//! Wire-protocol tests: token exchange, cookie auth, unary envelope, mux follow.
//!
//! Everything runs against a real `HostServer` on `127.0.0.1:0` with the mock
//! model, over raw TCP — no test-only shortcuts.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dsh_host::crypto::base64_encode;
use dsh_host::{
    HostContext, HostServer, HostServerOptions, HostState, ModuleRegistry, PairCodeStore, Store,
    AUTH_REQUIRED_BODY,
};
use dsh_kernel::{Kernel, KernelConfig, Llm, MockLlm, MockStep, RestoreRecord};
use serde_json::{json, Value};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dsh-host-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn start_host(tag: &str) -> HostServer {
    start_host_with(tag, Arc::new(ModuleRegistry::unavailable()))
}

/// Start one host with an explicit module registry (the tests never depend on
/// the machine's official install).
fn start_host_with(tag: &str, modules: Arc<ModuleRegistry>) -> HostServer {
    let dir = temp_dir(tag);
    let llm: Arc<dyn Llm> = Arc::new(MockLlm::echo());
    let kernel = Kernel::new(llm, KernelConfig::new(&dir)).expect("kernel");
    let context = Arc::new(HostContext::new(Arc::new(kernel), modules));
    HostServer::start(HostServerOptions {
        bind: "127.0.0.1:0".into(),
        pair_code: Arc::new(PairCodeStore::fixed(Some("test-token"))),
        context,
    })
    .expect("host")
}

/// Start one host with an explicit model (slow mocks need explicit pacing).
fn start_host_with_llm(tag: &str, llm: Arc<dyn Llm>) -> HostServer {
    let dir = temp_dir(tag);
    let kernel = Kernel::new(llm, KernelConfig::new(&dir)).expect("kernel");
    let context = Arc::new(HostContext::new(
        Arc::new(kernel),
        Arc::new(ModuleRegistry::unavailable()),
    ));
    HostServer::start(HostServerOptions {
        bind: "127.0.0.1:0".into(),
        pair_code: Arc::new(PairCodeStore::fixed(Some("test-token"))),
        context,
    })
    .expect("host")
}

/// Start one host on an existing state directory: this is the restart path
/// (`main` does the same: open store → restore kernel sessions → restore state).
fn start_persistent_host(state_dir: &Path, workspace: &Path) -> HostServer {
    let store = Arc::new(Store::open(state_dir).expect("state store"));
    let mut config = KernelConfig::new(workspace);
    config.shell_timeout = Duration::from_secs(5);
    let llm: Arc<dyn Llm> = Arc::new(MockLlm::echo());
    let journal = Some(Arc::clone(&store) as Arc<dyn dsh_kernel::Journal>);
    let kernel = Arc::new(Kernel::with_journal(llm, config, journal).expect("kernel"));

    let registry = store.load_registry();
    let settings = store.load_settings();
    let mut metas = Vec::new();
    for persisted in store.load_sessions() {
        metas.push(persisted.meta.clone());
        let cwd = PathBuf::from(&persisted.meta.cwd);
        let cwd = if cwd.as_os_str().is_empty() {
            workspace.to_path_buf()
        } else {
            cwd
        };
        kernel.restore(RestoreRecord {
            session_id: persisted.meta.session_id,
            cwd,
            agent_preset: persisted.meta.agent_preset,
            workspace_id: persisted.meta.workspace_id,
            title: persisted.meta.title,
            created_at: persisted.meta.created_at,
            updated_at: persisted.meta.updated_at,
            last_prompt_at: persisted.meta.last_prompt_at,
            blank: persisted.meta.blank,
            events: persisted.events,
        });
    }
    let state = HostState::restore(dsh_host::home_dir(), store, registry, settings, metas);
    let context = Arc::new(HostContext::with_state(
        kernel,
        Arc::new(ModuleRegistry::unavailable()),
        state,
    ));
    context.start_watchers();
    HostServer::start(HostServerOptions {
        bind: "127.0.0.1:0".into(),
        pair_code: Arc::new(PairCodeStore::fixed(Some("test-token"))),
        context,
    })
    .expect("host")
}

/// Poll `session/events` until the last event is a `turn/end`.
fn wait_for_turn_end(addr: std::net::SocketAddr, cookie: &str, session_id: &str) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let response = post_api(
            addr,
            "session/events",
            json!({ "request": { "address": { "kind": "session", "sessionId": session_id } } }),
            Some(cookie),
            "application/json",
        );
        let page = response.json()["result"]["value"].clone();
        let records = page["records"].as_array().cloned().unwrap_or_default();
        let settled = records
            .iter()
            .rev()
            .find_map(|record| record["event"]["type"].as_str())
            .map(|kind| kind == "turn/end")
            .unwrap_or(false);
        if settled {
            return records
                .iter()
                .map(|record| record["event"].clone())
                .collect();
        }
        assert!(Instant::now() < deadline, "turn never settled: {page}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn prompt_and_wait(
    addr: std::net::SocketAddr,
    cookie: &str,
    session_id: &str,
    text: &str,
) -> Vec<Value> {
    let prompted = post_api(
        addr,
        "session/prompt",
        json!({ "request": {
            "sessionId": session_id,
            "content": [{ "type": "text", "text": text }],
        } }),
        Some(cookie),
        "application/json",
    );
    assert_eq!(
        prompted.json()["result"]["value"]["accepted"], true,
        "session/prompt failed: {}",
        prompted.json()["result"]["error"]
    );
    wait_for_turn_end(addr, cookie, session_id)
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("json body")
    }
}

