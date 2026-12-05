//! The `POST /api/<ns>/<method>` unary envelope and method dispatch.
//!
//! Envelope (contract §2):
//!
//! ```text
//! → { type: "client-request", rpcId, method, payload: { args: { request: {…} } } }
//! ← { type: "server-response", rpcId, result: { ok: true, value } }
//! ← { type: "server-response", rpcId, result: { ok: false, error: {code, message, details} } }
//! ```
//!
//! The dispatch table is deliberately small but *complete for the official
//! shell's first screen*: the kernel conversation methods, the `workspace/*`
//! registry writes, the boot enumerations, the settings writer, the degraded
//! panel catalogues and the plugin inventory. Anything else answers
//! `gateway/method-unavailable` (never a 404, never a hang), which is what the
//! UI renders as a degraded panel instead of a broken shell.
//!
//! Shapes come from `packages/protocol-cli/src/host/{native,panels,settings}.mjs`, which were
//! captured from the live Host.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use dsh_kernel::{CreateRequest, KernelError, PresetSelectError, Session};
use serde_json::{json, Value};

use crate::attachments::{self, Failure, Staged};
use crate::files;
use crate::store::SessionMeta;
use crate::streams;
use crate::HostContext;

pub const CODE_BAD_REQUEST: &str = "gateway/bad-request";
pub const CODE_ARGUMENTS_INVALID: &str = "gateway/arguments-invalid";
pub const CODE_METHOD_UNAVAILABLE: &str = "gateway/method-unavailable";
pub const CODE_SESSION_NOT_FOUND: &str = "session/not-found";
pub const CODE_LOOKUP_NOT_FOUND: &str = "gateway/lookup-not-found";

pub struct RpcError {
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl RpcError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: json!({}),
        }
    }

    pub fn with_details(code: &'static str, message: impl Into<String>, details: Value) -> Self {
        Self {
            code,
            message: message.into(),
            details,
        }
    }

    pub fn to_wire(&self) -> Value {
        json!({ "code": self.code, "message": self.message, "details": self.details })
    }
}

pub fn from_kernel(error: KernelError) -> RpcError {
    match error {
        KernelError::NotFound(message) => RpcError::new(CODE_SESSION_NOT_FOUND, message),
        KernelError::Invalid(message) => RpcError::new(CODE_ARGUMENTS_INVALID, message),
    }
}

/// The `request` object of one RPC: `args.request`, falling back to `args._request`
/// (the `session/list` idiom) and then to `args` itself.
fn request_of(args: &Value) -> &Value {
    args.get("request")
        .filter(|request| request.is_object())
        .or_else(|| args.get("_request").filter(|request| request.is_object()))
        .unwrap_or(args)
}

fn require_session_id(request: &Value) -> Result<String, RpcError> {
    if let Some(session_id) = request.get("sessionId").and_then(Value::as_str) {
        if !session_id.is_empty() {
            return Ok(session_id.to_string());
        }
    }
    if let Some(session_id) = request
        .get("address")
        .and_then(|address| address.get("sessionId"))
        .and_then(Value::as_str)
    {
        if !session_id.is_empty() {
            return Ok(session_id.to_string());
        }
    }
    Err(RpcError::new(
        CODE_ARGUMENTS_INVALID,
        "request.sessionId is required",
    ))
}

