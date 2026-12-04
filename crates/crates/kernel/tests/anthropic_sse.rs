//! Anthropic Messages-API client tests against a local stub server.
//!
//! Covers the wire contract we verified against the live DeepSeek Anthropic
//! gateway: auth headers, `anthropic-version`, `messages` with `tool_use` /
//! `tool_result` blocks, `tools[].input_schema`, and SSE streaming
//! (`text_delta` → chunks, `input_json_delta` → tool arguments, `thinking_delta`
//! ignored). No network, no key.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use dsh_kernel::{
    AnthropicConfig, AnthropicLlm, CancelToken, ChatMessage, CompletionRequest, Llm, ToolCall,
    ToolSpec, ANTHROPIC_DEFAULT_BASE_URL, ANTHROPIC_DEFAULT_MODEL, ANTHROPIC_VERSION,
};
use serde_json::{json, Value};

fn stub_server(sse: String, status: u16) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..read]);
            if let Some(position) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..position]).to_string();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse().unwrap_or(0))
                    })
                    .unwrap_or(0);
                if raw.len() >= position + 4 + length {
                    break;
                }
            }
        }
        let request = String::from_utf8_lossy(&raw).to_string();
        let reason = if status == 200 { "OK" } else { "Not Found" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            sse.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(sse.as_bytes()).unwrap();
        stream.flush().unwrap();
        request
    });
    (base, handle)
}

fn sse(events: &[( &str, Value)]) -> String {
    let mut body = String::new();
    for (name, data) in events {
        body.push_str(&format!("event: {name}\ndata: {data}\n\n"));
    }
    body
}

fn client(base: String, api_key: &str) -> AnthropicLlm {
    AnthropicLlm::new(
        api_key.to_string(),
        AnthropicConfig::deepseek(None).with_base_url(base),
    )
}

fn request_body(request: &str) -> Value {
    serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).expect("request JSON")
}

fn shell_tool() -> ToolSpec {
    ToolSpec {
        name: "shell".into(),
        description: "Run a shell command".into(),
        parameters: json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        }),
    }
}

#[test]
fn anthropic_defaults_point_at_deepseek_flash() {
    let config = AnthropicConfig::deepseek(None);
    assert_eq!(config.provider, "deepseek");
    assert_eq!(config.base_url, ANTHROPIC_DEFAULT_BASE_URL);
    assert_eq!(ANTHROPIC_DEFAULT_BASE_URL, "https://api.deepseek.com/anthropic");
    assert_eq!(config.model, ANTHROPIC_DEFAULT_MODEL);
    assert_eq!(ANTHROPIC_DEFAULT_MODEL, "deepseek-flash");
    assert_eq!(config.anthropic_version, ANTHROPIC_VERSION);
    assert_eq!(ANTHROPIC_VERSION, "2023-06-01");
    assert_eq!(config.max_tokens, 4096);
}

#[test]
fn streams_text_deltas_and_ignores_thinking_blocks() {
    let body = sse(&[
        ("message_start", json!({
            "type": "message_start",
            "message": {
                "id": "msg_1", "type": "message", "role": "assistant", "model": "deepseek-flash",
                "content": [], "stop_reason": null,
                "usage": { "input_tokens": 34, "cache_read_input_tokens": 8, "output_tokens": 1 }
            }
        })),
        ("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"The user wants OK."}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}})),
        ("content_block_stop", json!({"type":"content_block_stop","index":0})),
        ("content_block_start", json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"O"}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"K"}})),
        ("content_block_stop", json!({"type":"content_block_stop","index":1})),
        ("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":9}})),
        ("message_stop", json!({"type":"message_stop"})),
    ]);
    let (base, handle) = stub_server(body, 200);
    let llm = client(base, "test-key");
    let mut deltas = Vec::new();
    let completion = llm
        .complete(
            &CompletionRequest {
                messages: vec![ChatMessage::user("reply with exactly OK")],
                tools: Vec::new(),
            },
            &mut |piece: &str| deltas.push(piece.to_string()),
            &CancelToken::new(),
        )
        .expect("completion");

    assert_eq!(deltas, vec!["O".to_string(), "K".to_string()]);
    assert_eq!(completion.text, "OK");
    assert!(completion.tool_calls.is_empty());
    assert_eq!(completion.usage.model, "deepseek-flash");
    assert_eq!(completion.usage.input_tokens, 34);
    assert_eq!(completion.usage.output_tokens, 9);
    assert_eq!(completion.usage.cache_read_tokens, 8);
    assert_eq!(completion.usage.total_tokens, 43);

    let request = handle.join().unwrap();
    let lower = request.to_ascii_lowercase();
    assert!(request.starts_with("POST /v1/messages"), "{request}");
    assert!(lower.contains("anthropic-version: 2023-06-01"), "{request}");
    assert!(lower.contains("x-api-key: test-key"), "{request}");
    assert!(lower.contains("authorization: bearer test-key"), "{request}");
    let body = request_body(&request);
    assert_eq!(body["model"], "deepseek-flash");
    assert_eq!(body["max_tokens"], 4096);
    assert_eq!(body["stream"], true);
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
}