fn http(addr: std::net::SocketAddr, request: &str) -> HttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("header terminator");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers = head
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    HttpResponse {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn get(addr: std::net::SocketAddr, path: &str, cookie: Option<&str>) -> HttpResponse {
    let host = format!("127.0.0.1:{}", addr.port());
    let mut request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n");
    if let Some(cookie) = cookie {
        request.push_str(&format!("cookie: {cookie}\r\n"));
    }
    request.push_str("\r\n");
    http(addr, &request)
}

fn post_api(
    addr: std::net::SocketAddr,
    method: &str,
    args: Value,
    cookie: Option<&str>,
    content_type: &str,
) -> HttpResponse {
    let host = format!("127.0.0.1:{}", addr.port());
    let body = json!({
        "type": "client-request",
        "rpcId": "rpc-test-1",
        "method": method,
        "payload": { "args": args },
    })
    .to_string();
    let mut request = format!(
        "POST /api/{method} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n",
        body.len()
    );
    if let Some(cookie) = cookie {
        request.push_str(&format!("cookie: {cookie}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(&body);
    http(addr, &request)
}

fn authenticate(server: &HostServer) -> String {
    let addr = server.addr;
    let response = get(addr, &format!("/?token={}", server.token()), None);
    assert_eq!(response.status, 303, "token exchange must redirect");
    response
        .header("set-cookie")
        .expect("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[test]
fn token_exchange_issues_a_cookie_and_auth_is_required() {
    let server = start_host("token");
    let addr = server.addr;

    let wrong = get(addr, "/?token=nope", None);
    assert_eq!(wrong.status, 401);
    assert!(wrong.text().contains("dsh web authentication required"));
    assert_eq!(wrong.header("set-cookie"), None);

    let exchange = get(addr, "/?token=test-token", None);
    assert_eq!(exchange.status, 303);
    assert_eq!(exchange.header("location"), Some("./"));
    assert_eq!(exchange.header("cache-control"), Some("no-store"));
    let cookie_header = exchange.header("set-cookie").expect("set-cookie");
    assert!(cookie_header.starts_with("dsh-auth-"), "{cookie_header}");
    assert!(cookie_header.contains("HttpOnly"));
    assert!(cookie_header.contains("SameSite=Strict"));
    assert!(cookie_header.contains("Max-Age=86400"));
    let cookie = cookie_header.split(';').next().unwrap().to_string();

    let anonymous = get(addr, "/", None);
    assert_eq!(anonymous.status, 401);
    assert_eq!(anonymous.text(), AUTH_REQUIRED_BODY);

    let authed = get(addr, "/", Some(&cookie));
    assert_eq!(authed.status, 200);
    assert!(authed.text().contains("dsh-rust host"));

    // Tampering with the signature must fail closed.
    let tampered = cookie.replace("v1.", "v1.x");
    assert_eq!(get(addr, "/", Some(&tampered)).status, 401);
}

#[test]
fn pair_reset_rotates_the_single_code_and_revokes_old_cookies() {
    let server = start_host("pair-reset");
    let addr = server.addr;
    let old = server.token();
    let exchange = get(addr, &format!("/?token={old}"), None);
    assert_eq!(exchange.status, 303);
    let cookie = exchange
        .header("set-cookie")
        .expect("set-cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert_eq!(get(addr, "/", Some(&cookie)).status, 200);

    let request = format!(
        "POST /__host/pair/reset HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nconnection: close\r\ncontent-length: 0\r\nauthorization: Bearer {old}\r\n\r\n",
        addr.port()
    );
    let response = http(addr, &request);
    assert_eq!(response.status, 200, "reset must be accepted with the live code");
    assert!(!response.text().contains(&old), "the response must not echo the code");
    assert!(response.text().contains("\"revoked\":true"), "reset must report revocation");

    let new = server.token();
    assert_ne!(new, old, "reset must rotate the code");
    assert_eq!(
        get(addr, &format!("/?token={old}"), None).status,
        401,
        "the old code must be dead"
    );
    assert_eq!(
        get(addr, &format!("/?token={new}"), None).status,
        303,
        "the new code must work"
    );
    assert_eq!(
        get(addr, "/", Some(&cookie)).status,
        401,
        "cookies issued before the reset must be dead"
    );

    // A reset without the code is rejected.
    let anonymous = format!(
        "POST /__host/pair/reset HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
        addr.port()
    );
    assert_eq!(http(addr, &anonymous).status, 401);
}

#[test]
fn api_requires_a_cookie_content_type_and_matching_method() {
    let server = start_host("api-auth");
    let addr = server.addr;

    let unauthenticated = post_api(addr, "session/create", json!({}), None, "application/json");
    assert_eq!(unauthenticated.status, 401);

    let cookie = authenticate(&server);
    let wrong_type = post_api(
        addr,
        "session/create",
        json!({}),
        Some(&cookie),
        "text/plain",
    );
    assert_eq!(wrong_type.status, 415);

    // Envelope method must equal the path method.
    let host = format!("127.0.0.1:{}", addr.port());
    let body = json!({
        "type": "client-request",
        "rpcId": 7,
        "method": "session/list",
        "payload": { "args": {} },
    })
    .to_string();
    let request = format!(
        "POST /api/session/create HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\ncookie: {cookie}\r\n\r\n{body}",
        body.len()
    );
    let mismatched = http(addr, &request);
    assert_eq!(mismatched.status, 200);
    let envelope = mismatched.json();
    assert_eq!(envelope["type"], "server-response");
    assert_eq!(envelope["rpcId"], 7);
    assert_eq!(envelope["result"]["ok"], false);
    assert_eq!(envelope["result"]["error"]["code"], "gateway/bad-request");

    let unknown = post_api(addr, "session/history", json!({}), Some(&cookie), "application/json");
    let envelope = unknown.json();
    assert_eq!(envelope["result"]["ok"], false);
    assert_eq!(
        envelope["result"]["error"]["code"],
        "gateway/method-unavailable"
    );

    let both = post_api(
        addr,
        "session/create",
        json!({ "request": { "cwd": ".", "workspaceId": "w1" } }),
        Some(&cookie),
        "application/json",
    );
    let envelope = both.json();
    assert_eq!(
        envelope["result"]["error"]["code"], "gateway/bad-request",
        "cwd + workspaceId must be rejected like the live Host"
    );
}

#[test]
fn create_prompt_and_events_round_trip_over_the_envelope() {
    let server = start_host("roundtrip");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let created = post_api(
        addr,
        "session/create",
        json!({ "request": {} }),
        Some(&cookie),
        "application/json",
    );
    let envelope = created.json();
    assert_eq!(envelope["type"], "server-response");
    assert_eq!(envelope["rpcId"], "rpc-test-1");
    assert_eq!(envelope["result"]["ok"], true);
    let session_id = envelope["result"]["value"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    assert!(session_id.starts_with("session-"));
    assert_eq!(envelope["result"]["value"]["agentPreset"], "standard");

    // Create again with the same id is idempotent.
    let again = post_api(
        addr,
        "session/create",
        json!({ "request": { "sessionId": session_id } }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(again.json()["result"]["value"]["sessionId"], session_id);

    let prompted = post_api(
        addr,
        "session/prompt",
        json!({ "request": {
            "requestId": "req-from-test",
            "sessionId": session_id,
            "mode": "queue",
            "content": [{ "type": "text", "text": "hello wire" }],
            "clientTimeZone": "Asia/Shanghai",
        } }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(prompted.json()["result"]["value"]["accepted"], true);

    // Poll session/events until the turn settles.
    let deadline = Instant::now() + Duration::from_secs(10);
    let page = loop {
        let response = post_api(
            addr,
            "session/events",
            json!({ "request": { "address": { "kind": "session", "sessionId": session_id } } }),
            Some(&cookie),
            "application/json",
        );
        let page = response.json()["result"]["value"].clone();
        let records = page["records"].as_array().cloned().unwrap_or_default();
        let settled = records
            .iter()
            .rev()
            .find_map(|record| record["event"]["type"].as_str())
            .map(|kind| kind == "turn/end")
            .unwrap_or(false);
        if settled {
            break page;
        }
        assert!(Instant::now() < deadline, "turn never settled: {page}");
        std::thread::sleep(Duration::from_millis(20));
    };

    let events: Vec<Value> = page["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| {
            assert_eq!(record["type"], "event");
            record["event"].clone()
        })
        .collect();
    let types: Vec<&str> = events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert!(types.starts_with(&["permission/preset", "sandbox/mode", "approval/policy"]));
    let turn_start = types.iter().position(|kind| *kind == "turn/start").unwrap();
    let user = types.iter().position(|kind| *kind == "user/message").unwrap();
    let assistant = types
        .iter()
        .position(|kind| *kind == "assistant/message")
        .unwrap();
    let end = types.iter().position(|kind| *kind == "turn/end").unwrap();
    assert!(turn_start < user && user < assistant && assistant < end);
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], index as u64, "seq must be real and contiguous");
        assert!(event["time"].as_i64().unwrap() > 0);
    }
    assert_eq!(events[user]["data"]["content"][0]["text"], "hello wire");
    assert_eq!(
        events[user]["data"]["source"]["clientTimeZone"],
        "Asia/Shanghai"
    );
    assert_eq!(
        events[assistant]["data"]["message"]["content"][0]["text"],
        "【本地回显】hello wire"
    );
    assert_eq!(events[end]["data"]["reason"]["kind"], "completed");

    // session/list sees the session.
    let list = post_api(addr, "session/list", json!({ "_request": {} }), Some(&cookie), "application/json");
    let items = list.json()["result"]["value"]["items"].as_array().unwrap().clone();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["sessionId"], session_id);
    assert_eq!(items[0]["blank"], false);

    // Unknown session id → session/not-found.
    let missing = post_api(
        addr,
        "session/prompt",
        json!({ "request": { "sessionId": "session-nope", "content": [] } }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(
        missing.json()["result"]["error"]["code"],
        "session/not-found"
    );
}

// ---------------------------------------------------------------------------
// WebSocket mux
// ---------------------------------------------------------------------------

struct WsTest {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl WsTest {
    fn connect(addr: std::net::SocketAddr, cookie: Option<&str>) -> Result<Self, String> {
        let mut stream = TcpStream::connect(addr).map_err(|cause| cause.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|cause| cause.to_string())?;
        let key = base64_encode(&[7u8; 16]);
        let mut request = format!(
            "GET /api/remote.mux HTTP/1.1\r\nhost: 127.0.0.1:{}\r\nupgrade: websocket\r\nconnection: Upgrade\r\nsec-websocket-key: {key}\r\nsec-websocket-version: 13\r\n",
            addr.port()
        );
        if let Some(cookie) = cookie {
            request.push_str(&format!("cookie: {cookie}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        stream.flush().unwrap();
        let mut raw = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(position) = raw
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                let head = String::from_utf8_lossy(&raw[..position]).to_string();
                let status: u16 = head
                    .split_whitespace()
                    .nth(1)
                    .and_then(|code| code.parse().ok())
                    .unwrap_or(0);
                if status != 101 {
                    return Err(format!("upgrade failed: {status} {head}"));
                }
                let leftover = raw[position + 4..].to_vec();
                return Ok(Self {
                    stream,
                    buffer: leftover,
                });
            }
            let read = stream.read(&mut chunk).map_err(|cause| cause.to_string())?;
            if read == 0 {
                return Err("closed during handshake".into());
            }
            raw.extend_from_slice(&chunk[..read]);
        }
    }

    fn send_json(&mut self, value: &Value) {
        let text = value.to_string();
        let payload = text.as_bytes();
        let mask = [1u8, 2, 3, 4];
        let mut frame = vec![0x81u8];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[index % 4]);
        }
        self.stream.write_all(&frame).unwrap();
        self.stream.flush().unwrap();
    }

    fn read_frame(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, String> {
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|cause| cause.to_string())?;
        loop {
            if self.buffer.len() >= 2 {
                let b0 = self.buffer[0];
                let b1 = self.buffer[1];
                let opcode = b0 & 0x0f;
                let mut length = (b1 & 0x7f) as usize;
                let mut offset = 2usize;
                if length == 126 {
                    if self.buffer.len() >= 4 {
                        length = u16::from_be_bytes([self.buffer[2], self.buffer[3]]) as usize;
                        offset = 4;
                    } else {
                        length = usize::MAX;
                    }
                } else if length == 127 {
                    if self.buffer.len() >= 10 {
                        let mut raw = [0u8; 8];
                        raw.copy_from_slice(&self.buffer[2..10]);
                        length = u64::from_be_bytes(raw) as usize;
                        offset = 10;
                    } else {
                        length = usize::MAX;
                    }
                }
                if length != usize::MAX && self.buffer.len() >= offset + length {
                    let payload = self.buffer[offset..offset + length].to_vec();
                    self.buffer.drain(..offset + length);
                    match opcode {
                        0x8 => return Ok(None),
                        0x1 => return Ok(Some(payload)),
                        _ => continue,
                    }
                }
            }
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => return Ok(None),
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err("timeout".into())
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    fn read_json(&mut self, timeout: Duration) -> Result<Value, String> {
        let payload = self
            .read_frame(timeout)?
            .ok_or_else(|| "stream ended".to_string())?;
        serde_json::from_slice(&payload).map_err(|cause| cause.to_string())
    }
}

#[test]
fn mux_rejects_unauthenticated_upgrades() {
    let server = start_host("mux-auth");
    let result = WsTest::connect(server.addr, None);
    assert!(result.is_err(), "upgrade without a cookie must fail");
    assert!(result.err().unwrap().contains("401"));
}

#[test]
fn mux_session_follow_streams_the_snapshot_then_live_events() {
    let server = start_host("mux-follow");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let created = post_api(
        addr,
        "session/create",
        json!({ "request": {} }),
        Some(&cookie),
        "application/json",
    );
    let session_id = created.json()["result"]["value"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "follow-1",
        "endpoint": "session/follow",
        "payload": { "args": { "request": {
            "address": { "kind": "session", "sessionId": session_id },
            "activate": true,
            "assistantStream": true,
        } } },
    }));
    let first = ws.read_json(Duration::from_secs(5)).expect("snapshot frame");
    assert_eq!(first["type"], "item");
    assert_eq!(first["streamId"], "follow-1");
    let snapshot = &first["value"];
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["header"]["id"], session_id);
    assert_eq!(snapshot["header"]["version"], 4);
    assert_eq!(snapshot["assistantStream"]["revision"], 0);
    assert_eq!(snapshot["projections"]["values"]["permissions"]["currentValue"], "danger-full-access");
    let snapshot_records = snapshot["records"].as_array().unwrap().len();
    assert_eq!(snapshot_records, 3, "three policy events on create");
    let mut last_seq = snapshot["cursor"].as_i64().unwrap();

    // Prompt through the unary channel; events must flow on the mux.
    post_api(
        addr,
        "session/prompt",
        json!({ "request": {
            "requestId": "req-mux",
            "sessionId": session_id,
            "content": [{ "type": "text", "text": "stream me" }],
        } }),
        Some(&cookie),
        "application/json",
    );

    let mut types = Vec::new();
    let mut stream_frames = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "no turn/end on the mux: {types:?}");
        let frame = ws.read_json(Duration::from_secs(5)).expect("event frame");
        assert_eq!(frame["type"], "item");
        let value = &frame["value"];
        if value["type"] == "assistant-stream" {
            stream_frames.push(value["frame"].clone());
            continue;
        }
        assert_eq!(value["type"], "event", "unexpected stream frame: {value}");
        let event = &value["event"];
        assert!(event["seq"].as_i64().unwrap() > last_seq, "seq must advance");
        last_seq = event["seq"].as_i64().unwrap();
        let kind = event["type"].as_str().unwrap().to_string();
        types.push(kind.clone());
        if kind == "turn/end" {
            break;
        }
    }
    assert!(types.contains(&"turn/start".to_string()));
    assert!(types.contains(&"user/message".to_string()));
    assert!(types.contains(&"assistant/message".to_string()));
    assert_eq!(types.last().unwrap(), "turn/end");

    // The official chat module renders live text from `assistant-stream`
    // frames, not from the durable chunk events: start → chunk* → settled end.
    assert!(!stream_frames.is_empty(), "no assistant-stream frames: {types:?}");
    let start = stream_frames
        .iter()
        .find(|frame| frame["type"] == "start")
        .expect("a start frame");
    assert_eq!(start["turn"], 1);
    assert_eq!(start["step"], 1);
    assert!(start["attemptId"].as_str().unwrap().starts_with("attempt-"));
    assert_eq!(start["revision"], 1, "revisions start after the baseline");
    let chunks: Vec<&Value> = stream_frames
        .iter()
        .filter(|frame| frame["type"] == "chunk")
        .collect();
    assert!(!chunks.is_empty(), "no chunk frames: {stream_frames:?}");
    for (index, chunk) in chunks.iter().enumerate() {
        assert_eq!(chunk["index"], index as u64);
        assert_eq!(chunk["chunk"]["type"], "text-delta");
        assert_eq!(chunk["chunk"]["index"], 0);
    }
    let end = stream_frames
        .iter()
        .find(|frame| frame["type"] == "end")
        .expect("an end frame");
    assert_eq!(end["index"], chunks.len() as u64, "end index must count the chunks");
    assert_eq!(end["outcome"]["kind"], "settled");
    assert_eq!(end["outcome"]["eventType"], "assistant/message");
    // Revisions must be contiguous from the snapshot baseline (0).
    let revisions: Vec<u64> = stream_frames
        .iter()
        .map(|frame| frame["revision"].as_u64().unwrap())
        .collect();
    for (index, revision) in revisions.iter().enumerate() {
        assert_eq!(*revision, index as u64 + 1, "revision gap: {revisions:?}");
    }
    // The settled seq must be the durable assistant/message seq.
    let assistant_seq = end["outcome"]["seq"].as_u64().unwrap();
    assert!(assistant_seq as i64 <= last_seq);
}

#[test]
fn mux_reports_unknown_endpoints_and_sessions_as_frames() {
    let server = start_host("mux-errors");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "control-1",
        "endpoint": "terminal/detach",
        "payload": { "args": {} },
    }));
    let frame = ws.read_json(Duration::from_secs(5)).unwrap();
    assert_eq!(frame["type"], "error");
    assert_eq!(frame["error"]["code"], "gateway/method-unavailable");

    ws.send_json(&json!({
        "type": "open",
        "streamId": "follow-x",
        "endpoint": "session/follow",
        "payload": { "args": { "request": { "address": { "kind": "session", "sessionId": "session-nope" } } } },
    }));
    let frame = ws.read_json(Duration::from_secs(5)).unwrap();
    assert_eq!(frame["type"], "error");
    assert_eq!(frame["error"]["code"], "session/not-found");
}

// ---------------------------------------------------------------------------
// The official Web shell: composed boot document, combos, static assets
// ---------------------------------------------------------------------------

/// A `dist/index.html` shaped like the official Vite entry.
const SHELL_INDEX: &str = "<!doctype html>\n<html lang=\"en\">\n  <head>\n    <meta charset=\"utf-8\" />\n    <title>DeepSeek Harness</title>\n    <script type=\"module\" crossorigin src=\"./assets/index-test.js\"></script>\n  </head>\n  <body>\n    <div id=\"root\"></div>\n  </body>\n</html>\n";

/// A two-module table: bootstrap (`dsh-client-modules`) plus one application
/// module, with both bundles embedded so no official install is needed.
fn shell_table() -> Value {
    json!({
        "version": 1,
        "boot": {
            "rev": "testrev",
            "release": { "version": "0.0.0-test" },
            "entries": [
                { "id": "@deepseek-ai/dsh-client-modules", "rev": "aaa", "url": "plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=aaa" },
                { "id": "@deepseek-ai/dsh-client-ui-chat", "rev": "bbb", "url": "plugins/??@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb" },
            ],
            "batches": [
                { "phase": "bootstrap", "url": "plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=aaa", "rev": "aaa", "entries": ["@deepseek-ai/dsh-client-modules"] },
                { "phase": "application", "url": "plugins/??@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb", "rev": "bbb", "entries": ["@deepseek-ai/dsh-client-ui-chat"] },
            ],
        },
        "configs": { "contact": { "contactFormUrl": "x" }, "shortcuts": { "stopSequenceMs": 500 } },
        "entries": {},
        "bundles": {
            "@deepseek-ai/dsh-client-modules": base64_encode(b"register(bootstrap)"),
            "@deepseek-ai/dsh-client-ui-chat": base64_encode(b"register(chat)"),
        },
    })
}

fn shell_registry() -> Arc<ModuleRegistry> {
    let mut files = std::collections::HashMap::new();
    files.insert("index.html".to_string(), SHELL_INDEX.as_bytes().to_vec());
    files.insert("assets/index-test.js".to_string(), b"console.log(1)".to_vec());
    Arc::new(ModuleRegistry::from_table_with_dist(
        &shell_table().to_string(),
        dsh_host::asar::DistSource::Memory(files),
    ))
}

fn read_item(ws: &mut WsTest) -> Value {
    let frame = ws.read_json(Duration::from_secs(5)).expect("mux frame");
    assert_eq!(frame["type"], "item", "{frame}");
    frame["value"].clone()
}

fn create_session(addr: std::net::SocketAddr, cookie: &str, request: Value) -> String {
    let created = post_api(
        addr,
        "session/create",
        json!({ "request": request }),
        Some(cookie),
        "application/json",
    );
    let envelope = created.json();
    assert_eq!(
        envelope["result"]["ok"], true,
        "session/create failed: {}",
        envelope["result"]["error"]
    );
    envelope["result"]["value"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn the_shell_document_is_composed_and_its_assets_are_served() {
    let server = start_host_with("shell", shell_registry());
    let addr = server.addr;
    let cookie = authenticate(&server);

    let index = get(addr, "/", Some(&cookie));
    assert_eq!(index.status, 200);
    assert_eq!(index.header("content-type"), Some("text/html; charset=utf-8"));
    let html = index.text();
    assert!(html.contains("<title>DeepSeek Harness</title>"), "{html}");
    assert!(html.contains("<base href=\"./\">"), "{html}");
    assert!(html.contains("__ModuleLoader__"), "{html}");
    assert!(html.contains("globalThis[\"__DSH_BOOT__\"] = {"), "{html}");
    assert!(html.contains("\"rev\":\"testrev\""), "{html}");
    assert!(html.contains("__DSH_BOOT_READY__"), "{html}");
    assert!(
        html.contains("plugins/??@deepseek-ai/dsh-client-modules/client.js&amp;rev=aaa"),
        "{html}"
    );

    // The bootstrap combo answers both modules' bundles in one response.
    let combo = get(
        addr,
        "/plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=aaa,@deepseek-ai/dsh-client-ui-chat/client.js&rev=bbb",
        None,
    );
    assert_eq!(combo.status, 200);
    assert_eq!(
        combo.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(combo.header("x-host-modules"), Some("2"));
    let body = combo.text();
    assert!(body.starts_with("register(bootstrap)"), "{body}");
    assert!(body.contains("register(chat)"), "{body}");

    // An unknown module is a 404, not a proxy error.
    assert_eq!(get(addr, "/plugins/??nope/client.js", None).status, 404);

    // Shell chunks come out of the same registry.
    let asset = get(addr, "/assets/index-test.js", None);
    assert_eq!(asset.status, 200);
    assert_eq!(
        asset.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert_eq!(asset.text(), "console.log(1)");

    // Traversal is rejected.
    assert_eq!(get(addr, "/../etc/passwd", None).status, 403);

    // Diagnostics.
    let modules = get(addr, "/__host/modules", Some(&cookie));
    assert_eq!(modules.status, 200);
    let snapshot = modules.json();
    assert_eq!(snapshot["available"], true);
    assert_eq!(snapshot["modules"], 2);
    assert_eq!(snapshot["bootRev"], "testrev");
    assert_eq!(snapshot["release"]["version"], "0.0.0-test");
}

#[test]
fn without_an_install_the_shell_falls_back_to_the_placeholder() {
    let server = start_host("no-shell");
    let addr = server.addr;
    let cookie = authenticate(&server);
    let index = get(addr, "/", Some(&cookie));
    assert_eq!(index.status, 200);
    assert!(index.text().contains("dsh-rust host"));
    assert_eq!(get(addr, "/assets/index.js", None).status, 404);
}

#[test]
fn plugins_events_is_an_sse_stream_with_a_retry_hint() {
    let server = start_host("hmr");
    let addr = server.addr;
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(
            format!(
                "GET /plugins/events HTTP/1.1\r\nhost: 127.0.0.1:{}\r\naccept: text/event-stream\r\n\r\n",
                addr.port()
            )
            .as_bytes(),
        )
        .unwrap();
    stream.flush().unwrap();
    let mut buffer = [0u8; 1024];
    let read = stream.read(&mut buffer).unwrap();
    let head = String::from_utf8_lossy(&buffer[..read]).to_string();
    assert!(head.contains("200 OK"), "{head}");
    assert!(head.contains("content-type: text/event-stream"), "{head}");
    assert!(head.contains("retry: 2000"), "{head}");
}

#[test]
fn session_control_opens_with_a_baseline_and_streams_projections() {
    let server = start_host("control");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "control",
        "endpoint": "session/control",
        "payload": { "args": {} },
    }));
    let baseline = read_item(&mut ws);
    assert_eq!(baseline["type"], "baseline");
    assert!(
        baseline["value"]["projections"].is_object(),
        "baseline must carry a projections map: {baseline}"
    );
    assert_eq!(baseline["value"]["projections"].as_object().unwrap().len(), 0);

    let session_id = create_session(addr, &cookie, json!({}));
    let projection = read_item(&mut ws);
    assert_eq!(projection["type"], "projection");
    assert_eq!(projection["sessionId"], session_id);
    assert_eq!(projection["changes"][0]["key"], "sessionListMetadata");
}

#[test]
fn session_control_baseline_lists_sessions_that_already_exist() {
    let server = start_host("control-baseline");
    let addr = server.addr;
    let cookie = authenticate(&server);
    let session_id = create_session(addr, &cookie, json!({}));

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "control",
        "endpoint": "session/control",
        "payload": { "args": {} },
    }));
    let baseline = read_item(&mut ws);
    let projections = baseline["value"]["projections"].as_object().unwrap();
    let entry = &projections[&session_id];
    assert_eq!(entry["kind"], "sequenced");
    assert_eq!(entry["values"]["permissions"]["currentValue"], "danger-full-access");
}

#[test]
fn workspace_follow_baseline_has_a_default_workspace_and_new_sessions_join_it() {
    let server = start_host("workspace");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "workspace",
        "endpoint": "workspace/follow",
        "payload": { "args": {} },
    }));
    let baseline = read_item(&mut ws);
    assert_eq!(baseline["type"], "baseline");
    let items = baseline["value"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "one default workspace: {baseline}");
    assert_eq!(items[0]["sessionIds"].as_array().unwrap().len(), 0);
    assert!(items[0]["path"].as_str().unwrap().len() > 0);
    assert!(items[0]["title"].as_str().unwrap().len() > 0);
    let workspace_id = items[0]["workspaceId"].as_str().unwrap().to_string();

    let session_id = create_session(addr, &cookie, json!({ "workspaceId": workspace_id }));
    let upsert = read_item(&mut ws);
    assert_eq!(upsert["type"], "upsert");
    assert_eq!(upsert["workspace"]["workspaceId"], workspace_id);
    let session_ids = upsert["workspace"]["sessionIds"].as_array().unwrap();
    assert!(
        session_ids.iter().any(|id| id == &json!(&session_id)),
        "the new Session must join the workspace: {upsert}"
    );

    // Renaming a Session updates the registry's own view too.
    post_api(
        addr,
        "session/rename",
        json!({ "request": { "sessionId": session_id, "title": "Renamed" } }),
        Some(&cookie),
        "application/json",
    );
    let list = post_api(
        addr,
        "session/list",
        json!({ "_request": {} }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(
        list.json()["result"]["value"]["items"][0]["projections"]["values"]["title"],
        "Renamed"
    );
}

#[test]
fn dollar_events_sends_ready_then_api_session_added() {
    let server = start_host("dollar-events");
    let addr = server.addr;
    let cookie = authenticate(&server);

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "events",
        "endpoint": "$events",
        "payload": { "args": {} },
    }));
    let ready = read_item(&mut ws);
    assert_eq!(ready["type"], "ready");
    let client_id = ready["clientId"].as_str().expect("clientId");
    assert!(client_id.starts_with("events-"), "{ready}");
    assert!(
        ready["host"]["home"].as_str().map(|home| !home.is_empty()).unwrap_or(false),
        "{ready}"
    );

    let session_id = create_session(addr, &cookie, json!({}));
    let emit = read_item(&mut ws);
    assert_eq!(emit["type"], "emit");
    assert_eq!(emit["event"], "api-session/added");
    assert_eq!(emit["args"][0]["sessionId"], session_id);
}

