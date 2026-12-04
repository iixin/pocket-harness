//! Model clients.
//!
//! [`DeepSeekLlm`] talks to the DeepSeek chat-completions API over SSE,
//! streaming text deltas to the caller. The key is read from the
//! `DEEPSEEK_API_KEY` environment variable at construction time — it is never a
//! literal, never logged and never written to disk.
//!
//! [`MockLlm`] is the deterministic stand-in used by `cargo test`, the
//! `dump_events` example and the host demo when no key is configured. Its
//! default reply mirrors the JS reference's `localReply`, which lets the shape
//! comparison compare message text as well.

use std::collections::VecDeque;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::Duration;

use serde_json::{json, Value};

use crate::cancel::CancelToken;
use crate::ids::new_id;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON object **as a string** — the wire shape of `tool/call.arguments`.
    pub arguments: String,
}

#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImagePart {
    /// IANA media type, e.g. `image/png` / `image/jpeg`.
    pub media_type: String,
    /// Base64 payload without the `data:` prefix.
    pub data: String,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub tool_call_id: Option<String>,
    /// Image content blocks attached to a user message. Empty for every other role.
    pub images: Vec<ImagePart>,
}

impl ChatMessage {
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            images: Vec::new(),
        }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            images: Vec::new(),
        }
    }

    /// A user message that carries text plus one or more base64 image blocks.
    pub fn user_with_images(text: impl Into<String>, images: Vec<ImagePart>) -> Self {
        Self {
            role: "user".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            images,
        }
    }

    pub fn assistant(text: impl Into<String>, tool_calls: Option<Vec<ToolCall>>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(text.into()),
            tool_calls,
            tool_call_id: None,
            images: Vec::new(),
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            images: Vec::new(),
        }
    }

    /// OpenAI/DeepSeek wire form. Images use the OpenAI `image_url` data-URL shape.
    pub fn to_wire(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("role".into(), json!(self.role));
        if !self.images.is_empty() {
            let mut parts: Vec<Value> = Vec::new();
            if let Some(content) = self.content.as_deref().filter(|text| !text.is_empty()) {
                parts.push(json!({ "type": "text", "text": content }));
            }
            for image in &self.images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image.media_type, image.data)
                    }
                }));
            }
            object.insert("content".into(), json!(parts));
        } else {
            match (&self.content, &self.tool_calls) {
                (Some(content), _) => {
                    object.insert("content".into(), json!(content));
                }
                (None, Some(_)) => {
                    object.insert("content".into(), Value::Null);
                }
                (None, None) => {
                    object.insert("content".into(), json!(""));
                }
            }
        }
        if let Some(calls) = &self.tool_calls {
            let wire: Vec<Value> = calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": { "name": call.name, "arguments": call.arguments }
                    })
                })
                .collect();
            object.insert("tool_calls".into(), json!(wire));
        }
        if let Some(tool_call_id) = &self.tool_call_id {
            object.insert("tool_call_id".into(), json!(tool_call_id));
        }
        Value::Object(object)
    }
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolSpec>,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub provider: String,
    pub model: String,
}

