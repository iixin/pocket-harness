//! Anthropic Messages API client.
//!
//! The DSH desktop/mobile clients talk to **DeepSeek Flash through DeepSeek's
//! Anthropic-compatible endpoint**:
//!
//! ```text
//! POST https://api.deepseek.com/anthropic/v1/messages
//! anthropic-version: 2023-06-01
//! x-api-key: <DEEPSEEK_API_KEY>        (the endpoint also accepts both headers)
//! authorization: Bearer <DEEPSEEK_API_KEY>
//! ```
//!
//! Verified against the live endpoint: `x-api-key` returns 200 with
//! `model: "deepseek-flash"` and a `thinking` block before the `text` block.
//!
//! Wire mapping:
//!
//! * our [`ChatMessage`]s become Anthropic `messages` with `text`, `tool_use`
//!   and `tool_result` blocks (consecutive same-role blocks are merged);
//! * our [`ToolSpec`]s become `{name, description, input_schema}`;
//! * streaming SSE is parsed: `text_delta` → [`Llm::complete`] `on_text`
//!   (i.e. the kernel's `assistant/chunk` events), `input_json_delta` fragments
//!   are reassembled into tool arguments, `thinking_delta` / `signature_delta`
//!   are ignored, `message_delta.usage` feeds the `assistant/message` usage.
//!
//! The key only ever comes from the environment (`ANTHROPIC_API_KEY`, or any
//! name passed to [`AnthropicLlm::from_env_named`], e.g. `DEEPSEEK_API_KEY`).

use std::fmt;
use std::io::{BufRead, BufReader};
use std::time::Duration;

use serde_json::{json, Value};

use crate::cancel::CancelToken;
use crate::ids::new_id;
use crate::llm::{
    api_key_from_env, retrying, ChatMessage, Completion, CompletionRequest, Llm, LlmError,
    ToolCall, Usage,
};

pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// DeepSeek's Anthropic-compatible gateway (the DSH conversation backend).
pub const ANTHROPIC_DEFAULT_BASE_URL: &str = "https://api.deepseek.com/anthropic";
/// Model used by the DSH desktop and mobile clients.
pub const ANTHROPIC_DEFAULT_MODEL: &str = "deepseek-flash";
const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Which auth headers to send. Verified live: both work, one of them alone may
/// be rejected by intermediaries, so `Both` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicAuth {
    Both,
    ApiKey,
    Bearer,
}

#[derive(Debug, Clone)]
pub struct AnthropicConfig {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub anthropic_version: String,
    pub auth: AnthropicAuth,
}

impl AnthropicConfig {
    pub fn new(
        provider: impl Into<String>,
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            base_url: base_url.into(),
            model: model.into(),
            max_tokens: DEFAULT_MAX_TOKENS,
            anthropic_version: ANTHROPIC_VERSION.to_string(),
            auth: AnthropicAuth::Both,
        }
    }

    /// DeepSeek official Anthropic-compatible endpoint; model defaults to
    /// [`ANTHROPIC_DEFAULT_MODEL`] (`deepseek-flash`).
    pub fn deepseek(model: Option<String>) -> Self {
        let model = model
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ANTHROPIC_DEFAULT_MODEL.to_string());
        Self::new("deepseek", ANTHROPIC_DEFAULT_BASE_URL, model)
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_auth(mut self, auth: AnthropicAuth) -> Self {
        self.auth = auth;
        self
    }
}

pub struct AnthropicLlm {
    client: reqwest::blocking::Client,
    api_key: String,
    config: AnthropicConfig,
}

impl fmt::Debug for AnthropicLlm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicLlm")
            .field("provider", &self.config.provider)
            .field("base_url", &self.config.base_url)
            .field("model", &self.config.model)
            .field("api_key", &"<from environment>")
            .finish()
    }
}

impl AnthropicLlm {
    /// Read `ANTHROPIC_API_KEY` from the environment; `ANTHROPIC_BASE_URL` /
    /// `ANTHROPIC_MODEL` override the defaults, an explicit model wins.
    pub fn from_env() -> Result<Self, LlmError> {
        Self::from_env_with_model(None)
    }

    pub fn from_env_with_model(model: Option<String>) -> Result<Self, LlmError> {
        let api_key = api_key_from_env("ANTHROPIC_API_KEY")?;
        Ok(Self::new(api_key, Self::config_from_env(model)))
    }

    /// Any env var (e.g. `DEEPSEEK_API_KEY`) plus an explicit config.
    pub fn from_env_named(env_var: &str, config: AnthropicConfig) -> Result<Self, LlmError> {
        let api_key = api_key_from_env(env_var)?;
        Ok(Self::new(api_key, config))
    }

