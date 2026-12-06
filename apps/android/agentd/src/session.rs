use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex as StdMutex;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::error::ApiError;
use crate::store::{Store, StoredSession};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptPoint {
    ModelPartial,
    ToolPending,
    ToolResultPending,
    Unknown,
}

impl InterruptPoint {
    pub fn label(self) -> &'static str {
        match self {
            Self::ModelPartial => "model_partial",
            Self::ToolPending => "tool_pending",
            Self::ToolResultPending => "tool_result_pending",
            Self::Unknown => "unknown",
        }
    }

    pub fn safe_to_auto_resume(self) -> bool {
        matches!(self, Self::ModelPartial | Self::ToolResultPending)
    }
}
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Clone, Debug, Serialize)]
pub struct Frame {
    pub seq: u64,
    #[serde(rename = "type")]
    pub kind: String,
    pub data: Value,
    pub ts: u64,
}

pub struct PendingSlot {
    pub kind: String,
    pub tx: oneshot::Sender<Value>,
}

pub struct Inner {
    pub title: String,
    pub kind: String,
    pub parent_id: String,
    pub archived: bool,
    pub deleted_at: u64,
    pub seq: u64,
    pub frames: Vec<Frame>,
    pub created: u64,
    pub updated: u64,
    pub running: bool,
    pub pending: HashMap<String, PendingSlot>,
    pub projections: HashMap<String, Value>,
    pub messages: Vec<Value>,
    pub build_fixed: bool,
    pub build_runs: u32,
    pub usage_in: u64,
    pub usage_out: u64,
    pub task_id: String,
    pub pinned: bool,
}

struct ReplayGuard {
    tool: String,
    args_json: String,
    command: String,
    blocked: bool,
}
pub struct Session {
    pub id: String,
    pub inner: Mutex<Inner>,
    tx: broadcast::Sender<Frame>,
    pub cancel: Mutex<CancellationToken>,
    max_steps: AtomicU64,
    steps: AtomicU64,
    budget_exceeded: AtomicBool,
    force_compact: AtomicBool,
    compact_failures: AtomicU64,
    compact_failed_tokens: AtomicU64,
    approvals: StdMutex<HashMap<String, oneshot::Sender<bool>>>,
    resumable: StdMutex<Option<InterruptPoint>>,
    replay_guard: StdMutex<Option<ReplayGuard>>,
    store: Arc<Store>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub parent_id: String,
    pub archived: bool,
    pub archived_at: u64,
    pub deleted_at: u64,
    pub created_at: u64,
    pub updated_at: u64,
    pub running: bool,
    pub resumable: bool,
    pub interrupt_point: String,
    pub last_text: String,
    pub last_seq: u64,
    pub task_id: String,
    pub pinned: bool,
}

impl Session {
    pub fn new(
        id: String,
        title: String,
        store: Arc<Store>,
        kind: &str,
        parent_id: &str,
    ) -> Self {
        let (tx, _) = broadcast::channel(2048);
        let now = now_ms();
        let session = Self {
            id,
            inner: Mutex::new(Inner {
                title: title.clone(),
                kind: kind.to_string(),
                parent_id: parent_id.to_string(),
                archived: false,
                deleted_at: 0,
                seq: 0,
                frames: Vec::new(),
                created: now,
                updated: now,
                running: false,
                pending: HashMap::new(),
                projections: HashMap::new(),
                messages: Vec::new(),
                build_fixed: false,
                build_runs: 0,
                usage_in: 0,
                usage_out: 0,
                task_id: String::new(),
                pinned: false,
            }),
            tx,
            cancel: Mutex::new(CancellationToken::new()),
            max_steps: AtomicU64::new(0),
            steps: AtomicU64::new(0),
            budget_exceeded: AtomicBool::new(false),
            force_compact: AtomicBool::new(false),
            compact_failures: AtomicU64::new(0),
            compact_failed_tokens: AtomicU64::new(0),
            approvals: StdMutex::new(HashMap::new()),
            resumable: StdMutex::new(None),
            replay_guard: StdMutex::new(None),
            store,
        };
        session.store.insert_session(&StoredSession {
            id: session.id.clone(),
            title,
            created: now,
            updated: now,
            running: false,
            usage_in: 0,
            usage_out: 0,
            build_fixed: false,
            build_runs: 0,
            task_id: String::new(),
            pinned: false,
            kind: kind.to_string(),
            parent_id: parent_id.to_string(),
            archived: false,
            deleted_at: 0,
        });
        session
    }

