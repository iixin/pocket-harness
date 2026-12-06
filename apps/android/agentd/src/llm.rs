use std::collections::BTreeMap;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::config::Config;
use crate::error::AgentError;

pub struct LlmDone {
    pub tool_calls: Vec<Value>,
    pub usage: Option<Value>,
}

type CallAcc = (String, String, String);

pub async fn stream_chat<F>(
    config: &Config,
    messages: &[Value],
    tools: &Value,
    on_delta: F,
) -> Result<LlmDone, String>
where
    F: FnMut(&str) + Send,
{
    if config.api_key.is_empty() {
        return Err("API Key 为空".into());
    }
    if config.protocol.eq_ignore_ascii_case("anthropic") {
        stream_anthropic(config, messages, tools, on_delta).await
    } else {
        stream_openai(config, messages, tools, on_delta).await
    }
}

async fn stream_openai<F>(
    config: &Config,
    messages: &[Value],
    tools: &Value,
    mut on_delta: F,
) -> Result<LlmDone, String>
where
    F: FnMut(&str) + Send,
{
    let body = json!({
        "model": config.model,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": messages,
        "tools": tools,
        "tool_choice": "auto",
        "temperature": 0.3,
    });
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let response = client
        .post(format!(
            "{}/chat/completions",
            config.base_url.trim_end_matches('/')
        ))
        .bearer_auth(&config.api_key)
        .json(&body)
        .send()
        .await
        .map_err(|error| AgentError::classify_transport(&error.to_string()).to_string())?;
    if !response.status().is_success() {
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let detail = response.text().await.unwrap_or_default();
        return Err(AgentError::classify_http(status.as_u16(), retry_after, &detail).to_string());
    }

    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut calls: BTreeMap<usize, CallAcc> = BTreeMap::new();
    let mut usage: Option<Value> = None;
    let mut finished = false;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|error| AgentError::classify_transport(&error.to_string()).to_string())?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(index) = buffer.find('\n') {
            let line: String = buffer.drain(..=index).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() || line.starts_with(':') {
                continue;
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                finished = true;
                break;
            }
            let Ok(value) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                return Err(AgentError::classify_http(400, None, &error.to_string()).to_string());
            }
            if let Some(value) = value.get("usage").filter(|usage| !usage.is_null()) {
                usage = Some(value.clone());
            }
            let Some(choice) = value.get("choices").and_then(|choices| choices.get(0)) else {
                continue;
            };
            if let Some(text) = choice["delta"]["content"].as_str() {
                if !text.is_empty() {
                    on_delta(text);
                }
            }
            if let Some(tool_calls) = choice["delta"]["tool_calls"].as_array() {
                for call in tool_calls {
                    let index = call["index"].as_u64().unwrap_or(0) as usize;
                    let entry = calls.entry(index).or_default();
                    if let Some(id) = call["id"].as_str() {
                        if !id.is_empty() {
                            entry.0 = id.to_string();
                        }
                    }
                    if let Some(name) = call["function"]["name"].as_str() {
                        if !name.is_empty() {
                            entry.1 = name.to_string();
                        }
                    }
                    if let Some(arguments) = call["function"]["arguments"].as_str() {
                        entry.2.push_str(arguments);
                    }
                }
            }
        }
        if finished {
            break;
        }
    }

    Ok(LlmDone {
        tool_calls: collect_calls(calls),
        usage,
    })
}

async fn stream_anthropic<F>(
    config: &Config,
    messages: &[Value],
    tools: &Value,
    mut on_delta: F,
) -> Result<LlmDone, String>
where
    F: FnMut(&str) + Send,
{
    let body = anthropic_body(config, messages, tools);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let response = client
        .post(format!(
            "{}/v1/messages",
            config.base_url.trim_end_matches('/')
        ))
        .header("x-api-key", &config.api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .send()
        .await
        .map_err(|error| AgentError::classify_transport(&error.to_string()).to_string())?;
    if !response.status().is_success() {
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        let detail = response.text().await.unwrap_or_default();
        return Err(AgentError::classify_http(status.as_u16(), retry_after, &detail).to_string());
    }

    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut calls: BTreeMap<usize, CallAcc> = BTreeMap::new();
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut finished = false;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|error| AgentError::classify_transport(&error.to_string()).to_string())?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(index) = buffer.find('\n') {
            let line: String = buffer.drain(..=index).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() || line.starts_with(':') || line.starts_with("event:") {
                continue;
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            match value["type"].as_str().unwrap_or("") {
                "message_start" => {
                    input_tokens = value["message"]["usage"]["input_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                }
                "content_block_start" => {
                    let block = &value["content_block"];
                    if block["type"].as_str() == Some("tool_use") {
                        let index = value["index"].as_u64().unwrap_or(0) as usize;
                        calls.insert(
                            index,
                            (
                                block["id"].as_str().unwrap_or("").to_string(),
                                block["name"].as_str().unwrap_or("").to_string(),
                                String::new(),
                            ),
                        );
                    }
                }
                "content_block_delta" => {
                    let index = value["index"].as_u64().unwrap_or(0) as usize;
                    let delta = &value["delta"];
                    match delta["type"].as_str().unwrap_or("") {
                        "text_delta" => {
                            if let Some(text) = delta["text"].as_str() {
                                if !text.is_empty() {
                                    on_delta(text);
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta["partial_json"].as_str() {
                                if let Some(entry) = calls.get_mut(&index) {
                                    entry.2.push_str(partial);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                "message_delta" => {
                    output_tokens = value["usage"]["output_tokens"]
                        .as_u64()
                        .unwrap_or(output_tokens);
                }
                "error" => {
                    return Err(value["error"].to_string());
                }
                "message_stop" => {
                    finished = true;
                    break;
                }
                _ => {}
            }
        }
        if finished {
            break;
        }
    }

    let usage = if input_tokens > 0 || output_tokens > 0 {
        Some(json!({
            "prompt_tokens": input_tokens,
            "completion_tokens": output_tokens,
            "total_tokens": input_tokens + output_tokens,
        }))
    } else {
        None
    };
    Ok(LlmDone {
        tool_calls: collect_calls(calls),
        usage,
    })
}

fn collect_calls(calls: BTreeMap<usize, CallAcc>) -> Vec<Value> {
    calls
        .into_values()
        .filter(|(_, name, _)| !name.is_empty())
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            let id = if id.is_empty() {
                format!("call_{index}")
            } else {
                id
            };
            let arguments = if arguments.is_empty() {
                "{}".to_string()
            } else {
                arguments
            };
            json!({
                "id": id,
                "type": "function",
                "function": { "name": name, "arguments": arguments }
            })
        })
        .collect()
}

/// Converts the internal OpenAI-style history into an Anthropic Messages body.
fn tool_result_block(tool_use_id: &str, content: &str) -> Value {
    if let Some(rest) = content.strip_prefix("SNAPSHOT_IMAGE:") {
        let mut lines = rest.lines();
        let path = lines.next().unwrap_or("").trim();
        let text = lines.collect::<Vec<_>>().join("\n");
        if let Ok(bytes) = std::fs::read(path) {
            use base64::engine::general_purpose::STANDARD;
            use base64::Engine as _;
            return json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": [
                    { "type": "text", "text": text },
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": STANDARD.encode(bytes)
                        }
                    }
                ]
            });
        }
    }
    json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": content,
    })
}