#[test]
fn unimplemented_unary_methods_answer_method_unavailable() {
    let server = start_host("unavailable");
    let addr = server.addr;
    let cookie = authenticate(&server);
    for method in ["session/history", "workspace/explode", "not/a-method"] {
        let response = post_api(addr, method, json!({}), Some(&cookie), "application/json");
        assert_eq!(response.status, 200);
        let envelope = response.json();
        assert_eq!(envelope["result"]["ok"], false, "{method}");
        assert_eq!(
            envelope["result"]["error"]["code"], "gateway/method-unavailable",
            "{method}: {}",
            envelope["result"]["error"]
        );
    }
    // The boot enumerations and panel catalogues the shell needs are answered.
    for method in [
        "settings/describe",
        "agentPresets/list",
        "credentials/describe",
        "web/listProviders",
        "session/modelCatalog",
        "permissionPresets/catalog",
        "commands/list",
        "skills/list",
        "llm/listProviders",
        "llm/listConfigurableProviders",
        "pluginInventory/list",
        "pluginManager/listPlugins",
        "pluginManager/listBundles",
        "workspace/initializeDefault",
    ] {
        let response = post_api(addr, method, json!({}), Some(&cookie), "application/json");
        let envelope = response.json();
        assert_eq!(
            envelope["result"]["ok"], true,
            "{method} failed: {}",
            envelope["result"]["error"]
        );
    }
    // settings/mutate is the shell's own chrome write (first-run notice).
    let mutated = post_api(
        addr,
        "settings/mutate",
        json!({ "request": { "ns": "ui-settings-general", "ops": [
            { "op": "set", "path": ["welcomeNoticeVersion"], "value": "1" }
        ] } }),
        Some(&cookie),
        "application/json",
    );
    let value = mutated.json()["result"]["value"].clone();
    assert_eq!(value["ns"], "ui-settings-general");
    assert_eq!(value["revision"], 1);
    assert_eq!(value["user"]["welcomeNoticeVersion"], "1");
    assert_eq!(value["applies"], "live");
}