    pub fn restore(store: Arc<Store>, stored: StoredSession) -> Self {
        let frames = store.frames(&stored.id);
        let projections = store.projections(&stored.id);
        let mut messages = store.messages(&stored.id);
        let repair = crate::context::repair_messages(&mut messages);
        if repair.changed {
            store.replace_messages(&stored.id, &messages);
        }
        let seq = frames.last().map(|frame| frame.seq).unwrap_or(0);
        let saved_resumable = projections.get("resumable").cloned();
        let (tx, _) = broadcast::channel(2048);
        let session = Self {
            id: stored.id,
            inner: Mutex::new(Inner {
                title: stored.title,
                kind: stored.kind,
                parent_id: stored.parent_id,
                archived: stored.archived,
                deleted_at: stored.deleted_at,
                seq,
                frames,
                created: stored.created,
                updated: stored.updated,
                running: false,
                pending: HashMap::new(),
                projections,
                messages,
                build_fixed: stored.build_fixed,
                build_runs: stored.build_runs,
                usage_in: stored.usage_in,
                usage_out: stored.usage_out,
                task_id: stored.task_id,
                pinned: stored.pinned,
            }),
            tx,
            cancel: Mutex::new(CancellationToken::new()),
            max_steps: AtomicU64::new(0),
            steps: AtomicU64::new(0),
            budget_exceeded: AtomicBool::new(false),
            force_compact: AtomicBool::new(false),
            compact_failures: AtomicU64::new(0),
            compact_failed_tokens: AtomicU64::new(0),
            approvals: StdMutex::new(HashMap::new()),
            resumable: StdMutex::new(None),
            replay_guard: StdMutex::new(None),
            store,
        };
        if let Some(saved) = saved_resumable {
            if saved.get("resumable").and_then(Value::as_bool) == Some(true) {
                let point = match saved.get("interruptPoint").and_then(Value::as_str) {
                    Some("model_partial") => InterruptPoint::ModelPartial,
                    Some("tool_pending") => InterruptPoint::ToolPending,
                    Some("tool_result_pending") => InterruptPoint::ToolResultPending,
                    _ => InterruptPoint::Unknown,
                };
                *session.resumable.lock().unwrap() = Some(point);
                if point == InterruptPoint::ToolPending {
                    if let Some((tool, args)) = session.pending_tool_call() {
                        session.set_replay_guard(&tool, &args);
                    }
                }
            }
        }
        session
    }
    pub fn has_subscribers(&self) -> bool {
        self.tx.receiver_count() > 0
    }
    pub fn register_approval(&self, id: &str) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut pending) = self.approvals.lock() {
            pending.insert(id.to_string(), tx);
        }
        rx
    }

    pub fn resolve_approval(&self, id: &str, approved: bool) -> bool {
        let sender = self.approvals.lock().ok().and_then(|mut pending| pending.remove(id));
        match sender {
            Some(sender) => {
                let _ = sender.send(approved);
                true
            }
            None => false,
        }
    }

    pub fn clear_approval(&self, id: &str) {
        if let Ok(mut pending) = self.approvals.lock() {
            pending.remove(id);
        }
    }
    pub fn publish(&self, kind: &str, data: Value) -> Frame {
        let frame = {
            let mut inner = self.inner.lock().unwrap();
            inner.seq += 1;
            inner.updated = now_ms();
            let frame = Frame {
                seq: inner.seq,
                kind: kind.to_string(),
                data,
                ts: now_ms(),
            };
            inner.frames.push(frame.clone());
            frame
        };
        let _ = self.tx.send(frame.clone());
        self.store.append_frame(&self.id, &frame);
        frame
    }

    pub fn project(&self, key: &str, value: Value) {
        self.inner.lock().unwrap().projections.insert(key.to_string(), value.clone());
        self.store.save_projection(&self.id, key, &value);
        self.publish("session/projection", json!({ "key": key, "value": value }));
    }

    pub fn set_title(&self, title: &str) {
        {
            self.inner.lock().unwrap().title = title.to_string();
        }
        self.store.save_title(&self.id, title);
        self.publish("session/title", json!({ "title": title }));
    }

    pub fn set_kind(&self, kind: &str) {
        self.inner.lock().unwrap().kind = kind.to_string();
        self.store.set_session_kind(&self.id, kind);
        self.publish("session/kind", json!({ "kind": kind }));
    }

    pub fn set_archived(&self, archived: bool) {
        self.inner.lock().unwrap().archived = archived;
        self.store.set_session_archived(&self.id, archived);
        self.project(
            "archivedAt",
            if archived { json!(now_ms()) } else { Value::Null },
        );
        self.publish("session/archived", json!({ "archived": archived }));
    }

    pub fn soft_delete(&self) {
        let now = now_ms();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.deleted_at = now;
        }
        self.store.set_session_deleted(&self.id, now);
        self.publish("session/deleted", json!({ "deletedAt": now }));
    }

    pub fn restore_deleted(&self) {
        {
            self.inner.lock().unwrap().deleted_at = 0;
        }
        self.store.set_session_deleted(&self.id, 0);
        self.publish("session/restored", json!({}));
    }

    pub fn kind(&self) -> String {
        self.inner.lock().unwrap().kind.clone()
    }

    pub fn subscribe(&self, last_seq: u64) -> (broadcast::Receiver<Frame>, Vec<Frame>) {
        let inner = self.inner.lock().unwrap();
        let replay = inner.frames.iter().filter(|frame| frame.seq > last_seq).cloned().collect();
        let receiver = self.tx.subscribe();
        (receiver, replay)
    }

    pub fn begin_turn(&self) -> Option<CancellationToken> {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.running {
                return None;
            }
            inner.running = true;
        }
        self.store.save_running(&self.id, true);
        self.steps.store(0, Ordering::SeqCst);
        self.budget_exceeded.store(false, Ordering::SeqCst);
        let token = CancellationToken::new();
        *self.cancel.lock().unwrap() = token.clone();
        Some(token)
    }

    /// Clears the running flag both in memory and on disk.
    pub fn end_turn(&self) {
        self.inner.lock().unwrap().running = false;
        self.store.save_running(&self.id, false);
    }

    pub fn set_build_state(&self, fixed: bool, runs: u32) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.build_fixed = fixed;
            inner.build_runs = runs;
        }
        self.store.save_build_state(&self.id, fixed, runs);
    }

    pub fn set_usage(&self, input: u64, output: u64) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.usage_in = input;
            inner.usage_out = output;
        }
        self.store.save_usage(&self.id, input, output);
        self.publish(
            "session/projection",
            json!({ "key": "usage", "value": { "input": input, "output": output } }),
        );
    }

    pub fn set_task_id(&self, task_id: &str) {
        self.inner.lock().unwrap().task_id = task_id.to_string();
        self.store.save_session_task(&self.id, task_id);
    }

    pub fn has_task(&self) -> bool {
        !self.inner.lock().unwrap().task_id.is_empty()
    }

    pub fn task_id(&self) -> String {
        self.inner.lock().unwrap().task_id.clone()
    }

    pub fn set_max_steps(&self, max_steps: u64) {
        self.max_steps.store(max_steps, Ordering::SeqCst);
    }

    pub fn max_steps(&self) -> u64 {
        self.max_steps.load(Ordering::SeqCst)
    }

    /// Returns false once the current turn has used all allowed tool calls.
    pub fn consume_step(&self) -> bool {
        let max = self.max_steps();
        if max == 0 {
            return true;
        }
        let used = self.steps.fetch_add(1, Ordering::SeqCst) + 1;
        if used > max {
            self.budget_exceeded.store(true, Ordering::SeqCst);
            false
        } else {
            true
        }
    }

    pub fn budget_exceeded(&self) -> bool {
        self.budget_exceeded.load(Ordering::SeqCst)
    }

    pub fn end_reason(&self, fallback: &str) -> String {
        if self.budget_exceeded() {
            "budget".to_string()
        } else {
            fallback.to_string()
        }
    }

    /// Called when the turn ends so a linked task reflects done/failed/cancelled.
    fn collect_artifacts(&self) -> Vec<String> {
        let mut paths: Vec<String> = Vec::new();
        for frame in self.store.frames(&self.id) {
            if frame.kind != "tool/call" {
                continue;
            }
            let name = frame.data.get("name").and_then(Value::as_str).unwrap_or("");
            if !matches!(name, "fs_write" | "edit_file" | "ssh_write_file") {
                continue;
            }
            let input = frame.data.get("input");
            let path = input
                .and_then(|value| {
                    value
                        .get("path")
                        .or_else(|| value.get("remotePath"))
                        .or_else(|| value.get("file"))
                })
                .and_then(Value::as_str)
                .unwrap_or("");
            if !path.is_empty() && !paths.iter().any(|existing| existing == path) {
                paths.push(path.to_string());
            }
        }
        paths
    }

    fn last_assistant_text(&self) -> Option<String> {
        for message in self.messages().iter().rev() {
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let Some(text) = message.get("content").and_then(Value::as_str) else {
                continue;
            };
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(1200).collect());
            }
        }
        // Remote sessions mirror frames instead of local chat messages.
        for frame in self.store.frames(&self.id).iter().rev() {
            if frame.kind != "assistant/message" {
                continue;
            }
            let Some(text) = frame.data.get("text").and_then(Value::as_str) else {
                continue;
            };
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.chars().take(1200).collect());
            }
        }
        None
    }

    pub fn finish_task(&self, reason: &str) {
        let task_id = self.inner.lock().unwrap().task_id.clone();
        if task_id.is_empty() {
            return;
        }
        if let Some(task) = self.store.task(&task_id) {
            if task.status != "running" {
                return;
            }
        }
        let (status, mut result) = match reason {
            "end_turn" => ("done", String::new()),
            "cancelled" => ("cancelled", "用户取消了任务".to_string()),
            "interrupted" => ("failed", "进程重启中断".to_string()),
            "error" => ("failed", "执行出错".to_string()),
            "timeout" => ("failed", "任务超时".to_string()),
            "budget" => ("failed", "超出工具调用预算".to_string()),
            _ => ("done", String::new()),
        };
        if status == "done" && result.is_empty() {
            if let Some(text) = self.last_assistant_text() {
                result = text;
            }
        }
        self.store.set_task_artifacts(&task_id, &self.collect_artifacts());
        self.store.update_task_status(&task_id, status, &result);
        if let Some(task) = self.store.task(&task_id) {
            crate::events::task_finished(&task.session_id, &task.id, &task.goal, status, &result);
        }
        self.publish(
            "task/status",
            json!({ "taskId": task_id, "status": status, "result": result }),
        );
    }

    pub fn push_message(&self, message: Value) {
        let idx = {
            let mut inner = self.inner.lock().unwrap();
            let idx = inner.messages.len();
            inner.messages.push(message.clone());
            idx
        };
        self.store.append_message(&self.id, idx, &message);
    }

    pub fn messages(&self) -> Vec<Value> {
        self.inner.lock().unwrap().messages.clone()
    }

    pub fn add_pending_user_request(&self, id: &str, text: &str, active: bool) {
        let mut requests = self.pending_user_requests();
        if !requests.iter().any(|item| item.get("id").and_then(Value::as_str) == Some(id)) {
            requests.push(json!({
                "id": id,
                "text": text,
                "createdAt": now_ms(),
                "active": active,
            }));
        }
        if requests.len() > 50 {
            let drop = requests.len() - 50;
            requests.drain(0..drop);
        }
        self.project("pending_user_requests", Value::Array(requests));
    }

    pub fn activate_pending_user_request(&self, id: &str) {
        let mut requests = self.pending_user_requests();
        for item in &mut requests {
            if item.get("id").and_then(Value::as_str) == Some(id) {
                item["active"] = json!(true);
            }
        }
        self.project("pending_user_requests", Value::Array(requests));
    }

    /// Successful turns close only their own active request; queued requests
    /// stay pending until their own turn starts.
    pub fn complete_active_user_requests(&self) {
        let requests: Vec<Value> = self
            .pending_user_requests()
            .into_iter()
            .filter(|item| !item.get("active").and_then(Value::as_bool).unwrap_or(false))
            .collect();
        self.project("pending_user_requests", Value::Array(requests));
    }

    pub fn pending_user_requests(&self) -> Vec<Value> {
        self.projections()
            .get("pending_user_requests")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    pub fn active_user_requests(&self) -> Vec<Value> {
        self.pending_user_requests()
            .into_iter()
            .filter(|item| item.get("active").and_then(Value::as_bool).unwrap_or(false))
            .collect()
    }
    /// Builds a compaction snapshot for the next model call. Raw messages are
    /// never rewritten; only this derived view is persisted as `compactState`.
    pub fn compaction_prompt(&self, target_tokens: u64) -> Option<String> {
        let raw = self.messages();
        let state = self.projections().get("compactState").cloned();
        let boundary = self.compact_boundary();
        let tail = raw.get(boundary..)?.to_vec();
        let dropped = crate::context::summary_prompt(&tail, target_tokens)?;
        let prior = state
            .as_ref()
            .and_then(|state| state.get("summaryText").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        let mut prompt = if prior.is_empty() {
            dropped
        } else {
            format!(
                "已有摘要（必须保留并合并，不要丢掉其中仍有效的信息）：\n{prior}\n\n本次新增、需要并入摘要的更早历史：\n{dropped}"
            )
        };
        let pending: Vec<String> = self
            .active_user_requests()
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_string))
            .collect();
        if !pending.is_empty() {
            prompt.push_str("\n\n[必须逐条保留原话的未完成用户指令]\n");
            for (index, text) in pending.iter().enumerate() {
                prompt.push_str(&format!("{}. {}\n", index + 1, text));
            }
        }
        Some(prompt)
    }

    pub fn compaction_prompt_all(&self, target_tokens: u64) -> Option<String> {
        crate::context::summary_prompt(&self.messages(), target_tokens)
    }

    fn compact_boundary(&self) -> usize {
        self.projections()
            .get("compactState")
            .filter(|state| state.get("applied").and_then(Value::as_bool).unwrap_or(false))
            .and_then(|state| state.get("summarizedUpToSeq").and_then(Value::as_u64))
            .unwrap_or(0) as usize
    }

    pub fn compact_now_with(
        &self,
        target_tokens: u64,
        summary: String,
        model: &str,
    ) -> crate::context::CompactReport {
        if summary.trim().is_empty() || model.trim().is_empty() {
            let before = crate::context::estimate_tokens(&self.messages());
            return crate::context::CompactReport {
                before_tokens: before,
                after_tokens: before,
                ..Default::default()
            };
        }
        if let Some(source) = self
            .projections()
            .get("compactState")
            .and_then(|state| state.get("source"))
            .and_then(Value::as_str)
        {
            if source != "model" {
                log::warn!("compactState source {source:?} is not model; replacing with model summary");
            }
        }
        let raw = self.messages();
        let boundary = self.compact_boundary().min(raw.len());
        let mut view = raw[boundary..].to_vec();
        let mut report =
            crate::context::compact_messages_with_summary(&mut view, target_tokens, &summary);
        if report.compacted {
            let new_boundary = boundary + report.dropped_messages;
            let summary_view = crate::context::estimate_tokens(&view);
            report.boundary = new_boundary;
            report.after_tokens = summary_view;
            report.before_tokens = crate::context::estimate_tokens(&raw);
            self.project(
                "compactState",
                json!({
                    "applied": true,
                    "summarizedUpToSeq": new_boundary,
                    "summaryText": report.summary,
                    "beforeTokens": report.before_tokens,
                    "afterTokens": report.after_tokens,
                    "droppedCount": report.dropped_messages,
                    "model": model,
                    "source": "model",
                    "createdAt": now_ms(),
                }),
            );
            self.note_compact_success();
        }
        self.take_compact();
        report
    }

    /// The transcript sent to the model: summary + messages after the compact
    /// boundary. The UI keeps rendering the untouched raw `messages`.
    pub fn model_view(&self) -> Vec<Value> {
        let raw = self.messages();
        let Some(state) = self.projections().get("compactState").cloned() else {
            return raw;
        };
        if !state.get("applied").and_then(Value::as_bool).unwrap_or(false) {
            return raw;
        }
        let boundary = state
            .get("summarizedUpToSeq")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let summary = state.get("summaryText").and_then(Value::as_str).unwrap_or("");
        if summary.trim().is_empty() || boundary > raw.len() {
            if boundary > raw.len() {
                log::warn!(
                    "compact boundary {} exceeds raw messages {}; falling back to raw",
                    boundary,
                    raw.len()
                );
            }
            return raw;
        }
        let mut view = vec![json!({
            "role": "system",
            "content": format!("[上下文摘要]\n{summary}"),
        })];
        view.extend(raw[boundary..].iter().cloned());
        view
    }

    pub fn compact_state(&self) -> Option<Value> {
        self.projections().get("compactState").cloned()
    }

    pub fn set_compact_state(&self, state: Option<Value>) {
        self.project("compactState", state.unwrap_or(Value::Null));
    }
    pub fn clear_compaction(&self) {
        self.project("compactState", Value::Null);
    }

    pub fn replace_messages(&self, messages: &[Value]) {
        self.inner.lock().unwrap().messages = messages.to_vec();
        self.store.replace_messages(&self.id, messages);
        self.clear_compaction();
    }

    /// Repairs/replacements of the raw transcript must not silently discard a
    /// valid derived summary. The compaction boundary is re-checked in
    /// `model_view`; an out-of-range boundary falls back to raw with a log.
    pub fn replace_raw_messages(&self, messages: &[Value]) {
        self.inner.lock().unwrap().messages = messages.to_vec();
        self.store.replace_messages(&self.id, messages);
    }

    pub fn request_compact(&self) {
        self.force_compact.store(true, Ordering::SeqCst);
    }

    pub fn auto_compact_allowed(&self, before_tokens: u64) -> bool {
        let failures = self.compact_failures.load(Ordering::SeqCst);
        if failures < 3 {
            return true;
        }
        let failed_at = self.compact_failed_tokens.load(Ordering::SeqCst);
        failed_at == 0 || before_tokens.saturating_mul(10) >= failed_at.saturating_mul(12)
    }

    pub fn note_compact_failure(&self, before_tokens: u64) {
        self.compact_failures.fetch_add(1, Ordering::SeqCst);
        self.compact_failed_tokens.store(before_tokens, Ordering::SeqCst);
    }

    pub fn note_compact_success(&self) {
        self.compact_failures.store(0, Ordering::SeqCst);
        self.compact_failed_tokens.store(0, Ordering::SeqCst);
    }

    pub fn take_compact(&self) -> bool {
        self.force_compact.swap(false, Ordering::SeqCst)
    }

    /// Inspects (and optionally repairs) unpaired tool calls/results.
    pub fn doctor(&self, repair: bool) -> Value {
        let mut messages = self.messages();
        let before = crate::context::estimate_tokens(&messages);
        let report = crate::context::repair_messages(&mut messages);
        let after = crate::context::estimate_tokens(&messages);
        if repair && report.changed {
            self.replace_raw_messages(&messages);
        }
        json!({
            "sessionId": self.id,
            "changed": report.changed,
            "removed": report.removed,
            "inserted": report.inserted,
            "messages": messages.len(),
            "tokensBefore": before,
            "tokensAfter": after,
            "repaired": repair && report.changed,
        })
    }

    /// Removes one persisted user message from the transcript and returns the
    /// attachment paths it referenced. The caller deletes the bytes only after
    /// the stored frame is gone, so a deleted message never keeps its image.
    pub fn delete_user_message(&self, message_id: &str) -> Result<Vec<String>, ApiError> {
        let (seq, paths) = {
            let mut inner = self.inner.lock().unwrap();
            if inner.running {
                return Err(ApiError::conflict(
                    "session-busy",
                    "会话正在运行，等这一轮结束再删除消息",
                ));
            }
            let Some(index) = inner.frames.iter().position(|frame| {
                frame.kind == "user/message"
                    && frame.data.get("messageId").and_then(Value::as_str) == Some(message_id)
            }) else {
                return Err(ApiError::not_found(format!("unknown message {message_id}")));
            };
            let frame = inner.frames.remove(index);
            let mut paths = Vec::new();
            if let Some(items) = frame.data.get("attachments").and_then(Value::as_array) {
                for item in items {
                    let Some(path) = item.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    if path.starts_with("attachments/")
                        && !paths.iter().any(|existing| existing == path)
                    {
                        paths.push(path.to_string());
                    }
                }
            }
            (frame.seq, paths)
        };
        self.store.delete_frames(&self.id, &[seq]);
        self.clear_compaction();
        self.publish("message/deleted", json!({ "messageId": message_id }));
        Ok(paths)
    }

    /// Register the blocking request before publishing it, so a fast client
    /// cannot answer a request the host has not recorded yet.
    pub async fn wait_request(
        &self,
        id: &str,
        kind: &str,
        data: Value,
        timeout: std::time::Duration,
    ) -> Option<Value> {
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.pending.insert(id.to_string(), PendingSlot { kind: kind.to_string(), tx });
        }
        let mut payload = if data.is_object() { data } else { json!({}) };
        if let Some(object) = payload.as_object_mut() {
            object.insert("questionId".into(), json!(id));
        }
        self.store.save_pending(&self.id, id, kind, &payload);
        self.publish("question/requested", payload.clone());
        crate::events::pending_requested(
            &self.id,
            id,
            kind,
            &pending_detail(&payload),
            &payload.to_string(),
        );

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(value)) => Some(value),
            _ => {
                self.inner.lock().unwrap().pending.remove(id);
                self.store.delete_pending(&self.id, id);
                crate::events::pending_resolved(id);
                self.publish("question/resolved", json!({ "questionId": id, "answers": {} }));
                None
            }
        }
    }

    pub fn respond(&self, id: &str, value: Value) -> Result<(), ApiError> {
        let slot = self.inner.lock().unwrap().pending.remove(id);
        let Some(slot) = slot else {
            return Err(ApiError::conflict("request-not-pending", format!("{id} is not pending")));
        };
        self.store.delete_pending(&self.id, id);
        let _ = slot.tx.send(value.clone());
        crate::events::pending_resolved(id);
        self.publish(
            "question/resolved",
            json!({
                "questionId": id,
                "answers": value.get("answers").cloned().unwrap_or(json!({})),
                "cancelled": value.get("cancelled").and_then(Value::as_bool).unwrap_or(false),
            }),
        );
        Ok(())
    }

    pub fn cancel(&self) {
        self.cancel.lock().unwrap().cancel();
        let slots: Vec<(String, PendingSlot)> = {
            let mut inner = self.inner.lock().unwrap();
            inner.pending.drain().collect()
        };
        for (id, slot) in slots {
            self.store.delete_pending(&self.id, &id);
            let _ = slot.tx.send(json!({ "cancelled": true }));
            crate::events::pending_resolved(&id);
            self.publish("question/resolved", json!({ "questionId": id, "answers": {} }));
        }
        self.store.save_running(&self.id, false);
        self.publish("session/status", json!({ "running": false }));
    }

    /// Infer where the last turn stopped from its persisted frame tail.
    /// - pending tool/call without a matching tool/result => ToolPending (unsafe)
    /// - last frame is assistant/chunk or assistant/message => ModelPartial (safe)
    /// - last frame is tool/result => ToolResultPending (safe)
    /// - anything else, including no turn/start => Unknown (unsafe)
    pub fn analyze_interrupted_turn(&self) -> InterruptPoint {
        use std::collections::HashMap;
        let inner = self.inner.lock().unwrap();
        let frames = &inner.frames;
        let Some(start) = frames.iter().rposition(|frame| frame.kind == "turn/start") else {
            return InterruptPoint::Unknown;
        };
        let tail = &frames[start..];
        let mut pending: HashMap<String, String> = HashMap::new();
        let mut last_kind = "";
        for frame in tail {
            last_kind = frame.kind.as_str();
            match frame.kind.as_str() {
                "tool/call" => {
                    let id = frame.data["callId"].as_str().unwrap_or("").to_string();
                    if !id.is_empty() {
                        pending.insert(
                            id,
                            frame.data["name"].as_str().unwrap_or("tool").to_string(),
                        );
                    }
                }
                "tool/result" => {
                    if let Some(id) = frame.data["callId"].as_str() {
                        pending.remove(id);
                    }
                }
                _ => {}
            }
        }
        if let Some(name) = pending.values().next() {
            let mut pending_names: Vec<&str> = pending.values().map(String::as_str).collect();
            pending_names.sort_unstable();
            let _ = name;
            return InterruptPoint::ToolPending;
        }
        match last_kind {
            "assistant/chunk" | "assistant/message" => InterruptPoint::ModelPartial,
            "tool/result" => InterruptPoint::ToolResultPending,
            _ => InterruptPoint::Unknown,
        }
    }

    pub fn resumable_point(&self) -> Option<InterruptPoint> {
        self.resumable.lock().ok().and_then(|value| *value)
    }

    pub fn take_resumable(&self) -> Option<InterruptPoint> {
        let taken = self.resumable.lock().ok().and_then(|mut value| value.take());
        if taken.is_some() {
            self.project("resumable", json!({ "resumable": false }));
        }
        taken
    }

    pub fn clear_resumable(&self) {
        let had = self.resumable.lock().ok().and_then(|mut value| value.take()).is_some();
        if had {
            self.project("resumable", json!({ "resumable": false }));
        }
    }
    pub fn set_resumable(&self, point: InterruptPoint) {
        if let Ok(mut value) = self.resumable.lock() {
            *value = Some(point);
        }
        self.project("resumable", json!({ "resumable": true, "interruptPoint": point.label() }));
    }

    /// For a tool that was in flight when the process died, append a synthetic
    /// tool result. This prevents the model from seeing an unresolved tool call
    /// and replaying it; the result explicitly says the outcome is unknown.
    pub fn attach_interrupted_tool_results(&self) -> usize {
        use std::collections::HashMap;
        let pending: HashMap<String, String> = {
            let inner = self.inner.lock().unwrap();
            let Some(start) = inner.frames.iter().rposition(|frame| frame.kind == "turn/start") else {
                return 0;
            };
            let mut pending = HashMap::new();
            for frame in &inner.frames[start..] {
                match frame.kind.as_str() {
                    "tool/call" => {
                        let id = frame.data["callId"].as_str().unwrap_or("").to_string();
                        if !id.is_empty() {
                            pending.insert(
                                id,
                                frame.data["name"].as_str().unwrap_or("tool").to_string(),
                            );
                        }
                    }
                    "tool/result" => {
                        if let Some(id) = frame.data["callId"].as_str() {
                            pending.remove(id);
                        }
                    }
                    _ => {}
                }
            }
            pending
        };
        if pending.is_empty() {
            return 0;
        }
        let existing: std::collections::HashSet<String> = self
            .messages()
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
            .filter_map(|message| message.get("tool_call_id").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let mut added = 0;
        for (id, name) in pending {
            if existing.contains(&id) {
                continue;
            }
            self.push_message(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": format!(
                    "进程重启：{name} 的结果未知。不要直接重放该操作；请先用只读命令核实当前状态，再决定是否重试。"
                ),
            }));
            added += 1;
        }
        added
    }
    fn pending_tool_call(&self) -> Option<(String, Value)> {
        use std::collections::HashMap;
        let inner = self.inner.lock().unwrap();
        let start = inner
            .frames
            .iter()
            .rposition(|frame| frame.kind == "turn/start")?;
        let mut pending: HashMap<String, (String, Value)> = HashMap::new();
        for frame in &inner.frames[start..] {
            match frame.kind.as_str() {
                "tool/call" => {
                    let id = frame.data["callId"].as_str().unwrap_or("").to_string();
                    if !id.is_empty() {
                        pending.insert(
                            id,
                            (
                                frame.data["name"].as_str().unwrap_or("tool").to_string(),
                                frame.data.get("input").cloned().unwrap_or_else(|| json!({})),
                            ),
                        );
                    }
                }
                "tool/result" => {
                    if let Some(id) = frame.data["callId"].as_str() {
                        pending.remove(id);
                    }
                }
                _ => {}
            }
        }
        pending.into_values().next()
    }

    pub fn set_replay_guard(&self, tool: &str, args: &Value) {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if let Ok(mut guard) = self.replay_guard.lock() {
            *guard = Some(ReplayGuard {
                tool: tool.to_string(),
                args_json: serde_json::to_string(args).unwrap_or_default(),
                command,
                blocked: false,
            });
        }
    }

    /// Returns a blocking message only for the first replay of the exact
    /// interrupted call. After that, the model has been informed and may retry.
    pub fn guard_replay(&self, tool: &str, args: &Value) -> Option<String> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let args_json = serde_json::to_string(args).unwrap_or_default();
        let mut slot = self.replay_guard.lock().ok()?;
        let guard = slot.as_mut()?;
        if guard.tool != tool {
            return None;
        }
        let exact = guard.args_json == args_json;
        let same_command = !guard.command.is_empty() && !command.is_empty() && guard.command == command;
        if !(exact || same_command) || guard.blocked {
            return None;
        }
        guard.blocked = true;
        Some("该操作在进程重启前已发起且结果未知，系统已阻止重复执行。请先用只读命令确认实际状态；若确需重试，请改变命令或在确认后重新发起。".into())
    }
    pub fn resume_prompt(&self) -> Option<String> {
        let point = self.resumable_point()?;
        let intro = "上一轮因进程重启被中断。已完成的部分见上文历史。请基于当前实际状态继续完成任务，不要重复已经完成的操作；不确定的操作先用只读命令核实。";
        let text = match point {
            InterruptPoint::ToolPending => format!(
                "{intro}\n上一次执行工具时进程重启，该操作是否生效未知。请先自行用只读命令确认现状，再决定是否重试；不要直接重放该操作。"
            ),
            InterruptPoint::Unknown => format!(
                "{intro}\n无法可靠判断上次中断点，请先核实当前状态，再决定下一步。"
            ),
            _ => intro.to_string(),
        };
        Some(text)
    }

    /// Called once at startup for a session that was mid-turn when the process
    /// died. Record an explicit resumable state; never fabricate a turn.
    pub fn mark_interrupted(&self) {
        let point = self.analyze_interrupted_turn();
        self.inner.lock().unwrap().running = false;
        self.store.save_running(&self.id, false);
        if let Ok(mut value) = self.resumable.lock() {
            *value = Some(point);
        }
        self.project("resumable", json!({ "resumable": true, "interruptPoint": point.label() }));
        if point == InterruptPoint::ToolPending {
            if let Some((tool, args)) = self.pending_tool_call() {
                self.set_replay_guard(&tool, &args);
            }
        }
        self.publish(
            "session/resumable",
            json!({
                "resumable": true,
                "interruptPoint": point.label(),
                "safeToAutoResume": point.safe_to_auto_resume(),
            }),
        );
        self.publish("turn/end", json!({ "reason": "interrupted" }));
        self.publish(
            "session/status",
            json!({
                "running": false,
                "resumable": true,
                "interruptPoint": point.label(),
            }),
        );
        self.finish_task("interrupted");
        log::warn!(
            "session {} was running at shutdown; marked interrupted at {:?}",
            self.id,
            point
        );
    }
    /// Pending requests cannot survive a process restart: resolve them as
    /// cancelled so the UI does not keep showing an answerable card.
    pub fn cancel_orphan_pending(&self) {
        for (pending_id, _kind) in self.store.pending(&self.id) {
            self.store.delete_pending(&self.id, &pending_id);
            self.publish(
                "question/resolved",
                json!({ "questionId": pending_id, "answers": {} }),
            );
        }
    }

    pub fn summary(&self) -> SessionSummary {
        let inner = self.inner.lock().unwrap();
        let last_text = inner
            .frames
            .iter()
            .rev()
            .find(|frame| frame.kind == "user/message")
            .and_then(|frame| frame.data.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        let resumable = self.resumable.lock().ok().and_then(|value| *value);
        SessionSummary {
            id: self.id.clone(),
            title: inner.title.clone(),
            kind: inner.kind.clone(),
            parent_id: inner.parent_id.clone(),
            archived: inner.archived,
            archived_at: inner
                .projections
                .get("archivedAt")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            deleted_at: inner.deleted_at,
            created_at: inner.created,
            updated_at: inner.updated,
            running: inner.running,
            resumable: resumable.is_some(),
            interrupt_point: resumable.map(|point| point.label().to_string()).unwrap_or_default(),
            last_text,
            last_seq: inner.seq,
            task_id: inner.task_id.clone(),
            pinned: inner.pinned,
        }
    }

    pub fn set_pinned(&self, pinned: bool) {
        self.inner.lock().unwrap().pinned = pinned;
        self.store.set_session_pinned(&self.id, pinned);
    }

    pub fn projections(&self) -> HashMap<String, Value> {
        self.inner.lock().unwrap().projections.clone()
    }
}