fn anthropic_body(config: &Config, messages: &[Value], tools: &Value) -> Value {
    let mut system = String::new();
    let mut out: Vec<Value> = Vec::new();
    let mut last_was_tool_result = false;

    for message in messages {
        match message["role"].as_str().unwrap_or("") {
            "system" => system.push_str(message["content"].as_str().unwrap_or("")),
            "user" => {
                out.push(json!({
                    "role": "user",
                    "content": anthropic_user_content(&message["content"]),
                }));
                last_was_tool_result = false;
            }
            "assistant" => {
                let mut blocks: Vec<Value> = Vec::new();
                if let Some(text) = message["content"].as_str() {
                    if !text.is_empty() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                if let Some(calls) = message["tool_calls"].as_array() {
                    for call in calls {
                        let arguments = serde_json::from_str::<Value>(
                            call["function"]["arguments"].as_str().unwrap_or("{}"),
                        )
                        .unwrap_or_else(|_| json!({}));
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call["id"].as_str().unwrap_or(""),
                            "name": call["function"]["name"].as_str().unwrap_or(""),
                            "input": arguments,
                        }));
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": " " }));
                }
                out.push(json!({ "role": "assistant", "content": blocks }));
                last_was_tool_result = false;
            }
            "tool" => {
                let block = tool_result_block(
                    message["tool_call_id"].as_str().unwrap_or(""),
                    message["content"].as_str().unwrap_or(""),
                );
                if last_was_tool_result {
                    if let Some(last) = out.last_mut() {
                        if let Some(blocks) = last["content"].as_array_mut() {
                            blocks.push(block);
                            continue;
                        }
                    }
                }
                out.push(json!({ "role": "user", "content": [block] }));
                last_was_tool_result = true;
            }
            _ => {}
        }
    }

    json!({
        "model": config.model,
        "max_tokens": 8192,
        "stream": true,
        "system": system,
        "messages": out,
        "tools": anthropic_tools(tools),
        "temperature": 0.3,
    })
}

fn anthropic_user_content(content: &Value) -> Value {
    if let Some(text) = content.as_str() {
        return Value::String(text.to_string());
    }
    let mut blocks: Vec<Value> = Vec::new();
    if let Some(parts) = content.as_array() {
        for part in parts {
            match part["type"].as_str().unwrap_or("") {
                "text" => {
                    if let Some(text) = part["text"].as_str() {
                        blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                "image_url" => {
                    let url = part["image_url"]["url"].as_str().unwrap_or("");
                    if let Some(rest) = url.strip_prefix("data:") {
                        let mut pieces = rest.splitn(2, ';');
                        let media_type = pieces.next().unwrap_or("image/png");
                        let data = pieces
                            .next()
                            .unwrap_or("")
                            .trim_start_matches("base64,");
                        blocks.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data,
                            }
                        }));
                    } else if !url.is_empty() {
                        blocks.push(json!({
                            "type": "image",
                            "source": { "type": "url", "url": url }
                        }));
                    }
                }
                _ => {}
            }
        }
    }
    if blocks.is_empty() {
        Value::String(String::new())
    } else {
        Value::Array(blocks)
    }
}

fn anthropic_tools(tools: &Value) -> Value {
    let mut out: Vec<Value> = Vec::new();
    if let Some(list) = tools.as_array() {
        for tool in list {
            let function = &tool["function"];
            out.push(json!({
                "name": function["name"],
                "description": function["description"],
                "input_schema": function["parameters"],
            }));
        }
    }
    Value::Array(out)
}
