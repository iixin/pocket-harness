//! The HTTP surface of the DSH-compatible host.
//!
//! | route | behaviour |
//! |---|---|
//! | `GET /`, `GET /index.html` | the composed official shell document (or a placeholder when the official install is not present); cookie required |
//! | `GET /?token=<pairingCode>` | `303 Location: ./` + `Set-Cookie` + `cache-control: no-store` |
//! | `POST /__host/pair/reset` | bearer = the live pairing code: rotate it (used by `agentd`'s "unpair all") |
//! | `POST /__host/pair/claim` | bearer = the live pairing code: record one desktop and return its long-lived token |
//! | `GET /__host/pair/state` | bearer = the live pairing code: token-free paired count/addresses |
//! | `GET /assets/…`, `GET /favicon…` | the official shell's built `dist/` files, straight out of `app.asar` |
//! | `GET /plugins/??<spec>,<spec>` | client-module combos from the local registry |
//! | `GET /plugins/events` | local HMR SSE stream (heartbeats) |
//! | `POST /api/<ns>/<method>` | unary DSH envelope |
//! | `GET /api/remote.mux` | WebSocket upgrade: `session/follow`, `session/control`, `workspace/follow`, `$events`, panels |
//! | `GET /voice-stream/config`, `GET /voice-stream/ws` | the official voice-stream plugin's Host half (DashScope realtime ASR bridge) |
//! | `GET /__host/health`, `GET /__host/modules` | diagnostics |
//!
//! Static assets and `/plugins/*` are served without a cookie on purpose: the
//! browser requests them with the same cookie anyway, and a 401 storm on the
//! shell's own chunks is worse than the (already same-origin) read.

use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use crate::api;
use crate::attachments;
use crate::auth::Auth;
use crate::crypto;
use crate::http::{self, Request, Response};
use crate::modules::mime_of;
use crate::mux;
use crate::paircode::{PairCodeStore, PairVerdict};
use crate::HostContext;

