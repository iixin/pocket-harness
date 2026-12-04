//! Sessions: creation, the event log, projections, snapshots and prompt admission.
//!
//! The shapes are copied from the JS reference (`packages/protocol-cli/src/host/turns.mjs`)
//! and `dispatch/PROTOCOL-CONTRACT.md` §7, including the values of the
//! `session/follow` projection object, so a real UI sees the fields it expects
//! and the comparison script can diff the field trees.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::{self, normalize_preset, ApprovalPolicy, DEFAULT_AGENT_PRESET};
use crate::assistant::AssistantStreamState;
use crate::cancel::CancelToken;
use crate::event::{now_ms, Event, EventLog, Journal};
use crate::ids::new_id;
use crate::llm::{ChatMessage, ImagePart, Llm, ToolCall};
use crate::pipeline;
use crate::tools::ToolRuntime;

/// Resolve one durable attachment id to `(media type, base64 bytes)`.
///
/// The Host installs this reader so a Session's `image` content parts can cite a
/// durable reference (`{ type: "image", attachment: { attachmentId, … } }`) the
/// way the official UI renders them, while the model request still receives the
/// bytes. Without a reader the kernel falls back to inline `source` blocks.
pub type AttachmentReader = Arc<dyn Fn(&str) -> Option<(String, String)> + Send + Sync>;

/// Permission preset locally-owned sessions run under (matches the observed Host
/// and the JS reference).
pub const LOCAL_PRESET: &str = "danger-full-access";
/// Maximum model steps in one turn; `0` means **unlimited**.
///
/// The official `dsh-agent-loop` has no step cap at all: `Agent.turn()` runs
/// `while (true)` and a step ends only when the model stops issuing tool calls,
/// hits its output-token ceiling, errors, or the turn is aborted
/// (`dsh-agent-loop/src/agent.ts:350-428` in the installed 0.2.2-rc.5 asar:
/// `while (true)`, `step/start`, `turn/end`).
/// This Host used to default to 8 and the Android JNI forced 18, which stopped
/// long tool chains ("执行 18 条左右就停下来了"). Keep `0` for parity; a caller
/// that explicitly wants a safety valve can set a positive value (CLI
/// `--max-steps`), and that path ends the turn visibly with `STEP_LIMIT`.
pub const DEFAULT_MAX_STEPS: usize = 0;
/// Estimated-token threshold for automatic context compaction.
///
/// The official `dsh-compaction-basic` compacts at
/// `min(contextWindow * thresholdRatio, contextWindow - reservedCompletionTokens
/// - headroomTokens)` with `thresholdRatio = 0.8`, `headroomTokens = 65_536`
/// (`packages/compaction/compaction-basic/src/config.ts:20,75,191-194` in the
/// installed asar). For a 128k window and the 8k output reservation the
/// DeepSeek adapter uses, that is `128_000 - 8_192 - 65_536 = 54_272` estimated
/// tokens (the 0.8 cap, 102_400, is not the binding one). Use that as the
/// aligned trigger. `0` disables compaction.
pub const DEFAULT_CONTEXT_BUDGET_TOKENS: usize = 54_272;

#[derive(Debug, Clone)]
pub struct KernelConfig {
    pub cwd: PathBuf,
    pub agent_preset: String,
    pub max_steps: usize,
    pub shell_timeout: Duration,
    /// Explicit system prompt override; `None` derives it from the preset.
    pub system_prompt: Option<String>,
    pub approval_policy: ApprovalPolicy,
    pub context_budget_tokens: usize,
}

impl KernelConfig {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            agent_preset: DEFAULT_AGENT_PRESET.to_string(),
            max_steps: DEFAULT_MAX_STEPS,
            shell_timeout: Duration::from_secs(10),
            system_prompt: None,
            approval_policy: ApprovalPolicy::Never,
            context_budget_tokens: DEFAULT_CONTEXT_BUDGET_TOKENS,
        }
    }

    /// Resolve the per-Session settings for an (already normalized) preset.
    pub fn session_settings(&self, agent_preset: &str) -> SessionSettings {
        let preset = normalize_preset(agent_preset);
        SessionSettings {
            max_steps: self.max_steps,
            system_prompt: self
                .system_prompt
                .clone()
                .filter(|prompt| !prompt.trim().is_empty())
                .or_else(|| agent::system_prompt_for(preset, &self.cwd)),
            approval_policy: self.approval_policy,
            context_budget_tokens: self.context_budget_tokens,
        }
    }
}

