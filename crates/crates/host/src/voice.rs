//! `/voice-stream/*`: the Host half of the official `dsh-plugin-voice-stream`.
//!
//! The browser half streams 16 kHz PCM16 to this Host over a same-origin
//! WebSocket and renders the sentences that come back. This module owns the
//! DashScope API key (handed over by the app through JNI, memory only) and
//! bridges that socket to the Qwen-Audio-ASR realtime WebSocket protocol, so the
//! key never reaches the WebView.
//!
//! The wire contract is the desktop plugin's, verbatim
//! (`~/.dsh/profiles/desktop/cordis.patch.yml` → `dsh-plugin-voice-stream`):
//!
//! ```text
//! GET /voice-stream/config
//!   {"enabled":true,"provider":"dashscope","model":"qwen-audio-3.1-asr-flash-streaming",
//!    "streaming":true,"wsUrl":"ws://127.0.0.1:14856/voice-stream/ws"}
//!   {"enabled":false,"provider":"local","model":"…","streaming":false,"reason":"no-api-key"}
//!
//! GET /voice-stream/ws          (WebSocket, same origin)
//!   C→S  binary                 raw PCM16 little-endian, 16 kHz, mono
//!   C→S  {"kind":"finish"}      stop and transcribe what was said
//!   C→S  {"kind":"abort"}       drop the utterance
//!   S→C  {"kind":"state","state":"started"}
//!   S→C  {"kind":"asr","event":<DashScope event json, forwarded verbatim>}
//!   S→C  {"kind":"error","message":"…"}
//! ```
//!
//! The DashScope side is `run-task` → binary PCM frames → `finish-task`, with
//! `result-generated` events carrying sentence revisions and final sentences.
//!
//! No HTTP/TLS client crate is used here: the socket is a plain
//! `std::net::TcpStream` wrapped in rustls (the same `ring` provider the kernel's
//! `reqwest` already builds), and RFC6455 framing is shared with [`crate::mux`].

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::crypto::{base64_decode, base64_encode, hex, sha1};
use crate::http::{self, Request};
use crate::mux::{accept_key, encode_frame, parse_frame, Frame};
use crate::HostContext;

pub const CONFIG_PATH: &str = "/voice-stream/config";
pub const STREAM_PATH: &str = "/voice-stream/ws";
pub const DEFAULT_MODEL: &str = "qwen-audio-3.1-asr-flash-streaming";
/// Diagnostics kept for `GET /__host/voice-log`.
pub const MAX_LOG_LINES: usize = 200;

const DASHSCOPE_HOST: &str = "dashscope.aliyuncs.com";
const DASHSCOPE_PATH: &str = "/api-ws/v1/inference";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const READ_POLL: Duration = Duration::from_millis(25);
const MAX_PENDING_AUDIO_BYTES: usize = 2 * 1024 * 1024;
const FINISH_GRACE: Duration = Duration::from_secs(15);

/// DashScope ASR credentials; handed over by the app, held in memory only.
#[derive(Clone, Default)]
pub struct AsrSettings {
    pub api_key: String,
    pub model: String,
}

/// Debug never prints the key: a stray `{:?}` must not leak a credential.
impl std::fmt::Debug for AsrSettings {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsrSettings")
            .field(
                "api_key",
                &if self.configured() {
                    "<configured>"
                } else {
                    "<empty>"
                },
            )
            .field("model", &self.model())
            .finish()
    }
}

impl AsrSettings {
    pub fn configured(&self) -> bool {
        !self.api_key.trim().is_empty()
    }

    /// The model to ask DashScope for (defaults when the app sends none).
    pub fn model(&self) -> &str {
        let model = self.model.trim();
        if model.is_empty() {
            DEFAULT_MODEL
        } else {
            model
        }
    }
}

/// `GET /voice-stream/config` — exactly the shape the plugin's `resolveCloud`
/// reads (`enabled`, optional `wsUrl`); everything else is informational.
pub fn config_response(request: &Request, context: &HostContext) -> http::Response {
    let settings = context.asr_snapshot();
    http::Response::json(200, "OK", &config_value(&settings, &request.host()))
        .with_header("cache-control", "no-store")
}

