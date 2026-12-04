//! `dsh-kernel` — the minimal DSH-compatible kernel.
//!
//! The kernel owns the three things a DSH Host must be able to do behind the
//! wire protocol:
//!
//! 1. an **event log with real `seq` numbers** ([`Event`], [`EventLog`]);
//! 2. a **turn pipeline** (`session/create` → `session/prompt` → model call →
//!    tool calls → streaming events → `turn/end`);
//! 3. a **tool runtime** (`fs_read` / `fs_write` / `shell`) plus **cancellation**.
//!
//! Wire shapes follow the reference implementation and `dispatch/PROTOCOL-CONTRACT.md`:
//!
//! ```text
//! SessionWireEvent = { type, seq, time, data, surfaceOp? }   // note: `time`, not `ts`
//! turn/start          { turn }
//! user/message        { content, source, role, id }          // payload IS the message
//! assistant/message   { turn, step, message, usage, stream }
//! tool/call           { turn, step, callId, name, arguments }
//! tool/result         { turn, step, message, error? }
//! turn/end            { turn, reason:{kind:'completed'|'cancelled'} }
//! ```
//!
//! The kernel itself is transport-agnostic and synchronous: the host crate
//! serves it over HTTP/WebSocket, the tests drive it directly.

pub mod agent;
pub mod assistant;
pub mod cancel;
pub mod device;
pub mod event;
pub mod ids;
pub mod llm;
pub mod anthropic;
pub mod pipeline;
pub mod remote;
pub mod session;
pub mod tools;

pub use agent::{
    approval_reason, normalize_preset, preset_catalog, preset_display, requires_approval,
    system_prompt_for, ApprovalPolicy, AGENT_PRESETS, DEFAULT_AGENT_PRESET,
};
pub use assistant::AssistantStreamState;
pub use anthropic::{
    AnthropicAuth, AnthropicConfig, AnthropicLlm, ANTHROPIC_DEFAULT_BASE_URL,
    ANTHROPIC_DEFAULT_MODEL, ANTHROPIC_VERSION,
};

pub use cancel::CancelToken;
pub use device::{
    DeviceBackend, DeviceChannel, DeviceStatus, DeviceTools, DEVICE_APPS, DEVICE_INTENT, DEVICE_KEY,
    DEVICE_NOTIFICATIONS, DEVICE_SCREENSHOT, DEVICE_STATUS, DEVICE_SWIPE, DEVICE_TAP, DEVICE_TEXT,
    DEVICE_TOOLS, DEVICE_UI_TREE,
};
pub use event::{Event, EventLog, Journal};
pub use remote::{
    KnownHosts, RemoteConfig, RemoteHost, RemoteMachine, RemoteTools, REMOTE_EXEC, REMOTE_LIST,
    REMOTE_MACHINES, REMOTE_READ, REMOTE_TOOLS, REMOTE_WRITE,
};
pub use ids::{new_id, uuid_v4};
pub use llm::{
    ChatMessage, Completion, CompletionRequest, Llm, LlmError, MockLlm, MockStep, MockToolCall,
    OpenAiCompatConfig, OpenAiCompatLlm, ToolCall, ToolSpec, Usage, DASHSCOPE_BASE_URL,
    DASHSCOPE_DEFAULT_MODEL, DEEPSEEK_BASE_URL, DEEPSEEK_DEFAULT_MODEL,
};
pub use session::{
    CreateRequest, CreateResult, EventsPage, Kernel, KernelConfig, KernelError, PresetSelectError,
    Session, SessionMetaView, SessionSettings, Snapshot, CompactionReport, RestoreRecord,
    AttachmentReader,
};
pub use tools::{ToolOutcome, ToolRuntime};

/// The fixed local-echo reply used by the JS reference (`localReply` in
/// `packages/protocol-cli/src/host/turns.mjs`) and mirrored by [`MockLlm::echo`] so the
/// shape comparison can also compare message text.
pub fn local_reply(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "（本地回显：空消息）".to_string()
    } else {
        format!("【本地回显】{trimmed}")
    }
}