pub struct Hub {
    pub config: Config,
    pub sessions: Mutex<HashMap<String, Arc<Session>>>,
    pub store: Arc<Store>,
    pub ssh_pool: Arc<StdMutex<Option<Arc<crate::ssh::MachineManager>>>>,
    pub remote: Option<Arc<crate::remote::RemoteManager>>,
    pending_dispatch: Mutex<Vec<(String, u64)>>,
    repair_mode: AtomicBool,
}

impl Hub {
    pub fn new(
        config: Config,
        store: Arc<Store>,
        ssh_pool: Option<Arc<crate::ssh::MachineManager>>,
        remote: Option<Arc<crate::remote::RemoteManager>>,
    ) -> Self {
        let hub = Self {
            config,
            sessions: Mutex::new(HashMap::new()),
            store: store.clone(),
            ssh_pool: Arc::new(StdMutex::new(ssh_pool)),
            remote,
            pending_dispatch: Mutex::new(Vec::new()),
            repair_mode: AtomicBool::new(
                store.get_meta("repair.mode").as_deref() == Some("1"),
            ),
        };
        hub.restore();
        hub
    }

    fn restore(&self) {
        let stored = self.store.sessions();
        let mut restored = Vec::with_capacity(stored.len());
        for row in stored {
            let was_running = row.running;
            let session = Arc::new(Session::restore(self.store.clone(), row));
            session.cancel_orphan_pending();
            if was_running {
                session.mark_interrupted();
            }
            restored.push(session);
        }
        if !restored.is_empty() {
            log::info!("restored {} session(s) from sqlite", restored.len());
        }
        let mut sessions = self.sessions.lock().unwrap();
        for session in restored {
            sessions.insert(session.id.clone(), session);
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    pub fn create(&self, title: String) -> Arc<Session> {
        let session = Arc::new(Session::new(
            uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            title,
            self.store.clone(),
            "chat",
            "",
        ));
        self.sessions.lock().unwrap().insert(session.id.clone(), session.clone());
        session
    }

    pub fn create_child(&self, parent_id: &str, title: String) -> Arc<Session> {
        let session = Arc::new(Session::new(
            uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            title,
            self.store.clone(),
            "child",
            parent_id,
        ));
        self.sessions.lock().unwrap().insert(session.id.clone(), session.clone());
        session
    }

    /// The durable main role. `mainSessionId` in meta is authoritative; if it
    /// points at an archived/deleted session, the most recently active session
    /// is promoted and the old main is downgraded atomically.
    pub fn current_main_session(&self) -> Arc<Session> {
        if let Some(id) = self.store.get_meta("mainSessionId") {
            if let Ok(session) = self.require(&id) {
                let summary = session.summary();
                if summary.deleted_at == 0 && !summary.archived {
                    if summary.kind != "main" {
                        self.promote_main(&session);
                    }
                    return session;
                }
            }
        }
        let candidate = {
            let sessions: Vec<Arc<Session>> =
                self.sessions.lock().unwrap().values().cloned().collect();
            sessions
                .into_iter()
                .filter(|session| {
                    let summary = session.summary();
                    summary.deleted_at == 0
                        && !summary.archived
                        && summary.kind != "repair"
                })
                .max_by_key(|session| session.summary().updated_at)
        };
        if let Some(session) = candidate {
            self.promote_main(&session);
            return session;
        }
        let session = Arc::new(Session::new(
            uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            "主会话".into(),
            self.store.clone(),
            "main",
            "",
        ));
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session.clone());
        self.store.set_meta("mainSessionId", &session.id);
        session
    }

    pub fn machine_pool(&self) -> Option<Arc<crate::ssh::MachineManager>> {
        self.ssh_pool.lock().ok().and_then(|pool| pool.clone())
    }

    pub fn replace_machine_pool(&self, pool: Option<Arc<crate::ssh::MachineManager>>) {
        if let Ok(mut slot) = self.ssh_pool.lock() {
            *slot = pool;
        }
    }

    pub fn is_current_main(&self, session_id: &str) -> bool {
        self.current_main_session().id == session_id
    }

    pub fn set_main_session(&self, session_id: &str) -> Result<Arc<Session>, ApiError> {
        let target = self.require(session_id)?;
        let summary = target.summary();
        if summary.archived || summary.deleted_at > 0 {
            return Err(ApiError::conflict(
                "main-unavailable",
                "归档或删除的会话不能设为主会话",
            ));
        }
        self.promote_main(&target);
        Ok(target)
    }

    fn promote_main(&self, target: &Arc<Session>) {
        let sessions: Vec<Arc<Session>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            if session.id != target.id && session.summary().kind == "main" {
                session.set_kind("chat");
            }
        }
        if target.summary().kind != "main" {
            target.set_kind("main");
        }
        self.store.set_meta("mainSessionId", &target.id);
    }