    /// Apply `ANTHROPIC_BASE_URL` / `ANTHROPIC_MODEL` on top of the defaults,
    /// then an explicit model.
    fn config_from_env(model: Option<String>) -> AnthropicConfig {
        let model = model
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .or_else(|| {
                std::env::var("ANTHROPIC_MODEL")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            })
            .unwrap_or_else(|| ANTHROPIC_DEFAULT_MODEL.to_string());
        let base_url = std::env::var("ANTHROPIC_BASE_URL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ANTHROPIC_DEFAULT_BASE_URL.to_string());
        AnthropicConfig::deepseek(Some(model)).with_base_url(base_url)
    }

    pub fn new(api_key: String, config: AnthropicConfig) -> Self {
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

    pub fn provider(&self) -> &str {
        &self.config.provider
    }

    pub fn model(&self) -> &str {
        &self.config.model
    }

    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    pub fn config(&self) -> &AnthropicConfig {
        &self.config
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.config.base_url.trim_end_matches('/'))
    }

    fn authorized(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> reqwest::blocking::RequestBuilder {
        match self.config.auth {
            AnthropicAuth::ApiKey => request.header("x-api-key", &self.api_key),
            AnthropicAuth::Bearer => {
                request.header("authorization", format!("Bearer {}", self.api_key))
            }
            // Verified live: the DeepSeek gateway accepts both.
            AnthropicAuth::Both => request
                .header("x-api-key", &self.api_key)
                .header("authorization", format!("Bearer {}", self.api_key)),
        }
    }

    fn body(&self, request: &CompletionRequest) -> Value {
        let (system, messages) = build_messages(&request.messages);
        let mut body = json!({
            "model": self.config.model,
            "max_tokens": self.config.max_tokens,
            "stream": true,
            "messages": messages,
        });
        if let Some(system) = system {
            body["system"] = json!(system);
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "name": tool.name,
                        "description": tool.description,
                        "input_schema": tool.parameters,
                    })
                })
                .collect();
            body["tools"] = json!(tools);
        }
        body
    }
}

impl Llm for AnthropicLlm {
    fn complete(
        &self,
        request: &CompletionRequest,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Completion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let body = self.body(request);
        let response = retrying(
            cancel,
            || {
                self.authorized(
                    self.client
                        .post(self.endpoint())
                        .header("content-type", "application/json")
                        .header("accept", "text/event-stream")
                        .header("anthropic-version", self.config.anthropic_version.clone())
                        .json(&body),
                )
                .send()
            },
            |response| {
                let status = response.status();
                status.as_u16() == 429 || status.is_server_error()
            },
        )?;

        let status = response.status();
        if !status.is_success() {
            // Surface the provider body verbatim (truncated): a 404/400 here means
            // the endpoint or the model is wrong, a 401 means auth.
            let body = response.text().unwrap_or_default();
            return Err(LlmError::Api(format!(
                "{} HTTP {status}: {}",
                self.config.provider,
                body.chars().take(2000).collect::<String>()
            )));
        }

        let mut usage = Usage {
            provider: self.config.provider.clone(),
            model: self.config.model.clone(),
            ..Usage::default()
        };
        let mut text = String::new();
        // content block index -> (tool_use id, name, partial_json)
        let mut tool_blocks: Vec<(usize, String, String, String)> = Vec::new();
        let mut stop_reason: Option<String> = None;
        let mut saw_message_start = false;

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
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            let event: Value = match serde_json::from_str(payload) {
                Ok(value) => value,
                Err(_) => continue,
            };
            match event.get("type").and_then(Value::as_str).unwrap_or_default() {
                "message_start" => {
                    saw_message_start = true;
                    if let Some(message) = event.get("message") {
                        if let Some(model) = message.get("model").and_then(Value::as_str) {
                            if !model.is_empty() {
                                usage.model = model.to_string();
                            }
                        }
                        if let Some(usage_value) = message.get("usage") {
                            usage.input_tokens = usage_value
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(usage.input_tokens);
                            usage.cache_read_tokens = usage_value
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(usage.cache_read_tokens);
                            usage.cache_write_tokens = usage_value
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(usage.cache_write_tokens);
                        }
                    }
                }
                "content_block_start" => {
                    let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(block) = event.get("content_block") {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let initial = block
                                .get("input")
                                .filter(|input| input.as_object().map(|o| !o.is_empty()).unwrap_or(false))
                                .map(|input| input.to_string())
                                .unwrap_or_default();
                            tool_blocks.retain(|(existing, _, _, _)| *existing != index);
                            tool_blocks.push((index, id, name, initial));
                        }
                    }
                }
                "content_block_delta" => {
                    let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if let Some(delta) = event.get("delta") {
                        match delta.get("type").and_then(Value::as_str).unwrap_or_default() {
                            "text_delta" => {
                                if let Some(piece) = delta.get("text").and_then(Value::as_str) {
                                    if !piece.is_empty() {
                                        text.push_str(piece);
                                        on_text(piece);
                                    }
                                }
                            }
                            "input_json_delta" => {
                                if let Some(fragment) =
                                    delta.get("partial_json").and_then(Value::as_str)
                                {
                                    if let Some(slot) =
                                        tool_blocks.iter_mut().find(|(slot, _, _, _)| *slot == index)
                                    {
                                        slot.3.push_str(fragment);
                                    }
                                }
                            }
                            // thinking / signature / citations deltas are not part of
                            // the DSH transcript.
                            _ => {}
                        }
                    }
                }
                "content_block_stop" => {}
                "message_delta" => {
                    if let Some(delta) = event.get("delta") {
                        if let Some(reason) = delta.get("stop_reason").and_then(Value::as_str) {
                            stop_reason = Some(reason.to_string());
                        }
                    }
                    if let Some(usage_value) = event.get("usage") {
                        usage.output_tokens = usage_value
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(usage.output_tokens);
                    }
                }
                "message_stop" => break,
                "error" => {
                    let message = event
                        .get("error")
                        .map(|error| error.to_string())
                        .unwrap_or_else(|| "unknown error".to_string());
                    return Err(LlmError::Api(message));
                }
                "ping" => {}
                _ => {}
            }
        }

        if !saw_message_start && text.is_empty() && tool_blocks.is_empty() {
            return Err(LlmError::Api(
                "stream ended without a message_start event".to_string(),
            ));
        }

        tool_blocks.sort_by_key(|(index, _, _, _)| *index);
        let tool_calls: Vec<ToolCall> = tool_blocks
            .into_iter()
            .filter(|(_, _, name, _)| !name.is_empty())
            .map(|(_, id, name, arguments)| ToolCall {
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
                "empty completion (stop_reason={stop_reason:?})"
            )));
        }
        if usage.output_tokens == 0 {
            usage.output_tokens = text.chars().count() as u64;
        }
        usage.total_tokens = usage.input_tokens + usage.output_tokens;
        Ok(Completion {
            text,
            tool_calls,
            usage,
        })
    }
}