impl Usage {
    pub fn to_wire(&self) -> Value {
        json!({
            "inputTokens": self.input_tokens,
            "outputTokens": self.output_tokens,
            "cacheReadTokens": self.cache_read_tokens,
            "cacheWriteTokens": self.cache_write_tokens,
            "totalTokens": self.total_tokens,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Completion {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
}

#[derive(Debug)]
pub enum LlmError {
    MissingApiKey(String),
    Http(String),
    Api(String),
    Cancelled,
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LlmError::MissingApiKey(name) => write!(f, "{name} is not set"),
            LlmError::Http(message) => write!(f, "http: {message}"),
            LlmError::Api(message) => write!(f, "api: {message}"),
            LlmError::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for LlmError {}

pub trait Llm: Send + Sync {
    /// Run one completion. Text deltas are handed to `on_text` as they arrive.
    fn complete(
        &self,
        request: &CompletionRequest,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Completion, LlmError>;
}

// ---------------------------------------------------------------------------
// Mock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MockToolCall {
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone)]
pub enum MockStep {
    Reply(String),
    Tools(Vec<MockToolCall>),
    Fail(String),
}

pub struct MockLlm {
    steps: Mutex<VecDeque<MockStep>>,
    provider: String,
    model: String,
    chunk_chars: usize,
    delay: Duration,
    calls: AtomicUsize,
}

impl MockLlm {
    /// Deterministic echo, matching the JS reference's `localReply`.
    pub fn echo() -> Self {
        Self {
            steps: Mutex::new(VecDeque::new()),
            provider: "host-c-local".into(),
            model: "local-echo".into(),
            chunk_chars: 6,
            delay: Duration::from_millis(0),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn scripted(steps: Vec<MockStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            provider: "mock".into(),
            model: "mock-scripted".into(),
            chunk_chars: 6,
            delay: Duration::from_millis(0),
            calls: AtomicUsize::new(0),
        }
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn with_identity(mut self, provider: &str, model: &str) -> Self {
        self.provider = provider.into();
        self.model = model.into();
        self
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn stream_text(
        &self,
        text: &str,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<(), LlmError> {
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let end = (start + self.chunk_chars).min(chars.len());
            let piece: String = chars[start..end].iter().collect();
            on_text(&piece);
            if !self.delay.is_zero() {
                sleep(self.delay);
            }
            start = end;
        }
        Ok(())
    }
}

impl Llm for MockLlm {
    fn complete(
        &self,
        request: &CompletionRequest,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Completion, LlmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let step = self
            .steps
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .pop_front();
        let mut usage = Usage {
            provider: self.provider.clone(),
            model: self.model.clone(),
            ..Usage::default()
        };
        match step {
            Some(MockStep::Fail(message)) => Err(LlmError::Api(message)),
            Some(MockStep::Tools(calls)) => {
                let tool_calls: Vec<ToolCall> = calls
                    .into_iter()
                    .map(|call| ToolCall {
                        id: new_id("call"),
                        arguments: call.arguments.to_string(),
                        name: call.name,
                    })
                    .collect();
                for call in &tool_calls {
                    usage.output_tokens += 8;
                    usage.total_tokens += 8;
                    let _ = call;
                }
                Ok(Completion {
                    text: String::new(),
                    tool_calls,
                    usage,
                })
            }
            Some(MockStep::Reply(text)) => {
                self.stream_text(&text, on_text, cancel)?;
                usage.output_tokens = text.chars().count() as u64;
                usage.total_tokens = usage.output_tokens;
                Ok(Completion {
                    text,
                    tool_calls: Vec::new(),
                    usage,
                })
            }
            None => {
                // Default: echo the last real user turn (before any tool results).
                let last_user = request
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == "user")
                    .and_then(|message| message.content.clone())
                    .unwrap_or_default();
                let text = crate::local_reply(&last_user);
                self.stream_text(&text, on_text, cancel)?;
                usage.output_tokens = text.chars().count() as u64;
                usage.total_tokens = usage.output_tokens;
                Ok(Completion {
                    text,
                    tool_calls: Vec::new(),
                    usage,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAI-compatible clients (DeepSeek / DashScope)
// ---------------------------------------------------------------------------
//
// Both providers expose the OpenAI chat-completions surface: streaming SSE,
// `tools`/`tool_calls`. One implementation serves both; the wrappers only fix
// the base URL, the model default and the environment variable that holds the
// key. Keys are read from the environment at construction time — never from a
// literal, never logged, never written to disk.

pub(crate) fn api_key_from_env(name: &str) -> Result<String, LlmError> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| LlmError::MissingApiKey(name.to_string()))
}

/// Shared transport retry: up to three attempts, 250 ms × attempt backoff,
/// retrying transport errors and transient responses (429/5xx). Cancellation is
/// honoured between attempts.
pub(crate) fn retrying<T>(
    cancel: &CancelToken,
    mut attempt: impl FnMut() -> Result<T, reqwest::Error>,
    mut transient: impl FnMut(&T) -> bool,
) -> Result<T, LlmError> {
    const MAX_ATTEMPTS: u32 = 3;
    let mut attempt_number = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        attempt_number += 1;
        match attempt() {
            Ok(value) => {
                if attempt_number < MAX_ATTEMPTS && transient(&value) {
                    std::thread::sleep(Duration::from_millis(250 * attempt_number as u64));
                    continue;
                }
                return Ok(value);
            }
            Err(cause) => {
                let retryable = attempt_number < MAX_ATTEMPTS
                    && (cause.is_connect() || cause.is_timeout() || cause.is_request());
                if retryable {
                    std::thread::sleep(Duration::from_millis(250 * attempt_number as u64));
                    continue;
                }
                return Err(LlmError::Http(describe_reqwest_error(&cause)));
            }
        }
    }
}

/// `reqwest::Error`'s own Display is generic ("error sending request for url …");
/// append the source chain and the classification so failures are diagnosable.
fn describe_reqwest_error(cause: &reqwest::Error) -> String {
    let mut message = cause.to_string();
    let mut source: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(cause);
    while let Some(inner) = source {
        message.push_str(&format!(": {inner}"));
        source = inner.source();
    }
    if cause.is_connect() {
        message.push_str(" [connect]");
    }
    if cause.is_timeout() {
        message.push_str(" [timeout]");
    }
    message
}

/// Configuration for the generic OpenAI-compatible client: every DSH provider
/// (DeepSeek official, DashScope compatible mode, …) is the same wire protocol
/// with a different base URL, model and provider label.
#[derive(Debug, Clone)]
pub struct OpenAiCompatConfig {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    /// DeepSeek returns usage in a final chunk when asked. DashScope's
    /// compatible mode does not document `stream_options`, so it is not sent
    /// there (usage is still parsed if the provider happens to send it).
    pub include_usage_in_stream: bool,
}

/// One OpenAI-compatible chat-completions client (SSE streaming, `tools` /
/// `tool_calls`). The API key is held in memory only.
pub struct OpenAiCompatLlm {
    client: reqwest::blocking::Client,
    api_key: String,
    config: OpenAiCompatConfig,
}

impl fmt::Debug for OpenAiCompatLlm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatLlm")
            .field("provider", &self.config.provider)
            .field("base_url", &self.config.base_url)
            .field("model", &self.config.model)
            .field("api_key", &"<from environment>")
            .finish()
    }
}

impl OpenAiCompatLlm {
    /// Build a client for an explicit key + config. Prefer [`Self::from_env`] /
    /// [`Self::from_env_named`] so the key never leaves the environment.
    pub fn new(api_key: String, config: OpenAiCompatConfig) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self {
            client,
            api_key,
            config,
        }
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.config.base_url.trim_end_matches('/')
        )
    }

    /// POST the completion with bounded retries for transport failures and
    /// transient status codes (429/5xx). Model calls are stateless, so retrying
    /// is safe; cancellation is honoured between attempts.
    fn send_with_retry(
        &self,
        body: &Value,
        cancel: &CancelToken,
    ) -> Result<reqwest::blocking::Response, LlmError> {
        retrying(
            cancel,
            || {
                self.client
                    .post(self.endpoint())
                    .header("authorization", format!("Bearer {}", self.api_key))
                    .header("content-type", "application/json")
                    .header("accept", "text/event-stream")
                    .json(body)
                    .send()
            },
            |response| {
                let status = response.status();
                status.as_u16() == 429 || status.is_server_error()
            },
        )
    }

    fn body(&self, request: &CompletionRequest) -> Value {
        let messages: Vec<Value> = request.messages.iter().map(ChatMessage::to_wire).collect();
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect();
        let mut body = json!({
            "model": self.config.model,
            "messages": messages,
            "stream": true,
            "temperature": 0.0,
        });
        if self.config.include_usage_in_stream {
            body["stream_options"] = json!({ "include_usage": true });
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
        body
    }
}

impl Llm for OpenAiCompatLlm {
    fn complete(
        &self,
        request: &CompletionRequest,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Completion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let response = self.send_with_retry(&self.body(request), cancel)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().unwrap_or_default();
            return Err(LlmError::Api(format!(
                "{} {status}: {}",
                self.config.provider,
                body.chars().take(500).collect::<String>()
            )));
        }

        let mut usage = Usage {
            provider: self.config.provider.clone(),
            model: self.config.model.clone(),
            ..Usage::default()
        };
        let mut text = String::new();
        // index -> (id, name, arguments)
        let mut partial_calls: Vec<(String, String, String)> = Vec::new();
        let mut finish_reason: Option<String> = None;
        // The provider may serve a different model than the requested alias
        // (e.g. `deepseek-chat` can be routed to `deepseek-flash`). Record what
        // actually answered, falling back to the requested name.
        let mut served_model: Option<String> = None;

        let reader = BufReader::new(response);
        for line in reader.lines() {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let line = line.map_err(|cause| LlmError::Http(cause.to_string()))?;
            let Some(payload) = line.strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload.is_empty() {
                continue;
            }
            if payload == "[DONE]" {
                break;
            }
            let chunk: Value = match serde_json::from_str(payload) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if let Some(error) = chunk.get("error") {
                return Err(LlmError::Api(error.to_string()));
            }
            if let Some(model) = chunk.get("model").and_then(Value::as_str) {
                if !model.is_empty() {
                    served_model = Some(model.to_string());
                }
            }
            if let Some(usage_value) = chunk.get("usage").filter(|value| value.is_object()) {
                usage.input_tokens = usage_value
                    .get("prompt_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(usage.input_tokens);
                usage.output_tokens = usage_value
                    .get("completion_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(usage.output_tokens);
                usage.total_tokens = usage_value
                    .get("total_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(usage.total_tokens);
                usage.cache_read_tokens = usage_value
                    .get("prompt_cache_hit_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(usage.cache_read_tokens);
            }
            let Some(choice) = chunk.get("choices").and_then(|value| value.get(0)) else {
                continue;
            };
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                finish_reason = Some(reason.to_string());
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            if let Some(piece) = delta.get("content").and_then(Value::as_str) {
                if !piece.is_empty() {
                    text.push_str(piece);
                    on_text(piece);
                }
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    while partial_calls.len() <= index {
                        partial_calls.push((String::new(), String::new(), String::new()));
                    }
                    let slot = &mut partial_calls[index];
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            slot.0 = id.to_string();
                        }
                    }
                    if let Some(function) = call.get("function") {
                        if let Some(name) = function.get("name").and_then(Value::as_str) {
                            if !name.is_empty() {
                                slot.1.push_str(name);
                            }
                        }
                        if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                            slot.2.push_str(arguments);
                        }
                    }
                }
            }
        }

        let tool_calls: Vec<ToolCall> = partial_calls
            .into_iter()
            .filter(|(_, name, _)| !name.is_empty())
            .map(|(id, name, arguments)| ToolCall {
                id: if id.is_empty() { new_id("call") } else { id },
                name,
                arguments: if arguments.trim().is_empty() {
                    "{}".to_string()
                } else {
                    arguments
                },
            })
            .collect();

        if text.is_empty() && tool_calls.is_empty() {
            return Err(LlmError::Api(format!(
                "empty completion (finish_reason={:?})",
                finish_reason
            )));
        }
        if usage.output_tokens == 0 {
            usage.output_tokens = text.chars().count() as u64;
        }
        if usage.total_tokens == 0 {
            usage.total_tokens = usage.input_tokens + usage.output_tokens;
        }
        if let Some(model) = served_model {
            usage.model = model;
        }
        Ok(Completion {
            text,
            tool_calls,
            usage,
        })
    }
}

// ---------------------------------------------------------------------------
// Provider presets + environment constructors
// ---------------------------------------------------------------------------
//
// The DSH desktop/mobile clients talk to **DeepSeek Flash** through the official
// OpenAI-compatible endpoint, so that is the default of this client. The same
// type covers DashScope (Qwen) by swapping the config, and any other
// OpenAI-compatible endpoint by building a config directly.

/// Official DeepSeek OpenAI-compatible endpoint.
pub const DEEPSEEK_BASE_URL: &str = "https://api.deepseek.com";
/// Model the DSH desktop/mobile clients use for conversation.
pub const DEEPSEEK_DEFAULT_MODEL: &str = "deepseek-flash";
/// Alibaba Cloud Model Studio (DashScope) OpenAI-compatible endpoint.
pub const DASHSCOPE_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
pub const DASHSCOPE_DEFAULT_MODEL: &str = "qwen-plus";

fn normalized(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

impl OpenAiCompatConfig {
    pub fn new(
        provider: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            base_url: base_url.into(),
            model: model.into(),
            include_usage_in_stream: true,
        }
    }

    /// DeepSeek official; `model` defaults to [`DEEPSEEK_DEFAULT_MODEL`].
    pub fn deepseek(model: Option<String>) -> Self {
        Self::new(
            "deepseek",
            DEEPSEEK_BASE_URL,
            normalized(model).unwrap_or_else(|| DEEPSEEK_DEFAULT_MODEL.to_string()),
        )
    }

    /// DashScope compatible mode; `model` defaults to `qwen-plus`.
    pub fn dashscope(model: Option<String>) -> Self {
        Self {
            include_usage_in_stream: false,
            ..Self::new(
                "dashscope",
                DASHSCOPE_BASE_URL,
                normalized(model).unwrap_or_else(|| DASHSCOPE_DEFAULT_MODEL.to_string()),
            )
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    pub fn with_stream_usage(mut self, include: bool) -> Self {
        self.include_usage_in_stream = include;
        self
    }
}

impl OpenAiCompatLlm {
    /// Default constructor for the DSH conversation model: DeepSeek official,
    /// key from `DEEPSEEK_API_KEY`, model `deepseek-flash`.
    ///
    /// `DEEPSEEK_BASE_URL` / `DEEPSEEK_MODEL` are honoured as overrides; an
    /// explicit `model` argument wins over the environment.
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_env_with_model(None)
    }

    pub fn from_env_with_model(model: Option<String>) -> Result<Self, LlmError> {
        let api_key = api_key_from_env("DEEPSEEK_API_KEY")?;
        let model = normalized(model)
            .or_else(|| normalized(std::env::var("DEEPSEEK_MODEL").ok()))
            .unwrap_or_else(|| DEEPSEEK_DEFAULT_MODEL.to_string());
        let base_url = normalized(std::env::var("DEEPSEEK_BASE_URL").ok())
            .unwrap_or_else(|| DEEPSEEK_BASE_URL.to_string());
        Ok(Self::new(
            api_key,
            OpenAiCompatConfig::deepseek(Some(model)).with_base_url(base_url),
        ))
    }

    /// Any OpenAI-compatible provider: read `env_var`, use `config`.
    /// Example: `from_env_named("DASHSCOPE_API_KEY", OpenAiCompatConfig::dashscope(None))`.
    pub fn from_env_named(env_var: &str, config: OpenAiCompatConfig) -> Result<Self, LlmError> {
        let api_key = api_key_from_env(env_var)?;
        Ok(Self::new(api_key, config))
    }

    pub fn provider(&self) -> &str {
        &self.config.provider
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    pub fn config(&self) -> &OpenAiCompatConfig {
        &self.config
    }
}
