//! Parsing test for the OpenAI-compatible client (DashScope shape) against a
//! local stub server: no network, no key. Proves that streamed `tool_calls`
//! deltas are assembled and that text deltas reach the caller.
//!
//! The stub speaks just enough HTTP/1.1 for one POST and writes a canned SSE
//! body — the same frames `qwen-plus`/`deepseek-chat` emit.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use dsh_kernel::{
    CancelToken, CompletionRequest, Llm, LlmError, MockLlm, OpenAiCompatConfig, OpenAiCompatLlm,
    ToolSpec, DASHSCOPE_DEFAULT_MODEL, DEEPSEEK_BASE_URL, DEEPSEEK_DEFAULT_MODEL,
};
use serde_json::{json, Value};

/// A DashScope-shaped client pointed at the local stub.
fn stub_client(base: String, api_key: &str) -> OpenAiCompatLlm {
    OpenAiCompatLlm::new(
        api_key.to_string(),
        OpenAiCompatConfig::dashscope(Some(DASHSCOPE_DEFAULT_MODEL.to_string()))
            .with_base_url(base),
    )
}

/// Serve exactly one canned SSE response, then stop.
fn stub_server(sse: String) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // Read the request head and body (single small request).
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
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            sse.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(sse.as_bytes()).unwrap();
        stream.flush().unwrap();
        request
    });
    (base, handle)
}