    pub fn require(&self, id: &str) -> Result<Arc<Session>, ApiError> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("unknown session {id}")))
    }

    /// Queue a task for the background dispatcher. Used by tools so a tool
    /// call does not recursively await another agent turn.
    pub fn queue_task_dispatch(&self, task_id: String) {
        self.queue_task_dispatch_at(task_id, now_ms());
    }

    pub fn queue_task_dispatch_at(&self, task_id: String, ready_at: u64) {
        self.pending_dispatch.lock().unwrap().push((task_id, ready_at));
    }

    pub fn repair_mode(&self) -> bool {
        self.repair_mode.load(Ordering::SeqCst)
    }

    pub fn set_repair_mode(&self, enabled: bool) {
        self.repair_mode.store(enabled, Ordering::SeqCst);
        self.store
            .set_meta("repair.mode", if enabled { "1" } else { "0" });
    }

    pub fn session_chain(&self, session_id: &str) -> Vec<String> {
        let sessions = self.sessions.lock().unwrap();
        let mut chain = Vec::new();
        let mut current = session_id.to_string();
        for _ in 0..64 {
            if current.is_empty() || chain.iter().any(|id| id == &current) {
                break;
            }
            chain.push(current.clone());
            let Some(session) = sessions.get(&current) else { break };
            current = session.inner.lock().unwrap().parent_id.clone();
        }
        chain
    }

    pub fn repair_session_for(&self, target_session_id: &str) -> Option<Arc<Session>> {        self.sessions
            .lock()
            .unwrap()
            .values()
            .find(|session| {
                let inner = session.inner.lock().unwrap();
                inner.kind == "repair"
                    && inner.parent_id == target_session_id
                    && inner.deleted_at == 0
            })
            .cloned()
    }

    pub fn create_repair_session(&self, target: &str, title: String) -> Arc<Session> {
        let session = Arc::new(Session::new(
            uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            title,
            self.store.clone(),
            "repair",
            target,
        ));
        self.sessions
            .lock()
            .unwrap()
            .insert(session.id.clone(), session.clone());
        session
    }

    /// Backs up and hard-deletes every repair session. Returns their ids.
    pub fn purge_repair_sessions(&self) -> Vec<String> {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| session.inner.lock().unwrap().kind == "repair")
            .cloned()
            .collect();
        let mut ids = Vec::new();
        for session in sessions {
            ids.push(session.id.clone());
            self.sessions.lock().unwrap().remove(&session.id);
            self.store.purge_session(&session.id);
        }
        ids
    }

    /// Hard-deletes one session and its rows. Callers must have already
    /// archived/collected attachments and written the local audit line.
    pub fn purge_session(&self, session: &Arc<Session>) {
        self.sessions.lock().unwrap().remove(&session.id);
        self.store.purge_session(&session.id);
    }

    pub fn take_due_tasks(&self, now: u64) -> Vec<String> {        let mut pending = self.pending_dispatch.lock().unwrap();
        let mut due = Vec::new();
        let mut keep = Vec::new();
        for (task_id, ready_at) in pending.drain(..) {
            if ready_at <= now {
                due.push(task_id);
            } else {
                keep.push((task_id, ready_at));
            }
        }
        *pending = keep;
        due
    }

    pub fn list_active(&self) -> Vec<SessionSummary> {
        self.list()
            .into_iter()
            .filter(|session| !session.archived)
            .collect()
    }

    pub fn list(&self) -> Vec<SessionSummary> {
        let mut sessions: Vec<Arc<Session>> = self.sessions.lock().unwrap().values().cloned().collect();
        sessions.sort_by(|a, b| {
            let a_main = a.inner.lock().unwrap().kind == "main";
            let b_main = b.inner.lock().unwrap().kind == "main";
            b_main
                .cmp(&a_main)
                .then_with(|| b.inner.lock().unwrap().updated.cmp(&a.inner.lock().unwrap().updated))
        });
        sessions
            .iter()
            .filter(|session| session.inner.lock().unwrap().deleted_at == 0)
            .map(|session| session.summary())
            .collect()
    }
}