pub const AUTH_REQUIRED_BODY: &str =
    "dsh web authentication required; reopen the URL printed by dsh web.\n";

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>dsh-rust host</title>
<style>
  body { font: 15px/1.55 ui-monospace, SFMono-Regular, Menlo, monospace; margin: 3rem auto; max-width: 46rem; color: #e6e6e6; background: #14161a; }
  h1 { font-size: 1.3rem; color: #8ab4f8; }
  code { color: #ffd479; }
  .ok { color: #7ee787; }
  .todo { color: #d2a8ff; }
  li { margin: .25rem 0; }
</style>
</head>
<body>
<h1>dsh-rust host</h1>
<p>The official Web shell could not be composed because the DeepSeek Harness
install (<code>app.asar</code>) was not found. Set <code>DSH_ASAR</code> to the
install's <code>app.asar</code> path to serve the official UI.</p>
<p class="ok">Implemented: <code>GET /</code>, <code>GET /?token=</code>,
<code>POST /api/session/create</code>, <code>POST /api/session/prompt</code>,
<code>POST /api/session/events</code>, <code>GET /api/remote.mux</code> →
<code>session/follow</code> / <code>session/control</code> /
<code>workspace/follow</code> / <code>$events</code>.</p>
<p>Kernel: real <code>seq</code> event log, DeepSeek model calls, tool runtime
(<code>fs_read</code> / <code>fs_write</code> / <code>shell</code>), cancellation.</p>
</body>
</html>
"#;

pub struct HostServerOptions {
    pub bind: String,
    /// One live pairing code shared by `GET /?token=`, `/dist/bundle.tgz` and
    /// `agentd`'s `/api/pair.claim` (the Rust Host is the only writer).
    pub pair_code: Arc<PairCodeStore>,
    pub context: Arc<HostContext>,
}

pub struct HostServer {
    pub addr: SocketAddr,
    auth: Arc<Auth>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    /// Keeps the persisted code fresh while the Host is idle, so the Settings
    /// page never shows an expired code.
    ticker: Option<JoinHandle<()>>,
}

impl HostServer {
    pub fn start(options: HostServerOptions) -> io::Result<Self> {
        let listener = TcpListener::bind(&options.bind)?;
        let addr = listener.local_addr()?;
        // The identity endpoint reports the real listening port (the requested
        // one can be 0, meaning "pick a free port").
        options.context.peers.set_listen_port(addr.port());
        let auth = Arc::new(Auth::new(options.pair_code));
        let context = options.context;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread_auth = Arc::clone(&auth);
        let join = thread::Builder::new()
            .name("dsh-host-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if thread_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match incoming {
                        Ok(stream) => {
                            let source = stream
                                .peer_addr()
                                .map(|addr| addr.ip())
                                .unwrap_or_else(|_| IpAddr::from([127, 0, 0, 1]));
                            let context = Arc::clone(&context);
                            let auth = Arc::clone(&thread_auth);
                            thread::spawn(move || {
                                let _ = handle_connection(stream, context, auth, source);
                            });
                        }
                        Err(_) => {
                            if thread_stop.load(Ordering::SeqCst) {
                                break;
                            }
                        }
                    }
                }
            })?;
        // Rotate on the TTL edge even when nobody is making requests.
        let ticker_pair = Arc::clone(auth.pair_code());
        let ticker_stop = Arc::clone(&stop);
        let ticker = thread::Builder::new()
            .name("dsh-host-pair-code".into())
            .spawn(move || {
                while !ticker_stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_secs(1));
                    if ticker_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = ticker_pair.ensure_current();
                }
            })?;
        Ok(Self {
            addr,
            auth,
            stop,
            join: Some(join),
            ticker: Some(ticker),
        })
    }

    /// The current pairing code. Never log it.
    pub fn token(&self) -> String {
        self.auth.token()
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn token_url(&self) -> String {
        format!("{}/?token={}", self.base_url(), self.auth.token())
    }

    /// Block until the accept loop stops.
    pub fn wait(mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Unblock `accept()` by connecting once to ourselves.
        let _ = TcpStream::connect(self.addr);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
    }
}

impl Drop for HostServer {
    fn drop(&mut self) {
        if self.join.is_some() {
            self.shutdown();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    context: Arc<HostContext>,
    auth: Arc<Auth>,
    source: IpAddr,
) -> io::Result<()> {
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let request = match http::read_request(&mut stream) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(cause) => {
            return http::write_response(
                &mut stream,
                &Response::text(400, "Bad Request", format!("bad request: {cause}\n")),
            )
        }
    };

    if request.method == "GET" && request.path == "/api/remote.mux" {
        if !auth.is_authenticated(&request) {
            return http::write_response(
                &mut stream,
                &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
            );
        }
        if !request.is_websocket_upgrade() {
            return http::write_response(
                &mut stream,
                &Response::text(400, "Bad Request", "expected a websocket upgrade\n"),
            );
        }
        return mux::serve(stream, &request, context);
    }

    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/__host/pair/reset") => {
            let verdict = request
                .header("authorization")
                .and_then(|value| {
                    value
                        .strip_prefix("Bearer ")
                        .or_else(|| value.strip_prefix("bearer "))
                })
                .map(|value| auth.check_token(source, value.trim()))
                .unwrap_or(PairVerdict::Denied);
            match verdict {
                PairVerdict::Ok => {
                    // A real revocation, not just a code rotation:
                    //   1. every browser cookie issued so far is rejected,
                    //   2. `peers.json` is emptied (desktop tokens this Host
                    //      would otherwise keep using),
                    //   3. the inbound pairing record is emptied and its
                    //      long-lived token rotated (`pairing.json`),
                    //   4. the six-digit code is rotated (old `/dist` bearer
                    //      and `/?token=` stop working).
                    auth.revoke_sessions();
                    let unpaired = context.peers.clear_all();
                    let pairing_removed = context.pairing.reset();
                    let snapshot = auth.reset_code();
                    http::write_response(
                        &mut stream,
                        &Response::json(
                            200,
                            "OK",
                            &json!({
                                "ok": true,
                                "revoked": true,
                                "unpaired": unpaired,
                                "pairingRemoved": pairing_removed,
                                "paired": 0,
                                "expiresIn": snapshot.expires_in_secs(crate::paircode::now_ms()),
                            }),
                        )
                        .with_header("cache-control", "no-store"),
                    )
                }
                PairVerdict::RateLimited => http::write_response(
                    &mut stream,
                    &Response::text(
                        429,
                        "Too Many Requests",
                        "too many pairing attempts; wait a minute\n",
                    )
                    .with_header("retry-after", "60"),
                ),
                PairVerdict::Denied => http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                ),
            }
        }
        ("POST", "/__host/pair/claim") => {
            // The mesh listener (`agentd`) has already checked the six-digit
            // code; this route re-checks the same code as a bearer so a direct
            // loopback caller cannot mint a token. The Host owns the record and
            // is the only writer of `pairing.json`.
            let verdict = request
                .header("authorization")
                .and_then(|value| {
                    value
                        .strip_prefix("Bearer ")
                        .or_else(|| value.strip_prefix("bearer "))
                })
                .map(|value| auth.check_token(source, value.trim()))
                .unwrap_or(PairVerdict::Denied);
            match verdict {
                PairVerdict::Ok => {
                    let addr = serde_json::from_slice::<serde_json::Value>(&request.body)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("addr")
                                .and_then(serde_json::Value::as_str)
                                .map(str::trim)
                                .map(str::to_string)
                        })
                        .filter(|addr| !addr.is_empty());
                    let Some(addr) = addr else {
                        return http::write_response(
                            &mut stream,
                            &Response::text(400, "Bad Request", "addr is required\n"),
                        );
                    };
                    let token = context.pairing.claim(&addr);
                    http::write_response(
                        &mut stream,
                        &Response::json(
                            200,
                            "OK",
                            &json!({
                                "ok": true,
                                // Loopback only (the phone's Host binds
                                // 127.0.0.1); never logged.
                                "token": token,
                                "paired": context.pairing.paired_count(),
                            }),
                        )
                        .with_header("cache-control", "no-store"),
                    )
                }
                PairVerdict::RateLimited => http::write_response(
                    &mut stream,
                    &Response::text(429, "Too Many Requests", "too many pairing attempts\n")
                        .with_header("retry-after", "60"),
                ),
                PairVerdict::Denied => http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                ),
            }
        }
        ("GET", "/__host/pair/state") => {
            // Bearer = the live six-digit code (agentd/diagnostics) **or** the
            // shell's own cookie. The cookie path is what lets the phone's
            // 「设备」 panel render "本机配对码" without ever learning the code
            // through a separate file read.
            let by_cookie = auth.is_authenticated(&request);
            let verdict = if by_cookie {
                PairVerdict::Ok
            } else {
                request
                    .header("authorization")
                    .and_then(|value| {
                        value
                            .strip_prefix("Bearer ")
                            .or_else(|| value.strip_prefix("bearer "))
                    })
                    .map(|value| auth.check_token(source, value.trim()))
                    .unwrap_or(PairVerdict::Denied)
            };
            match verdict {
                PairVerdict::Ok => http::write_response(
                    &mut stream,
                    &Response::json(
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "code": auth.token(),
                            "paired": context.pairing.paired_count(),
                            "devices": context.pairing.state_json()["devices"],
                        }),
                    )
                    .with_header("cache-control", "no-store"),
                ),
                PairVerdict::RateLimited => http::write_response(
                    &mut stream,
                    &Response::text(429, "Too Many Requests", "too many pairing attempts\n")
                        .with_header("retry-after", "60"),
                ),
                PairVerdict::Denied => http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                ),
            }
        }
        // Rotate only the six-digit code: paired devices keep their long-lived
        // tokens (the shell's 「换一个」 is not "unpair all").
        ("POST", "/__host/pair/rotate") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            let snapshot = auth.pair_code().reset();
            http::write_response(
                &mut stream,
                &Response::json(
                    200,
                    "OK",
                    &json!({
                        "ok": true,
                        "expiresIn": snapshot.expires_in_secs(crate::paircode::now_ms()),
                    }),
                )
                .with_header("cache-control", "no-store"),
            )
        }
        ("GET", "/") | ("GET", "/index.html") => {
            serve_index(&mut stream, &request, &auth, &context, source)
        }
        ("GET", path) if path == crate::voice::CONFIG_PATH => {
            http::write_response(&mut stream, &crate::voice::config_response(&request, &context))
        }
        ("GET", path) if path == crate::voice::STREAM_PATH => {
            if !request.is_websocket_upgrade() {
                return http::write_response(
                    &mut stream,
                    &Response::text(400, "Bad Request", "expected a websocket upgrade\n"),
                );
            }
            return crate::voice::serve(stream, &request, context);
        }
        (_, path) if path == crate::voice::CONFIG_PATH => http::write_response(
            &mut stream,
            &Response::text(405, "Method Not Allowed", "voice-stream/config is GET\n"),
        ),
        ("GET", path) if path.starts_with("/voice-stream/") => http::write_response(
            &mut stream,
            &Response::text(
                404,
                "Not Found",
                format!("voice-stream route not found: {path}\n"),
            ),
        ),
        // ---------------------------------------------------------- peers
        // The identity endpoint is token-free on purpose: it is what a scanning
        // peer reads, and bound to loopback for the phone Host's own identity.
        ("GET", "/api/device") | ("HEAD", "/api/device") => {
            http::write_response(&mut stream, &Response::json(200, "OK", &context.peers.identity()))
        }
        ("GET", "/peers/api/devices") | ("HEAD", "/peers/api/devices") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            let body = context.peers.devices(false);
            http::write_response(
                &mut stream,
                &Response::json(200, "OK", &body).with_header("cache-control", "no-store"),
            )
        }
        ("POST", "/peers/api/scan") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            let body = context.peers.devices(true);
            http::write_response(
                &mut stream,
                &Response::json(200, "OK", &body).with_header("cache-control", "no-store"),
            )
        }
        ("POST", "/peers/api/pair") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            http::write_response(
                &mut stream,
                &context
                    .peers
                    .pair(&request)
                    .with_header("cache-control", "no-store"),
            )
        }
        ("POST", "/peers/api/unpair") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            http::write_response(
                &mut stream,
                &context
                    .peers
                    .unpair(&request)
                    .with_header("cache-control", "no-store"),
            )
        }
        // ------------------------------------------------- control policy
        // `GET /peers/api/self` is answered by the **queried** device: the
        // bearer is the token that device issued to the caller, and
        // `youMayControl` is this device's own inbound grant. Nothing about
        // other devices is disclosed.
        ("GET", "/peers/api/self") => {
            if !pairing_token_ok(&context, &request) {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        401,
                        "Unauthorized",
                        &json!({ "ok": false, "error": "unauthorized" }),
                    ),
                );
            }
            let caller = context.peers.resolve_caller(source, &request);
            let identity = context.peers.identity();
            let paired = caller.is_some();
            let you_may_control = caller
                .as_deref()
                .map(|id| context.control.allow(id))
                .unwrap_or(false);
            http::write_response(
                &mut stream,
                &Response::json(
                    200,
                    "OK",
                    &json!({
                        "id": identity.get("id").cloned().unwrap_or(Value::Null),
                        "name": identity.get("name").cloned().unwrap_or(Value::Null),
                        "paired": paired,
                        "youMayControl": you_may_control,
                    }),
                )
                .with_header("cache-control", "no-store"),
            )
        }
        // The local shell (cookie) is the only writer: a remote device must
        // never be able to grant itself control with the token it already has.
        ("POST", "/peers/api/allow") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            let body: Value = match serde_json::from_slice(&request.body) {
                Ok(value) => value,
                Err(error) => {
                    return http::write_response(
                        &mut stream,
                        &Response::json(
                            400,
                            "Bad Request",
                            &json!({ "ok": false, "error": format!("invalid json body: {error}") }),
                        ),
                    )
                }
            };
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let Some(allow) = body.get("allow").and_then(Value::as_bool) else {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        400,
                        "Bad Request",
                        &json!({ "ok": false, "error": "allow must be a boolean" }),
                    ),
                );
            };
            if id.is_empty() {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        400,
                        "Bad Request",
                        &json!({ "ok": false, "error": "id is required" }),
                    ),
                );
            }
            let Some(grant) = context.control.set(&id, allow) else {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        400,
                        "Bad Request",
                        &json!({ "ok": false, "error": "id is required" }),
                    ),
                );
            };
            eprintln!("[control] allow id={id} allow={allow}");
            http::write_response(
                &mut stream,
                &Response::json(
                    200,
                    "OK",
                    &json!({
                        "ok": true,
                        "id": id,
                        "paired": context.peers.is_paired(&id),
                        "allowInbound": grant.allow_inbound,
                        "updatedAt": grant.updated_at,
                    }),
                )
                .with_header("cache-control", "no-store"),
            )
        }
        // Remote control endpoints: valid device token **and** a live grant.
        // Anything else is `403 control-not-allowed`; the grant is checked on
        // every request, so revoking it applies to the very next call.
        ("GET", "/peers/api/sessions") => {
            if let Err(response) = authorize_control(&context, source, &request) {
                return http::write_response(&mut stream, &response);
            }
            let sessions: Vec<Value> = context
                .kernel
                .list()
                .into_iter()
                .map(compact_session)
                .collect();
            http::write_response(
                &mut stream,
                &Response::json(200, "OK", &json!({ "ok": true, "sessions": sessions }))
                    .with_header("cache-control", "no-store"),
            )
        }
        ("GET", "/peers/api/history") => {
            if let Err(response) = authorize_control(&context, source, &request) {
                return http::write_response(&mut stream, &response);
            }
            let Some(session_id) = request
                .query_param("sessionId")
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
            else {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        400,
                        "Bad Request",
                        &json!({ "ok": false, "error": "sessionId is required" }),
                    ),
                );
            };
            let mut args = json!({ "sessionId": session_id });
            if let Some(before) = request
                .query_param("before")
                .and_then(|value| value.parse::<u64>().ok())
            {
                args["beforeSeq"] = json!(before);
            }
            if let Some(limit) = request
                .query_param("limit")
                .and_then(|value| value.parse::<u64>().ok())
            {
                args["maxMessages"] = json!(limit);
            }
            match api::dispatch(&context, "session/events", &args) {
                Ok(value) => http::write_response(
                    &mut stream,
                    &Response::json(
                        200,
                        "OK",
                        &json!({ "ok": true, "sessionId": session_id, "value": value }),
                    )
                    .with_header("cache-control", "no-store"),
                ),
                Err(error) => http::write_response(&mut stream, &rpc_error_response(error)),
            }
        }
        ("POST", "/peers/api/prompt") => {
            if let Err(response) = authorize_control(&context, source, &request) {
                return http::write_response(&mut stream, &response);
            }
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            let session_id = body
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let text = body.get("text").and_then(Value::as_str).unwrap_or("");
            if session_id.is_empty() || text.trim().is_empty() {
                return http::write_response(
                    &mut stream,
                    &Response::json(
                        400,
                        "Bad Request",
                        &json!({ "ok": false, "error": "sessionId and text are required" }),
                    ),
                );
            }
            let args = json!({
                "sessionId": session_id,
                "content": [{ "type": "text", "text": text }],
                "requestId": body.get("requestId").cloned().unwrap_or(Value::Null),
            });
            match api::dispatch(&context, "session/prompt", &args) {
                Ok(value) => http::write_response(
                    &mut stream,
                    &Response::json(200, "OK", &json!({ "ok": true, "value": value }))
                        .with_header("cache-control", "no-store"),
                ),
                Err(error) => http::write_response(&mut stream, &rpc_error_response(error)),
            }
        }
        ("GET", path) | ("POST", path) if path.starts_with("/peers/api/proxy/") => {
            // The phone's own shell authenticates with its cookie and is the
            // local operator, so it keeps the proxy. A bearer caller is a
            // remote device driving this Host and must hold a live grant.
            if !auth.is_authenticated(&request) {
                if let Err(response) = authorize_control(&context, source, &request) {
                    return http::write_response(&mut stream, &response);
                }
            }
            serve_peer_proxy(&mut stream, &request, path, &context)
        }
        ("POST", path) if path == attachments::UPLOAD_PATH => {
            serve_upload(&mut stream, &request, &context, &auth)
        }
        ("POST", path) if path.starts_with("/api/") => {
            serve_api(&mut stream, &request, path, &context, &auth)
        }
        ("GET", "/plugins/events") | ("HEAD", "/plugins/events") => {
            context.hmr.serve(stream)
        }
        ("GET", "/plugins/") if request.raw_query.starts_with('?') => {
            serve_combo(&mut stream, &request, &context)
        }
        ("GET", "/__host/health") | ("HEAD", "/__host/health") => http::write_response(
            &mut stream,
            &Response::json(200, "OK", &json!({ "ok": true })),
        ),
        ("GET", "/__host/voice-log") | ("HEAD", "/__host/voice-log") => {
            let body = context.voice_log_text();
            http::write_response(
                &mut stream,
                &Response::text(200, "OK", if body.is_empty() { "voice-stream: no events\n".to_string() } else { format!("{body}\n") })
                    .with_header("cache-control", "no-store"),
            )
        }
        ("GET", "/__host/modules") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            http::write_response(&mut stream, &Response::json(200, "OK", &context.modules.snapshot()))
        }
        ("GET", "/__host/stats") => {
            if !auth.is_authenticated(&request) {
                return http::write_response(
                    &mut stream,
                    &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
                );
            }
            http::write_response(&mut stream, &Response::json(200, "OK", &context.stats()))
        }
        ("GET", "/open-in-app/apps") => http::write_response(
            &mut stream,
            &Response::json(200, "OK", &json!({ "apps": [] })),
        ),
        ("POST", "/open-in-app/open") => http::write_response(
            &mut stream,
            &Response::json(200, "OK", &json!({ "opened": false, "reason": "not-a-desktop-host" })),
        ),
        ("GET", path) if path.starts_with("/plugins/") => {
            serve_module_asset(&mut stream, path, &context)
        }
        ("GET", path) => serve_static(&mut stream, &request, path, &context),
        _ => http::write_response(&mut stream, &Response::text(404, "Not Found", "not found\n")),
    }
}