fn string_field(request: &Value, key: &str) -> Option<String> {
    request
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Prompt attachment admission
// ---------------------------------------------------------------------------

/// `session/prompt` accepts the browser's content parts and the official
/// Anthropic-style image blocks. Every image is stored durably first, so the
/// logged `user/message` carries a reference the official UI can render and the
/// model request carries the bytes in an inline `source` block.
///
/// Wire shapes (`dsh-api-session-controller/src/commands.ts`
/// `resolvePromptFileReceipts` + `dsh-attachment/src/types.ts`):
///
/// ```jsonc
/// { "type": "text", "text": "…" }
/// { "type": "file", "receiptId": "<upload receipt>" }            // browser
/// { "type": "image", "mediaType": "image/png", "data": "<b64>" } // inline browser image
/// { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "…" } }
/// { "type": "image", "attachment": { "attachmentId": "…", … } }
/// ```
fn normalize_prompt_content(
    context: &HostContext,
    session_id: &str,
    content: &Value,
) -> Result<Value, RpcError> {
    let parts = content.as_array().ok_or_else(|| {
        RpcError::new(
            CODE_ARGUMENTS_INVALID,
            "request.content must be an array of parts",
        )
    })?;
    let mut normalized: Vec<Value> = Vec::with_capacity(parts.len());
    let mut image_count = 0usize;
    let mut image_bytes = 0u64;
    for part in parts {
        let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "text" => {
                let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
                normalized.push(json!({ "type": "text", "text": text }));
            }
            "file" => {
                let staged = match part.get("receiptId").and_then(Value::as_str) {
                    Some(receipt_id) => context
                        .uploads
                        .resolve(session_id, receipt_id)
                        .ok_or_else(|| {
                            Failure::new(
                                "FILE_NOT_STAGED",
                                "file was not uploaded for this session",
                            )
                            .to_error()
                        })?,
                    None => match part.get("attachment").filter(|value| value.is_object()) {
                        Some(attachment) => {
                            normalized.push(json!({ "type": "file", "attachment": attachment }));
                            continue;
                        }
                        None => {
                            return Err(Failure::new(
                                "FILE_NOT_STAGED",
                                "file part carries neither a receiptId nor an attachment",
                            )
                            .to_error())
                        }
                    },
                };
                match staged {
                    Staged::Image(image) => {
                        image_count += 1;
                        image_bytes += image.bytes;
                        normalized.push(
                            context
                                .uploads
                                .image_prompt_block(&image)
                                .map_err(|failure| failure.to_error())?,
                        );
                    }
                    Staged::File(file) => {
                        normalized.push(json!({ "type": "file", "attachment": file.to_wire() }));
                    }
                }
            }
            "image" => {
                let block = image_prompt_block(context, part)?;
                image_count += 1;
                image_bytes += block
                    .get("attachment")
                    .and_then(|attachment| attachment.get("bytes"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                normalized.push(block);
            }
            _ => {}
        }
    }
    if image_count > attachments::MAX_IMAGES_PER_MESSAGE {
        return Err(Failure::new(
            "TOO_MANY_IMAGES",
            format!(
                "one message accepts at most {} images",
                attachments::MAX_IMAGES_PER_MESSAGE
            ),
        )
        .to_error());
    }
    if image_bytes > attachments::MAX_MESSAGE_IMAGE_BYTES {
        return Err(Failure::new(
            "IMAGES_TOO_LARGE",
            format!(
                "the message's images total {image_bytes} bytes; the limit is {}",
                attachments::MAX_MESSAGE_IMAGE_BYTES
            ),
        )
        .to_error());
    }
    Ok(Value::Array(normalized))
}

/// One image part → stored image + prompt block (durable ref plus inline bytes).
fn image_prompt_block(context: &HostContext, part: &Value) -> Result<Value, RpcError> {
    if let Some(attachment) = part.get("attachment").filter(|value| value.is_object()) {
        let attachment_id = attachment
            .get("attachmentId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Failure::new("INVALID_ATTACHMENT_REF", "attachment.attachmentId is required")
                    .to_error()
            })?;
        let (image, _) = context
            .uploads
            .read_image(attachment_id)
            .map_err(|failure| failure.to_error())?;
        return context
            .uploads
            .image_prompt_block(&image)
            .map_err(|failure| failure.to_error());
    }
    if let Some(source) = part.get("source").filter(|value| value.is_object()) {
        if source.get("type").and_then(Value::as_str) != Some("base64") {
            return Err(Failure::new(
                "INVALID_IMAGE",
                "only base64 image sources are accepted",
            )
            .to_error());
        }
        let media_type = source
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let data = source.get("data").and_then(Value::as_str).unwrap_or_default();
        return adopt_image(context, data, media_type, part.get("name").and_then(Value::as_str));
    }
    // Browser inline shape: { type: "image", mediaType, data }
    let media_type = part
        .get("mediaType")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::new("INVALID_IMAGE", "image part has no media type").to_error())?;
    let data = part
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| Failure::new("INVALID_IMAGE", "image part has no data").to_error())?;
    adopt_image(context, data, media_type, part.get("name").and_then(Value::as_str))
}

fn adopt_image(
    context: &HostContext,
    data: &str,
    media_type: &str,
    name: Option<&str>,
) -> Result<Value, RpcError> {
    let bytes = attachments::decode_base64(data).map_err(|failure| failure.to_error())?;
    let image = context
        .uploads
        .store_image(&bytes, Some(media_type), name)
        .map_err(|failure| failure.to_error())?;
    context
        .uploads
        .image_prompt_block(&image)
        .map_err(|failure| failure.to_error())
}