/// The config document itself, kept pure so the contract can be asserted.
pub fn config_value(settings: &AsrSettings, host: &str) -> Value {
    let enabled = settings.configured();
    let mut body = Map::new();
    body.insert("enabled".into(), json!(enabled));
    body.insert(
        "provider".into(),
        json!(if enabled { "dashscope" } else { "local" }),
    );
    body.insert("model".into(), json!(settings.model()));
    body.insert("streaming".into(), json!(enabled));
    if enabled {
        // The desktop plugin derives this from the bound listener; the Host's
        // own `Host` header is the same origin the page was served from.
        body.insert(
            "wsUrl".into(),
            json!(format!("ws://{host}{STREAM_PATH}")),
        );
    } else {
        body.insert("reason".into(), json!("no-api-key"));
    }
    Value::Object(body)
}

/// Which messages the browser thread hands to the upstream thread.
enum Outbound {
    /// One PCM16 frame from the microphone.
    Audio(Vec<u8>),
    /// `{"kind":"finish"}` — flush and ask DashScope to finish.
    Finish,
    /// `{"kind":"abort"}` — drop the utterance.
    Abort,
    /// The browser socket went away without a `finish`.
    ClientGone,
}

/// `GET /voice-stream/ws` — one browser socket ↔ one DashScope realtime task.
pub fn serve(mut stream: TcpStream, request: &Request, context: Arc<HostContext>) -> io::Result<()> {
    let client_key = match request.header("sec-websocket-key") {
        Some(key) => key.to_string(),
        None => {
            return http::write_response(
                &mut stream,
                &http::Response::text(400, "Bad Request", "voice-stream: missing sec-websocket-key\n"),
            )
        }
    };
    let settings = context.asr_snapshot();
    if !settings.configured() {
        context.voice_log("ws rejected: no ASR key");
        return http::write_response(
            &mut stream,
            &http::Response::text(503, "Service Unavailable", "voice-stream: no ASR key configured\n"),
        );
    }

    stream.set_nodelay(true).ok();
    let mut writer_stream = stream.try_clone()?;
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(&client_key)
    );
    writer_stream.write_all(handshake.as_bytes())?;
    writer_stream.flush()?;
    let writer = Arc::new(Mutex::new(writer_stream));

    context.record_voice_event("bridge-open");
    context.voice_log(format!("bridge open model={}", settings.model()));

    let upstream = match Upstream::open(&settings.api_key) {
        Ok(upstream) => upstream,
        Err(error) => {
            context.record_voice_event("upstream-error");
            context.voice_log(format!("upstream connect failed: {error}"));
            // The plugin renders this message in the composer area, which is far
            // more useful than a bare WebSocket close.
            let _ = send_json_to(&writer, &json!({ "kind": "error", "message": error }));
            close_browser(&writer);
            return Ok(());
        }
    };

    let (sender, receiver) = mpsc::channel::<Outbound>();
    let task_id = new_task_id();
    let model = settings.model().to_string();
    let browser = Arc::clone(&writer);
    let thread_context = Arc::clone(&context);
    thread::Builder::new()
        .name("dsh-voice-upstream".into())
        .spawn(move || upstream.run(receiver, browser, thread_context, model, task_id))
        .ok();

    let mut buffer: Vec<u8> = Vec::new();
    loop {
        match read_frame(&mut stream, &mut buffer, READ_POLL) {
            Ok(None) => continue,
            Ok(Some(Frame::Close)) | Err(_) => break,
            Ok(Some(Frame::Ping(payload))) => {
                let _ = send_to(&writer, 0xA, &payload);
            }
            Ok(Some(Frame::Pong)) | Ok(Some(Frame::Other)) => {}
            Ok(Some(Frame::Binary(data))) => {
                if sender.send(Outbound::Audio(data)).is_err() {
                    break;
                }
            }
            Ok(Some(Frame::Text(text))) => {
                let kind = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| value.get("kind").and_then(Value::as_str).map(str::to_string));
                match kind.as_deref() {
                    Some("finish") => {
                        if sender.send(Outbound::Finish).is_err() {
                            break;
                        }
                    }
                    Some("abort") => {
                        let _ = sender.send(Outbound::Abort);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
    // Either the browser closed the socket or asked to abort: let the upstream
    // thread finish the task (and close DashScope) before this handle drops.
    let _ = sender.send(Outbound::ClientGone);
    Ok(())
}

// ---------------------------------------------------------------- upstream ---

/// A WebSocket transport: plain TCP, or TCP inside rustls.
///
/// Only the TLS arm is constructed today (`wss://`), but keeping the plain arm
/// means the bridge still works against a local/plain `ws://` ASR endpoint.
enum Transport {
    #[allow(dead_code)]
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Transport {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        match self {
            // Fully qualified so this never resolves to `FrameIo` below.
            Transport::Plain(stream) => TcpStream::set_read_timeout(stream, Some(timeout)),
            Transport::Tls(stream) => TcpStream::set_read_timeout(&stream.sock, Some(timeout)),
        }
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(stream) => stream.read(buf),
            Transport::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Transport::Plain(stream) => stream.write(buf),
            Transport::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Transport::Plain(stream) => stream.flush(),
            Transport::Tls(stream) => stream.flush(),
        }
    }
}

/// One DashScope realtime ASR task, driven from its own thread.
struct Upstream {
    io: Transport,
    buffer: Vec<u8>,
    mask_counter: u64,
}

impl Upstream {
    /// TCP + TLS + RFC6455 upgrade against DashScope.
    ///
    /// Error strings are safe to show the user and to log: they may name the
    /// host and the TLS failure, never the API key.
    fn open(api_key: &str) -> Result<Self, String> {
        let address = format!("{DASHSCOPE_HOST}:443");
        let mut last_error = None;
        let mut tcp = None;
        let resolved = address
            .to_socket_addrs()
            .map_err(|error| format!("dns {DASHSCOPE_HOST}: {error}"))?;
        for socket in resolved {
            match TcpStream::connect_timeout(&socket, CONNECT_TIMEOUT) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| match last_error {
            Some(error) => format!("connect {address}: {error}"),
            None => format!("connect {address}: no address"),
        })?;
        tcp.set_nodelay(true).ok();
        tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).ok();
        tcp.set_write_timeout(Some(CONNECT_TIMEOUT)).ok();

        let server_name = rustls::pki_types::ServerName::try_from(DASHSCOPE_HOST.to_string())
            .map_err(|error| format!("tls server name: {error}"))?;
        let connection = rustls::ClientConnection::new(tls_config(), server_name)
            .map_err(|error| format!("tls setup: {error}"))?;
        let mut io = Transport::Tls(Box::new(rustls::StreamOwned::new(connection, tcp)));

        // RFC6455 key: 16 bytes, base64. Derived from the clock + a counter; the
        // value only has to be unpredictable enough to avoid cache poisoning.
        let key = base64_encode(&new_ws_key());
        let request = format!(
            "GET {DASHSCOPE_PATH} HTTP/1.1\r\n\
             Host: {DASHSCOPE_HOST}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: Bearer {api_key}\r\n\
             User-Agent: dsh-rust-host/0.1\r\n\r\n"
        );
        io.write_all(request.as_bytes())
            .map_err(|error| format!("upstream handshake write: {error}"))?;
        io.flush()
            .map_err(|error| format!("upstream handshake flush: {error}"))?;

        let head = read_http_head(&mut io)?;
        let status = head.lines().next().unwrap_or_default().to_string();
        if !status.contains(" 101") {
            return Err(format!("upstream upgrade rejected: {status}"));
        }
        match header_value(&head, "sec-websocket-accept") {
            Some(accept) if accept == accept_key(&key) => {}
            Some(_) => return Err("upstream upgrade: bad sec-websocket-accept".to_string()),
            None => return Err("upstream upgrade: missing sec-websocket-accept".to_string()),
        }
        io.set_read_timeout(READ_POLL).ok();
        Ok(Self {
            io,
            buffer: Vec::new(),
            mask_counter: 0,
        })
    }

    /// Send `run-task`, relay audio, then close the task; runs until DashScope
    /// says `task-finished` / `task-failed` or the browser goes away.
    fn run(
        mut self,
        receiver: Receiver<Outbound>,
        browser: Arc<Mutex<TcpStream>>,
        context: Arc<HostContext>,
        model: String,
        task_id: String,
    ) {
        if let Err(error) = self.send_json(&run_task(&model, &task_id)) {
            context.voice_log(format!("run-task failed: {error}"));
            let _ = send_json_to(&browser, &json!({ "kind": "error", "message": format!("run-task failed: {error}") }));
            close_browser(&browser);
            return;
        }

        let mut started = false;
        let mut finished = false;
        let mut want_finish = false;
        let mut gone = false;
        let mut pending: Vec<Vec<u8>> = Vec::new();
        let mut pending_bytes = 0usize;
        let mut deadline: Option<Instant> = None;

        loop {
            // 1. Drain what the browser thread produced.
            loop {
                match receiver.try_recv() {
                    Ok(Outbound::Audio(data)) => {
                        if started {
                            if self.send_binary(&data).is_err() {
                                return;
                            }
                        } else if pending_bytes + data.len() <= MAX_PENDING_AUDIO_BYTES {
                            pending_bytes += data.len();
                            pending.push(data);
                        }
                    }
                    Ok(Outbound::Finish) => want_finish = true,
                    Ok(Outbound::Abort) => return,
                    Ok(Outbound::ClientGone) => {
                        gone = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        gone = true;
                        break;
                    }
                }
            }

            // 2. Ask DashScope to finish once, as soon as the task is running.
            if (want_finish || gone) && started && !finished {
                finished = true;
                if let Err(error) = self.send_json(&finish_task(&task_id)) {
                    context.voice_log(format!("finish-task failed: {error}"));
                }
                deadline = Some(Instant::now() + FINISH_GRACE);
            }
            // A client that vanished before the task started has nothing to say.
            if gone && !started {
                return;
            }

            // 3. Relay upstream events.
            match read_frame(&mut self.io, &mut self.buffer, READ_POLL) {
                Ok(None) => {}
                Ok(Some(Frame::Close)) => {
                    if !finished {
                        context.voice_log("upstream closed before task-finished");
                        let _ = send_json_to(
                            &browser,
                            &json!({ "kind": "error", "message": "ASR connection closed before task-finished" }),
                        );
                    }
                    close_browser(&browser);
                    return;
                }
                Ok(Some(Frame::Text(text))) => {
                    let event: Value = match serde_json::from_str(&text) {
                        Ok(value) => value,
                        Err(_) => continue,
                    };
                    let name = event
                        .get("header")
                        .and_then(|header| header.get("event"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    match name.as_str() {
                        "task-started" => {
                            started = true;
                            context.record_voice_event("task-started");
                            context.voice_log("upstream task-started");
                            let _ = send_json_to(&browser, &json!({ "kind": "state", "state": "started" }));
                            for chunk in pending.drain(..) {
                                if self.send_binary(&chunk).is_err() {
                                    return;
                                }
                            }
                            pending_bytes = 0;
                        }
                        "result-generated" | "task-failed" | "task-finished" => {
                            if name == "result-generated" {
                                context.record_voice_event("result-generated");
                            }
                            let _ = send_json_to(
                                &browser,
                                &json!({ "kind": "asr", "event": event }),
                            );
                            if name == "task-failed" {
                                let message = event
                                    .get("payload")
                                    .and_then(|payload| payload.get("message"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("task failed");
                                context.record_voice_event("task-failed");
                                context.voice_log(format!("upstream task-failed {message}"));
                                close_browser(&browser);
                                return;
                            }
                            if name == "task-finished" {
                                context.record_voice_event("task-finished");
                                context.voice_log("upstream task-finished");
                                close_browser(&browser);
                                return;
                            }
                        }
                        _ => {}
                    }
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    if !finished {
                        context.voice_log(format!("upstream read failed: {error}"));
                        let _ = send_json_to(
                            &browser,
                            &json!({ "kind": "error", "message": format!("upstream read failed: {error}") }),
                        );
                    }
                    close_browser(&browser);
                    return;
                }
            }

            if let Some(deadline) = deadline {
                if Instant::now() >= deadline {
                    context.voice_log("finish grace elapsed; closing");
                    close_browser(&browser);
                    return;
                }
            }
        }
    }

    fn send_json(&mut self, value: &Value) -> io::Result<()> {
        let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
        self.send_frame(0x1, text.as_bytes())
    }

    fn send_binary(&mut self, payload: &[u8]) -> io::Result<()> {
        self.send_frame(0x2, payload)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mask = self.next_mask();
        let frame = encode_frame(opcode, payload, Some(mask));
        self.io.write_all(&frame)?;
        self.io.flush()
    }

    /// Clients must mask; the bytes only have to be unpredictable, not secret.
    fn next_mask(&mut self) -> [u8; 4] {
        self.mask_counter = self.mask_counter.wrapping_add(1);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u64)
            .unwrap_or(0);
        let digest = sha1(&[self.mask_counter.to_le_bytes(), nanos.to_le_bytes()].concat());
        [digest[0], digest[1], digest[2], digest[3]]
    }
}

/// `run-task`; field for field the desktop plugin's opening frame.
pub fn run_task(model: &str, task_id: &str) -> Value {
    json!({
        "header": { "action": "run-task", "task_id": task_id, "streaming": "duplex" },
        "payload": {
            "task_group": "audio",
            "task": "asr",
            "function": "recognition",
            "model": model,
            "parameters": {
                "format": "pcm",
                "sample_rate": 16000,
                "intermediate_result_enabled": true,
                "disfluency_removal_enabled": true,
                "language_hints": ["zh"]
            },
            "input": {}
        }
    })
}

fn finish_task(task_id: &str) -> Value {
    json!({
        "header": { "action": "finish-task", "task_id": task_id, "streaming": "duplex" },
        "payload": { "input": {} }
    })
}

// ---------------------------------------------------------------- plumbing ---

/// A stream the RFC6455 reader can poll with a timeout.
trait FrameIo: Read + Write {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()>;
}

impl FrameIo for TcpStream {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        TcpStream::set_read_timeout(self, Some(timeout))
    }
}

impl FrameIo for Transport {
    fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        Transport::set_read_timeout(self, timeout)
    }
}

/// Read one frame, or `Ok(None)` when the timeout elapsed without a full one.
fn read_frame<T: FrameIo>(
    io: &mut T,
    buffer: &mut Vec<u8>,
    timeout: Duration,
) -> io::Result<Option<Frame>> {
    io.set_read_timeout(timeout)?;
    loop {
        if let Some(parsed) = parse_frame(buffer) {
            return parsed.map(Some);
        }
        let mut chunk = [0u8; 8192];
        match io.read(&mut chunk) {
            Ok(0) => return Ok(Some(Frame::Close)),
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        }
    }
}

fn send_to(browser: &Arc<Mutex<TcpStream>>, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let frame = encode_frame(opcode, payload, None);
    let mut stream = browser.lock().unwrap_or_else(|poison| poison.into_inner());
    stream.write_all(&frame)?;
    stream.flush()
}

fn send_json_to(browser: &Arc<Mutex<TcpStream>>, value: &Value) -> io::Result<()> {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string());
    send_to(browser, 0x1, text.as_bytes())
}

/// Close frame with code 1000 ("done"), matching the desktop bridge.
fn close_browser(browser: &Arc<Mutex<TcpStream>>) {
    let mut payload = 1000u16.to_be_bytes().to_vec();
    payload.extend_from_slice(b"done");
    let _ = send_to(browser, 0x8, &payload);
}

fn read_http_head<T: Read>(io: &mut T) -> Result<String, String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match io.read(&mut byte) {
            Ok(0) => return Err("upstream closed during upgrade".to_string()),
            Ok(_) => {
                head.push(byte[0]);
                if head.len() >= 4 && head.ends_with(b"\r\n\r\n") {
                    break;
                }
                if head.len() > 16 * 1024 {
                    return Err("upstream upgrade response too large".to_string());
                }
            }
            Err(error) => return Err(format!("upstream upgrade read: {error}")),
        }
    }
    Ok(String::from_utf8_lossy(&head).to_string())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    for line in head.lines().skip(1) {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case(name) {
                return Some(value.trim().to_string());
            }
        }
    }
    None
}