fn serve_index(
    stream: &mut TcpStream,
    request: &Request,
    auth: &Auth,
    context: &Arc<HostContext>,
    source: IpAddr,
) -> io::Result<()> {
    let authority = request.host();
    if let Some(token) = request.query_param("token") {
        match auth.check_token(source, token) {
            PairVerdict::Ok => {
                let authority = if authority.is_empty() {
                    format!("127.0.0.1:{}", 0)
                } else {
                    authority
                };
                let cookie = auth.issue_cookie(&authority);
                let set_cookie = auth.set_cookie_header(&authority, &cookie);
                let response = Response::new(303, "See Other")
                    .with_header("location", "./")
                    .with_header("set-cookie", set_cookie)
                    .with_header("cache-control", "no-store");
                return http::write_response(stream, &response);
            }
            PairVerdict::RateLimited => {
                return http::write_response(
                    stream,
                    &Response::text(
                        429,
                        "Too Many Requests",
                        "too many pairing attempts; wait a minute\n",
                    )
                    .with_header("retry-after", "60"),
                );
            }
            PairVerdict::Denied => {}
        }
        return http::write_response(
            stream,
            &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
        );
    }
    if !auth.is_authenticated(request) {
        return http::write_response(
            stream,
            &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
        );
    }
    let shell = context.modules.compose_index();
    match shell {
        Some(html) => http::write_response(
            stream,
            &Response::html(200, "OK", html).with_header("cache-control", "no-store"),
        ),
        None => http::write_response(stream, &Response::html(200, "OK", INDEX_HTML)),
    }
}