// ---------------------------------------------------------------------------
// Boot enumerations (static chrome the shell needs before it can paint)
// ---------------------------------------------------------------------------

const PERMISSION_PRESETS: &[&str] = &["read-only", "workspace-write", "danger-full-access"];

/// The composer's slash-command catalogue (`commands/list`).
fn local_commands() -> Value {
    json!([
        { "definitionId": "@deepseek-ai/dsh-command-compact", "name": "compact", "description": "Compact older conversation history" },
        { "definitionId": "@deepseek-ai/dsh-session-log-export", "name": "export", "description": "Download this Session log as a ZIP archive" },
        { "definitionId": "@deepseek-ai/dsh-command-feedback", "name": "feedback", "description": "Record feedback about this session", "input": { "hint": "<text>" } },
        { "definitionId": "@deepseek-ai/dsh-command-goal", "name": "goal", "description": "Set or view the goal for a long-running task", "input": { "hint": "[<objective>|clear|edit <objective>|pause|resume]", "attachments": true } },
        { "definitionId": "@deepseek-ai/dsh-permission-presets", "name": "permission", "description": "Switch the permission preset (sandbox mode + approval policy)", "input": { "hint": "<preset>" } },
        { "definitionId": "@deepseek-ai/dsh-plan-mode", "name": "plan", "description": "Enter or leave plan mode", "input": { "hint": "[off|message]", "attachments": true } },
    ])
}

/// `skills/list` — the user-invocable skill catalogue installed on this host.
fn local_skills() -> Value {
    json!({ "skills": [
        { "name": "android-dev", "description": "Build Android apps with the wslc image (Rust JNI .so and APK/AAR via Gradle).", "modelInvocable": true },
        { "name": "diagnose-windows-sandbox-acl", "description": "Use on Windows for unexpected DSH sandbox access denials: workspace writes or listing fail, or an ordinarily readable path cannot be read.", "modelInvocable": true },
        { "name": "dsh-doc", "description": "Use when a task needs facts about DeepSeek Harness (DSH) itself, such as how a feature, setting, plugin, agent preset, tool, or Cordis API of the running installation works; and when upgrading a plugin or profile to a newer DSH release.", "modelInvocable": true },
        { "name": "office", "description": "Create or edit Office files; inspect Office files and PDFs. Load before rendering, conversion, or recalculation.", "modelInvocable": true },
        { "name": "office-docx", "description": "Create, read, edit, and validate Word documents (.docx).", "modelInvocable": true },
        { "name": "office-pptx", "description": "Create, read, edit, and validate PowerPoint presentations (.pptx).", "modelInvocable": true },
        { "name": "office-xlsx", "description": "Read, create, edit, and validate Excel workbooks, data, and formulas (.xlsx).", "modelInvocable": true },
        { "name": "rust-dev", "description": "Build ordinary Rust projects with the wslc images (glibc native, musl static, extra cross targets).", "modelInvocable": true },
    ] })
}

/// The live Host's model catalogue shape (static chrome: the model chip reads
/// `default.provider` before the first turn).
fn static_model_catalog() -> Value {
    let efforts = json!([
        { "id": "off", "name": "Off", "description": "Use for simple tasks that do not need reasoning." },
        { "id": "low", "name": "Low", "description": "Prefer for routine or latency-sensitive tasks." },
        { "id": "high", "name": "High", "description": "The default balance for most tasks." },
        { "id": "max", "name": "Max", "description": "Reserve for the hardest quality-first tasks." },
    ]);
    let model = |id: &str, name: &str, description: Option<&str>| {
        let mut value = json!({
            "id": id,
            "name": name,
            "reasoning": { "efforts": efforts.clone(), "defaultEffort": "high" },
        });
        if let Some(description) = description {
            value["description"] = json!(description);
        }
        value
    };
    json!({
        "default": { "provider": "deepseek-account", "model": "deepseek-flash" },
        "routableProviders": ["deepseek-official", "deepseek-account"],
        "groups": [
            {
                "id": "deepseek-official",
                "name": "DeepSeek",
                "models": [
                    model("deepseek-flash", "DeepSeek-V4.1-Flash", None),
                    model("deepseek-v4-pro", "DeepSeek-V4-Pro", Some("Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost.")),
                ],
            },
            {
                "id": "deepseek-account",
                "name": "DeepSeek Account",
                "models": [
                    model("deepseek-flash", "DeepSeek-V4.1-Flash", None),
                    model("deepseek-v4-pro", "DeepSeek-V4-Pro", Some("Stronger agentic coding, knowledge, and difficult reasoning; suited to complex or quality-critical tasks at higher cost.")),
                ],
            },
        ],
        "failures": [],
    })
}