/// Short, notification-friendly description of a blocking request.
fn pending_detail(data: &Value) -> String {
    let raw = data
        .pointer("/questions/0/question")
        .and_then(Value::as_str)
        .unwrap_or("Agent 需要你做一个选择");
    raw.chars().take(160).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_now_persists_smaller_consistent_history() {
        let dir = std::env::temp_dir().join(format!(
            "agentd-session-compact-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(Store::open(dir.to_str().unwrap()).expect("open store"));
        let session = Session::new("s_compact".into(), "t".into(), store.clone(), "chat", "");
        for index in 0..30 {
            session.push_message(json!({"role":"user","content":format!("问题 {index} {}", "a".repeat(200))}));
            session.push_message(json!({"role":"assistant","content":"","tool_calls":[
                {"id":format!("c{index}"),"type":"function","function":{"name":"shell","arguments":"{}"}}
            ]}));
            session.push_message(json!({"role":"tool","tool_call_id":format!("c{index}"),"content":"b".repeat(400)}));
            session.push_message(json!({"role":"assistant","content":"回答"}));
        }
        let raw_before = session.messages();
        let before = crate::context::estimate_tokens(&raw_before);
        let report = session.compact_now_with(before / 2, "固定测试摘要，保留目标与结论。".to_string(), "test-model");
        assert!(report.compacted);
        assert!(session.model_view().len() < raw_before.len());
        assert!(
            crate::context::estimate_tokens(&session.model_view()) < before,
            "model view must be smaller"
        );
        assert_eq!(
            session.messages().len(),
            raw_before.len(),
            "raw transcript must stay untouched"
        );
        assert!(session.compact_state().is_some(), "compact state must persist");
        assert!(!session.take_compact(), "manual compaction must clear the queued flag");
        let mut raw_after = session.messages();
        let repaired = crate::context::repair_messages(&mut raw_after);
        assert!(!repaired.changed, "raw transcript must remain consistent");
        let mut view = session.model_view();
        let repaired_view = crate::context::repair_messages(&mut view);
        assert!(!repaired_view.changed, "model view must not split tool pairs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_state_survives_raw_repair_and_never_leaks_into_raw() {
        let dir = std::env::temp_dir().join(format!(
            "agentd-session-repair-compact-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(Store::open(dir.to_str().unwrap()).expect("open store"));
        let session = Session::new("s_repair".into(), "t".into(), store.clone(), "chat", "");
        for index in 0..10 {
            session.push_message(json!({"role":"user","content":format!("问题 {index} {}", "a".repeat(260))}));
            session.push_message(json!({"role":"assistant","content":"回答"}));
        }
        let before = crate::context::estimate_tokens(&session.messages());
        let report = session.compact_now_with(before / 2, "摘要保留标记".to_string(), "test-model");
        assert!(report.compacted);
        let state = session.compact_state().expect("compact state");
        assert_eq!(state["source"], "model");
        assert_eq!(state["model"], "test-model");
        assert!(!state["summaryText"].as_str().unwrap_or("").is_empty());
        session.push_message(json!({
            "role":"assistant",
            "content":"",
            "tool_calls":[{"id":"orphan","type":"function","function":{"name":"shell","arguments":"{}"}}]
        }));
        let mut raw = session.messages();
        let repaired = crate::context::repair_messages(&mut raw);
        assert!(repaired.changed);
        session.replace_raw_messages(&raw);
        assert!(session.compact_state().is_some(), "repair must keep compact state");
        assert!(session
            .model_view()
            .first()
            .and_then(|message| message.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("上下文摘要"));
        assert!(!session.messages().iter().any(|message| {
            message
                .get("content")
                .and_then(Value::as_str)
                .map(|text| text.starts_with("[上下文摘要]"))
                .unwrap_or(false)
        }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_compaction_does_not_reuse_first_summary() {
        let dir = std::env::temp_dir().join(format!(
            "agentd-session-recompact-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(Store::open(dir.to_str().unwrap()).expect("open store"));
        let session = Session::new("s_re".into(), "t".into(), store.clone(), "chat", "");
        for index in 0..8 {
            session.push_message(json!({"role":"user","content":format!("第一段 {index} {}", "a".repeat(300))}));
            session.push_message(json!({"role":"assistant","content":"回答一"}));
        }
        let before = crate::context::estimate_tokens(&session.messages());
        session.compact_now_with(before / 2, "FIRST_SUMMARY_TOKEN".to_string(), "test-model");
        for index in 0..8 {
            session.push_message(json!({"role":"user","content":format!("第二段 {index} {}", "b".repeat(300))}));
            session.push_message(json!({"role":"assistant","content":"回答二"}));
        }
        let report = session.compact_now_with(before / 2, "固定测试摘要，保留目标与结论。".to_string(), "test-model");
        assert!(report.compacted);
        assert!(
            !report.summary.contains("FIRST_SUMMARY_TOKEN"),
            "the second deterministic summary must not include the first summary"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_model_summary_leaves_state_and_messages_untouched() {
        let dir = std::env::temp_dir().join(format!(
            "agentd-session-no-summary-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(Store::open(dir.to_str().unwrap()).expect("open store"));
        let session = Session::new("s_no_summary".into(), "t".into(), store.clone(), "chat", "");
        for index in 0..8 {
            session.push_message(json!({"role":"user","content":format!("历史 {index} {}", "z".repeat(300))}));
            session.push_message(json!({"role":"assistant","content":"回答"}));
        }
        let before_tokens = crate::context::estimate_tokens(&session.messages());
        session.compact_now_with(before_tokens / 2, "有效摘要".to_string(), "test-model");
        let state_before = session.compact_state();
        let len_before = session.messages().len();
        let report = session.compact_now_with(before_tokens / 2, String::new(), "test-model");
        assert!(!report.compacted);
        assert_eq!(session.messages().len(), len_before);
        assert_eq!(session.compact_state(), state_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_compact_boundary_falls_back_without_touching_raw() {
        let dir = std::env::temp_dir().join(format!(
            "agentd-session-boundary-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(Store::open(dir.to_str().unwrap()).expect("open store"));
        let session = Session::new("s_boundary".into(), "t".into(), store.clone(), "chat", "");
        for index in 0..6 {
            session.push_message(json!({"role":"user","content":format!("历史 {index} {}", "x".repeat(300))}));
            session.push_message(json!({"role":"assistant","content":"好的"}));
        }
        let before = crate::context::estimate_tokens(&session.messages());
        session.compact_now_with(before / 2, "固定测试摘要".to_string(), "test-model");
        let raw = session.messages();
        let shortened = vec![raw[0].clone()];
        session.replace_raw_messages(&shortened);
        assert_eq!(session.messages().len(), 1);
        let view = session.model_view();
        assert_eq!(view.len(), 1, "invalid boundary must fall back to raw");
        assert_eq!(view[0]["content"], shortened[0]["content"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_interrupt_points() {
        let dir = std::env::temp_dir().join(format!("interrupt-{}", uuid::Uuid::new_v4().simple()));
        let store = Arc::new(Store::open(dir.to_str().unwrap()).unwrap());
        let session = Session::new("i".into(), "i".into(), store, "chat", "");
        session.publish("turn/start", json!({}));
        session.publish("assistant/chunk", json!({ "delta": "half" }));
        assert_eq!(session.analyze_interrupted_turn(), InterruptPoint::ModelPartial);
        session.publish("tool/call", json!({ "callId": "c1", "name": "shell" }));
        assert_eq!(session.analyze_interrupted_turn(), InterruptPoint::ToolPending);
        session.publish("tool/result", json!({ "callId": "c1", "ok": true }));
        assert_eq!(session.analyze_interrupted_turn(), InterruptPoint::ToolResultPending);
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn replay_guard_blocks_exact_call_once() {
        let dir = std::env::temp_dir().join(format!("guard-{}", uuid::Uuid::new_v4().simple()));
        let store = Arc::new(Store::open(dir.to_str().unwrap()).unwrap());
        let session = Session::new("g".into(), "g".into(), store, "chat", "");
        session.set_replay_guard("shell", &json!({"command":"sleep 30"}));
        assert!(session.guard_replay("shell", &json!({"command":"sleep 30","timeout":60000})).is_some());
        assert!(session.guard_replay("shell", &json!({"command":"sleep 30"})).is_none());
        assert!(session.guard_replay("shell", &json!({"command":"echo ok"})).is_none());
        assert!(session.guard_replay("fs_read", &json!({"command":"sleep 30"})).is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clear_resumable_removes_banner_state() {
        let dir = std::env::temp_dir().join(format!("resume-clear-{}", uuid::Uuid::new_v4().simple()));
        let store = Arc::new(Store::open(dir.to_str().unwrap()).unwrap());
        let session = Session::new("r".into(), "r".into(), store.clone(), "chat", "");
        session.set_resumable(InterruptPoint::ModelPartial);
        assert!(session.summary().resumable);
        session.clear_resumable();
        assert!(!session.summary().resumable);
        assert_eq!(
            store.projections(&session.id).get("resumable").and_then(|value| value.get("resumable")).and_then(Value::as_bool),
            Some(false)
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