/// 16 bytes for `Sec-WebSocket-Key`.
fn new_ws_key() -> Vec<u8> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut material = Vec::with_capacity(20);
    material.extend_from_slice(&nanos.to_le_bytes());
    material.extend_from_slice(&counter.to_le_bytes());
    material.extend_from_slice(&(std::process::id() as u64).to_le_bytes());
    let digest = sha1(&material);
    digest[..16].to_vec()
}

/// A unique task id per bridge, in UUID shape (DashScope only needs uniqueness).
fn new_task_id() -> String {
    let digest = hex(&new_ws_key());
    let digest = digest.as_str();
    format!(
        "{}-{}-{}-{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    )
}

/// rustls configuration: the bundled public roots **plus** whatever the device
/// trust store holds, so a phone-local capture/proxy CA (a fake-IP DNS proxy is
/// common on Android) verifies exactly as it does for the app's Java HTTP stack.
fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            for directory in [
                // Android 14+ (conscrypt apex) and earlier system stores.
                "/apex/com.android.conscrypt/cacerts",
                "/system/etc/security/cacerts",
            ] {
                load_pem_certificates(&mut roots, directory);
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("ring provides a default protocol version set")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// Add every PEM-encoded certificate in `directory` to `roots` (best effort).
fn load_pem_certificates(roots: &mut rustls::RootCertStore, directory: &str) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => continue,
        };
        for pem in pem_blocks(&text) {
            if let Some(der) = base64_decode(&pem) {
                let _ = roots.add(rustls::pki_types::CertificateDer::from(der));
            }
        }
    }
}