fn permission_presets_catalog() -> Value {
    let options: Vec<Value> = PERMISSION_PRESETS
        .iter()
        .map(|preset| json!({ "value": preset, "name": preset }))
        .collect();
    json!({
        "options": options,
        "defaultOptions": options,
        "defaultPreset": "danger-full-access",
    })
}

fn credentials_describe(args: &Value) -> Value {
    let refs: Vec<String> = args
        .get("refs")
        .and_then(Value::as_array)
        .map(|refs| {
            refs.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| vec!["DEEPSEEK_API_KEY".to_string()]);
    let mut value = serde_json::Map::new();
    for reference in refs {
        value.insert(
            reference,
            json!({ "configured": false, "source": "none", "writable": false }),
        );
    }
    Value::Object(value)
}

// ---------------------------------------------------------------------------
// Session watchers
// ---------------------------------------------------------------------------

/// The persisted form of one live Session (index row + workspace link).
fn session_meta(session: &Session) -> SessionMeta {
    let meta = session.meta();
    SessionMeta {
        session_id: session.id.clone(),
        cwd: session.cwd.to_string_lossy().to_string(),
        agent_preset: session.agent_preset(),
        workspace_id: session.workspace_id.clone(),
        title: meta.title,
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        last_prompt_at: meta.last_prompt_at,
        blank: meta.blank,
        turn: meta.turn,
    }
}

/// Persist one Session's index row (create / prompt / rename / turn end).
fn persist_session(context: &HostContext, session: &Session) {
    context.state.record_session(session_meta(session));
}

/// Follow one Session's log and publish `session/control` projections plus
/// `$events` `api-session/added` notifications.
pub(crate) fn watch_session(context: Arc<HostContext>, session: Arc<Session>) {
    let events = session.subscribe();
    thread::Builder::new()
        .name(format!("dsh-watch-{}", session.id))
        .spawn(move || {
            let mut last_metadata = Value::Null;
            while let Ok(event) = events.recv() {
                if event.kind == "assistant/chunk" {
                    continue;
                }
                let metadata = session
                    .projection_values()
                    .get("sessionListMetadata")
                    .cloned()
                    .unwrap_or(Value::Null);
                if metadata != last_metadata || event.kind == "turn/end" {
                    last_metadata = metadata;
                    context
                        .state
                        .emit_control(streams::projection_frame(&session, session.cursor()));
                }
                if event.kind == "turn/end" {
                    persist_session(&context, &session);
                    context
                        .state
                        .emit_session_notification("api-session/added", &session.summary());
                }
            }
        })
        .ok();
}

fn notify_session(context: &HostContext, session: &Arc<Session>, kind: &str) {
    persist_session(context, session);
    context
        .state
        .emit_session_notification(kind, &session.summary());
    context
        .state
        .emit_control(streams::projection_frame(session, session.cursor()));
}

/// Pick the Workspace a new Session belongs to: the requested one, else the
/// Workspace whose path is the Session cwd, else the only Workspace.
fn workspace_for(context: &HostContext, requested: Option<&str>, cwd: Option<&str>) -> Option<String> {
    if let Some(requested) = requested {
        if context.state.workspace(requested).is_some() {
            return Some(requested.to_string());
        }
    }
    let registry = context.state.registry_value();
    let items = registry.get("items").and_then(Value::as_array)?;
    if let Some(cwd) = cwd {
        if let Some(found) = items.iter().find(|item| {
            item.get("path").and_then(Value::as_str) == Some(cwd)
        }) {
            return found
                .get("workspaceId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    if items.len() == 1 {
        return items[0]
            .get("workspaceId")
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    None
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

pub fn dispatch(context: &Arc<HostContext>, method: &str, args: &Value) -> Result<Value, RpcError> {
    let request = request_of(args);
    match method {
        "session/create" => {
            let cwd = string_field(request, "cwd");
            let workspace_id = string_field(request, "workspaceId");
            if cwd.is_some() && workspace_id.is_some() {
                // Same rejection the live Host produces (deviation #30).
                return Err(RpcError::new(
                    CODE_BAD_REQUEST,
                    "session.create accepts workspaceId or cwd, not both",
                ));
            }
            // Resolve the target workspace before creating the Session so the
            // durable index row (and a later restart) keeps the membership.
            let resolved_workspace =
                workspace_for(context, workspace_id.as_deref(), cwd.as_deref());
            let created = context.kernel.create(CreateRequest {
                session_id: string_field(request, "sessionId"),
                cwd: cwd.clone(),
                workspace_id: resolved_workspace.clone(),
                agent_preset: string_field(request, "agentPreset"),
            });
            if created.created {
                if let Some(session) = context.kernel.get(&created.session_id) {
                    if let Some(workspace) = resolved_workspace {
                        context
                            .state
                            .add_session_to_workspace(&workspace, &created.session_id);
                    }
                    notify_session(context, &session, "api-session/added");
                    watch_session(Arc::clone(context), Arc::clone(&session));
                }
            }
            Ok(created.to_wire())
        }
        "session/prompt" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            let content = request.get("content").cloned().unwrap_or_else(|| json!([]));
            if !content.is_array() {
                return Err(RpcError::new(
                    CODE_ARGUMENTS_INVALID,
                    "request.content must be an array of parts",
                ));
            }
            let content = normalize_prompt_content(context, &session_id, &content)?;
            let request_id = request
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let time_zone = request
                .get("clientTimeZone")
                .and_then(Value::as_str)
                .map(str::to_string);
            let accepted = session.prompt(request_id, &content, time_zone);
            notify_session(context, &session, "api-session/added");
            Ok(accepted)
        }
        // `session/attachment`: the official UI loads one durable history image.
        // It answers the reference plus base64 bytes, which the client turns into
        // a blob URL (`dsh-client-ui-conversation/src/client/conversation/
        // historical-images.ts`).
        "session/attachment" => {
            let attachment = request
                .get("attachment")
                .filter(|value| value.is_object())
                .ok_or_else(|| {
                    RpcError::new(
                        CODE_ARGUMENTS_INVALID,
                        "request.attachment is required",
                    )
                })?;
            let attachment_id = attachment
                .get("attachmentId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(
                        CODE_ARGUMENTS_INVALID,
                        "request.attachment.attachmentId is required",
                    )
                })?;
            let (image, data) = context
                .uploads
                .read_image(attachment_id)
                .map_err(|failure| failure.to_error())?;
            Ok(json!({
                "attachment": image.to_wire(),
                "data": crate::crypto::base64_encode(&data),
            }))
        }
        // `fileUploads/upload`: the Remote fallback the browser uses when it has
        // a `Uint8Array` rather than a Blob (the Blob path is the raw HTTP
        // route). Body is canonical base64 plus an optional display name.
        "fileUploads/upload" => {
            let session_id = require_session_id(request)?;
            context.kernel.require(&session_id).map_err(from_kernel)?;
            let upload = request
                .get("request")
                .filter(|value| value.is_object())
                .unwrap_or(request);
            let data = upload
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(CODE_ARGUMENTS_INVALID, "request.data (base64) is required")
                })?;
            let name = upload.get("name").and_then(Value::as_str);
            let bytes = attachments::decode_base64(data).map_err(|failure| failure.to_error())?;
            let file = context
                .uploads
                .store_file(&bytes, name)
                .map_err(|failure| failure.to_error())?;
            let staged = Staged::File(file);
            let receipt = context.uploads.stage(&session_id, staged.clone());
            Ok(attachments::upload_value(&receipt, &staged))
        }
        "session/events" | "session/page" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            let before_seq = request.get("beforeSeq").and_then(Value::as_u64);
            let max_messages = request
                .get("maxMessages")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            Ok(session.events_page(before_seq, max_messages).to_wire())
        }
        "session/cancel" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            Ok(session.cancel())
        }
        "session/list" => Ok(json!({ "items": context.kernel.list() })),
        "session/state" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            Ok(session.state_value())
        }
        "session/rename" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            let title = request
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let value = session.rename(&title);
            notify_session(context, &session, "api-session/added");
            Ok(value)
        }
        "session/wait" => {
            let session_id = require_session_id(request)?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            let timeout = request
                .get("timeoutMs")
                .and_then(Value::as_u64)
                .filter(|ms| *ms > 0)
                .unwrap_or(30_000);
            let started = Instant::now();
            let idle = session.wait_idle(Duration::from_millis(timeout));
            let _ = started;
            let reason = if idle && !session.is_running() {
                "idle"
            } else {
                "timeout"
            };
            let after_seq = request.get("afterSeq").and_then(Value::as_u64);
            let max_messages = request
                .get("maxMessages")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .unwrap_or(200) as usize;
            let events: Vec<dsh_kernel::Event> = session
                .events()
                .into_iter()
                .filter(|event| after_seq.map(|after| event.seq > after).unwrap_or(true))
                .collect();
            let truncated = events.len() > max_messages;
            let records: Vec<Value> = events
                .iter()
                .rev()
                .take(max_messages)
                .rev()
                .map(|event| event.to_record())
                .collect();
            Ok(json!({
                "reason": reason,
                "state": session.state_value(),
                "output": { "records": records, "truncated": truncated },
            }))
        }
        "$events/result" => Ok(Value::Null),

        // ---------------------------------------------------- workspace writes
        "workspace/create" => {
            let path = string_field(request, "path")
                .ok_or_else(|| RpcError::new(CODE_BAD_REQUEST, "workspace/create requires path"))?;
            let title = request.get("title").and_then(Value::as_str);
            match context.state.create_workspace(&path, title) {
                Ok((workspace, created)) => Ok(json!({
                    "workspace": workspace.to_wire(),
                    "created": created,
                })),
                Err(message) => Err(RpcError::with_details(
                    "workspace/invalid-path",
                    message,
                    json!({ "path": path }),
                )),
            }
        }
        "workspace/initializeDefault" => {
            let path = string_field(request, "path")
                .unwrap_or_else(|| context.kernel.config().cwd.to_string_lossy().to_string());
            Ok(context
                .state
                .initialize_default(&path)
                .map(|workspace| json!({ "workspace": workspace.to_wire() }))
                .unwrap_or(Value::Null))
        }
        "workspace/rename" => {
            let workspace_id = string_field(request, "workspaceId").unwrap_or_default();
            let title = request.get("title").and_then(Value::as_str).unwrap_or_default();
            context
                .state
                .rename_workspace(&workspace_id, title)
                .ok_or_else(|| {
                    RpcError::with_details(
                        "workspace/not-found",
                        format!("no workspace {workspace_id}"),
                        json!({ "workspaceId": workspace_id }),
                    )
                })
        }
        "workspace/delete" => {
            let workspace_id = string_field(request, "workspaceId").unwrap_or_default();
            if context.state.delete_workspace(&workspace_id) {
                Ok(json!({ "deleted": true }))
            } else {
                Err(RpcError::with_details(
                    "workspace/not-found",
                    format!("no workspace {workspace_id}"),
                    json!({ "workspaceId": workspace_id }),
                ))
            }
        }
        "workspace/insertBefore" => {
            let workspace_id = string_field(request, "workspaceId").unwrap_or_default();
            let before = string_field(request, "beforeWorkspaceId");
            context
                .state
                .insert_workspace_before(&workspace_id, before.as_deref())
                .ok_or_else(|| {
                    RpcError::with_details(
                        "workspace/not-found",
                        format!("no workspace {workspace_id}"),
                        json!({ "workspaceId": workspace_id }),
                    )
                })
        }
        "workspace/insertSessionBefore" => {
            let workspace_id = string_field(request, "workspaceId").unwrap_or_default();
            let session_id = string_field(request, "sessionId").unwrap_or_default();
            let before = string_field(request, "beforeSessionId");
            context
                .state
                .insert_session_before(&workspace_id, &session_id, before.as_deref())
                .ok_or_else(|| {
                    RpcError::with_details(
                        "workspace/not-found",
                        format!("no workspace {workspace_id}"),
                        json!({ "workspaceId": workspace_id }),
                    )
                })
        }
        "workspace/archiveSession" => {
            let session_id = string_field(request, "sessionId").unwrap_or_default();
            let stop_activity = request
                .get("stopActivity")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Ok(context.state.archive_session(&session_id, stop_activity))
        }
        "workspace/unarchiveSession" => {
            let session_id = string_field(request, "sessionId").unwrap_or_default();
            Ok(context.state.unarchive_session(&session_id))
        }
        "workspace/pinSession" => {
            let session_id = string_field(request, "sessionId").unwrap_or_default();
            Ok(context.state.pin_session(&session_id))
        }
        "workspace/unpinSession" => {
            let session_id = string_field(request, "sessionId").unwrap_or_default();
            Ok(context.state.unpin_session(&session_id))
        }

        // ------------------------------------------------------------ settings
        "settings/describe" => Ok(context.state.settings_describe()),
        "settings/mutate" => {
            let ns = string_field(request, "ns").unwrap_or_else(|| "ui-settings-general".into());
            let ops = request
                .get("ops")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Ok(context.state.settings_mutate(&ns, &ops))
        }
        "settings/update" => {
            let ns = string_field(request, "ns").unwrap_or_else(|| "ui-settings-general".into());
            let patch = request.get("patch").cloned().unwrap_or_else(|| json!({}));
            Ok(context.state.settings_update(&ns, &patch))
        }
        "settings/replace" => {
            let ns = string_field(request, "ns").unwrap_or_else(|| "ui-settings-general".into());
            let value = request.get("value").cloned().unwrap_or_else(|| json!({}));
            Ok(context.state.settings_replace(&ns, &value))
        }

        // -------------------------------------------------------- workspace files
        // Read-only file panel surface: `workspaceFiles/{list,stat,read}` with
        // the official wire args (`workspaceFileScopeId`, `path`, `range`).
        // `readBytes`/`search`/`changes` stay unimplemented this round.
        "workspaceFiles/list" => files::list(context, request),
        "workspaceFiles/stat" => files::stat(context, request),
        "workspaceFiles/read" => files::read(context, request),

        // ---------------------------------------------------- boot enumerations
        "agentPresets/list" => Ok(dsh_kernel::preset_catalog()),
        // Session-level operating mode. The official UI's new-task chip calls
        // `agentPresets/select` on the blank Session; after the first turn the
        // mode is frozen (`agent-preset/locked`) and a new Session is required,
        // so an existing conversation never changes behaviour mid-way.
        "agentPresets/select" => {
            let session_id = request
                .get("agentId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| string_field(request, "sessionId"))
                .ok_or_else(|| {
                    RpcError::new(CODE_ARGUMENTS_INVALID, "request.agentId is required")
                })?;
            let agent_preset = string_field(request, "agentPreset").ok_or_else(|| {
                RpcError::new(CODE_ARGUMENTS_INVALID, "request.agentPreset is required")
            })?;
            let session = context.kernel.require(&session_id).map_err(from_kernel)?;
            match session.select_agent_preset(&agent_preset) {
                Ok(committed) => {
                    // Persist the mode and push both the header projection and
                    // the Session row so the current UI and a later restart see
                    // the same `agentPreset`.
                    notify_session(context, &session, "api-session/added");
                    Ok(json!(committed))
                }
                Err(PresetSelectError::NotFound(requested)) => Err(RpcError::with_details(
                    "agent-preset/not-found",
                    format!("unknown agent preset: {requested}"),
                    json!({
                        "agentPreset": requested,
                        "available": dsh_kernel::AGENT_PRESETS,
                    }),
                )),
                Err(PresetSelectError::Locked) => Err(RpcError::with_details(
                    "agent-preset/locked",
                    "this session has already started; choose the mode in a new session",
                    json!({
                        "sessionId": session_id,
                        "agentPreset": agent_preset,
                    }),
                )),
            }
        }
        "agentPresets/read" => {
            let agent_preset = string_field(request, "agentPreset").ok_or_else(|| {
                RpcError::new(CODE_ARGUMENTS_INVALID, "request.agentPreset is required")
            })?;
            if !dsh_kernel::AGENT_PRESETS.contains(&agent_preset.as_str()) {
                return Err(RpcError::with_details(
                    "agent-preset/not-found",
                    format!("unknown agent preset: {agent_preset}"),
                    json!({
                        "agentPreset": agent_preset,
                        "available": dsh_kernel::AGENT_PRESETS,
                    }),
                ));
            }
            let content =
                dsh_kernel::system_prompt_for(&agent_preset, &context.kernel.config().cwd)
                    .unwrap_or_default();
            let mut value = json!({
                "agentPreset": agent_preset,
                "content": content,
            });
            if let Some((name, description)) = dsh_kernel::preset_display(&agent_preset) {
                value["name"] = json!(name);
                value["description"] = json!(description);
            }
            Ok(value)
        }
        "credentials/describe" => Ok(credentials_describe(args)),
        "web/listProviders" => Ok(json!({ "search": [], "fetch": [] })),
        "session/modelCatalog" => Ok(static_model_catalog()),
        "permissionPresets/catalog" => Ok(permission_presets_catalog()),

        // ------------------------------------------------------ panel catalogues
        "commands/list" => Ok(local_commands()),
        "skills/list" => Ok(local_skills()),
        "llm/listProviders" => Ok(json!([
            { "id": "deepseek-official", "name": "DeepSeek" },
            { "id": "deepseek-account", "name": "DeepSeek Account" },
        ])),
        "llm/listConfigurableProviders" => Ok(json!([
            { "provider": "deepseek-official", "displayName": "DeepSeek", "settingsNs": "llm-deepseek", "settingsPath": [] },
            { "provider": "deepseek-account", "displayName": "DeepSeek Account", "settingsNs": "llm-deepseek-account", "settingsPath": [] },
        ])),
        "schedule/catalog" => Ok(json!([])),
        "dynamicCordisRunner/inventory" => Ok(json!([])),
        "dynamicCordisRunner/syncInspectManifest" => Ok(Value::Null),

        // -------------------------------------------------------- plugin panels
        "pluginInventory/list" => Ok(context.modules.plugin_inventory()),
        "pluginManager/listPlugins" => Ok(Value::Array(context.modules.plugin_entries())),
        "pluginManager/listBundles" => Ok(context.modules.plugin_bundles()),

        other => Err(RpcError::new(
            CODE_METHOD_UNAVAILABLE,
            format!("{other} is not implemented by this host"),
        )),
    }
}