/// Map our transcript to the Anthropic `(system, messages)` pair.
fn build_messages(messages: &[ChatMessage]) -> (Option<String>, Vec<Value>) {
    let mut system: Option<String> = None;
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "system" | "developer" => {
                if let Some(content) = message.content.as_deref().filter(|text| !text.is_empty()) {
                    let entry = system.get_or_insert_with(String::new);
                    if !entry.is_empty() {
                        entry.push('\n');
                    }
                    entry.push_str(content);
                }
            }
            "tool" => {
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": [{
                        "type": "text",
                        "text": message.content.clone().unwrap_or_default(),
                    }],
                });
                push_block(&mut out, "user", block);
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(content) = message.content.as_deref().filter(|text| !text.is_empty()) {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                for call in message.tool_calls.iter().flatten() {
                    let input: Value = serde_json::from_str(&call.arguments)
                        .unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                for block in blocks {
                    push_block(&mut out, "assistant", block);
                }
            }
            _ => {
                let text = message.content.clone().unwrap_or_default();
                if message.images.is_empty() {
                    push_block(&mut out, "user", json!({ "type": "text", "text": text }));
                } else {
                    if !text.is_empty() {
                        push_block(&mut out, "user", json!({ "type": "text", "text": text }));
                    }
                    for image in &message.images {
                        push_block(
                            &mut out,
                            "user",
                            json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": image.media_type,
                                    "data": image.data,
                                }
                            }),
                        );
                    }
                }
            }
        }
    }
    (system, out)
}

/// Append one content block, merging into the previous message when the role matches.
fn push_block(out: &mut Vec<Value>, role: &str, block: Value) {
    if let Some(last) = out.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
                content.push(block);
                return;
            }
        }
    }
    out.push(json!({ "role": role, "content": [block] }));
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use crate::llm::{ChatMessage, ImagePart};

    #[test]
    fn base64_image_blocks_map_to_anthropic() {
        let messages = vec![ChatMessage::user_with_images(
            "look",
            vec![ImagePart {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            }],
        )];
        let (_system, out) = build_messages(&messages);
        let blocks = out[0]["content"].as_array().expect("content array");
        assert!(blocks.iter().any(|block| block["type"] == "image"));
        assert!(blocks.iter().any(|block| block["type"] == "text"));
        let image = blocks
            .iter()
            .find(|block| block["type"] == "image")
            .expect("image block");
        assert_eq!(image["source"]["type"], "base64");
        assert_eq!(image["source"]["media_type"], "image/png");
        assert_eq!(image["source"]["data"], "AAAA");
    }
}