#[test]
fn session_wait_reports_idle_and_the_turn_events() {
    let server = start_host("wait");
    let addr = server.addr;
    let cookie = authenticate(&server);
    let session_id = create_session(addr, &cookie, json!({}));
    post_api(
        addr,
        "session/prompt",
        json!({ "request": { "sessionId": session_id, "content": [{ "type": "text", "text": "wait for me" }] } }),
        Some(&cookie),
        "application/json",
    );
    let waited = post_api(
        addr,
        "session/wait",
        json!({ "request": { "sessionId": session_id, "timeoutMs": 10_000, "maxMessages": 50 } }),
        Some(&cookie),
        "application/json",
    );
    let value = waited.json()["result"]["value"].clone();
    assert_eq!(value["reason"], "idle", "{value}");
    assert_eq!(value["state"]["running"], false);
    let records = value["output"]["records"].as_array().unwrap();
    assert!(records.iter().any(|record| record["event"]["type"] == "turn/end"));
}

// ---------------------------------------------------------------------------
// Persistence: two restarts keep workspaces, sessions, history and settings
// ---------------------------------------------------------------------------

#[test]
fn workspaces_sessions_history_and_settings_survive_two_restarts() {
    let base = temp_dir("persistence");
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let state_dir = base.join("state");
    let workspace_text = workspace.to_string_lossy().to_string();
    let session_id: String;

    {
        let server = start_persistent_host(&state_dir, &workspace);
        let addr = server.addr;
        let cookie = authenticate(&server);
        session_id = create_session(addr, &cookie, json!({ "cwd": workspace_text }));
        let events = prompt_and_wait(addr, &cookie, &session_id, "before the restart");
        assert!(events.iter().any(|event| event["type"] == "assistant/message"));
        post_api(
            addr,
            "session/rename",
            json!({ "request": { "sessionId": &session_id, "title": "Survivor" } }),
            Some(&cookie),
            "application/json",
        );
        post_api(
            addr,
            "settings/mutate",
            json!({ "request": { "ns": "ui-settings-general", "ops": [
                { "op": "set", "path": ["welcomeNoticeVersion"], "value": "restart-1" }
            ] } }),
            Some(&cookie),
            "application/json",
        );
        std::thread::sleep(Duration::from_millis(150));
        drop(server);
    }

    for round in 1..=2 {
        let server = start_persistent_host(&state_dir, &workspace);
        let addr = server.addr;
        let cookie = authenticate(&server);

        // session/list still has the Session, with the persisted title.
        let list = post_api(
            addr,
            "session/list",
            json!({ "_request": {} }),
            Some(&cookie),
            "application/json",
        );
        let items = list.json()["result"]["value"]["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(items.len(), 1, "round {round}: restored session list: {items:?}");
        assert_eq!(items[0]["sessionId"], session_id);
        assert_eq!(
            items[0]["projections"]["values"]["title"], "Survivor",
            "round {round}: the persisted title"
        );
        assert_eq!(items[0]["cwd"], workspace_text);

        // The durable history is readable.
        let events = wait_for_turn_end(addr, &cookie, &session_id);
        assert!(
            events.iter().any(|event| {
                event["type"] == "user/message"
                    && event["data"]["content"][0]["text"] == "before the restart"
            }),
            "round {round}: history lost: {events:?}"
        );
        assert!(
            events.iter().any(|event| event["type"] == "turn/end"),
            "round {round}: no settled turn in the restored log"
        );

        // The settings overlay survived too.
        let settings = post_api(
            addr,
            "settings/describe",
            json!({ "request": {} }),
            Some(&cookie),
            "application/json",
        );
        let namespaces = settings.json()["result"]["value"]["namespaces"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let general = namespaces
            .iter()
            .find(|namespace| namespace["ns"] == "ui-settings-general")
            .cloned()
            .unwrap_or_else(|| panic!("round {round}: settings namespace missing: {namespaces:?}"));
        assert_eq!(general["value"]["welcomeNoticeVersion"], "restart-1");
        assert!(general["revision"].as_u64().unwrap() >= 1);

        // The workspace follow baseline re-lists the Session.
        let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
        ws.send_json(&json!({
            "type": "open",
            "streamId": "workspace",
            "endpoint": "workspace/follow",
            "payload": { "args": {} },
        }));
        let baseline = read_item(&mut ws);
        let registry_items = baseline["value"]["items"].as_array().unwrap();
        assert_eq!(registry_items.len(), 1, "round {round}: {baseline}");
        let session_ids = registry_items[0]["sessionIds"].as_array().unwrap();
        assert!(
            session_ids.iter().any(|id| id == &json!(&session_id)),
            "round {round}: restored Session must be re-linked to its workspace: {baseline}"
        );

        // Opening the Session mid-life replays the snapshot; a new prompt still
        // streams over the mux with revisions continuing after the baseline.
        ws.send_json(&json!({
            "type": "open",
            "streamId": "follow",
            "endpoint": "session/follow",
            "payload": { "args": { "request": {
                "address": { "kind": "session", "sessionId": session_id },
                "activate": true,
                "assistantStream": true,
            } } },
        }));
        let snapshot = read_item(&mut ws);
        assert_eq!(snapshot["type"], "snapshot");
        assert_eq!(snapshot["header"]["id"], session_id);
        assert!(
            snapshot["records"].as_array().unwrap().len() > 3,
            "round {round}: restored snapshot has no records"
        );
        assert!(
            snapshot["assistantStream"].get("activeAttempt").is_none(),
            "round {round}: a restarted process has no live attempt"
        );
        let baseline_revision = snapshot["assistantStream"]["revision"].as_u64().unwrap();
        let mut last_seq = snapshot["cursor"].as_i64().unwrap();

        let prompt_text = format!("after restart {round}");
        let prompted = post_api(
            addr,
            "session/prompt",
            json!({ "request": {
                "sessionId": session_id,
                "content": [{ "type": "text", "text": prompt_text }],
            } }),
            Some(&cookie),
            "application/json",
        );
        assert_eq!(prompted.json()["result"]["value"]["accepted"], true);

        let mut stream_frames: Vec<Value> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline, "round {round}: no turn/end on the mux");
            let value = read_item(&mut ws);
            if value["type"] == "assistant-stream" {
                stream_frames.push(value["frame"].clone());
                continue;
            }
            assert_eq!(value["type"], "event", "round {round}: unexpected frame {value}");
            let seq = value["event"]["seq"].as_i64().unwrap();
            assert_eq!(seq, last_seq + 1, "round {round}: seq continuity");
            last_seq = seq;
            if value["event"]["type"] == "turn/end" {
                break;
            }
        }
        assert!(
            stream_frames.iter().any(|frame| frame["type"] == "chunk"),
            "round {round}: no assistant-stream chunks after the restart"
        );
        let first = &stream_frames[0];
        assert_eq!(
            first["revision"].as_u64().unwrap(),
            baseline_revision + 1,
            "round {round}: the stream must continue after the snapshot baseline"
        );
        for (index, frame) in stream_frames.iter().enumerate() {
            assert_eq!(
                frame["revision"].as_u64().unwrap(),
                baseline_revision + 1 + index as u64,
                "round {round}: revision gap"
            );
        }
        drop(ws);
        std::thread::sleep(Duration::from_millis(100));
        drop(server);
    }
}