fn sse(events: &[Value]) -> String {
    let mut body = String::new();
    for event in events {
        body.push_str(&format!("data: {}\n\n", event));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

#[test]
fn dashscope_streams_text_deltas() {
    let body = sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"你好"}}]}),
        json!({"choices":[{"index":0,"delta":{"content":"，OK"}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":3,"total_tokens":12}}),
    ]);
    let (base, handle) = stub_server(body);
    let llm = stub_client(base, "test-key");
    let mut deltas = Vec::new();
    let completion = llm
        .complete(
            &CompletionRequest {
                messages: vec![dsh_kernel::ChatMessage::user("hi")],
                tools: Vec::new(),
            },
            &mut |delta: &str| deltas.push(delta.to_string()),
            &CancelToken::new(),
        )
        .expect("completion");
    assert_eq!(deltas, vec!["你好".to_string(), "，OK".to_string()]);
    assert_eq!(completion.text, "你好，OK");
    assert!(completion.tool_calls.is_empty());
    assert_eq!(completion.usage.provider, "dashscope");
    assert_eq!(completion.usage.model, "qwen-plus");
    assert_eq!(completion.usage.input_tokens, 9);
    assert_eq!(completion.usage.total_tokens, 12);

    let request = handle.join().unwrap();
    assert!(request.starts_with("POST /chat/completions"), "{request}");
    assert!(request.to_ascii_lowercase().contains("authorization: bearer test-key"));
    // DashScope does not get `stream_options` (DeepSeek does).
    assert!(!request.contains("stream_options"), "{request}");
    let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!(body["model"], "qwen-plus");
    assert_eq!(body["stream"], true);
}

#[test]
fn dashscope_assembles_fragmented_tool_calls() {
    let body = sse(&[
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[
            {"index":0,"id":"call_abc","type":"function","function":{"name":"shell","arguments":""}}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"{\"comm"}}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"and\":\"echo qwen-ok\"}"}}
        ]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
    ]);
    let (base, handle) = stub_server(body);
    let llm = stub_client(base, "test-key");
    let completion = llm
        .complete(
            &CompletionRequest {
                messages: vec![dsh_kernel::ChatMessage::user("run shell")],
                tools: vec![ToolSpec {
                    name: "shell".into(),
                    description: "run".into(),
                    parameters: json!({"type":"object"}),
                }],
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .expect("completion");
    assert_eq!(completion.tool_calls.len(), 1);
    let call = &completion.tool_calls[0];
    assert_eq!(call.id, "call_abc");
    assert_eq!(call.name, "shell");
    let arguments: Value = serde_json::from_str(&call.arguments).expect("arguments JSON");
    assert_eq!(arguments["command"], "echo qwen-ok");
    assert!(completion.text.is_empty());

    let request = handle.join().unwrap();
    assert!(request.contains("\"tools\""), "tools must be sent: {request}");
    assert!(request.contains("\"tool_choice\":\"auto\""));
}

#[test]
fn dashscope_reports_http_errors_without_leaking_the_key() {
    // A stub that answers 401 with an OpenAI-style error body.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
        let body = r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#;
        let head = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
    });
    let llm = stub_client(base, "secret-key-value");
    let error = llm
        .complete(
            &CompletionRequest {
                messages: vec![dsh_kernel::ChatMessage::user("hi")],
                tools: Vec::new(),
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .expect_err("401 must fail");
    let message = format!("{error}");
    assert!(message.contains("401"), "{message}");
    assert!(message.contains("Incorrect API key"), "{message}");
    assert!(
        !message.contains("secret-key"),
        "the API key must never appear in an error: {message}"
    );
    handle.join().unwrap();
}

#[test]
fn missing_key_is_reported_by_name() {
    // Read-only check of the error variant; env mutation would race with other tests.
    let error = LlmError::MissingApiKey("DASHSCOPE_API_KEY".into());
    assert_eq!(error.to_string(), "DASHSCOPE_API_KEY is not set");
    assert!(matches!(error, LlmError::MissingApiKey(_)));
    // The mock still works with no key at all.
    let mock = MockLlm::echo();
    let completion = mock
        .complete(
            &CompletionRequest {
                messages: vec![dsh_kernel::ChatMessage::user("hi")],
                tools: Vec::new(),
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(completion.usage.provider, "host-c-local");
}

#[test]
fn deepseek_preset_defaults_to_flash() {
    let config = OpenAiCompatConfig::deepseek(None);
    assert_eq!(config.provider, "deepseek");
    assert_eq!(config.base_url, DEEPSEEK_BASE_URL);
    assert_eq!(config.model, DEEPSEEK_DEFAULT_MODEL);
    assert_eq!(DEEPSEEK_DEFAULT_MODEL, "deepseek-flash");
    assert_eq!(config.base_url, "https://api.deepseek.com");
    assert!(config.include_usage_in_stream, "DeepSeek reports stream usage");

    let custom = OpenAiCompatConfig::deepseek(Some("deepseek-chat".into()));
    assert_eq!(custom.model, "deepseek-chat");

    // DashScope keeps its own base + model and does not send stream_options.
    let dashscope = OpenAiCompatConfig::dashscope(None);
    assert_eq!(dashscope.model, DASHSCOPE_DEFAULT_MODEL);
    assert_eq!(
        dashscope.base_url,
        "https://dashscope.aliyuncs.com/compatible-mode/v1"
    );
    assert!(!dashscope.include_usage_in_stream);
}

#[test]
fn transport_failure_is_retried() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let body = sse(&[json!({"choices":[{"index":0,"delta":{"content":"ok"}}]})]);
    let handle = thread::spawn(move || {
        // First connection: read the request, then close without a response.
        let (mut first, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 4096];
        let _ = first.read(&mut buffer);
        drop(first);
        // Second connection (the retry): serve a valid SSE response.
        let (mut second, _) = listener.accept().unwrap();
        let mut buffer = [0u8; 8192];
        let _ = second.read(&mut buffer);
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        second.write_all(head.as_bytes()).unwrap();
        second.flush().unwrap();
    });
    let llm = stub_client(base, "test-key");
    let completion = llm
        .complete(
            &CompletionRequest {
                messages: vec![dsh_kernel::ChatMessage::user("hi")],
                tools: Vec::new(),
            },
            &mut |_| {},
            &CancelToken::new(),
        )
        .expect("the transport retry should recover");
    assert_eq!(completion.text, "ok");
    handle.join().unwrap();
}