/// Parse and answer one unary envelope. Returns the JSON body to send.
pub fn respond(
    context: &Arc<HostContext>,
    path_method: &str,
    body: &[u8],
) -> Result<Value, RpcError> {
    let envelope: Value = serde_json::from_slice(body)
        .map_err(|cause| RpcError::new(CODE_BAD_REQUEST, format!("invalid JSON body: {cause}")))?;
    let rpc_id = envelope.get("rpcId").cloned().unwrap_or(Value::Null);
    if envelope.get("type").and_then(Value::as_str) != Some("client-request") {
        return Ok(json!({
            "type": "server-response",
            "rpcId": rpc_id,
            "result": { "ok": false, "error": RpcError::new(CODE_BAD_REQUEST, "type must be client-request").to_wire() }
        }));
    }
    let method = envelope
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if method != path_method {
        return Ok(json!({
            "type": "server-response",
            "rpcId": rpc_id,
            "result": {
                "ok": false,
                "error": RpcError::new(
                    CODE_BAD_REQUEST,
                    format!("method {method} does not match path /api/{path_method}")
                ).to_wire()
            }
        }));
    }
    let args = envelope
        .get("payload")
        .and_then(|payload| payload.get("args"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let result = match dispatch(context, method, &args) {
        Ok(value) => {
            context.record_api_call(method, None);
            if method.starts_with("settings/") || method.starts_with("workspace/") {
                eprintln!("[api] {method} ok args={args}");
            } else {
                eprintln!("[api] {method} ok");
            }
            json!({ "ok": true, "value": value })
        }
        Err(error) => {
            context.record_api_call(method, Some(error.code));
            eprintln!("[api] {method} error={} message={}", error.code, error.message);
            json!({ "ok": false, "error": error.to_wire() })
        }
    };
    Ok(json!({ "type": "server-response", "rpcId": rpc_id, "result": result }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_unwraps_contract_wrappers() {
        assert_eq!(request_of(&json!({ "request": { "sessionId": "a" } }))["sessionId"], "a");
        assert_eq!(request_of(&json!({ "_request": { "x": 1 } }))["x"], 1);
        assert_eq!(request_of(&json!({ "y": 2 }))["y"], 2);
    }

    #[test]
    fn model_catalog_carries_the_default_the_chip_reads() {
        let catalog = static_model_catalog();
        assert_eq!(catalog["default"]["provider"], "deepseek-account");
        assert_eq!(catalog["default"]["model"], "deepseek-flash");
        assert_eq!(catalog["groups"][0]["models"][0]["name"], "DeepSeek-V4.1-Flash");
    }

    #[test]
    fn credentials_answer_exactly_the_named_refs() {
        let value = credentials_describe(&json!({ "refs": ["A", "B"] }));
        assert_eq!(value["A"]["configured"], false);
        assert_eq!(value["A"]["source"], "none");
        assert!(value.get("C").is_none());
    }
}