// ---------------------------------------------------------------------------
// Mid-attempt join: the snapshot carries the half-written text
// ---------------------------------------------------------------------------

#[test]
fn a_follower_joining_mid_attempt_gets_the_half_text_baseline() {
    let reply = format!("MIDJOIN-{}", "0123456789abcdef".repeat(8));
    let llm: Arc<dyn Llm> = Arc::new(
        MockLlm::scripted(vec![MockStep::Reply(reply.clone())])
            .with_delay(Duration::from_millis(40)),
    );
    let server = start_host_with_llm("midjoin", llm);
    let addr = server.addr;
    let cookie = authenticate(&server);
    let session_id = create_session(addr, &cookie, json!({}));

    // Prompt first, then join 300 ms later — the attempt is already streaming.
    post_api(
        addr,
        "session/prompt",
        json!({ "request": {
            "sessionId": session_id,
            "content": [{ "type": "text", "text": "stream slowly" }],
        } }),
        Some(&cookie),
        "application/json",
    );
    std::thread::sleep(Duration::from_millis(300));

    let mut ws = WsTest::connect(addr, Some(&cookie)).expect("ws connect");
    ws.send_json(&json!({
        "type": "open",
        "streamId": "midjoin",
        "endpoint": "session/follow",
        "payload": { "args": { "request": {
            "address": { "kind": "session", "sessionId": session_id },
            "activate": true,
            "assistantStream": true,
        } } },
    }));
    let snapshot = read_item(&mut ws);
    let baseline = &snapshot["assistantStream"];
    let active = &baseline["activeAttempt"];
    assert!(
        active.is_object(),
        "the opening snapshot must carry the live attempt: {snapshot}"
    );
    assert_eq!(active["turn"], 1);
    assert_eq!(active["step"], 1);
    assert!(active["attemptId"].as_str().unwrap().starts_with("attempt-"));
    let texts: Vec<String> = active["stream"][0]["texts"]
        .as_array()
        .expect("compact text-chunks record")
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    let prefix = texts.join("");
    assert!(!prefix.is_empty(), "activeAttempt carries no half text: {active}");
    assert!(
        reply.starts_with(&prefix),
        "activeAttempt prefix {prefix:?} is not the start of the reply"
    );
    let base_revision = baseline["revision"].as_u64().unwrap();
    let next_index = active["nextIndex"].as_u64().unwrap();
    assert_eq!(next_index, texts.len() as u64);
    println!(
        "MIDJOIN activeAttempt: {{\"revision\":{base_revision},\"attemptId\":{:?},\"nextIndex\":{next_index},\"chunks\":{},\"textChars\":{},\"prefix\":{:?}}}",
        active["attemptId"].as_str().unwrap_or(""),
        texts.len(),
        prefix.chars().count(),
        prefix
    );
    let mut last_seq = snapshot["cursor"].as_i64().unwrap();

    // Continue the same attempt: no new start frame, chunk indexes pick up at
    // `nextIndex`, revisions continue after the baseline.
    let mut stream_frames: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "turn never settled: {stream_frames:?}");
        let value = read_item(&mut ws);
        if value["type"] == "assistant-stream" {
            stream_frames.push(value["frame"].clone());
            continue;
        }
        assert_eq!(value["type"], "event");
        let seq = value["event"]["seq"].as_i64().unwrap();
        assert_eq!(seq, last_seq + 1, "seq continuity on the durable channel");
        last_seq = seq;
        if value["event"]["type"] == "turn/end" {
            break;
        }
    }
    assert!(!stream_frames.is_empty());
    let first = &stream_frames[0];
    assert_eq!(
        first["type"], "chunk",
        "an already-active attempt must not re-emit its start frame: {first}"
    );
    assert_eq!(first["index"].as_u64().unwrap(), next_index);
    for (index, frame) in stream_frames.iter().enumerate() {
        assert_eq!(
            frame["revision"].as_u64().unwrap(),
            base_revision + 1 + index as u64,
            "revision gap after the baseline"
        );
    }
    let end = stream_frames
        .iter()
        .find(|frame| frame["type"] == "end")
        .expect("a settled end frame");
    let total_chunks = (reply.chars().count() as u64).div_ceil(6);
    assert_eq!(end["index"].as_u64().unwrap(), total_chunks);
    assert_eq!(end["outcome"]["kind"], "settled");
    let chunks: Vec<&Value> = stream_frames.iter().filter(|frame| frame["type"] == "chunk").collect();
    assert_eq!(
        chunks.len() as u64,
        total_chunks - next_index,
        "the follower only receives the chunks after the join"
    );
}