/// Runtime knobs copied into each [`Session`].
#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub max_steps: usize,
    pub system_prompt: Option<String>,
    pub approval_policy: ApprovalPolicy,
    pub context_budget_tokens: usize,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            max_steps: DEFAULT_MAX_STEPS,
            system_prompt: None,
            approval_policy: ApprovalPolicy::Never,
            context_budget_tokens: DEFAULT_CONTEXT_BUDGET_TOKENS,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CreateRequest {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub workspace_id: Option<String>,
    pub agent_preset: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CreateResult {
    pub session_id: String,
    pub agent_preset: String,
    pub created: bool,
}

impl CreateResult {
    /// `session/create` wire value: `{ sessionId, agentPreset }`.
    pub fn to_wire(&self) -> Value {
        json!({ "sessionId": self.session_id, "agentPreset": self.agent_preset })
    }
}

#[derive(Debug, Clone)]
pub struct EventsPage {
    pub cursor: i64,
    pub records: Vec<Value>,
    pub has_more: bool,
}

impl EventsPage {
    pub fn to_wire(&self) -> Value {
        json!({ "cursor": self.cursor, "records": self.records, "hasMore": self.has_more })
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub header: Value,
    pub projections: Value,
    pub cursor: i64,
    pub records: Vec<Value>,
    pub has_more: bool,
    /// `{revision, activeAttempt?}` — the assistant-stream baseline, including
    /// the compact prefix of a live attempt (mid-attempt join / replay).
    pub assistant_stream: Value,
}

impl Snapshot {
    pub fn to_wire(&self) -> Value {
        json!({
            "type": "snapshot",
            "header": self.header,
            "projections": self.projections,
            "cursor": self.cursor,
            "records": self.records,
            "hasMore": self.has_more,
            "assistantStream": self.assistant_stream,
        })
    }
}

/// The Session metadata the Host persists and hands back on restore.
#[derive(Debug, Clone, Default)]
pub struct SessionMetaView {
    pub created_at: i64,
    pub updated_at: i64,
    pub last_prompt_at: Option<i64>,
    pub blank: bool,
    pub title: Option<String>,
    pub turn: u32,
}

/// One compaction pass; the pipeline turns it into the audit-event triplet.
#[derive(Debug, Clone)]
pub struct CompactionReport {
    pub removed_messages: usize,
    pub kept_messages: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub summary: String,
}

/// Everything [`Kernel::restore`] needs to bring a Session back from disk.
#[derive(Debug, Clone)]
pub struct RestoreRecord {
    pub session_id: String,
    pub cwd: PathBuf,
    pub agent_preset: String,
    pub workspace_id: Option<String>,
    pub title: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_prompt_at: Option<i64>,
    pub blank: bool,
    pub events: Vec<Event>,
}

#[derive(Debug)]
pub enum KernelError {
    NotFound(String),
    Invalid(String),
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KernelError::NotFound(message) => write!(f, "{message}"),
            KernelError::Invalid(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for KernelError {}

/// Why `agentPresets/select` was refused. The Host maps these to the official
/// error codes (`agent-preset/not-found` / `agent-preset/locked`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetSelectError {
    /// No preset with that id is registered.
    NotFound(String),
    /// The Session already started its first turn; its mode is fixed.
    Locked,
}

/// One admitted prompt.
#[derive(Debug, Clone)]
pub(crate) struct PromptJob {
    pub request_id: String,
    pub text: String,
    pub images: Vec<ImagePart>,
    /// Durable `attachment` reference objects, aligned with `images` by index.
    /// An image without a reference is stored as an inline `source` block.
    pub image_refs: Vec<Value>,
    /// Durable `file` reference objects carried by the prompt (no model input).
    pub file_refs: Vec<Value>,
    pub client_time_zone: Option<String>,
}

#[derive(Debug)]
pub(crate) struct RuntimeState {
    pub turn: u32,
    pub running: bool,
    pub cancelled: bool,
    pub blank: bool,
    pub title: Option<String>,
    pub last_prompt_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub generation: u64,
    pub cancel: CancelToken,
    pub queue: VecDeque<PromptJob>,
}

pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    /// Session-level operating mode (`agentPreset`). Mutable only before the
    /// Session's first turn (`agentPresets/select`); from then on it is fixed
    /// and is what the UI header badge reports.
    pub(crate) agent_preset: Mutex<String>,
    pub workspace_id: Option<String>,
    pub(crate) llm: Arc<dyn Llm>,
    pub(crate) tools: Arc<ToolRuntime>,
    /// Per-preset runtime knobs; replaced atomically by `agentPresets/select`.
    pub(crate) settings: Mutex<SessionSettings>,
    /// The kernel config, so a preset selection can recompose the prompt /
    /// approval policy for the newly selected preset.
    pub(crate) config: Arc<KernelConfig>,
    pub(crate) log: EventLog,
    pub(crate) state: Mutex<RuntimeState>,
    pub(crate) messages: Mutex<Vec<ChatMessage>>,
    /// Resolves durable image references when history is rebuilt for the model.
    pub(crate) attachment_reader: RwLock<Option<AttachmentReader>>,
    /// Per-session assistant-stream accumulator (snapshot baseline + frames).
    pub(crate) assistant: Mutex<AssistantStreamState>,
    /// Serialises `append` against `snapshot`, so the log cursor and the
    /// assistant baseline are read as one consistent pair.
    append_lock: Mutex<()>,
    /// Durable event sink; `None` for in-memory kernels (tests, examples).
    journal: Option<Arc<dyn Journal>>,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    fn new(
        id: String,
        cwd: PathBuf,
        agent_preset: String,
        workspace_id: Option<String>,
        llm: Arc<dyn Llm>,
        tools: Arc<ToolRuntime>,
        settings: SessionSettings,
        config: Arc<KernelConfig>,
        journal: Option<Arc<dyn Journal>>,
        attachment_reader: Option<AttachmentReader>,
    ) -> Self {
        let now = now_ms();
        Self {
            id,
            cwd,
            agent_preset: Mutex::new(agent_preset),
            workspace_id,
            llm,
            tools,
            settings: Mutex::new(settings),
            config,
            log: EventLog::new(),
            state: Mutex::new(RuntimeState {
                turn: 0,
                running: false,
                cancelled: false,
                blank: true,
                title: None,
                last_prompt_at: None,
                created_at: now,
                updated_at: now,
                generation: 0,
                cancel: CancelToken::new(),
                queue: VecDeque::new(),
            }),
            messages: Mutex::new(Vec::new()),
            attachment_reader: RwLock::new(attachment_reader),
            assistant: Mutex::new(AssistantStreamState::default()),
            append_lock: Mutex::new(()),
            journal,
        }
    }

    /// A Session rehydrated from the persisted event log. The turn thread of
    /// the previous process is gone, so a trailing half-finished assistant
    /// attempt is not advertised as live; the model history is rebuilt from the
    /// durable events (they are the source of truth).
    fn restored(
        record: RestoreRecord,
        turn: u32,
        llm: Arc<dyn Llm>,
        tools: Arc<ToolRuntime>,
        settings: SessionSettings,
        config: Arc<KernelConfig>,
        journal: Option<Arc<dyn Journal>>,
        attachment_reader: Option<AttachmentReader>,
    ) -> Self {
        let assistant = AssistantStreamState::replay(&record.events, false);
        let messages = messages_from_events_with(&record.events, attachment_reader.as_ref());
        Self {
            id: record.session_id,
            cwd: record.cwd,
            agent_preset: Mutex::new(record.agent_preset),
            workspace_id: record.workspace_id,
            llm,
            tools,
            settings: Mutex::new(settings),
            config,
            log: EventLog::from_events(record.events),
            state: Mutex::new(RuntimeState {
                turn,
                running: false,
                cancelled: false,
                blank: record.blank,
                title: record.title,
                last_prompt_at: record.last_prompt_at,
                created_at: record.created_at,
                updated_at: record.updated_at,
                generation: 0,
                cancel: CancelToken::new(),
                queue: VecDeque::new(),
            }),
            messages: Mutex::new(messages),
            attachment_reader: RwLock::new(attachment_reader),
            assistant: Mutex::new(assistant),
            append_lock: Mutex::new(()),
            journal,
        }
    }

    pub fn append(&self, kind: &str, data: Value, surface_op: Option<&str>) -> Event {
        let event = {
            let _guard = self
                .append_lock
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let event = self.log.append(kind, data, surface_op);
            self.assistant
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .observe(&event);
            event
        };
        if let Some(journal) = &self.journal {
            journal.append(&self.id, &event);
        }
        event
    }

    pub fn events(&self) -> Vec<Event> {
        self.log.events()
    }

    pub fn subscribe(&self) -> Receiver<Event> {
        self.log.subscribe()
    }

    pub fn cursor(&self) -> i64 {
        self.log.cursor().map(|seq| seq as i64).unwrap_or(-1)
    }

    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner()).running
    }

    pub fn turn(&self) -> u32 {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner()).turn
    }

    pub(crate) fn generation(&self) -> u64 {
        self.state.lock().unwrap_or_else(|poison| poison.into_inner()).generation
    }

    pub(crate) fn cancel_token(&self) -> CancelToken {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .cancel
            .clone()
    }

    pub(crate) fn dequeue(&self) -> Option<PromptJob> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .queue
            .pop_front()
    }

    pub(crate) fn set_running(&self, running: bool) {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.running = running;
        state.updated_at = now_ms();
    }

    pub(crate) fn bump_turn(&self) -> u32 {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.turn += 1;
        state.updated_at = now_ms();
        state.turn
    }

    pub(crate) fn messages(&self) -> Vec<ChatMessage> {
        self.messages
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Install the durable-image reader and rebuild the cached model history so
    /// images already in the log resolve to bytes on the next request.
    pub(crate) fn install_attachment_reader(&self, reader: AttachmentReader) {
        {
            let mut slot = self
                .attachment_reader
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            *slot = Some(reader);
        }
        let reader = self
            .attachment_reader
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let events = self.events();
        let messages = messages_from_events_with(&events, reader.as_ref());
        *self
            .messages
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = messages;
    }

    pub(crate) fn push_message(&self, message: ChatMessage) {
        self.messages
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(message);
    }

    pub(crate) fn push_assistant(&self, text: &str, tool_calls: Option<Vec<ToolCall>>) {
        self.push_message(ChatMessage::assistant(text.to_string(), tool_calls));
    }

    pub(crate) fn push_tool(&self, call_id: &str, text: &str) {
        self.push_message(ChatMessage::tool(call_id.to_string(), text.to_string()));
    }

    /// The persisted metadata view of this Session.
    pub fn meta(&self) -> SessionMetaView {
        let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        SessionMetaView {
            created_at: state.created_at,
            updated_at: state.updated_at,
            last_prompt_at: state.last_prompt_at,
            blank: state.blank,
            title: state.title.clone(),
            turn: state.turn,
        }
    }

    pub fn settings(&self) -> SessionSettings {
        self.settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// The Session-level operating mode (the `agentPreset` projection).
    pub fn agent_preset(&self) -> String {
        self.agent_preset
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// `agentPresets/select`: switch the mode of a Session that has not started
    /// its first turn yet. Once a turn starts the mode is frozen; switching a
    /// running conversation is deliberately not supported (start a new session
    /// instead), which is also what the official UI enforces.
    ///
    /// The choice is recorded as an `agent-preset/selected` event, so the
    /// projection/log carries it, and the Host persists it in the session index
    /// (`agentPreset`), which is what survives a restart.
    pub fn select_agent_preset(&self, preset: &str) -> Result<String, PresetSelectError> {
        let wanted = preset.trim();
        if wanted.is_empty() || !crate::agent::AGENT_PRESETS.contains(&wanted) {
            return Err(PresetSelectError::NotFound(wanted.to_string()));
        }
        // Keep the state lock while committing so a first prompt cannot start
        // between the "still blank" check and the new composition.
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !state.blank || state.turn > 0 || state.running {
            return Err(PresetSelectError::Locked);
        }
        let already = self.agent_preset() == wanted;
        if already {
            return Ok(wanted.to_string());
        }
        *self
            .agent_preset
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = wanted.to_string();
        *self
            .settings
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = self.config.session_settings(wanted);
        self.append(
            "agent-preset/selected",
            json!({ "agentPreset": wanted }),
            None,
        );
        drop(state);
        Ok(wanted.to_string())
    }

    /// The messages one model request carries: the preset system prompt first,
    /// then the rebuilt conversation history. The prompt is injected per request
    /// rather than stored, so a restart cannot duplicate it.
    pub(crate) fn request_messages(&self) -> Vec<ChatMessage> {
        let settings = self.settings();
        let mut messages = Vec::new();
        if let Some(system) = settings
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|prompt| !prompt.is_empty())
        {
            messages.push(ChatMessage::system(system));
        }
        messages.extend(self.messages());
        messages
    }

    /// Replace the oldest history with a short textual summary when the
    /// estimated context exceeds the configured budget. Returns the report the
    /// pipeline turns into the `compaction/*` audit triplet.
    pub(crate) fn compact_if_needed(&self) -> Option<CompactionReport> {
        let budget = self.settings().context_budget_tokens;
        if budget == 0 {
            return None;
        }
        let mut messages = self
            .messages
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let tokens_before = estimate_tokens(&messages);
        if tokens_before <= budget {
            return None;
        }
        // Keep the newest half of the budget; the model keeps enough immediate
        // context while the summary preserves the gist of the rest.
        let keep_budget = (budget / 2).max(1);
        let mut kept_tokens = 0usize;
        let mut cut = messages.len();
        while cut > 0 {
            let tokens = estimate_message_tokens(&messages[cut - 1]);
            if !messages.is_empty() && kept_tokens + tokens > keep_budget && cut < messages.len() {
                break;
            }
            kept_tokens += tokens;
            cut -= 1;
        }
        // Never start the kept window on a tool result: a tool result without
        // its assistant tool-call message is rejected by both providers.
        while cut > 0 && cut < messages.len() && messages[cut].role == "tool" {
            cut -= 1;
        }
        if cut == 0 || cut >= messages.len() {
            return None;
        }
        let removed: Vec<ChatMessage> = messages.drain(0..cut).collect();
        let summary = summarize_messages(&removed);
        messages.insert(0, ChatMessage::system(summary.clone()));
        let kept_messages = messages.len();
        let tokens_after = estimate_tokens(&messages);
        Some(CompactionReport {
            removed_messages: removed.len(),
            kept_messages,
            tokens_before,
            tokens_after,
            summary,
        })
    }

    /// Assistant-stream state at "now", for a fresh follower to continue from.
    pub fn assistant_state(&self) -> AssistantStreamState {
        let _guard = self
            .append_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.assistant
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Snapshot plus the matching assistant-stream state, read atomically so a
    /// mid-attempt join sees the same durable cut and the same live prefix.
    pub fn follow_opening(&self) -> (Snapshot, AssistantStreamState) {
        let _guard = self
            .append_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = self
            .assistant
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        (self.snapshot_locked(), state)
    }

    // ------------------------------------------------------------- admission

    /// Admit one prompt. Returns immediately with `{accepted:true}`, exactly like
    /// the real Host; the turn runs on a background thread. The user message is
    /// appended to the model history at **turn start** (not here), so prompts
    /// that queue behind a running turn keep their conversation order.
    pub fn prompt(
        self: &Arc<Self>,
        request_id: Option<String>,
        content: &Value,
        client_time_zone: Option<String>,
    ) -> Value {
        let text = content_text(content);
        let images = content_images(content);
        let image_refs = content_image_refs(content);
        let file_refs = content_file_refs(content);
        let request_id = request_id.unwrap_or_else(|| new_id("req"));
        let start = {
            let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
            state.blank = false;
            state.cancelled = false;
            state.last_prompt_at = Some(now_ms());
            state.updated_at = now_ms();
            state.cancel = CancelToken::new();
            state.queue.push_back(PromptJob {
                request_id: request_id.clone(),
                text,
                images,
                image_refs,
                file_refs,
                client_time_zone,
            });
            let start = !state.running;
            if start {
                state.running = true;
            }
            start
        };
        if start {
            let session = Arc::clone(self);
            thread::Builder::new()
                .name(format!("turn-{}", self.id))
                .spawn(move || pipeline::run_session(session))
                .expect("failed to spawn turn thread");
        }
        json!({ "accepted": true })
    }

    /// `session/rename`: set the title and answer `{ title, seq }` (the live
    /// Host's shape).
    pub fn rename(&self, title: &str) -> Value {
        {
            let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
            state.title = Some(title.to_string());
            state.updated_at = now_ms();
        }
        json!({ "title": title, "seq": self.cursor() })
    }

    /// Cancel queued and running work.
    pub fn cancel(&self) -> Value {
        let mut state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.queue.clear();
        state.cancelled = true;
        state.generation += 1;
        state.cancel.cancel();
        json!({ "accepted": true })
    }

    /// Block until the session is idle (or the timeout elapses).
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        while self.is_running() {
            if started.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    // --------------------------------------------------------------- reading

    pub fn events_page(&self, before_seq: Option<u64>, max_messages: Option<usize>) -> EventsPage {
        let (events, has_more) = self.log.page(before_seq, max_messages);
        EventsPage {
            cursor: self.cursor(),
            records: events.iter().map(Event::to_record).collect(),
            has_more,
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let _guard = self
            .append_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.snapshot_locked()
    }

    /// Snapshot under an already-held `append_lock`.
    fn snapshot_locked(&self) -> Snapshot {
        let records: Vec<Value> = self.events().iter().map(Event::to_record).collect();
        let cursor = self.cursor();
        let assistant_stream = self
            .assistant
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .baseline_value();
        Snapshot {
            header: self.header(),
            projections: json!({
                "asOfSeq": cursor,
                "values": self.projection_values(),
            }),
            cursor,
            records,
            has_more: false,
            assistant_stream,
        }
    }

    pub fn header(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        json!({
            "version": 4,
            "id": self.id,
            "createdAt": state.created_at,
            "cwd": self.cwd.to_string_lossy(),
            "isSeeded": false,
            "origin": "user",
            "delegationDepth": 0,
            "agentPreset": self.agent_preset(),
        })
    }

    /// `session/state` value.
    pub fn state_value(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        json!({
            "cursor": self.cursor(),
            "active": true,
            "running": state.running,
            "queue": [],
            "pendingInput": [],
        })
    }

    /// `SessionSummary` for `session/list` and `$events` notifications.
    pub fn summary(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        json!({
            "sessionId": self.id,
            "updatedAt": state.updated_at,
            "agentAvailable": true,
            "formatStatus": "current",
            "running": state.running,
            "blank": state.blank,
            "cwd": self.cwd.to_string_lossy(),
            "projections": {
                "kind": "sequenced",
                "asOfSeq": self.cursor(),
                "values": self.projection_values_locked(&state),
            },
        })
    }

    pub fn projection_values(&self) -> Value {
        let state = self.state.lock().unwrap_or_else(|poison| poison.into_inner());
        self.projection_values_locked(&state)
    }

    /// Copied field-for-field from the JS reference `projectionValues`.
    fn projection_values_locked(&self, state: &RuntimeState) -> Value {
        json!({
            "sessionStats": {
                "turns": state.turn,
                "steps": state.turn,
                "llmMs": 0,
                "toolMs": 0,
                "ttftMs": 0,
                "ttftSteps": 0,
                "decodeMs": 0,
                "decodeTokens": 0,
            },
            "turnOutline": [],
            "userQuestions": { "active": [], "settled": [] },
            "tokenUsage": {
                "uncachedInputTokens": 0,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0,
            },
            "contextPressure": {},
            "title": state.title,
            "goal": null,
            "agentPreset": self.agent_preset(),
            "modelSelection": { "lastUsed": null, "next": null },
            "workingDirectory": self.cwd.to_string_lossy(),
            "contextBreakdown": { "systemTokens": 0, "toolsTokens": 0, "messageTokens": 0 },
            "inbox": { "next-turn": [], "next-step": [] },
            "permissions": { "currentValue": LOCAL_PRESET },
            "subagentCatalog": [],
            "subagentTiming": { "settledMs": 0 },
            "subagent": null,
            "agentTeam": { "enabled": false, "tasks": [] },
            "todos": null,
            "plan": { "active": false, "pending": false },
            "conversationContinuation": null,
            "sessionListMetadata": { "blank": state.blank, "lastPromptAt": state.last_prompt_at },
            "imageLimits": {
                // Deployment policy of this Host: 5 MiB per image, 10 MiB per
                // message, four images, 40 MP / 16384 px per side. The Host
                // enforces the same numbers, so the composer's copy matches the
                // actual rejection.
                "maxImageBytes": 5_242_880,
                "maxImagesPerMessage": 4,
                "maxMessageImageBytes": 10_485_760,
                "maxImagePixels": 40_000_000,
                "maxImageDimension": 16_384,
                "mediaTypes": ["image/png", "image/jpeg", "image/webp", "image/gif"],
            },
        })
    }
}

/// Flatten prompt `content` parts: text parts only, joined with `\n`
/// (same rule as the JS reference).
pub fn content_text(content: &Value) -> String {
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<&str>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// Anthropic-style base64 image blocks carried by a prompt:
/// `{ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "…" } }`.
pub fn content_images(content: &Value) -> Vec<ImagePart> {
    content_images_with(content, None)
}

/// Image parts of a prompt, preferring a durable `attachment` reference (resolved
/// through `reader`) over an inline `source` block.
pub fn content_images_with(content: &Value, reader: Option<&AttachmentReader>) -> Vec<ImagePart> {
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(|part| {
                    if let Some(attachment) = part.get("attachment") {
                        let id = attachment.get("attachmentId").and_then(Value::as_str)?;
                        if let Some(reader) = reader {
                            if let Some((media_type, data)) = reader(id) {
                                return Some(ImagePart { media_type, data });
                            }
                        }
                    }
                    let source = part.get("source")?;
                    if source.get("type").and_then(Value::as_str) != Some("base64") {
                        return None;
                    }
                    let media_type = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .filter(|value| value.starts_with("image/"))?
                        .to_string();
                    let data = source
                        .get("data")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())?
                        .to_string();
                    Some(ImagePart { media_type, data })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Durable `attachment` objects of a prompt's image parts, **aligned by index**
/// with [`content_images`]: an image without a durable reference is `null`.
pub fn content_image_refs(content: &Value) -> Vec<Value> {
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("image"))
                .map(|part| {
                    part.get("attachment")
                        .filter(|value| value.is_object())
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Durable `file` attachment objects of a prompt, in part order.
pub fn content_file_refs(content: &Value) -> Vec<Value> {
    content
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("file"))
                .filter_map(|part| part.get("attachment").filter(|value| value.is_object()).cloned())
                .collect()
        })
        .unwrap_or_default()
}

pub struct Kernel {
    llm: Arc<dyn Llm>,
    tools: Arc<ToolRuntime>,
    config: KernelConfig,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    journal: Option<Arc<dyn Journal>>,
    /// Installed by the Host once its attachment store exists; inherited by
    /// every Session created or restored afterwards.
    attachment_reader: RwLock<Option<AttachmentReader>>,
}

impl Kernel {
    pub fn new(llm: Arc<dyn Llm>, config: KernelConfig) -> std::io::Result<Self> {
        Self::with_journal(llm, config, None)
    }

    /// A kernel whose Sessions append every event to `journal` (the Host's
    /// durable event log).
    pub fn with_journal(
        llm: Arc<dyn Llm>,
        config: KernelConfig,
        journal: Option<Arc<dyn Journal>>,
    ) -> std::io::Result<Self> {
        Self::with_journal_and_device(llm, config, journal, None)
    }

    /// Like [`Kernel::with_journal`], plus the phone capability bridge. The
    /// Android JNI layer passes its JNI channel here; the desktop host never
    /// does, so `device_*` tools are not advertised there.
    pub fn with_journal_and_device(
        llm: Arc<dyn Llm>,
        config: KernelConfig,
        journal: Option<Arc<dyn Journal>>,
        device: Option<Arc<dyn crate::device::DeviceChannel>>,
    ) -> std::io::Result<Self> {
        Self::with_journal_and_channels(llm, config, journal, device, None)
    }

    /// Full constructor: the phone device bridge *and* the remote-computer
    /// (SSH) config. Either may be absent; the corresponding tools are then not
    /// advertised to the model.
    pub fn with_journal_and_channels(
        llm: Arc<dyn Llm>,
        config: KernelConfig,
        journal: Option<Arc<dyn Journal>>,
        device: Option<Arc<dyn crate::device::DeviceChannel>>,
        remote: Option<Arc<std::sync::RwLock<crate::remote::RemoteConfig>>>,
    ) -> std::io::Result<Self> {
        let tools = Arc::new(ToolRuntime::with_channels(
            &config.cwd,
            config.shell_timeout,
            device,
            remote,
        )?);
        Ok(Self {
            llm,
            tools,
            config,
            sessions: Mutex::new(HashMap::new()),
            journal,
            attachment_reader: RwLock::new(None),
        })
    }

    /// Install the durable-image reader used when history is replayed to the
    /// model. Sessions that already exist are refreshed immediately.
    pub fn set_attachment_reader(&self, reader: AttachmentReader) {
        {
            let mut slot = self
                .attachment_reader
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            *slot = Some(Arc::clone(&reader));
        }
        for session in self.sessions() {
            session.install_attachment_reader(Arc::clone(&reader));
        }
    }

    fn attachment_reader(&self) -> Option<AttachmentReader> {
        self.attachment_reader
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub fn config(&self) -> &KernelConfig {
        &self.config
    }

    /// The phone backend snapshot when this kernel was built with a device
    /// bridge (`None` on the desktop).
    pub fn device_status(&self) -> Option<crate::device::DeviceStatus> {
        self.tools.device().map(|device| device.status())
    }

    pub fn create(&self, request: CreateRequest) -> CreateResult {
        let session_id = request
            .session_id
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| new_id("session"));
        if let Some(existing) = self.get(&session_id) {
            return CreateResult {
                session_id: existing.id.clone(),
                agent_preset: existing.agent_preset(),
                created: false,
            };
        }
        let cwd = request
            .cwd
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.config.cwd.clone());
        let agent_preset = normalize_preset(
            request
                .agent_preset
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| self.config.agent_preset.clone())
                .as_str(),
        )
        .to_string();
        let settings = self.config.session_settings(&agent_preset);
        let session = Arc::new(Session::new(
            session_id.clone(),
            cwd,
            agent_preset.clone(),
            request.workspace_id,
            Arc::clone(&self.llm),
            Arc::clone(&self.tools),
            settings,
            Arc::new(self.config.clone()),
            self.journal.clone(),
            self.attachment_reader(),
        ));
        // The official Host opens every Session with these three policy events.
        session.append("permission/preset", json!({ "preset": LOCAL_PRESET }), None);
        session.append("sandbox/mode", json!({ "mode": LOCAL_PRESET }), None);
        session.append(
            "approval/policy",
            json!({ "policy": self.config.approval_policy.as_str() }),
            None,
        );
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(session_id.clone(), session);
        CreateResult {
            session_id,
            agent_preset,
            created: true,
        }
    }

    /// Rehydrate one persisted Session (the Host calls this once per record at
    /// startup). The Turn counter comes from the durable `turn/start` events,
    /// so it continues where the previous process stopped.
    pub fn restore(&self, record: RestoreRecord) -> Arc<Session> {
        if let Some(existing) = self.get(&record.session_id) {
            return existing;
        }
        let agent_preset = normalize_preset(&record.agent_preset).to_string();
        let turn = record
            .events
            .iter()
            .rev()
            .find(|event| event.kind == "turn/start")
            .and_then(|event| event.data.get("turn"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let session = Arc::new(Session::restored(
            RestoreRecord {
                agent_preset: agent_preset.clone(),
                ..record
            },
            turn,
            Arc::clone(&self.llm),
            Arc::clone(&self.tools),
            self.config.session_settings(&agent_preset),
            Arc::new(self.config.clone()),
            self.journal.clone(),
            self.attachment_reader(),
        ));
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(session.id.clone(), Arc::clone(&session));
        session
    }

    pub fn get(&self, session_id: &str) -> Option<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(session_id)
            .cloned()
    }

    pub fn require(&self, session_id: &str) -> Result<Arc<Session>, KernelError> {
        self.get(session_id)
            .ok_or_else(|| KernelError::NotFound(format!("session/{session_id} not found")))
    }

    /// Every live Session, for restoring watchers at startup.
    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect()
    }

    /// `session/list` items, newest first.
    pub fn list(&self) -> Vec<Value> {
        let sessions: Vec<Arc<Session>> = self
            .sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .values()
            .cloned()
            .collect();
        let mut items: Vec<Value> = sessions.iter().map(|session| session.summary()).collect();
        items.sort_by(|left, right| {
            let left = left.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
            let right = right.get("updatedAt").and_then(Value::as_i64).unwrap_or(0);
            right.cmp(&left)
        });
        items
    }
}

// ---------------------------------------------------------------------------
// History / compaction helpers
// ---------------------------------------------------------------------------

/// Rebuild the model history from the durable event log.
///
/// `user/message`, `assistant/message` and `tool/result` are the only events
/// that enter the conversation, so a restart resumes with exactly the history
/// the model saw before (and without any transient assistant text).
pub fn messages_from_events(events: &[Event]) -> Vec<ChatMessage> {
    messages_from_events_with(events, None)
}

/// Like [`messages_from_events`], resolving durable image references through
/// `reader` so a logged `{ type: "image", attachment }` part still reaches the
/// model with its bytes.
pub fn messages_from_events_with(
    events: &[Event],
    reader: Option<&AttachmentReader>,
) -> Vec<ChatMessage> {
    let mut messages = Vec::new();
    for event in events {
        match event.kind.as_str() {
            "user/message" => {
                let content = event.data.get("content").unwrap_or(&Value::Null);
                let text = content_text(content);
                let images = content_images_with(content, reader);
                messages.push(ChatMessage::user_with_images(text, images));
            }
            "assistant/message" => {
                let message = event.data.get("message").unwrap_or(&Value::Null);
                let mut text = String::new();
                let mut calls: Vec<ToolCall> = Vec::new();
                for block in message
                    .get("content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(block.get("text").and_then(Value::as_str).unwrap_or(""));
                        }
                        Some("tool-call") => calls.push(ToolCall {
                            id: block
                                .get("id")
                                .or_else(|| block.get("callId"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            name: block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            arguments: block
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or("{}")
                                .to_string(),
                        }),
                        _ => {}
                    }
                }
                messages.push(ChatMessage::assistant(
                    text,
                    (!calls.is_empty()).then_some(calls),
                ));
            }
            "tool/result" => {
                let message = event.data.get("message").unwrap_or(&Value::Null);
                let call_id = message
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        message
                            .get("source")
                            .and_then(|source| source.get("callId"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default()
                    .to_string();
                let text = message
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<&str>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                messages.push(ChatMessage::tool(call_id, text));
            }
            _ => {}
        }
    }
    messages
}

/// Fixed-estimator token price of one message (roughly `chars / 3 + 8`), the
/// same style of heuristics the official token meter uses for planning.
fn estimate_message_tokens(message: &ChatMessage) -> usize {
    let mut chars = message
        .content
        .as_deref()
        .map(|content| content.chars().count())
        .unwrap_or(0);
    for call in message.tool_calls.iter().flatten() {
        chars += call.name.chars().count() + call.arguments.chars().count() + call.id.chars().count();
    }
    // Images are billed by area, not by base64 length. Use a deliberately
    // conservative per-image estimate so compaction never ignores them.
    chars / 3 + 8 + message.images.len() * 4800
}

fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    messages.iter().map(estimate_message_tokens).sum()
}

/// A deliberately simple summary: who spoke, and the opening words of the first
/// and last removed user turns. Good enough to keep the gist across a long
/// Session; a model-written summary is a later round.
fn summarize_messages(removed: &[ChatMessage]) -> String {
    let users: Vec<&str> = removed
        .iter()
        .filter(|message| message.role == "user")
        .filter_map(|message| message.content.as_deref())
        .filter(|text| !text.trim().is_empty())
        .collect();
    let assistants = removed
        .iter()
        .filter(|message| message.role == "assistant")
        .count();
    let tools = removed
        .iter()
        .filter(|message| message.role == "tool")
        .count();
    let mut summary = format!(
        "[compaction] Earlier conversation summarised: {} messages removed ({} user, {} assistant, {} tool results).",
        removed.len(),
        users.len(),
        assistants,
        tools
    );
    let clip = |text: &str| -> String {
        let text = text.trim().replace('\n', " ");
        if text.chars().count() > 160 {
            format!("{}…", text.chars().take(160).collect::<String>())
        } else {
            text
        }
    };
    if let Some(first) = users.first() {
        summary.push_str(&format!("\nFirst user message: {}", clip(first)));
    }
    if users.len() > 1 {
        if let Some(last) = users.last() {
            summary.push_str(&format!("\nLatest user message: {}", clip(last)));
        }
    }
    summary
}


#[cfg(test)]
mod image_content_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_anthropic_base64_images_and_text() {
        let content = json!([
            { "type": "text", "text": "look" },
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": "AAAA"
                }
            },
            { "type": "image", "source": { "type": "file", "path": "/x" } }
        ]);
        assert_eq!(content_text(&content), "look");
        let images = content_images(&content);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/jpeg");
        assert_eq!(images[0].data, "AAAA");
    }

    #[test]
    fn durable_attachment_references_resolve_through_the_reader() {
        let content = json!([
            { "type": "text", "text": "describe" },
            {
                "type": "image",
                "attachment": {
                    "attachmentId": "a".repeat(64),
                    "mediaType": "image/png",
                    "bytes": 4,
                    "width": 2,
                    "height": 2
                }
            },
            {
                "type": "file",
                "attachment": { "attachmentId": "b".repeat(64), "name": "a.pdf", "bytes": 9 }
            }
        ]);
        let reader: AttachmentReader = Arc::new(|id: &str| {
            if id == "a".repeat(64) {
                Some(("image/png".to_string(), "BASE64".to_string()))
            } else {
                None
            }
        });
        let images = content_images_with(&content, Some(&reader));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(images[0].data, "BASE64");
        // Without a reader the inline source is the only fallback; a durable
        // reference alone yields no model image.
        assert!(content_images(&content).is_empty());
        let refs = content_image_refs(&content);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["attachmentId"], "a".repeat(64));
        assert_eq!(content_file_refs(&content).len(), 1);
    }

    #[test]
    fn image_reference_slots_stay_aligned_with_inline_images() {
        let content = json!([
            { "type": "image", "attachment": { "attachmentId": "a".repeat(64) } },
            { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA" } }
        ]);
        let refs = content_image_refs(&content);
        assert_eq!(refs.len(), 2);
        assert!(refs[0].is_object());
        assert!(refs[1].is_null());
    }
}