/// The DER payloads of every `CERTIFICATE` PEM block in `text`.
fn pem_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut inside = false;
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN CERTIFICATE-----") {
            inside = true;
            current.clear();
            continue;
        }
        if line.starts_with("-----END CERTIFICATE-----") {
            if inside && !current.is_empty() {
                blocks.push(current.clone());
            }
            inside = false;
            current.clear();
            continue;
        }
        if inside {
            current.push_str(line);
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_enabled_shape_matches_the_desktop_plugin() {
        let settings = AsrSettings {
            api_key: "sk-test".into(),
            model: String::new(),
        };
        let body = config_value(&settings, "127.0.0.1:14856");
        assert_eq!(body["enabled"], json!(true));
        assert_eq!(body["provider"], json!("dashscope"));
        assert_eq!(body["model"], json!(DEFAULT_MODEL));
        assert_eq!(body["streaming"], json!(true));
        assert_eq!(
            body["wsUrl"],
            json!("ws://127.0.0.1:14856/voice-stream/ws")
        );
        assert!(body.get("reason").is_none());
    }

    #[test]
    fn config_without_key_stays_disabled_and_is_honest_about_why() {
        let settings = AsrSettings::default();
        let body = config_value(&settings, "127.0.0.1:18080");
        assert_eq!(body["enabled"], json!(false));
        assert_eq!(body["provider"], json!("local"));
        assert_eq!(body["streaming"], json!(false));
        assert_eq!(body["reason"], json!("no-api-key"));
        assert!(body.get("wsUrl").is_none());
    }

    #[test]
    fn app_supplied_model_wins_over_the_default() {
        let settings = AsrSettings {
            api_key: "sk-test".into(),
            model: "custom-asr".into(),
        };
        assert_eq!(settings.model(), "custom-asr");
        assert_eq!(config_value(&settings, "h")["model"], json!("custom-asr"));
    }

    #[test]
    fn run_task_uses_the_desktop_parameters() {
        let value = run_task(DEFAULT_MODEL, "task-1");
        assert_eq!(value["header"]["action"], json!("run-task"));
        assert_eq!(value["header"]["task_id"], json!("task-1"));
        assert_eq!(value["header"]["streaming"], json!("duplex"));
        assert_eq!(value["payload"]["task_group"], json!("audio"));
        assert_eq!(value["payload"]["task"], json!("asr"));
        assert_eq!(value["payload"]["function"], json!("recognition"));
        assert_eq!(value["payload"]["model"], json!(DEFAULT_MODEL));
        assert_eq!(value["payload"]["parameters"]["format"], json!("pcm"));
        assert_eq!(value["payload"]["parameters"]["sample_rate"], json!(16000));
        assert_eq!(
            value["payload"]["parameters"]["intermediate_result_enabled"],
            json!(true)
        );
        assert_eq!(value["payload"]["parameters"]["language_hints"], json!(["zh"]));
        assert_eq!(
            finish_task("task-1")["header"]["action"],
            json!("finish-task")
        );
    }

    #[test]
    fn masked_client_frames_round_trip_through_the_shared_parser() {
        let payload = b"abc";
        let mut buffer = encode_frame(0x2, payload, Some([1, 2, 3, 4]));
        match parse_frame(&mut buffer).unwrap().unwrap() {
            Frame::Binary(data) => assert_eq!(data, payload),
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(buffer.is_empty());
    }

    #[test]
    fn pem_blocks_extracts_certificate_bodies() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\nQUJD\nREVG\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_blocks(pem), vec!["QUJDREVG".to_string()]);
    }

    #[test]
    fn task_ids_are_uuid_shaped_and_unique() {
        let first = new_task_id();
        let second = new_task_id();
        assert_ne!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(first.matches('-').count(), 4);
    }
}