// ------------------------------------------------------------ control policy

/// The bearer credential (the pairing token, never the six-digit code).
fn bearer_of(request: &Request) -> Option<&str> {
    request
        .header("authorization")
        .and_then(|value| {
            value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Constant-time check of the Host's inbound long-lived pairing token.
///
/// The desktop mints/stores this token at pairing; it proves "a paired
/// device", not which one (see [`crate::peers::Peers::resolve_caller`]).
fn pairing_token_ok(context: &Arc<HostContext>, request: &Request) -> bool {
    let Some(presented) = bearer_of(request) else {
        return false;
    };
    let expected = context.pairing.token();
    !expected.is_empty() && crypto::constant_time_eq(expected.as_bytes(), presented.as_bytes())
}

/// The one error a denied control request may reveal: caller identity and
/// grants are deliberately absent (`403 control-not-allowed`).
fn control_not_allowed() -> Response {
    Response::json(
        403,
        "Forbidden",
        &json!({
            "ok": false,
            "error": { "code": "control-not-allowed", "message": "control not allowed" }
        }),
    )
}

/// Authorize one remote control request. Order matters:
/// 1. no/invalid token -> 401 (no guidance about pairing or grants);
/// 2. unknown caller -> 403 `control-not-allowed` (fails closed);
/// 3. known caller without a live grant -> the same 403.
fn authorize_control(
    context: &Arc<HostContext>,
    source: IpAddr,
    request: &Request,
) -> Result<String, Response> {
    if !pairing_token_ok(context, request) {
        return Err(Response::json(
            401,
            "Unauthorized",
            &json!({ "ok": false, "error": "unauthorized" }),
        ));
    }
    let Some(caller) = context.peers.resolve_caller(source, request) else {
        eprintln!("[control] deny source={source} (no paired device maps to it)");
        return Err(control_not_allowed());
    };
    if !context.control.allow(&caller) {
        eprintln!("[control] deny caller={caller} source={source}");
        return Err(control_not_allowed());
    }
    eprintln!("[control] allow caller={caller} source={source}");
    Ok(caller)
}

/// Compact one `session/list` item for a remote controller: no projections.
fn compact_session(session: Value) -> Value {
    json!({
        "id": session.get("sessionId").cloned().unwrap_or(Value::Null),
        "title": session
            .pointer("/projections/values/title")
            .cloned()
            .unwrap_or(Value::Null),
        "updatedAt": session.get("updatedAt").cloned().unwrap_or(Value::Null),
        "running": session.get("running").cloned().unwrap_or(Value::Bool(false)),
        "blank": session.get("blank").cloned().unwrap_or(Value::Bool(false)),
        "cwd": session.get("cwd").cloned().unwrap_or(Value::Null),
    })
}

/// Map a unary RPC error to a small control-endpoint response.
fn rpc_error_response(error: api::RpcError) -> Response {
    let (status, reason) = if error.code == api::CODE_SESSION_NOT_FOUND {
        (404, "Not Found")
    } else {
        (400, "Bad Request")
    };
    Response::json(
        status,
        reason,
        &json!({ "ok": false, "error": error.to_wire() }),
    )
}

/// Serve one `/plugins/??<spec>,<spec>` combo from the local registry.
fn serve_combo(
    stream: &mut TcpStream,
    request: &Request,
    context: &Arc<HostContext>,
) -> io::Result<()> {
    let search = format!("?{}", request.raw_query);
    match context.modules.combo(&search) {
        Some((body, ids)) => {
            let mut response = Response::new(200, "OK");
            response.headers.push((
                "content-type".into(),
                "text/javascript; charset=utf-8".into(),
            ));
            response
                .headers
                .push(("cache-control".into(), "no-cache".into()));
            response
                .headers
                .push(("x-host-module".into(), "registry".into()));
            response
                .headers
                .push(("x-host-modules".into(), ids.len().to_string().into()));
            response.body = body;
            http::write_response(stream, &response)
        }
        None => http::write_response(
            stream,
            &Response::text(
                404,
                "Not Found",
                format!("client module not found: {}\n", request.raw_query),
            ),
        ),
    }
}

/// Serve one client-module asset (`/plugins/<id>/assets/<file>`) or a
/// single-module `/plugins/<id>/client.js` (the combo route owns `??…`).
fn serve_module_asset(
    stream: &mut TcpStream,
    path: &str,
    context: &Arc<HostContext>,
) -> io::Result<()> {
    let relative = path.trim_start_matches("/plugins/");
    if let Some(body) = context.modules.module_asset(relative) {
        let mut response = Response::new(200, "OK");
        response
            .headers
            .push(("content-type".into(), mime_of(relative).to_string()));
        response
            .headers
            .push(("cache-control".into(), "no-cache".into()));
        response
            .headers
            .push(("x-host-module".into(), "asset".into()));
        response.body = body;
        return http::write_response(stream, &response);
    }
    if let Some(id) = relative.strip_suffix("/client.js") {
        if let Some(body) = context.modules.module_body(id) {
            let mut response = Response::new(200, "OK");
            response.headers.push((
                "content-type".into(),
                "text/javascript; charset=utf-8".into(),
            ));
            response
                .headers
                .push(("cache-control".into(), "no-cache".into()));
            response
                .headers
                .push(("x-host-module".into(), "single".into()));
            response.body = body;
            return http::write_response(stream, &response);
        }
    }
    http::write_response(
        stream,
        &Response::text(404, "Not Found", format!("client module asset not found: {path}\n")),
    )
}

/// Serve one shell `dist/` asset (Vite chunks, styles, fonts), rejecting
/// traversal.
fn serve_static(
    stream: &mut TcpStream,
    request: &Request,
    path: &str,
    context: &Arc<HostContext>,
) -> io::Result<()> {
    let relative = path.trim_start_matches('/');
    if relative.is_empty() || relative.contains('\0') || relative.contains('\\') {
        return http::write_response(stream, &Response::text(400, "Bad Request", "bad path\n"));
    }
    if relative
        .split('/')
        .any(|segment| segment == ".." || segment == ".")
    {
        return http::write_response(stream, &Response::text(403, "Forbidden", "forbidden\n"));
    }
    match context.modules.dist_asset(relative) {
        Some(body) => {
            let mut response = Response::new(200, "OK");
            response.headers.push((
                "content-type".into(),
                mime_of(relative).to_string(),
            ));
            response
                .headers
                .push(("cache-control".into(), "no-cache".into()));
            response.body = body;
            http::write_response(stream, &response)
        }
        None => {
            let message = if path.starts_with("/plugins/") {
                format!("client module not found: {path}\n")
            } else {
                format!("not found: {path}\n")
            };
            let _ = request;
            http::write_response(stream, &Response::text(404, "Not Found", message))
        }
    }
}

/// Forward one `/peers/api/proxy/<deviceId>/<rest>` exchange to the device.
fn serve_peer_proxy(
    stream: &mut TcpStream,
    request: &Request,
    path: &str,
    context: &Arc<HostContext>,
) -> io::Result<()> {
    let rest = path.trim_start_matches("/peers/api/proxy/");
    let (device_id, tail) = match rest.split_once('/') {
        Some((device_id, tail)) => (device_id, tail),
        None => (rest, ""),
    };
    if device_id.is_empty() {
        return http::write_response(
            stream,
            &Response::json(
                404,
                "Not Found",
                &json!({ "ok": false, "error": "missing-device-id" }),
            ),
        );
    }
    context.peers.proxy(stream, request, device_id, tail)
}

/// `POST /api/session/uploadFileBinary?sessionId=…&mediaType=…&name=…`
///
/// The official browser posts the raw bytes here from a background Worker
/// (`dsh-client-file-upload/src/client/runtime.ts`). Every reply is HTTP 200
/// JSON: `{ ok: true, value }` or `{ ok: false, error: {code,message,details} }`.
fn serve_upload(
    stream: &mut TcpStream,
    request: &Request,
    context: &Arc<HostContext>,
    auth: &Auth,
) -> io::Result<()> {
    if !auth.is_authenticated(request) {
        return http::write_response(
            stream,
            &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
        );
    }
    if !request
        .content_type()
        .to_ascii_lowercase()
        .starts_with("application/octet-stream")
    {
        return http::write_response(
            stream,
            &Response::text(
                415,
                "Unsupported Media Type",
                "content type must be application/octet-stream\n",
            ),
        );
    }
    let Some(session_id) = request
        .query_param("sessionId")
        .filter(|value| !value.is_empty())
        .map(str::to_string)
    else {
        return http::write_response(
            stream,
            &Response::text(400, "Bad Request", "sessionId is required\n"),
        );
    };
    let media_type = request.query_param("mediaType");
    let name = request.query_param("name");
    let payload = if context.kernel.get(&session_id).is_none() {
        context.record_api_call("session/uploadFileBinary", Some("session/not-found"));
        json!({
            "ok": false,
            "error": {
                "code": "session/not-found",
                "message": format!("session \"{session_id}\" is not attached"),
                "details": { "sessionId": session_id },
            }
        })
    } else {
        match attachments::admit_body(
            &context.uploads,
            &request.body,
            media_type,
            name,
        ) {
            Ok(staged) => {
                let receipt = context.uploads.stage(&session_id, staged.clone());
                context.record_api_call("session/uploadFileBinary", None);
                json!({ "ok": true, "value": attachments::upload_value(&receipt, &staged) })
            }
            Err(failure) => {
                context.record_api_call("session/uploadFileBinary", Some(failure.reason));
                json!({ "ok": false, "error": failure.to_error().to_wire() })
            }
        }
    };
    http::write_response(
        stream,
        &Response::json(200, "OK", &payload).with_header("cache-control", "no-store"),
    )
}

fn serve_api(
    stream: &mut TcpStream,
    request: &Request,
    path: &str,
    context: &Arc<HostContext>,
    auth: &Auth,
) -> io::Result<()> {
    if !auth.is_authenticated(request) {
        return http::write_response(
            stream,
            &Response::text(401, "Unauthorized", AUTH_REQUIRED_BODY),
        );
    }
    let method = path.strip_prefix("/api/").unwrap_or_default();
    if method.is_empty() {
        return http::write_response(stream, &Response::text(404, "Not Found", "not found\n"));
    }
    if !request.content_type().starts_with("application/json") {
        return http::write_response(
            stream,
            &Response::text(
                415,
                "Unsupported Media Type",
                "content-type must be application/json\n",
            ),
        );
    }
    let body = match api::respond(context, method, &request.body) {
        Ok(value) => value,
        Err(error) => json!({
            "type": "server-response",
            "rpcId": null,
            "result": { "ok": false, "error": error.to_wire() },
        }),
    };
    http::write_response(
        stream,
        &Response::json(200, "OK", &body)
            .with_header("cache-control", "no-store"),
    )
}