// ---------------------------------------------------------------------------
// workspaceFiles/*: list / stat / read
// ---------------------------------------------------------------------------

#[test]
fn workspace_files_list_stat_and_read_serve_the_session_cwd() {
    let dir = temp_dir("workspace-files");
    std::fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    std::fs::write(dir.join(".hidden"), "hidden\n").unwrap();
    std::fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/b.txt"), "b\n").unwrap();

    let server = start_host_with_llm("workspace-files-host", Arc::new(MockLlm::echo()));
    let addr = server.addr;
    let cookie = authenticate(&server);
    let dir_text = dir.to_string_lossy().to_string();
    let session_id = create_session(addr, &cookie, json!({ "cwd": &dir_text }));

    let call = |method: &str, args: Value| -> Value {
        let response = post_api(addr, method, args, Some(&cookie), "application/json");
        let envelope = response.json();
        assert_eq!(
            envelope["result"]["ok"], true,
            "{method} failed: {}",
            envelope["result"]["error"]
        );
        envelope["result"]["value"].clone()
    };

    // list the workspace root (absolute path, as the sidebar does)
    let listing = call(
        "workspaceFiles/list",
        json!({ "request": { "workspaceFileScopeId": &session_id, "path": &dir_text } }),
    );
    assert_eq!(listing["path"], "");
    assert_eq!(listing["truncated"], false);
    let names: Vec<String> = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec![".hidden", "a.txt", "bin.dat", "sub"]);
    let sub = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "sub")
        .unwrap();
    assert_eq!(sub["type"], "directory");
    let a = listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "a.txt")
        .unwrap();
    assert_eq!(a["type"], "file");
    assert_eq!(a["size"], 14);

    // list a relative subdirectory
    let sub_listing = call(
        "workspaceFiles/list",
        json!({ "request": { "workspaceFileScopeId": &session_id, "path": "sub" } }),
    );
    assert_eq!(sub_listing["path"], "sub");
    assert_eq!(sub_listing["entries"][0]["name"], "b.txt");

    // stat
    let stat = call(
        "workspaceFiles/stat",
        json!({ "request": { "workspaceFileScopeId": &session_id, "path": "a.txt" } }),
    );
    assert_eq!(stat["bytes"], 14);
    assert!(stat["version"].as_str().unwrap().contains('-'));
    assert!(stat["absolutePath"].as_str().unwrap().ends_with("a.txt"));

    // read: page of lines, 1-based
    let page = call(
        "workspaceFiles/read",
        json!({ "request": {
            "workspaceFileScopeId": &session_id,
            "path": "a.txt",
            "range": { "offset": 2, "limit": 1 },
        } }),
    );
    assert_eq!(page["offset"], 2);
    assert_eq!(page["text"], "two");
    assert_eq!(page["lines"], 1);
    assert_eq!(page["eof"], false);
    let whole = call(
        "workspaceFiles/read",
        json!({ "request": { "workspaceFileScopeId": &session_id, "path": "a.txt" } }),
    );
    assert_eq!(whole["text"], "one\ntwo\nthree");
    assert_eq!(whole["lines"], 3);
    assert_eq!(whole["eof"], true);

    // failures use the official workspace-file/* codes
    let error_code = |args: Value| -> String {
        let response = post_api(
            addr,
            "workspaceFiles/read",
            args,
            Some(&cookie),
            "application/json",
        );
        response.json()["result"]["error"]["code"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        error_code(json!({ "request": { "workspaceFileScopeId": &session_id, "path": "bin.dat" } })),
        "workspace-file/not-text"
    );
    assert_eq!(
        error_code(json!({ "request": { "workspaceFileScopeId": &session_id, "path": "sub" } })),
        "workspace-file/not-regular-file"
    );
    assert_eq!(
        error_code(json!({ "request": { "workspaceFileScopeId": &session_id, "path": "missing.txt" } })),
        "workspace-file/not-found"
    );
    let outside = post_api(
        addr,
        "workspaceFiles/list",
        json!({ "request": { "workspaceFileScopeId": &session_id, "path": ".." } }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(
        outside.json()["result"]["error"]["code"],
        "workspace-file/outside-workspace"
    );
    let unknown_scope = post_api(
        addr,
        "workspaceFiles/list",
        json!({ "request": { "workspaceFileScopeId": "session-nope", "path": &dir_text } }),
        Some(&cookie),
        "application/json",
    );
    assert_eq!(
        unknown_scope.json()["result"]["error"]["code"],
        "gateway/lookup-not-found"
    );
}
