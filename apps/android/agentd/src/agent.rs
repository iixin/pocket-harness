use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::error::ApiError;
use crate::llm;
use crate::session::{Hub, Session};
use crate::tools;

/// Maximum number of LLM round-trips (and therefore tool-call rounds) in one
/// turn. This is a per-turn safety stop, separate from the task/session tool
/// budget (`max_steps`, where 0 means unlimited).
const MAX_STEPS_PER_TURN: usize = 50;

fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", &uuid::Uuid::new_v4().simple().to_string()[..8])
}

pub async fn start_turn(
    hub: Arc<Hub>,
    session: Arc<Session>,
    text: String,
    rpc_id: String,
) -> Result<String, ApiError> {
    start_turn_with_images(hub, session, text, rpc_id, Vec::new(), Vec::new(), None).await
}

/// Like [`start_turn`], but the first user message can carry image data URLs so
/// a vision-capable model can see phone captures, plus per-image metadata so
/// the transcript can render the same images after a restart.
///
/// `model` pins this turn to a specific model (the voice page uses it to force
/// `qwen-flash`); `None` keeps the configured default.
pub async fn start_turn_with_images(
    hub: Arc<Hub>,
    session: Arc<Session>,
    text: String,
    rpc_id: String,
    images: Vec<String>,
    attachments: Vec<Value>,
    model: Option<String>,
) -> Result<String, ApiError> {
    let Some(cancel) = session.begin_turn() else {
        return Err(ApiError::conflict("session-busy", "this session already has a running turn"));
    };
    crate::events::turn_active(true);
    let message_id = new_id("msg");
    session.add_pending_user_request(&message_id, &text, true);
    if session.messages().is_empty() && !session.has_task() {
        let title: String = text.trim().replace('\n', " ").chars().take(24).collect();
        session.set_title(if title.is_empty() { "新会话" } else { &title });
    }
    session.publish("turn/start", json!({ "turnId": new_id("turn") }));
    session.publish("session/status", json!({ "running": true }));
    session.publish(
        "user/message",
        json!({
            "messageId": &message_id,
            "text": &text,
            "rpcId": &rpc_id,
            "images": images.len(),
            "attachments": attachments,
        }),
    );
    let content = if images.is_empty() {
        json!(text)
    } else {
        let mut parts = vec![json!({ "type": "text", "text": text })];
        for url in images {
            parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
        Value::Array(parts)
    };
    session.push_message(json!({ "role": "user", "content": content }));

    let worker_hub = hub.clone();
    let worker_session = session.clone();
    tokio::spawn(async move {
        run_turn(worker_hub, worker_session, cancel, model).await;
    });
    Ok(message_id)
}

/// Persist a user prompt immediately, even when the session is busy. The
/// user/message frame is published now so the UI shows it; the model only
/// sees it when `drain_queue` starts the queued turn.
pub fn enqueue_prompt(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    text: &str,
    rpc_id: &str,
    images: Vec<String>,
    attachments: Vec<Value>,
) -> (String, usize) {
    let message_id = new_id("msg");
    session.add_pending_user_request(&message_id, text, false);
    if session.messages().is_empty() && !session.has_task() {
        let title: String = text.trim().replace('\n', " ").chars().take(24).collect();
        session.set_title(if title.is_empty() { "新会话" } else { &title });
    }
    session.publish(
        "user/message",
        json!({
            "messageId": &message_id,
            "text": text,
            "rpcId": rpc_id,
            "images": images.len(),
            "attachments": attachments,
        }),
    );
    hub.store.enqueue_prompt(
        &message_id,
        &session.id,
        text,
        rpc_id,
        &images,
        &attachments,
    );
    let position = hub.store.queued_prompt_count(&session.id);
    session.publish(
        "prompt/queued",
        json!({ "messageId": &message_id, "position": position }),
    );
    (message_id, position)
}

fn prompt_content(prompt: &crate::store::QueuedPrompt) -> Value {
    if prompt.images.is_empty() {
        json!(prompt.text)
    } else {
        let mut parts = vec![json!({ "type": "text", "text": prompt.text })];
        for url in &prompt.images {
            parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
        }
        Value::Array(parts)
    }
}

async fn start_queued_turn(
    hub: Arc<Hub>,
    session: Arc<Session>,
    prompt: crate::store::QueuedPrompt,
) -> Result<(), ApiError> {
    let Some(cancel) = session.begin_turn() else {
        return Err(ApiError::conflict("session-busy", "this session already has a running turn"));
    };
    crate::events::turn_active(true);
    session.publish("turn/start", json!({ "turnId": new_id("turn") }));
    session.publish("session/status", json!({ "running": true }));
    let already_recorded = session.messages().iter().any(|message| {
        message
            .get("queueId")
            .and_then(Value::as_str)
            .map(|id| id == prompt.id)
            .unwrap_or(false)
    });
    if !already_recorded {
        session.push_message(json!({
            "role": "user",
            "content": prompt_content(&prompt),
            "queueId": &prompt.id,
        }));
    }
    hub.store.delete_queued_prompt(&prompt.id);
    let worker_hub = hub.clone();
    let worker_session = session.clone();
    tokio::spawn(async move {
        run_turn(worker_hub, worker_session, cancel, None).await;
    });
    Ok(())
}

/// Consume exactly one queued prompt. The next one is consumed by `finish`
/// after this turn ends, preserving arrival order.
async fn drain_queue(hub: Arc<Hub>, session: Arc<Session>) {
    if session.summary().running {
        return;
    }
    let Some(prompt) = hub
        .store
        .queued_prompts(&session.id)
        .into_iter()
        .next()
    else {
        return;
    };
    if let Err(error) = start_queued_turn(hub, session, prompt).await {
        log::warn!("queued prompt start failed: {}", error.message);
    }
}

/// Startup recovery for prompts persisted before a process restart.
pub fn drain_all_queued(hub: Arc<Hub>) {
    let sessions: Vec<Arc<Session>> = hub
        .sessions
        .lock()
        .unwrap()
        .values()
        .cloned()
        .collect();
    for session in sessions {
        let hub = hub.clone();
        tokio::spawn(async move {
            drain_queue(hub, session).await;
        });
    }
}

/// Persist first, then try to start. A concurrent turn makes this a queued
/// prompt instead of a lost 409.
pub async fn submit_prompt(
    hub: Arc<Hub>,
    session: Arc<Session>,
    text: String,
    rpc_id: String,
    images: Vec<String>,
    attachments: Vec<Value>,
    model: Option<String>,
) -> Result<(String, bool), ApiError> {
    let running = session.summary().running;
    let queued = hub.store.queued_prompt_count(&session.id) > 0;
    if running || queued {
        let (message_id, _) =
            enqueue_prompt(&hub, &session, &text, &rpc_id, images, attachments);
        if !running {
            tokio::spawn(drain_queue(hub, session));
        }
        return Ok((message_id, true));
    }
    match start_turn_with_images(
        hub.clone(),
        session.clone(),
        text.clone(),
        rpc_id.clone(),
        images.clone(),
        attachments.clone(),
        model.clone(),
    )
    .await
    {
        Ok(message_id) => Ok((message_id, false)),
        Err(error) if error.code == "session-busy" => {
            let (message_id, _) =
                enqueue_prompt(&hub, &session, &text, &rpc_id, images, attachments);
            Ok((message_id, true))
        }
        Err(error) => Err(error),
    }
}
fn compaction_guard_error(after: u64, threshold: u64) -> Option<String> {
    if after >= threshold {
        Some(format!("压缩后仍有 {after} tokens，未低于阈值 {threshold}"))
    } else {
        None
    }
}
async fn run_turn(
    hub: Arc<Hub>,
    session: Arc<Session>,
    cancel: CancellationToken,
    model: Option<String>,
) {
    if !hub.config.has_api_key() {
        session.publish(
            "host/agent-error",
            json!({ "message": "未配置 API Key，请在设置里填写后再试。" }),
        );
        finish(&hub, &session, "error");
        return;
    }
    let result = run_live(&hub, &session, &cancel, model.as_deref()).await;
    match result {
        Ok(reason) => finish(&hub, &session, &reason),
        Err(message) => {
            session.publish("host/agent-error", json!({ "message": message }));
            finish(&hub, &session, "error");
        }
    }
}

fn finish(hub: &Arc<Hub>, session: &Arc<Session>, reason: &str) {
    if reason == "end_turn" {
        session.clear_resumable();
        session.complete_active_user_requests();
    }
    session.end_turn();
    session.publish("turn/end", json!({ "reason": reason }));
    session.publish("session/status", json!({ "running": false }));
    session.finish_task(reason);
    crate::events::turn_active(false);
    let drain_hub = hub.clone();
    let drain_session = session.clone();
    tokio::spawn(async move {
        drain_queue(drain_hub, drain_session).await;
    });
    let task_id = session.task_id();
    if task_id.is_empty() {
        return;
    }
    let Some(task) = hub.store.task(&task_id) else { return };
    if task.parent_session_id.is_empty() {
        return;
    }
    if let Some(parent) = hub.get(&task.parent_session_id) {
        let result_text: String = task.result.chars().take(3000).collect();
        parent.push_message(json!({
            "role": "system",
            "content": format!(
                "[子任务结果] {} · {}\n目标：{}\n结果：{}\n产物：{}",
                task.id,
                task.status,
                task.goal,
                if result_text.trim().is_empty() { "（无文本结果）" } else { &result_text },
                if task.artifacts.is_empty() { "无".to_string() } else { task.artifacts.join("、") }
            ),
        }));
        parent.publish(
            "task/result",
            json!({
                "taskId": task.id,
                "status": task.status,
                "goal": task.goal,
                "result": task.result,
                "artifacts": task.artifacts,
                "sessionId": session.id,
                "parentSessionId": task.parent_session_id,
            }),
        );
        if task.status == "failed" && task.attempts < 3 && reason == "error" {
            let delay_ms = 5_000u64.saturating_mul(task.attempts.max(1));
            hub.store
                .set_task_retry(&task.id, crate::session::now_ms() + delay_ms);
            parent.publish(
                "task/retry_scheduled",
                json!({
                    "taskId": task.id,
                    "attempt": task.attempts + 1,
                    "delayMs": delay_ms,
                }),
            );
        }
    }
}

fn update_usage(session: &Session, usage: &Option<Value>) {
    let Some(usage) = usage else { return };
    let (input, output) = {
        let mut inner = session.inner.lock().unwrap();
        inner.usage_in += usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        inner.usage_out += usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
        (inner.usage_in, inner.usage_out)
    };
    session.set_usage(input, output);
}

fn enter_repair_mode(hub: &Arc<Hub>, session: &Arc<Session>, reason: &str) {
    let backup = crate::server::backup_session(hub, session, "auto").ok();
    let doctor = session.doctor(false);
    let repair_session = hub.repair_session_for(&session.id).unwrap_or_else(|| {
        hub.create_repair_session(
            &session.id,
            format!("修复 · {}", session.summary().title),
        )
    });
    let diagnosis = crate::server::diagnose_sessions(hub);
    repair_session.project("repairDiagnosis", json!(diagnosis));
    repair_session.publish(
        "repair/diagnosis",
        json!({ "text": diagnosis }),
    );
    hub.set_repair_mode(true);
    session.publish(
        "session/repair_mode",
        json!({
            "auto": true,
            "reason": reason,
            "backup": backup,
            "doctor": doctor,
            "repairSessionId": repair_session.id,
        }),
    );
}

fn repair_system_prompt(hub: &Hub, session: &Session) -> String {
    let mut prompt = tools::system_prompt(&hub.config.workspace);
    prompt.push_str(
        "\n\n[修复模式] 当前唯一任务是诊断并修复本 App 的会话，重点是坏掉的对话。修复模式下不加载会话历史；先用 session_list 定位、session_read_messages 只读查看原始消息、session_doctor(false) 诊断，再按需 session_doctor(true)、session_restore_latest、session_rewrite_messages 或 session_scan 修复。除修会话外保持只读；修好后向用户报告并请用户决定是否退出修复模式。",
    );
    if let Some(diagnosis) = session
        .projections()
        .get("repairDiagnosis")
        .and_then(Value::as_str)
    {
        prompt.push_str("\n\n");
        prompt.push_str(diagnosis);
    }
    prompt
}

fn current_turn_messages(session: &Session) -> Vec<Value> {
    let messages = session.messages();
    let start = messages
        .iter()
        .rposition(|message| message.get("role").and_then(Value::as_str) == Some("user"))
        .unwrap_or(0);
    messages[start..].to_vec()
}

fn runtime_context(hub: &Hub) -> Option<String> {
    let pool = hub.machine_pool()?;
    let id = pool.active_id();
    let (platform, shell) = pool.runtime_for(Some(&id))?;
    if platform.is_empty() {
        return None;
    }
    let info = pool.infos().iter().find(|info| info.id == id)?;
    let root = if platform == "windows" { "盘符根目录（如 C:\\）" } else { "/" };
    let commands = match platform.as_str() {
        "windows" => "Get-NetTCPConnection / Get-Process / pwsh / cmd；不可用 lsof / uname / brew",
        "macos" => "lsof / uname / brew / zsh；不可用 Get-NetTCPConnection / pwsh",
        _ => "ss / lsof / uname / bash；不可用 Get-NetTCPConnection / pwsh",
    };
    let mut text = format!(
        "[运行环境] 当前机器 {} ({})，platform={}，shell={}\n- 路径分隔符 {}，磁盘根目录 {}\n- 可用命令：{}\n- 命令按 {} 语法书写，不要包成其它 shell",
        info.name,
        info.label,
        platform,
        shell,
        if platform == "windows" { "\\" } else { "/" },
        root,
        commands,
        shell,
    );
    if pool.infos().len() > 1 {
        let others: Vec<String> = pool
            .infos()
            .iter()
            .filter(|other| other.id != id)
            .map(|other| {
                format!(
                    "{}@{}{}",
                    other.name,
                    other
                        .hosts
                        .first()
                        .map(|host| host.host.as_str())
                        .unwrap_or(""),
                    other
                        .hosts
                        .first()
                        .map(|host| format!(":{}", host.port))
                        .unwrap_or_default()
                )
            })
            .collect();
        text.push_str(&format!(
            "\n- 还有其他机器（{}），跨机操作时用 machine 参数",
            others.join("、")
        ));
    }
    Some(text)
}
fn memory_system_prompt(hub: &Hub, session: &Session) -> String {
    if session.kind() == "repair" {
        return repair_system_prompt(hub, session);
    }
    let mut prompt = tools::system_prompt(&hub.config.workspace);
    if let Some(context) = runtime_context(hub) {
        log::info!("runtime context: {context}");
        prompt.push_str("\n\n");
        prompt.push_str(&context);
    }
    prompt.push_str(
        "\n\n[会话进度] 需要记录本会话的执行步骤时用 step_add/step_update/step_done。这里只是你自己的草稿纸，只写本会话，用户只读。",
    );
    if hub.is_current_main(&session.id) {
        prompt.push_str(
            "\n\n[主会话] 你现在是新主会话，拥有完整工具集和全局计划维护权限。可以调用 session_digest 按需了解其它会话历史，不要自动全量扫描。若对话中明确出现未来的事，克制地用 plan_add 整理进全局计划；不要批量乱写。",
        );
    }
    let mut global = Vec::new();
    let mut local = Vec::new();
    let mut chars = 0usize;
    for memory in hub.store.memories(Some("active")) {
        if memory.scope == "global" {
            if global.len() < 20 {
                global.push(format!("- {}", memory.text));
                chars += memory.text.chars().count();
            }
        } else if memory.scope == "session" && memory.source_session == session.id {
            local.push(format!("- {}", memory.text));
            chars += memory.text.chars().count();
        }
        if chars > 4000 {
            break;
        }
    }
    if !global.is_empty() {
        prompt.push_str("\n\n[全局记忆]\n");
        prompt.push_str(&global.join("\n"));
    }
    if !local.is_empty() {
        prompt.push_str("\n\n[本会话记忆]\n");
        prompt.push_str(&local.join("\n"));
    }
    prompt
}

async fn stream_once(
    config: &Config,
    messages: &[Value],
    tools: &Value,
    session: &Arc<Session>,
    message_id: &str,
) -> Result<(llm::LlmDone, String), String> {
    let buffer = Arc::new(Mutex::new(String::new()));
    let publish_buffer = buffer.clone();
    let publish_id = message_id.to_string();
    let publish_session = session.clone();
    let done = llm::stream_chat(config, messages, tools, move |delta| {
        publish_buffer.lock().unwrap().push_str(delta);
        publish_session.publish(
            "assistant/chunk",
            json!({ "messageId": &publish_id, "delta": delta }),
        );
    })
    .await
    .map_err(|error| error.to_string())?;
    let text = buffer.lock().unwrap().clone();
    Ok((done, text))
}

async fn execute_tool_batch(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    calls: &[Value],
    cancel: &CancellationToken,
) -> Vec<(Value, String)> {
    let mut futures = Vec::new();
    for call in calls {
        let hub = hub.clone();
        let session = session.clone();
        let cancel = cancel.clone();
        let call = call.clone();
        futures.push(async move {
            let id = call["id"].clone();
            let result = tools::execute_tool(&hub, &session, &call, &cancel).await;
            (id, result)
        });
    }
    futures_util::future::join_all(futures).await
}

/// Estimate one tool result in the same currency as `turn_tokens` so a single
/// huge result cannot silently consume the whole turn budget before the next
/// model call happens.
fn tool_result_tokens(result: &str) -> u64 {
    crate::context::estimate_tokens(&[json!({ "role": "tool", "content": result })])
}

fn emit_turn_budget_stop(
    session: &Arc<Session>,
    message_id: &str,
    text: &str,
    turn_tokens: u64,
    budget: u64,
) {
    let message = format!("本轮已使用 {turn_tokens} tokens，超过预算 {budget}，已停止继续调用模型。");
    // Close any open assistant bubble before reporting the budget stop;
    // otherwise the UI keeps a streaming cursor forever.
    session.publish(
        "assistant/message",
        json!({ "messageId": message_id, "text": text }),
    );
    session.publish("host/agent-error", json!({ "message": message }));
}

async fn run_live(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    cancel: &CancellationToken,
    model: Option<&str>,
) -> Result<String, String> {
    if let Some(pool) = hub.machine_pool() {
        let _ = pool.ensure_runtime(None).await;
    }
    let mut turn_tokens: u64 = 0;
    let mut prompt_baseline: u64 = 0;
    // Tool results are billed when they are produced; the next prompt contains
    // them again, so remember how much was already charged to avoid billing a
    // single result twice.
    let mut charged_tool_tokens: u64 = 0;
    let mut context_retried = false;
    for _ in 0..MAX_STEPS_PER_TURN {
        if cancel.is_cancelled() {
            return Ok(session.end_reason("cancelled"));
        }
        let message_id = new_id("msg");
        let repair_mode = session.kind() == "repair";
        let mut history = if repair_mode {
            current_turn_messages(session)
        } else {
            session.model_view()
        };
        if !repair_mode {
            // Repair tool pairs only in the derived view; raw history is immutable.
            let _ = crate::context::repair_messages(&mut history);
        }
        let mut compaction_failure: Option<String> = None;
        let mut over_window = false;
        if !repair_mode {
            let threshold = hub.config.context_window.saturating_mul(7) / 10;
            let forced = session.take_compact();
            let before = crate::context::estimate_tokens(&history);
            over_window = before > threshold;
            if forced || over_window {
                let can_try = forced || session.auto_compact_allowed(before);
                let previous = session.compact_state();
                if can_try {
                    let target = hub.config.context_window.saturating_mul(55) / 100;
                    match session.compaction_prompt(target) {
                        Some(prompt) => {
                            session.publish(
                                "context/summarizing",
                                json!({ "active": true, "message": "正在总结历史…" }),
                            );
                            match crate::context::summarize_with_model(&hub.config, &prompt).await {
                                Ok(summary) => {
                                    let compacted = session.compact_now_with(
                                        target,
                                        summary,
                                        &hub.config.model,
                                    );
                                    session.publish(
                                        "context/summarizing",
                                        json!({ "active": false }),
                                    );
                                    if compacted.compacted {
                                        history = session.model_view();
                                        session.publish(
                                            "context/compacted",
                                            json!({
                                                "before": compacted.before_tokens,
                                                "after": compacted.after_tokens,
                                                "dropped": compacted.dropped_messages,
                                                "forced": forced,
                                                "threshold": threshold,
                                                "source": "model",
                                                "model": hub.config.model,
                                            }),
                                        );
                                    } else {
                                        compaction_failure = Some("摘要没有缩短历史".into());
                                    }
                                }
                                Err(error) => {
                                    session.note_compact_failure(before);
                                    compaction_failure = Some(error.clone());
                                    session.publish(
                                        "context/summarizing",
                                        json!({ "active": false, "error": &error }),
                                    );
                                    log::warn!("context summary failed; history untouched: {error}");
                                }
                            }
                        }
                        None => {
                            compaction_failure = Some("没有可压缩的历史片段".into());
                        }
                    }
                } else {
                    compaction_failure = Some("连续摘要失败，自动压缩已暂停".into());
                }
                let after = crate::context::estimate_tokens(&history);
                if compaction_failure.is_none() {
                    compaction_failure = compaction_guard_error(after, threshold);
                }
                if let Some(error) = &compaction_failure {
                    session.set_compact_state(previous);
                    session.publish(
                        "context/compaction-failed",
                        json!({
                            "error": error,
                            "beforeTokens": before,
                            "afterTokens": after,
                            "threshold": threshold,
                            "historyUntouched": true,
                        }),
                    );
                    return Err(format!("上下文压缩未达到安全阈值，已在调用模型前中止；历史未改动：{error}"));
                }
            }
        }
        let pending = session.active_user_requests();
        if !pending.is_empty() {
            let mut checklist = String::from("[未完成用户指令清单] 以下用户原话尚未被最终回答，必须逐条处理：\n");
            for (index, item) in pending.iter().enumerate() {
                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    checklist.push_str(&format!("{}. {}\n", index + 1, text));
                }
            }
            history.push(json!({ "role": "system", "content": checklist }));
        }

        let mut messages =
            vec![json!({ "role": "system", "content": memory_system_prompt(hub, session) })];
        messages.extend(history);
        let tools_value = tools::tools(hub.machine_pool().is_some(), hub.config.tool_output_chars);
        let mut call_config = hub.config.clone();
        // A caller-supplied model (the voice page pins qwen-flash) applies to
        // the foreground calls of this turn; the repair model still wins when
        // self-heal is active.
        if let Some(pinned) = model.map(str::trim).filter(|value| !value.is_empty()) {
            call_config.model = pinned.to_string();
        }
        if repair_mode && !hub.config.repair_model.trim().is_empty() {
            call_config.model = hub.config.repair_model.trim().to_string();
        }

        let mut attempt = stream_once(&call_config, &messages, &tools_value, session, &message_id).await;
        if let Err(error) = &attempt {
            if !repair_mode && !context_retried && crate::error::AgentError::is_context_overflow(error) {
                context_retried = true;
                session.request_compact();
                log::warn!("context overflow; forcing compaction before retry");
                continue;
            }
            log::warn!("model call failed, attempting self-heal: {error}");
            let mut repaired_summary = (0usize, 0usize);
            let retry_history = if repair_mode {
                current_turn_messages(session)
            } else {
                let mut view = session.model_view();
                let repaired = crate::context::repair_messages(&mut view);
                repaired_summary = (repaired.inserted, repaired.removed);
                view
            };
            if !repair_mode {
                session.publish(
                    "context/repaired",
                    json!({
                        "inserted": repaired_summary.0,
                        "removed": repaired_summary.1,
                    }),
                );
            }
            let mut retry_messages = vec![json!({
                "role": "system",
                "content": memory_system_prompt(hub, session),
            })];
            retry_messages.extend(retry_history);
            attempt = stream_once(&call_config, &retry_messages, &tools_value, session, &message_id).await;
        }

        let (done, text) = match attempt {
            Ok(value) => value,
            Err(error) => {
                enter_repair_mode(hub, session, &error);
                if over_window && compaction_failure.is_some() {
                    return Err(format!(
                        "上下文已超过窗口且摘要失败，请手动压缩或新建会话：{error}"
                    ));
                }
                return Err(format!("模型调用失败，已进入修复模式并尝试自愈：{error}"));
            }
        };
        update_usage(session, &done.usage);
        if let Some(usage) = &done.usage {
            let prompt = usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            if prompt_baseline == 0 {
                prompt_baseline = prompt;
            }
            // Budget counts growth during this turn, not the already-existing history.
            // Tool results were already charged when produced and are part of
            // this growth, so remove that part to keep the count honest.
            turn_tokens += prompt
                .saturating_sub(prompt_baseline)
                .saturating_sub(charged_tool_tokens);
            turn_tokens += usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
            if hub.config.turn_token_budget > 0 && turn_tokens > hub.config.turn_token_budget {
                emit_turn_budget_stop(
                    session,
                    &message_id,
                    &text,
                    turn_tokens,
                    hub.config.turn_token_budget,
                );
                return Ok("error".into());
            }
        }
        if !text.trim().is_empty() {
            session.publish(
                "assistant/message",
                json!({ "messageId": &message_id, "text": &text }),
            );
        }

        if done.tool_calls.is_empty() {
            let text = if text.trim().is_empty() {
                "（模型没有返回内容，再试一次？）".to_string()
            } else {
                text
            };
            session.push_message(json!({ "role": "assistant", "content": &text }));
            return Ok("end_turn".into());
        }

        session.push_message(json!({
            "role": "assistant",
            "content": &text,
            "tool_calls": done.tool_calls.clone()
        }));
        let results = execute_tool_batch(hub, session, &done.tool_calls, cancel).await;
        for (id, result) in results {
            if cancel.is_cancelled() {
                return Ok(session.end_reason("cancelled"));
            }
            session.push_message(json!({
                "role": "tool",
                "tool_call_id": &id,
                "content": &result
            }));
            // Charge the result to this turn's budget immediately: a single
            // oversized tool output must stop the turn instead of being sent
            // to the model and eating the whole window.
            let cost = tool_result_tokens(&result);
            charged_tool_tokens = charged_tool_tokens.saturating_add(cost);
            turn_tokens = turn_tokens.saturating_add(cost);
            if hub.config.turn_token_budget > 0 && turn_tokens > hub.config.turn_token_budget {
                let message = format!(
                    "本轮已使用 {turn_tokens} tokens（含工具结果 {cost} tokens），超过预算 {}，已停止继续调用模型。",
                    hub.config.turn_token_budget
                );
                session.publish("host/agent-error", json!({ "message": message }));
                return Ok("error".into());
            }
        }
    }
    session.publish(
        "host/agent-error",
        json!({ "message": format!("工具调用超过 {MAX_STEPS_PER_TURN} 轮，已停止。") }),
    );
    Ok("error".into())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "nearby-agent-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ))
    }

    fn test_config(base_url: String, data_dir: &str, workspace: &str) -> crate::config::Config {
        crate::config::Config {
            api_key: "test-key".into(),
            base_url,
            model: "test-model".into(),
            protocol: "openai".into(),
            host: "127.0.0.1".into(),
            port: 0,
            web_dir: String::new(),
            data_dir: data_dir.to_string(),
            workspace: workspace.to_string(),
            snapshot_dir: String::new(),
            remote_workspace: String::new(),
            remote_command: String::new(),
            remote_timeout_secs: 3600,
            context_window: 128_000,
            repair_model: String::new(),
            approval_mode: "normal".into(),
            turn_token_budget: 1_000_000,
            tool_output_chars: 24_000,
            max_concurrent_child_sessions: 3,
            resume_interrupted: "manual".into(),
            machines: Vec::new(),
            mesh_enabled: false,
            mesh_port: crate::config::DEFAULT_MESH_PORT,
            mesh_bind: String::new(),
            device_id: "test-device".into(),
            device_name: "test-device".into(),
            pair_token: String::new(),
            paired_devices: Vec::new(),
            rhost_enabled: false,
            rhost_port: 18080,
        }
    }

    #[tokio::test]
    async fn parallel_tool_calls_keep_order_and_overlap() {
        let dir = temp_dir("parallel-tools");
        std::fs::create_dir_all(&dir).unwrap();
        let config = test_config("http://127.0.0.1:1".into(), dir.to_str().unwrap(), dir.to_str().unwrap());
        let store = std::sync::Arc::new(crate::store::Store::open(dir.to_str().unwrap()).unwrap());
        let hub = std::sync::Arc::new(Hub::new(config, store, None, None));
        let session = hub.create("parallel".into());
        let calls = vec![
            json!({"id":"a","function":{"name":"shell","arguments":"{\"command\":\"sleep 1\"}"}}),
            json!({"id":"b","function":{"name":"shell","arguments":"{\"command\":\"sleep 1\"}"}}),
            json!({"id":"c","function":{"name":"shell","arguments":"{\"command\":\"sleep 1\"}"}}),
        ];
        let cancel = CancellationToken::new();
        let seq_started = std::time::Instant::now();
        for call in &calls {
            let _ = tools::execute_tool(&hub, &session, call, &cancel).await;
        }
        let seq_elapsed = seq_started.elapsed();
        let started = std::time::Instant::now();
        let results = execute_tool_batch(&hub, &session, &calls, &cancel).await;
        let elapsed = started.elapsed();
        eprintln!("sequential={seq_elapsed:?} parallel={elapsed:?}");
        assert_eq!(results.iter().map(|(id, _)| id.as_str().unwrap()).collect::<Vec<_>>(), vec!["a", "b", "c"]);
        assert!(elapsed < std::time::Duration::from_millis(2500), "elapsed {elapsed:?}");
        assert!(elapsed < seq_elapsed, "parallel {elapsed:?} vs sequential {seq_elapsed:?}");
        std::fs::remove_dir_all(dir).ok();
    }    #[tokio::test]
    async fn turn_stops_at_token_budget() {
        let root = temp_dir("budget");
        let data_dir = root.join("data");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("hello.txt"), "hi").unwrap();
        let store = Arc::new(crate::store::Store::open(data_dir.to_str().unwrap()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(mock_llm(listener, 3));
        let mut config = test_config(
            format!("http://{address}"),
            data_dir.to_str().unwrap(),
            workspace.to_str().unwrap(),
        );
        config.turn_token_budget = 1;
        let hub = Arc::new(Hub::new(config, store, None, None));
        let session = hub.create("budget".into());
        start_turn(hub, session.clone(), "跑".into(), "rpc-budget".into())
            .await
            .expect("turn starts");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while session.inner.lock().unwrap().running {
            assert!(tokio::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The budget stop is expected to end the turn before the mock has
        // served all tool rounds. Wait for the turn (above), not for every
        // accept, otherwise this test blocks forever on a mock that is never
        // contacted again.
        server.abort();
        let _ = server.await;
        let frames = session.inner.lock().unwrap().frames.clone();
        let error = frames.iter().find(|frame| frame.kind == "host/agent-error").unwrap();
        eprintln!("budget-error={}", error.data["message"]);
        assert!(frames.iter().any(|frame| frame.kind == "host/agent-error"));
        std::fs::remove_dir_all(root).ok();
    }    /// Reads one complete HTTP request so the client finishes sending its JSON
    /// body before the mock writes the SSE response.
    async fn read_request(socket: &mut TcpStream) {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut header_end = None;
        loop {
            let Ok(read) = socket.read(&mut chunk).await else { return };
            if read == 0 {
                return;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if header_end.is_none() {
                if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                    header_end = Some(index + 4);
                }
            }
            let Some(end) = header_end else { continue };
            let headers = String::from_utf8_lossy(&buffer[..end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if buffer.len() >= end + length {
                return;
            }
        }
    }

    /// Minimal OpenAI-compatible SSE endpoint. The first `tool_rounds` calls
    /// ask for one `fs_list` tool call; the last call answers with text.
    async fn mock_llm(listener: TcpListener, tool_rounds: usize) -> usize {
        let mut requests = 0;
        for _ in 0..=tool_rounds {
            let Ok((mut socket, _)) = listener.accept().await else { return requests };
            requests += 1;
            read_request(&mut socket).await;
            let payload = if requests <= tool_rounds {
                format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_{requests}\",\"type\":\"function\",\"function\":{{\"name\":\"fs_list\",\"arguments\":\"{{\\\"path\\\":\\\".\\\"}}\"}}}}]}}}}]}}\n\ndata: [DONE]\n\n"
                )
            } else {
                "data: {\"choices\":[{\"delta\":{\"content\":\"完成\"}}],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":1000}}\n\ndata: [DONE]\n\n"
                    .to_string()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
        requests
    }

    #[tokio::test]
    async fn turn_keeps_going_past_the_old_eight_round_limit() {
        assert_eq!(MAX_STEPS_PER_TURN, 50);
        let root = temp_dir("steps");
        let data_dir = root.join("data");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&data_dir).expect("data dir");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::write(workspace.join("hello.txt"), "hi").expect("seed workspace");

        let store = Arc::new(crate::store::Store::open(data_dir.to_str().unwrap()).expect("store"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let server = tokio::spawn(mock_llm(listener, 12));
        let config = test_config(
            format!("http://{address}"),
            data_dir.to_str().unwrap(),
            workspace.to_str().unwrap(),
        );
        let hub = Arc::new(Hub::new(config, store.clone(), None, None));
        let session = hub.create("steps".into());

        start_turn_with_images(
            hub.clone(),
            session.clone(),
            "数一数".into(),
            "rpc-test".into(),
            Vec::new(),
            Vec::new(),
            None,
        )
        .await
        .expect("turn starts");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while session.inner.lock().unwrap().running {
            assert!(
                tokio::time::Instant::now() < deadline,
                "turn did not finish before the deadline"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let requests = server.await.expect("mock server");
        assert_eq!(requests, 13, "12 tool rounds plus the final answer");

        let frames = session.inner.lock().unwrap().frames.clone();
        assert!(
            !frames.iter().any(|frame| frame.kind == "host/agent-error"),
            "the old 8-round cutoff must not fire"
        );
        assert!(frames.iter().any(|frame| {
            frame.kind == "turn/end"
                && frame.data.get("reason").and_then(Value::as_str) == Some("end_turn")
        }));
        assert_eq!(
            session
                .messages()
                .iter()
                .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
                .count(),
            12
        );

        drop(session);
        drop(hub);
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[tokio::test]
    async fn running_prompts_are_persisted_then_drained_in_order() {
        let root = temp_dir("prompt-queue");
        let data_dir = root.join("data");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let store = Arc::new(crate::store::Store::open(data_dir.to_str().unwrap()).unwrap());
        let mut config = test_config(String::new(), data_dir.to_str().unwrap(), workspace.to_str().unwrap());
        config.api_key.clear();
        let hub = Arc::new(Hub::new(config, store.clone(), None, None));
        let session = hub.create("queued".into());
        let _cancel = session.begin_turn().expect("turn starts");
        for index in 0..3 {
            let (_, position) = enqueue_prompt(
                &hub,
                &session,
                &format!("queued prompt {index}"),
                &format!("rpc-{index}"),
                Vec::new(),
                Vec::new(),
            );
            assert_eq!(position, index + 1);
        }
        assert_eq!(store.queued_prompt_count(&session.id), 3);
        assert_eq!(
            session
                .messages()
                .iter()
                .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
                .count(),
            0,
            "queued prompts must not enter the running turn"
        );
        session.end_turn();
        drain_all_queued(hub.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while store.queued_prompt_count(&session.id) > 0
            || session.summary().running
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "queue did not drain"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let users: Vec<String> = session
            .messages()
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .filter_map(|message| message.get("content").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(users, vec!["queued prompt 0".to_string(), "queued prompt 1".to_string(), "queued prompt 2".to_string()]);
        assert_eq!(
            session
                .inner
                .lock()
                .unwrap()
                .frames
                .iter()
                .filter(|frame| frame.kind == "user/message")
                .count(),
            3,
            "each queued prompt must be visible immediately"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn compaction_guard_aborts_at_or_above_threshold() {
        assert!(compaction_guard_error(threshold_value(), threshold_value()).is_some());
        assert!(compaction_guard_error(threshold_value() + 1, threshold_value()).is_some());
        assert!(compaction_guard_error(threshold_value() - 1, threshold_value()).is_none());
    }

    fn threshold_value() -> u64 {
        89_600
    }

    #[test]
    fn compaction_prompt_keeps_pending_user_original_text() {
        let root = temp_dir("compact-pending");
        let data_dir = root.join("data");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let store = Arc::new(crate::store::Store::open(data_dir.to_str().unwrap()).unwrap());
        let hub = Arc::new(Hub::new(
            test_config(String::new(), data_dir.to_str().unwrap(), workspace.to_str().unwrap()),
            store,
            None,
            None,
        ));
        let session = hub.create("pending".into());
        for index in 0..8 {
            session.push_message(json!({"role":"user","content":format!("很早的问题 {index} {}", "x".repeat(500))}));
            session.push_message(json!({"role":"assistant","content":format!("很早的回答 {index} {}", "y".repeat(500))}));
        }
        session.add_pending_user_request("req-1", "请保留这条未完成原话：把侧栏搜索框补上", true);
        let prompt = session.compaction_prompt(500).expect("summary prompt");
        assert!(prompt.contains("请保留这条未完成原话：把侧栏搜索框补上"));
    }
}