#[test]
fn assembles_tool_use_from_input_json_deltas() {
    let body = sse(&[
        ("message_start", json!({
            "type": "message_start",
            "message": { "id": "msg_2", "model": "deepseek-flash", "content": [],
                         "usage": { "input_tokens": 120, "output_tokens": 1 } }
        })),
        ("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01","name":"shell","input":{}}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"comm"}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"and\": \"echo anthropic-ok\"}"}})),
        ("content_block_stop", json!({"type":"content_block_stop","index":0})),
        ("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":27}})),
        ("message_stop", json!({"type":"message_stop"})),
    ]);
    let (base, handle) = stub_server(body, 200);
    let llm = client(base, "test-key");
    let completion = llm
        .complete(
            &CompletionRequest {
                messages: vec![ChatMessage::user("用 shell 执行 echo anthropic-ok 并复述输出")],
                tools: vec![shell_tool()],
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .expect("completion");

    assert!(completion.text.is_empty());
    assert_eq!(completion.tool_calls.len(), 1);
    let call = &completion.tool_calls[0];
    assert_eq!(call.id, "toolu_01");
    assert_eq!(call.name, "shell");
    let arguments: Value = serde_json::from_str(&call.arguments).expect("arguments JSON");
    assert_eq!(arguments["command"], "echo anthropic-ok");
    assert_eq!(completion.usage.output_tokens, 27);

    let request = handle.join().unwrap();
    let body = request_body(&request);
    assert_eq!(body["tools"][0]["name"], "shell");
    assert_eq!(body["tools"][0]["input_schema"]["required"][0], "command");
    assert!(body.get("tool_choice").is_none(), "Anthropic has no tool_choice here");
}

#[test]
fn maps_the_transcript_to_anthropic_blocks() {
    let body = sse(&[
        ("message_start", json!({
            "type": "message_start",
            "message": { "id": "msg_3", "model": "deepseek-flash", "content": [],
                         "usage": { "input_tokens": 10, "output_tokens": 1 } }
        })),
        ("content_block_start", json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})),
        ("content_block_delta", json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}})),
        ("content_block_stop", json!({"type":"content_block_stop","index":0})),
        ("message_delta", json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}})),
        ("message_stop", json!({"type":"message_stop"})),
    ]);
    let (base, handle) = stub_server(body, 200);
    let llm = client(base, "test-key");
    let messages = vec![
        ChatMessage::user("用 shell 执行 echo anthropic-ok 并复述输出"),
        ChatMessage::assistant(
            "",
            Some(vec![ToolCall {
                id: "toolu_7".into(),
                name: "shell".into(),
                arguments: r#"{"command":"echo anthropic-ok"}"#.into(),
            }]),
        ),
        ChatMessage::tool("toolu_7", "anthropic-ok\n"),
    ];
    llm.complete(
        &CompletionRequest {
            messages,
            tools: vec![shell_tool()],
        },
        &mut |_| {},
        &CancelToken::new(),
    )
    .expect("completion");

    let request = handle.join().unwrap();
    let body = request_body(&request);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3, "user, assistant, user(tool_result): {messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][0]["type"], "tool_use");
    assert_eq!(messages[1]["content"][0]["id"], "toolu_7");
    assert_eq!(messages[1]["content"][0]["input"]["command"], "echo anthropic-ok");
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "toolu_7");
    assert_eq!(
        messages[2]["content"][0]["content"][0]["text"],
        "anthropic-ok\n"
    );
}

#[test]
fn surfaces_the_provider_body_on_not_found_and_never_leaks_the_key() {
    let body = json!({
        "error": {
            "message": "Not Found (request_id: 327bcfc4)",
            "type": "not_found_error",
            "code": "invalid_request_error"
        }
    })
    .to_string();
    let (base, handle) = stub_server(body, 404);
    let llm = client(base, "secret-key-value");
    let error = llm
        .complete(
            &CompletionRequest {
                messages: vec![ChatMessage::user("hi")],
                tools: Vec::new(),
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .expect_err("404 must fail");
    let message = format!("{error}");
    assert!(message.contains("404"), "{message}");
    assert!(message.contains("Not Found (request_id: 327bcfc4)"), "{message}");
    assert!(
        !message.contains("secret-key"),
        "the API key must never appear in an error: {message}"
    );
    handle.join().unwrap();
}
