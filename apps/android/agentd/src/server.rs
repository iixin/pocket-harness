use std::convert::Infallible;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_stream::stream;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::serve::{IncomingStream, Listener};
use axum::{Json, Router};
use futures_util::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tower_http::services::{ServeDir, ServeFile};

use base64::Engine;

use crate::agent;
use crate::config::{Config, PairedDevice};
use crate::control_policy::{is_control_path, ControlPolicy};
use crate::error::ApiError;
use crate::paircode::SharedPairCode;
use crate::pairing_store::{PairingSnapshot, SharedPairing};
use crate::session::{now_ms, Frame, Hub, Session};
use crate::store::{Capture, Store, Task};

/// Everything that backs the "pair once, reconnect forever" flow. The token and
/// the paired-device list are owned by the Rust Host (`files/rhost/pairing.json`)
/// and loaded at boot, so they survive agent restarts; only an explicit
/// "unpair all computers" rotates the token.
///
/// The in-memory copies exist so `mesh_guard` can check a bearer without a file
/// read per request. They are written only by a successful claim (`agentd`
/// forwards it to the Host, then adopts the token it returns) and by the reset
/// path (which re-reads the Host document).
///
/// The **code** is deliberately absent: it belongs to the in-process Rust Host
/// (`files/rhost/pair-code.json`), which is the single signer. `agentd` only
/// reads it through [`SharedPairCode`].
#[derive(Clone)]
struct PairingState {
    token: Arc<StdMutex<String>>,
    paired: Arc<StdMutex<Vec<PairedDevice>>>,
    /// Failed claim attempts per source address inside a one minute window.
    attempts: Arc<StdMutex<HashMap<IpAddr, VecDeque<Instant>>>>,
}

#[derive(Clone)]
struct AppState {
    hub: Arc<Hub>,
    token: Arc<String>,
    queue: Arc<TriggerQueue>,
    seen: Arc<StdMutex<HashMap<String, Instant>>>,
    mesh: Arc<StdMutex<Option<MeshHandle>>>,
    pairing: PairingState,
    /// Read-only view of the Host's one pairing code.
    pair_code: Arc<SharedPairCode>,
    /// Read-only view of the Host's inbound pairing record (`pairing.json`).
    /// The Host writes it; `agentd` only reads it at boot and after a reset.
    shared_pairing: SharedPairing,
    /// Read-only view of the Host's per-device control grants. Re-read on every
    /// mesh request so the switch takes effect immediately.
    control: ControlPolicy,
}

fn ok(value: Value) -> Json<Value> {
    Json(json!({ "ok": true, "value": value }))
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "ok": false,
            "error": { "code": "unauthorized", "message": "missing or invalid agent token" }
        })),
    )
        .into_response()
}

/// One mesh caller tried to drive this device without a live grant.
fn control_not_allowed() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "ok": false,
            "error": { "code": "control-not-allowed", "message": "control not allowed" }
        })),
    )
        .into_response()
}

fn token_matches(expected: &str, candidate: &str) -> bool {
    if expected.len() != candidate.len() {
        return false;
    }
    expected
        .bytes()
        .zip(candidate.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix("agentd=") {
            return Some(value.to_string());
        }
    }
    None
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let value = raw.strip_prefix("Bearer ").or_else(|| raw.strip_prefix("bearer "))?;
    Some(value.trim().to_string())
}

fn is_authorized(expected: &str, headers: &HeaderMap) -> bool {
    cookie_token(headers)
        .or_else(|| bearer_token(headers))
        .map(|candidate| token_matches(expected, &candidate))
        .unwrap_or(false)
}

async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/auth" {
        return next.run(request).await;
    }
    if is_authorized(&state.token, request.headers()) {
        return next.run(request).await;
    }
    unauthorized()
}

// ---- EasyTier ("mesh") transport -------------------------------------------
//
// A second listener on the fixed mesh port, reachable from the desktop over
// `tun0/tun1`. It accepts only peers inside the EasyTier subnet plus loopback,
// and every request except `GET /api/device` must carry the same agent token as
// the loopback API. It is opt-in (Settings toggle) and can be started/stopped
// at runtime through `mesh.set`.

/// One running mesh listener. Aborting the task drops the listener (and asks
/// axum to shut its connections down), so the port is free again.
struct MeshHandle {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

fn mesh_peer_allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || (ip.octets()[0] == 10 && ip.octets()[1] == 144 && ip.octets()[2] == 0)
        }
        IpAddr::V6(ip) => ip.is_loopback(),
    }
}

/// Accepts a connection only from allowed sources. Rejected peers are dropped
/// before a single HTTP byte is read.
struct MeshListener {
    inner: TcpListener,
}

impl Listener for MeshListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, peer)) => {
                    if mesh_peer_allowed(peer.ip()) {
                        return (stream, peer);
                    }
                    log::warn!("[mesh] reject source={peer}");
                }
                Err(error) => {
                    log::warn!("[mesh] accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

// `axum` only maps `tokio::net::TcpListener` to `SocketAddr` for `ConnectInfo`,
// and the orphan rules forbid implementing its trait for `SocketAddr` directly.
// A local newtype carries the peer address for both listeners, which is what the
// pairing rate limiter keys on.
#[derive(Clone)]
struct PeerAddr(SocketAddr);

impl<'a> Connected<IncomingStream<'a, TcpListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'a, TcpListener>) -> Self {
        PeerAddr(*stream.remote_addr())
    }
}

impl<'a> Connected<IncomingStream<'a, MeshListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'a, MeshListener>) -> Self {
        PeerAddr(*stream.remote_addr())
    }
}

/// Failed claims allowed from one source inside `PAIR_ATTEMPT_WINDOW`.
const PAIR_ATTEMPT_LIMIT: usize = 5;
const PAIR_ATTEMPT_WINDOW: Duration = Duration::from_secs(60);

fn pair_rate_limited(state: &AppState, source: IpAddr) -> bool {
    let mut attempts = state.pairing.attempts.lock().unwrap();
    let now = Instant::now();
    let bucket = attempts.entry(source).or_default();
    while let Some(front) = bucket.front() {
        if now.duration_since(*front) > PAIR_ATTEMPT_WINDOW {
            bucket.pop_front();
        } else {
            break;
        }
    }
    bucket.len() >= PAIR_ATTEMPT_LIMIT
}

fn record_pair_attempt(state: &AppState, source: IpAddr) {
    let mut attempts = state.pairing.attempts.lock().unwrap();
    attempts.entry(source).or_default().push_back(Instant::now());
}

/// Never log a token in full: only the first and last four characters.
fn mask_secret(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

fn pair_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let message: String = message.into();
    (
        status,
        Json(json!({
            "ok": false,
            "error": { "code": code, "message": message }
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
struct PairClaimBody {
    #[serde(default)]
    code: String,
}

/// Anonymous and token-free **only** on the mesh listener: the desktop proves
/// itself with the six digit code shown on the phone. The code is the one the
/// in-process Rust Host persists and rotates (`files/rhost/pair-code.json`);
/// `agentd` never generates or spends it. On success the long-term token is
/// handed out and the computer is persisted as paired through `SettingsStore`.
async fn pair_claim(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<PeerAddr>,
    Json(body): Json<PairClaimBody>,
) -> Response {
    let source = peer.0.ip();
    if pair_rate_limited(&state, source) {
        log::warn!("[pair] claim rejected reason=rate-limited source={source}");
        return pair_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate-limited",
            "too many pairing attempts, wait a minute",
        );
    }
    let submitted = body.code.trim();
    let shared = match state.pair_code.read() {
        Some(shared) => shared,
        None => {
            log::warn!("[pair] claim rejected reason=no-shared-code source={source}");
            return pair_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "pairing-unavailable",
                "the phone's Host has not published a pairing code (enable 本机 Host)",
            );
        }
    };
    if !state.hub.config.rhost_enabled {
        log::warn!("[pair] claim rejected reason=host-disabled source={source}");
        return pair_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "pairing-unavailable",
            "this device's Host is disabled, so no pairing code is in force",
        );
    }
    if !shared.is_live() {
        record_pair_attempt(&state, source);
        log::warn!("[pair] claim rejected reason=code-expired source={source}");
        return pair_error(
            StatusCode::UNAUTHORIZED,
            "pairing-rejected",
            "pairing code is wrong or expired",
        );
    }
    let shape_ok = submitted.len() == 6 && submitted.bytes().all(|byte| byte.is_ascii_digit());
    if !shape_ok || !token_matches(&shared.code, submitted) {
        record_pair_attempt(&state, source);
        log::warn!(
            "[pair] claim rejected reason=bad-code source={source} submitted={}",
            mask_secret(submitted)
        );
        return pair_error(
            StatusCode::UNAUTHORIZED,
            "pairing-rejected",
            "pairing code is wrong or expired",
        );
    }
    // The code is NOT spent here: the same code must remain valid for the
    // Host's `/dist/bundle.tgz` Bearer fetch. It expires/rotates on its TTL or
    // an explicit "unpair all". The Host owns the token and the paired list;
    // `agentd` only forwards the claim over loopback.
    let addr = source.to_string();
    let token = match host_pair_claim(state.hub.config.rhost_port, submitted, &addr).await {
        Ok(token) => {
            *state.pairing.token.lock().unwrap() = token.clone();
            let count = {
                let mut paired = state.pairing.paired.lock().unwrap();
                if !paired.iter().any(|item| item.addr == addr) {
                    paired.push(PairedDevice {
                        addr: addr.clone(),
                        paired_at: now_ms(),
                    });
                }
                paired.len()
            };
            log::info!("[pair] claim accepted source={source} paired={count} (rhost record)");
            token
        }
        Err(HostClaimError::RouteMissing) => {
            // Compatibility with a Host that predates `/__host/pair/claim`:
            // keep the historical local record until the new `.so` is installed.
            log::warn!("[pair] rhost has no /__host/pair/claim; using the legacy local record");
            let token = state.pairing.token.lock().unwrap().clone();
            if token.trim().is_empty() {
                log::warn!("[pair] claim rejected reason=no-pair-token source={source}");
                return pair_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pairing-unavailable",
                    "no pairing token is configured on this device",
                );
            }
            {
                let mut paired = state.pairing.paired.lock().unwrap();
                if !paired.iter().any(|item| item.addr == addr) {
                    paired.push(PairedDevice {
                        addr: addr.clone(),
                        paired_at: now_ms(),
                    });
                }
            }
            persist_paired(addr).await;
            log::info!(
                "[pair] claim accepted source={source} token={} (legacy prefs)",
                mask_secret(&token)
            );
            token
        }
        Err(HostClaimError::Rejected) => {
            // The code rotated between agentd's read and the Host's check.
            log::warn!("[pair] claim rejected reason=rhost-code-rotated source={source}");
            return pair_error(
                StatusCode::UNAUTHORIZED,
                "pairing-rejected",
                "pairing code is wrong or expired",
            );
        }
        Err(HostClaimError::Unavailable(reason)) => {
            log::warn!("[pair] claim rejected reason=rhost-unavailable source={source} detail={reason}");
            return pair_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "pairing-unavailable",
                "the phone's Host could not record this pairing",
            );
        }
    };
    let config = &state.hub.config;
    Json(json!({
        "ok": true,
        "value": {
            "token": token,
            "deviceId": if config.device_id.is_empty() { "unknown" } else { config.device_id.as_str() },
            "name": if config.device_name.is_empty() { "unknown" } else { config.device_name.as_str() },
        }
    }))
    .into_response()
}

/// Why a loopback claim forward to the Rust Host failed.
enum HostClaimError {
    /// An older Host without the route: the caller falls back to the legacy
    /// in-process record.
    RouteMissing,
    /// The Host rotated its code between `agentd`'s read and this request.
    Rejected,
    /// The Host is not reachable or refused to write the record.
    Unavailable(String),
}

/// Records one paired desktop in the Rust Host (`POST /__host/pair/claim`).
///
/// The Host is the only writer of `files/rhost/pairing.json`; the response
/// carries the long-lived token, which is never logged.
async fn host_pair_claim(
    rhost_port: u16,
    code: &str,
    addr: &str,
) -> Result<String, HostClaimError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|error| HostClaimError::Unavailable(format!("HTTP client: {error}")))?;
    let response = client
        .post(format!(
            "http://127.0.0.1:{rhost_port}/__host/pair/claim"
        ))
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", code.trim()),
        )
        .json(&json!({ "addr": addr }))
        .send()
        .await
        .map_err(|error| HostClaimError::Unavailable(format!("connect: {error}")))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(HostClaimError::RouteMissing);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED
        || status == reqwest::StatusCode::FORBIDDEN
    {
        return Err(HostClaimError::Rejected);
    }
    if !status.is_success() {
        return Err(HostClaimError::Unavailable(format!(
            "HTTP {}",
            status.as_u16()
        )));
    }
    let value: Value = response
        .json()
        .await
        .map_err(|error| HostClaimError::Unavailable(format!("response: {error}")))?;
    if !value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
        return Err(HostClaimError::Rejected);
    }
    let token = value
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(HostClaimError::Unavailable("empty token".to_string()));
    }
    Ok(token)
}

/// Persists a successful claim through the legacy Android bridge. Only used
/// when the installed Host predates `/__host/pair/claim`; the new path writes
/// nothing outside `files/rhost/pairing.json`.
async fn persist_paired(addr: String) {
    #[cfg(target_os = "android")]
    {
        let outcome = tokio::task::spawn_blocking(move || {
            crate::android::pairing_call("markPaired", &[addr.as_str()])
        })
        .await;
        match outcome {
            Ok(Ok(raw)) => {
                if let Ok(value) = serde_json::from_str::<Value>(&raw) {
                    if value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
                        log::info!("[pair] paired record persisted");
                    } else {
                        log::warn!(
                            "[pair] paired record rejected by Android: {}",
                            value.get("error").and_then(Value::as_str).unwrap_or("")
                        );
                    }
                }
            }
            Ok(Err(error)) => log::warn!("[pair] paired record persist failed: {error}"),
            Err(error) => log::warn!("[pair] paired record persist join failed: {error}"),
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = addr;
    }
}

/// Clears every paired computer **and** rotates the long-term pairing token:
/// already-issued tokens stop working immediately. The new token is kept in
/// memory so `mesh_guard` starts rejecting the old one on the next request
/// (no agentd restart needed). The six-digit code is rotated separately by the
/// Rust Host, which also empties `peers.json`.
async fn reset_pairing_records(state: &AppState) -> Result<Option<String>, ApiError> {
    #[cfg(target_os = "android")]
    {
        let raw = tokio::task::spawn_blocking(|| crate::android::pairing_call("resetPairing", &[]))
            .await
            .map_err(|error| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pair-reset-failed",
                    format!("pairing bridge join: {error}"),
                )
            })?
            .map_err(|error| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "pair-reset-failed",
                    format!("pairing bridge: {error}"),
                )
            })?;
        let value: Value = serde_json::from_str(&raw).map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "pair-reset-failed",
                format!("pairing bridge returned invalid JSON: {error}"),
            )
        })?;
        if !value.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "pair-reset-failed",
                value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("SettingsStore rejected the reset")
                    .to_string(),
            ));
        }
        let token = value
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if token.is_empty() {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "pair-reset-failed",
                "SettingsStore returned an empty replacement token".to_string(),
            ));
        }
        // mesh_guard reads this per request, so the old bearer is already dead
        // when the HTTP response below reaches the caller.
        *state.pairing.token.lock().unwrap() = token.clone();
        state.pairing.paired.lock().unwrap().clear();
        Ok(Some(token))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = state;
        Ok(None)
    }
}

/// Asks the Rust Host to rotate the shared code. The Host is the only writer of
/// `pair-code.json`; `agentd` proves it can read the live code by presenting it
/// as the Bearer on the loopback-only control route. A stopped Host is not an
/// error: it publishes no code, so there is nothing to rotate.
async fn rotate_shared_code(state: &AppState) -> bool {
    let Some(shared) = state.pair_code.read() else {
        log::info!("[pair] code reset skipped: the Host has not published a code");
        return false;
    };
    if !shared.is_live() {
        log::info!("[pair] code reset skipped: the shared code is already expired");
        return false;
    }
    let url = format!(
        "http://127.0.0.1:{}/__host/pair/reset",
        state.hub.config.rhost_port
    );
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            log::warn!("[pair] code reset skipped: HTTP client: {error}");
            return false;
        }
    };
    match client
        .post(url)
        .header(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", shared.code),
        )
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            log::info!("[pair] shared pairing code rotated by the Host");
            true
        }
        Ok(response) => {
            log::warn!(
                "[pair] code reset rejected by the Host: HTTP {}",
                response.status().as_u16()
            );
            false
        }
        Err(error) => {
            // No code/token in this error: it is a connect/timeout message.
            log::warn!("[pair] code reset request failed: {error}");
            false
        }
    }
}

/// The mesh port never accepts the loopback cookie: only a `Bearer` carrying
/// the per-boot token or the long-lived pairing token. Missing and wrong
/// candidates are the same answer (401) so the route cannot be probed.
fn mesh_bearer_ok(expected: &str, pair_token: &str, headers: &HeaderMap) -> bool {
    bearer_token(headers)
        .map(|candidate| {
            token_matches(expected, &candidate)
                || (!pair_token.trim().is_empty() && token_matches(pair_token, &candidate))
        })
        .unwrap_or(false)
}

/// Mesh auth: bearer only (no cookie, no `/auth` bypass). Two anonymous routes:
/// `GET /api/device` for discovery and `POST /api/pair/claim` for the one-time
/// code handshake. Everything else accepts the per-boot agent token *or* the
/// long-term pairing token, which is what makes reconnects survive restarts.
async fn mesh_guard(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<PeerAddr>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if request.method() == Method::GET && path == "/api/device" {
        return next.run(request).await;
    }
    if request.method() == Method::POST && path == "/api/pair/claim" {
        return next.run(request).await;
    }
    let pair_token = state.pairing.token.lock().unwrap().clone();
    if !mesh_bearer_ok(&state.token, &pair_token, request.headers()) {
        log::warn!("[mesh] auth failed path={}", request.uri().path());
        return unauthorized();
    }
    // A valid token only proves pairing. Control also needs the local user's
    // live grant, keyed by the caller's device id (resolved from the source
    // address through the Host's peers.json). Unmapped -> deny. `/peers/api/self`
    // stays outside `/api/`, so it is never gated by the document it reports.
    if is_control_path(path) {
        let source = peer.0.ip();
        if !state.control.allow_inbound(source) {
            log::warn!("[mesh] control denied path={path} source={source}");
            return control_not_allowed();
        }
        log::info!("[mesh] control allowed path={path} source={source}");
    }
    next.run(request).await
}

async fn device(State(state): State<AppState>) -> Json<Value> {
    let config = &state.hub.config;
    let paired = !state.pairing.paired.lock().unwrap().is_empty();
    Json(json!({
        "id": if config.device_id.is_empty() { "unknown" } else { config.device_id.as_str() },
        "name": if config.device_name.is_empty() { "unknown" } else { config.device_name.as_str() },
        "port": config.mesh_port,
        "version": env!("CARGO_PKG_VERSION"),
        "paired": paired,
    }))
}

/// Body of `GET /peers/api/self`, the mesh answer to "may this caller control
/// me?". The caller learns this phone's identity and its **own** grant; no
/// other device, token or policy row is disclosed.
///
/// The canonical shape is the agentd envelope `{ok, value:{…}}`. The same four
/// fields are mirrored at the top level because the desktop's `fetchPeerSelf`
/// (written against the Host's bare loopback route) reads them without
/// unwrapping. `Err` is the 403 for a source address that maps to no paired
/// device; a missing mapping must never degrade into "allowed".
fn peer_self_body(
    source: IpAddr,
    device_id: &str,
    device_name: &str,
    control: &ControlPolicy,
) -> Result<Value, Response> {
    let Some(caller) = control.caller_device(source) else {
        log::warn!("[mesh] peers/self unknown caller source={source}");
        return Err(control_not_allowed());
    };
    let you_may_control = control.allow(&caller);
    log::info!(
        "[mesh] peers/self source={source} caller={caller} youMayControl={you_may_control}"
    );
    let id = if device_id.is_empty() { "unknown" } else { device_id };
    let name = if device_name.is_empty() { "unknown" } else { device_name };
    Ok(json!({
        "ok": true,
        "value": {
            "id": id,
            "name": name,
            "paired": true,
            "youMayControl": you_may_control,
        },
        "id": id,
        "name": name,
        "paired": true,
        "youMayControl": you_may_control,
    }))
}

/// `GET /peers/api/self` on the mesh listener. Bearer-only (enforced by
/// `mesh_guard`), read-only, and outside the control gate: it is how a caller
/// discovers that it currently may *not* control this phone.
async fn peers_self(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<PeerAddr>,
) -> Response {
    let source = peer.0.ip();
    let config = &state.hub.config;
    match peer_self_body(source, &config.device_id, &config.device_name, &state.control) {
        Ok(body) => Json(body).into_response(),
        Err(response) => response,
    }
}

/// Starts the mesh listener. A bind failure (port taken, missing interface
/// address) is logged and leaves the listener off; it never panics the agent.
async fn mesh_enable(state: &AppState, port: u16, bind: Option<IpAddr>) -> Result<SocketAddr, String> {
    if let Some(existing) = state.mesh.lock().unwrap().as_ref() {
        return Ok(existing.addr);
    }
    let target = SocketAddr::new(
        bind.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
        port,
    );
    let listener = match TcpListener::bind(target).await {
        Ok(listener) => listener,
        Err(error) => {
            log::warn!("[mesh] bind failed addr={target} error={error}");
            return Err(format!("{target}: {error}"));
        }
    };
    let addr = listener.local_addr().unwrap_or(target);
    let app = mesh_router(state);
    let task = tokio::spawn(async move {
        let listener = MeshListener { inner: listener };
        // ConnectInfo feeds the per-source pairing rate limiter.
        if let Err(error) = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<PeerAddr>(),
        )
        .await
        {
            log::warn!("[mesh] serve failed: {error}");
        }
    });
    *state.mesh.lock().unwrap() = Some(MeshHandle { addr, task });
    log::info!("[mesh] listening {addr}");
    Ok(addr)
}

async fn mesh_disable(state: &AppState) -> bool {
    let handle = state.mesh.lock().unwrap().take();
    let Some(handle) = handle else {
        return false;
    };
    handle.task.abort();
    let _ = handle.task.await;
    log::info!("[mesh] stopped");
    true
}

#[derive(Deserialize)]
struct AuthQuery {
    t: String,
}

/// WebView entry point: exchanges the one-time token (from the JNI handoff)
/// for an HttpOnly cookie, then redirects to the app. The token itself never
/// becomes readable from JavaScript.
async fn auth(State(state): State<AppState>, Query(query): Query<AuthQuery>) -> Response {
    if !token_matches(&state.token, &query.t) {
        return unauthorized();
    }
    let cookie = format!("agentd={}; Path=/; HttpOnly; SameSite=Lax", state.token);
    let mut response = Redirect::to("/").into_response();
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn bootstrap(State(state): State<AppState>) -> Json<Value> {
    let sessions = state.hub.list_active();
    let main_id = state.hub.current_main_session().id.clone();
    let active = sessions
        .iter()
        .find(|session| session.id == main_id)
        .or_else(|| sessions.first())
        .map(|session| session.id.clone());
    let projections = match &active {
        Some(id) => state
            .hub
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|session| session.projections())
            .unwrap_or_default(),
        None => Default::default(),
    };
    ok(json!({
        "sessions": sessions,
        "activeSessionId": active,
        "model": &state.hub.config.model,
        "cwd": &state.hub.config.workspace,
        "server": { "name": "agentd", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": ["session.events", "question", "projections", "cancel", "tools"],
        "repairMode": state.hub.repair_mode(),
        "projections": projections,
        "tasks": state.hub.store.tasks(20).iter().map(task_value).collect::<Vec<_>>(),
        "captures": state.hub.store.captures(20).iter().map(capture_value).collect::<Vec<_>>()
    }))
}

#[derive(Deserialize)]
struct TriggerBody {
    source: Option<String>,
    kind: Option<String>,
    text: Option<String>,
    #[serde(rename = "captureIds")]
    capture_ids: Option<Vec<String>>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "idempotencyKey")]
    idempotency_key: Option<String>,
    priority: Option<String>,
}

#[derive(Clone)]
struct TriggerJob {
    source: String,
    kind: String,
    text: String,
    capture_ids: Vec<String>,
    session_id: Option<String>,
    priority: u8,
}

struct TriggerQueue {
    items: StdMutex<VecDeque<TriggerJob>>,
    notify: Notify,
}

impl TriggerQueue {
    fn new() -> Self {
        Self {
            items: StdMutex::new(VecDeque::new()),
            notify: Notify::new(),
        }
    }

    /// Lower priority value runs first: 0 interactive, 1 explicit,
    /// 2 scheduled, 3 background. Equal priorities stay FIFO.
    fn push(&self, job: TriggerJob) {
        {
            let mut items = self.items.lock().unwrap();
            let position = items
                .iter()
                .position(|item| item.priority > job.priority)
                .unwrap_or(items.len());
            items.insert(position, job);
        }
        self.notify.notify_one();
    }

    async fn pop(&self) -> TriggerJob {
        loop {
            if let Some(job) = self.items.lock().unwrap().pop_front() {
                return job;
            }
            self.notify.notified().await;
        }
    }

    fn snapshot(&self) -> Vec<Value> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .map(|job| {
                json!({
                    "source": job.source,
                    "kind": job.kind,
                    "priority": job.priority,
                    "sessionId": job.session_id,
                })
            })
            .collect()
    }

    fn len(&self) -> usize {
        self.items.lock().unwrap().len()
    }
}

async fn dispatch_trigger(hub: &Arc<Hub>, job: &TriggerJob) -> Result<Value, ApiError> {
    let session = match job.session_id.as_deref() {
        Some(id) if !id.is_empty() => hub.require(id)?,
        _ => hub.current_main_session(),
    };
    ensure_openable(&session)?;
    if session.summary().running {
        return Err(ApiError::conflict(
            "session-busy",
            "主会话正在处理上一条请求，稍后再试",
        ));
    }
    let images = image_data_urls(&hub.store, &job.capture_ids);
    let attachments = capture_attachments(&hub.store, &job.capture_ids);
    if job.text.is_empty() && images.is_empty() {
        return Err(ApiError::bad_request(
            "empty-trigger",
            "trigger requires text or an image capture",
        ));
    }
    let rpc_id = format!("trg_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let message_id = agent::start_turn_with_images(
        hub.clone(),
        session.clone(),
        job.text.clone(),
        rpc_id,
        images,
        attachments,
        None,
    )
    .await?;
    session.publish(
        "trigger/accepted",
        json!({
            "source": job.source,
            "kind": job.kind,
            "messageId": message_id,
            "sessionId": session.id,
        }),
    );
    Ok(json!({
        "sessionId": session.id,
        "messageId": message_id,
        "source": job.source,
    }))
}

/// Unified entry point for overlay, voice, notifications, shares and timers.
/// Work is serialized through one queue so the main session never overlaps.
async fn trigger(
    State(state): State<AppState>,
    Json(body): Json<TriggerBody>,
) -> Result<Json<Value>, ApiError> {
    let source = body.source.unwrap_or_else(|| "unknown".into());
    let kind = body.kind.unwrap_or_else(|| "message".into());
    let text = body.text.unwrap_or_default().trim().to_string();
    let capture_ids = body.capture_ids.unwrap_or_default();
    let session = match body.session_id.as_deref() {
        Some(id) if !id.is_empty() => state.hub.require(id)?,
        _ => state.hub.current_main_session(),
    };
    let key = body.idempotency_key.filter(|value| !value.trim().is_empty());
    if let Some(key) = &key {
        let mut seen = state.seen.lock().unwrap();
        seen.retain(|_, at| at.elapsed() < Duration::from_secs(300));
        if seen.contains_key(key) {
            return Ok(ok(json!({
                "duplicate": true,
                "sessionId": session.id,
                "source": source,
            })));
        }
        seen.insert(key.clone(), Instant::now());
    }
    let job = TriggerJob {
        source: source.clone(),
        kind,
        text,
        capture_ids,
        session_id: Some(session.id.clone()),
        priority: body
            .priority
            .as_deref()
            .map(|value| match value {
                "interactive" => 0,
                "scheduled" => 2,
                "background" => 3,
                _ => 1,
            })
            .unwrap_or_else(|| if source == "schedule" { 2 } else { 1 }),
    };
    state.queue.push(job);
    let queued = state.queue.len();
    session.publish("trigger/queued", json!({ "source": source, "queued": queued }));
    Ok(ok(json!({
        "queued": true,
        "queueLength": queued,
        "sessionId": session.id,
        "source": source,
    })))
}

async fn trigger_queue(State(state): State<AppState>) -> Json<Value> {
    ok(json!({
        "count": state.queue.len(),
        "items": state.queue.snapshot(),
    }))
}

async fn trigger_worker(queue: Arc<TriggerQueue>, hub: Arc<Hub>) {
    loop {
        let job = queue.pop().await;
        let target = match job.session_id.as_deref() {
            Some(id) => hub.get(id),
            None => Some(hub.current_main_session()),
        };
        let Some(target) = target else { continue };
        for _ in 0..60 {
            if !target.summary().running {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match dispatch_trigger(&hub, &job).await {
            Ok(_) => log::info!("trigger {} delivered to {}", job.source, target.id),
            Err(error) => log::warn!("trigger {} failed: {}", job.source, error.message),
        }
    }
}

async fn schedule_worker(queue: Arc<TriggerQueue>, hub: Arc<Hub>) {
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        let now = now_ms();
        for schedule in hub.store.due_schedules(now) {
            let job = TriggerJob {
                source: "schedule".into(),
                kind: "message".into(),
                text: schedule.text.clone(),
                capture_ids: Vec::new(),
                session_id: None,
                priority: 2,
            };
            queue.push(job);
            let next = if schedule.every_secs > 0 {
                now + schedule.every_secs * 1000
            } else {
                0
            };
            hub.store
                .advance_schedule(&schedule.id, next, schedule.every_secs > 0);
            log::info!("scheduled trigger {} fired", schedule.id);
        }
    }
}
const SNAPSHOT_TTL_SECS: u64 = 2 * 60 * 60;

/// Removes unread overlay snapshots after 2 hours. Read snapshots are deleted
/// by `read_snapshot` after being promoted to session attachments.
fn cleanup_snapshots(hub: &Hub) {
    let dir = hub.config.snapshot_dir.trim();
    if dir.is_empty() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else { continue };
        if !metadata.is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else { continue };
        let Ok(age) = now.duration_since(modified) else { continue };
        if age.as_secs() >= SNAPSHOT_TTL_SECS && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        log::info!("cleaned {removed} stale overlay snapshot(s)");
    }
}

fn normalize_plan_section(value: &str) -> &str {
    match value {
        "doing" => "doing",
        "done" => "done",
        "archived" => "archived",
        _ => "planned",
    }
}

fn normalize_step_status(value: &str) -> &str {
    match value {
        "doing" => "doing",
        "done" => "done",
        _ => "todo",
    }
}

fn plan_json(hub: &Hub, plan: &crate::store::Plan) -> Value {
    let source_title = if plan.source_session.is_empty() {
        String::new()
    } else {
        hub.get(&plan.source_session)
            .map(|session| session.summary().title)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| plan.source_session.clone())
    };
    json!({
        "id": plan.id,
        "text": plan.text,
        "section": plan.section,
        "note": plan.note,
        "invalidatedReason": plan.invalidated_reason,
        "sourceSessionId": plan.source_session,
        "sourceTitle": source_title,
        "createdAt": plan.created_at,
        "updatedAt": plan.updated_at,
    })
}

fn step_json(step: &crate::store::SessionStep) -> Value {
    json!({
        "idx": step.idx,
        "text": step.text,
        "status": step.status,
        "updatedAt": step.updated_at,
    })
}

pub fn diagnose_sessions(hub: &Arc<Hub>) -> String {
    let mut scanned = 0usize;
    let mut problems = Vec::new();
    for summary in hub.list_active() {
        if summary.kind == "repair" {
            continue;
        }
        let Some(session) = hub.get(&summary.id) else { continue };
        scanned += 1;
        let mut messages = session.messages();
        let stale_summary = session.compact_state().is_none()
            && messages.iter().any(|message| {
                message.get("role").and_then(Value::as_str) == Some("system")
                    && message
                        .get("content")
                        .and_then(Value::as_str)
                        .map(|text| {
                            text.starts_with("历史摘要")
                                || text.starts_with("[上下文摘要]")
                        })
                        .unwrap_or(false)
            });
        if stale_summary {
            problems.push(format!(
                "- {}（{}）：原始消息里残留摘要 system 消息但 compactState 为空，疑似触发过历史覆盖 bug（未自动删除）",
                summary.title, summary.id
            ));
        }
        let report = crate::context::repair_messages(&mut messages);
        if !report.changed {
            continue;
        }
        problems.push(format!(
            "- {}（{}）：缺工具结果 {} 条，孤立结果 {} 条",
            summary.title, summary.id, report.inserted, report.removed
        ));
    }
    if problems.is_empty() {
        return format!("[修复模式诊断] 未发现需要修复的会话（已扫描 {scanned} 个）。");
    }
    format!(
        "[修复模式诊断] 已扫描 {scanned} 个会话，发现 {} 个需要修复：\n{}\n建议：先 session_read_messages 查看原始消息，再 session_doctor(repair=true)、session_restore_latest 或 session_rewrite_messages 修复；也可用 session_scan(repair=true) 批量处理。",
        problems.len(),
        problems.join("\n")
    )
}

/// Defaults/caps for one `session_digest` page. The digest is read by the
/// model, so the defaults must stay small enough that a single tool result
/// cannot eat the turn's token budget.
pub const DIGEST_SEGMENT_DEFAULT: usize = 10;
pub const DIGEST_SEGMENT_MAX: usize = 50;
pub const DIGEST_RECENT_DEFAULT: usize = 3;
pub const DIGEST_RECENT_MAX: usize = 20;
pub const DIGEST_RECENT_CHARS_DEFAULT: usize = 300;
pub const DIGEST_RECENT_CHARS_MAX: usize = 600;
/// Absolute ceiling for one digest payload, even when `tool_output_chars` is
/// configured much larger. Above it the digest degrades to a tiny summary plus
/// a paging hint instead of dumping the whole conversation.
pub const DIGEST_MAX_CHARS: usize = 8_000;

#[derive(Debug, Clone)]
pub struct DigestOptions {
    /// `Some(n)` pages forward from segment `n`; `None` shows the newest page.
    pub offset: Option<usize>,
    /// Segments per page (`limit` / `tail`).
    pub limit: usize,
    /// Recent raw messages to include.
    pub recent: usize,
    /// Per-message character cap for `recent`.
    pub recent_chars: usize,
    /// Hard ceiling for the serialized payload.
    pub max_chars: usize,
}

impl Default for DigestOptions {
    fn default() -> Self {
        Self {
            offset: None,
            limit: DIGEST_SEGMENT_DEFAULT,
            recent: DIGEST_RECENT_DEFAULT,
            recent_chars: DIGEST_RECENT_CHARS_DEFAULT,
            max_chars: DIGEST_MAX_CHARS,
        }
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn digest_segments(messages: &[Value]) -> Vec<Value> {
    let mut segments: Vec<Value> = Vec::new();
    let mut segment_start = 0usize;
    let close_segment = |from: usize, to: usize, messages: &[Value], segments: &mut Vec<Value>| {
        if to <= from {
            return;
        }
        let mut goal = String::new();
        let mut latest = String::new();
        let mut tools = 0usize;
        for message in &messages[from..to] {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            let text = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if role == "user" && goal.is_empty() {
                goal = text.chars().take(120).collect();
            } else if role == "assistant" && !text.is_empty() {
                latest = text.chars().take(120).collect();
            } else if role == "tool" {
                tools += 1;
            }
        }
        let mut line = String::new();
        if !goal.is_empty() {
            line.push_str(&goal);
        }
        if !latest.is_empty() {
            if !line.is_empty() {
                line.push_str(" → ");
            }
            line.push_str(&latest);
        }
        if tools > 0 {
            line.push_str(&format!("（{tools} 次工具调用）"));
        }
        if line.is_empty() {
            line = format!("第 {}–{} 条消息", from + 1, to);
        }
        segments.push(json!({
            "from": from + 1,
            "to": to,
            "summary": line,
        }));
    };
    for (index, message) in messages.iter().enumerate() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "user" && index > segment_start {
            close_segment(segment_start, index, messages, &mut segments);
            segment_start = index;
        }
    }
    if segment_start < messages.len() {
        close_segment(segment_start, messages.len(), messages, &mut segments);
    }
    segments
}

/// Newest `count` non-empty messages, oldest first, each clipped to `chars`.
fn digest_recent(messages: &[Value], count: usize, chars: usize) -> (Vec<Value>, usize) {
    let mut items: Vec<(String, String)> = messages
        .iter()
        .rev()
        .filter_map(|message| {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            let text = message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return None;
            }
            Some((role.to_string(), text.to_string()))
        })
        .collect();
    let total = items.len();
    items.truncate(count);
    items.reverse();
    let recent = items
        .into_iter()
        .map(|(role, text)| json!({ "role": role, "text": clip_chars(&text, chars) }))
        .collect();
    (recent, total)
}

pub fn session_digest_value(hub: &Hub, session: &Arc<Session>, opts: &DigestOptions) -> Value {
    let limit = opts.limit.clamp(1, DIGEST_SEGMENT_MAX);
    let recent_wanted = opts.recent.min(DIGEST_RECENT_MAX);
    let recent_chars = opts.recent_chars.clamp(80, DIGEST_RECENT_CHARS_MAX);
    let max_chars = opts.max_chars.max(512);

    let messages = session.messages();
    let summary = session.summary();
    let source_title = hub
        .get(&session.id)
        .map(|value| value.summary().title)
        .unwrap_or_else(|| summary.title.clone());
    let segments = digest_segments(&messages);
    let segment_total = segments.len();
    let (initial_start, initial_end) = match opts.offset {
        Some(offset) => {
            let start = offset.min(segment_total);
            (start, start.saturating_add(limit).min(segment_total))
        }
        None => (segment_total.saturating_sub(limit), segment_total),
    };
    let (recent, recent_total) = digest_recent(&messages, recent_wanted, recent_chars);
    let mut page_start = initial_start;
    let page_end = initial_end;
    let mut recent_from = 0usize;
    let last_size;

    loop {
        let shown: Vec<Value> = segments[page_start..page_end].to_vec();
        let recent_shown: Vec<Value> = recent[recent_from..].to_vec();
        let page_trimmed = page_start > initial_start;
        let recent_trimmed = recent_from > 0;
        let has_older = page_start > 0;
        let has_newer = page_end < segment_total;
        let segment_note = if segment_total == 0 {
            "segments 共 0 条（会话还没有消息）".to_string()
        } else if shown.is_empty() {
            format!(
                "segments 共 {segment_total} 条，offset {page_start} 已超出范围（没有更多分段）"
            )
        } else if page_start == 0 && page_end == segment_total {
            format!("segments 共 {segment_total} 条，已全部显示")
        } else if opts.offset.is_none() && page_end == segment_total {
            format!(
                "segments 共 {segment_total} 条，仅显示最近 {} 条（第 {}–{} 条）",
                shown.len(),
                page_start + 1,
                page_end
            )
        } else {
            format!(
                "segments 共 {segment_total} 条，显示第 {}–{} 条（共 {} 条）",
                page_start + 1,
                page_end,
                shown.len()
            )
        };
        let recent_note = if recent_total == 0 {
            "recent 共 0 条".to_string()
        } else {
            format!(
                "recent 共 {recent_total} 条，显示最近 {} 条（每条最多 {recent_chars} 字）",
                recent_shown.len()
            )
        };
        let mut note = format!("{segment_note}；{recent_note}");
        if page_trimmed || recent_trimmed {
            note.push_str("；为控制体积已自动裁剪");
        }
        let value = json!({
            "sessionId": &session.id,
            "title": &source_title,
            "createdAt": summary.created_at,
            "updatedAt": summary.updated_at,
            "messages": messages.len(),
            "segmentTotal": segment_total,
            "segmentsOffset": page_start,
            "segmentsShown": shown.len(),
            "hasOlderSegments": has_older,
            "nextOlderOffset": if has_older { json!(page_start.saturating_sub(limit)) } else { Value::Null },
            "hasNewerSegments": has_newer,
            "nextNewerOffset": if has_newer { json!(page_end) } else { Value::Null },
            "trimmedForBudget": page_trimmed || recent_trimmed,
            "tooLarge": false,
            "note": note,
            "hint": if page_trimmed || recent_trimmed {
                json!(format!(
                    "内容过大，请用 offset / limit 分页读取更多或更早的分段（已按 {max_chars} 字上限裁剪）。"
                ))
            } else {
                Value::Null
            },
            "segments": shown,
            "recentTotal": recent_total,
            "recentShown": recent_shown.len(),
            "recent": recent_shown,
            "maxChars": max_chars,
        });
        let size = serde_json::to_string(&value)
            .map(|text| text.chars().count())
            .unwrap_or(0);
        if size <= max_chars {
            return value;
        }
        // Shrink the cheap detail first, then the page itself; a single
        // oversized response must never be returned in full.
        if recent_from < recent.len() {
            recent_from += 1;
            continue;
        }
        if page_end.saturating_sub(page_start) > 1 {
            page_start += 1;
            continue;
        }
        last_size = size;
        break;
    }

    let headline = segments
        .last()
        .and_then(|segment| segment.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let headline_chars = max_chars.saturating_sub(380).min(200);
    let fallback = json!({
        "sessionId": &session.id,
        "title": &source_title,
        "messages": messages.len(),
        "segmentTotal": segment_total,
        "recentTotal": recent_total,
        "tooLarge": true,
        "approxChars": last_size,
        "maxChars": max_chars,
        "hint": format!(
            "内容过大，请用 offset / limit 分页读取（约 {last_size} 字，上限 {max_chars} 字；明细已省略，例如 offset=0、limit=5）。"
        ),
        "headline": clip_chars(headline, headline_chars),
    });
    if serde_json::to_string(&fallback)
        .map(|text| text.chars().count())
        .unwrap_or(usize::MAX)
        <= max_chars
    {
        return fallback;
    }
    json!({
        "sessionId": &session.id,
        "title": &source_title,
        "segmentTotal": segment_total,
        "recentTotal": recent_total,
        "tooLarge": true,
        "maxChars": max_chars,
        "hint": "内容过大，请用 offset / limit 分页读取（例如 offset=0、limit=5）。",
    })
}

pub fn summarize_session(
    _hub: &Arc<Hub>,
    session: &Arc<Session>,
) -> String {
    let messages = session.messages();
    let mut goal = String::new();
    let mut latest = String::new();
    for message in &messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let text = message.get("content").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        if role == "user" && goal.is_empty() {
            goal = text.chars().take(240).collect();
        } else if role == "assistant" {
            latest = text.chars().take(800).collect();
        }
    }
    let title = session.summary().title;
    let mut summary = format!("会话「{title}」");
    if !goal.is_empty() {
        summary.push_str(&format!("\n目标：{goal}"));
    }
    if !latest.is_empty() {
        summary.push_str(&format!("\n最近结果：{latest}"));
    }
    if goal.is_empty() && latest.is_empty() {
        summary.push_str("\n（还没有足够内容生成摘要）");
    }
    summary
}

pub fn extract_memories(hub: &Arc<Hub>, session: &Arc<Session>) -> Vec<Value> {
    let patterns = [
        "记住", "以后", "我喜欢", "我不喜欢", "默认", "偏好", "不要", "始终",
        "remember", "always", "never", "prefer",
    ];
    let mut existing: HashSet<String> = hub
        .store
        .memories(None)
        .into_iter()
        .map(|memory| memory.text.trim().to_string())
        .collect();
    let mut created = Vec::new();
    for message in session.messages().iter().rev().take(80) {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = message.get("content").and_then(Value::as_str).unwrap_or("").trim();
        if text.chars().count() < 6 || text.chars().count() > 240 {
            continue;
        }
        let matches = patterns
            .iter()
            .any(|pattern| text.to_lowercase().contains(pattern));
        if !matches || existing.contains(text) {
            continue;
        }
        let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        hub.store
            .insert_memory(&id, "global", text, "candidate", &session.id, 0.6);
        existing.insert(text.to_string());
        created.push(json!({
            "id": id,
            "scope": "global",
            "text": text,
            "status": "candidate",
            "confidence": 0.6,
            "sourceSessionId": session.id,
        }));
        if created.len() >= 5 {
            break;
        }
    }
    created
}


pub fn backup_session(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    tag: &str,
) -> Result<String, ApiError> {
    let dir = hub.store.root().join("backups");
    std::fs::create_dir_all(&dir).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup-failed",
            error.to_string(),
        )
    })?;
    let name = format!("{tag}-{}-{}.json", session.id, now_ms());
    let path = dir.join(&name);
    let backup = json!({
        "session": session.summary(),
        "projections": session.projections(),
        "messages": session.messages(),
    });
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&backup).unwrap_or_default(),
    )
    .map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup-failed",
            error.to_string(),
        )
    })?;
    prune_session_backups(&dir, &session.id, 10);
    Ok(name)
}

fn prune_session_backups(dir: &std::path::Path, session_id: &str, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let needle = format!("-{session_id}-");
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.contains(&needle) && name.ends_with(".json"))
        .collect();
    names.sort();
    if names.len() <= keep {
        return;
    }
    for name in &names[..names.len() - keep] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

pub fn validate_session_history(session: &Arc<Session>) -> bool {
    let mut messages = session.messages();
    let report = crate::context::repair_messages(&mut messages);
    !report.changed
}

pub fn publish_rollback(session: &Arc<Session>, reason: &str) {
    session.publish(
        "repair/rollback",
        json!({
            "text": format!("本次修复未生效，已自动回滚（{reason}）。"),
        }),
    );
}

pub fn list_session_backups(hub: &Hub, session_id: &str) -> Vec<String> {
    let dir = hub.store.root().join("backups");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let needle = format!("-{session_id}-");
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.contains(&needle) && name.ends_with(".json"))
        .collect();
    names.sort();
    names.reverse();
    names
}

pub fn latest_session_backup(hub: &Hub, session_id: &str) -> Option<std::path::PathBuf> {
    let dir = hub.store.root().join("backups");
    let entries = std::fs::read_dir(dir).ok()?;
    let needle = format!("-{session_id}-");
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.contains(&needle) && name.ends_with(".json"))
                .unwrap_or(false)
        })
        .max()
}

pub fn restore_latest_backup(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
) -> Result<Value, ApiError> {
    let Some(path) = latest_session_backup(hub, &session.id) else {
        return Err(ApiError::not_found("没有可用备份"));
    };
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "restore-failed",
            error.to_string(),
        )
    })?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| ApiError::bad_request("bad-backup", format!("备份损坏：{error}")))?;
    let Some(messages) = value.get("messages").and_then(Value::as_array) else {
        return Err(ApiError::bad_request("bad-backup", "备份缺少 messages"));
    };
    session.replace_messages(messages);
    session.project("safeMode", json!(true));
    Ok(json!({
        "sessionId": session.id,
        "backup": path.file_name().and_then(|name| name.to_str()).unwrap_or(""),
        "messages": messages.len(),
        "safeMode": true,
    }))
}

pub fn merge_sessions(
    hub: &Arc<Hub>,
    source: &Arc<Session>,
    target: &Arc<Session>,
    actor: &str,
) -> Result<Value, ApiError> {
    if source.id == target.id {
        return Err(ApiError::bad_request("same-session", "不能合并到自身"));
    }
    if hub.is_current_main(&source.id) {
        return Err(ApiError::bad_request("main-protected", "主会话不能作为合并来源"));
    }
    let messages = source.messages();
    let mut lines = Vec::new();
    for message in messages.iter().rev().take(60).rev() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let text = message.get("content").and_then(Value::as_str).unwrap_or("");
        if text.trim().is_empty() {
            continue;
        }
        let clipped: String = text.chars().take(300).collect();
        lines.push(format!(
            "{}: {}",
            if role == "user" { "用户" } else { "助手" },
            clipped.replace('\n', " ")
        ));
    }
    let summary: String = lines.join("\n").chars().take(6000).collect();
    let backup_dir = hub.store.root().join("backups");
    std::fs::create_dir_all(&backup_dir)
        .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "backup-failed", error.to_string()))?;
    let backup_path = backup_dir.join(format!("merge-{}-{}.json", source.id, now_ms()));
    let backup = json!({
        "source": source.summary(),
        "targetSessionId": target.id,
        "messages": messages,
    });
    std::fs::write(
        &backup_path,
        serde_json::to_vec_pretty(&backup).unwrap_or_default(),
    )
    .map_err(|error| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "backup-failed", error.to_string()))?;

    target.push_message(json!({
        "role": "system",
        "content": format!(
            "[会话合并] 来源“{}”已合并到本会话，原会话已归档。摘要：\n{}",
            source.summary().title,
            if summary.is_empty() { "（无可摘要消息）" } else { &summary }
        ),
    }));
    let before = source.summary().title;
    source.set_archived(true);
    hub.store.record_audit(
        &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
        actor,
        "merge",
        &source.id,
        &before,
        &target.id,
    );
    Ok(json!({
        "sourceSessionId": source.id,
        "targetSessionId": target.id,
        "backup": backup_path.to_string_lossy(),
        "archivedSource": true,
    }))
}


#[derive(Deserialize)]
struct EventsQuery {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "lastSeq")]
    last_seq: Option<u64>,
}

fn frame_event(frame: &Frame) -> Event {
    Event::default()
        .event("frame")
        .id(frame.seq.to_string())
        .data(serde_json::to_string(frame).unwrap_or_default())
}

async fn events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let session = state.hub.require(&query.session_id)?;
    ensure_openable(&session)?;
    let header_last = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let last = query.last_seq.unwrap_or(0).max(header_last);
    let (mut receiver, replay) = session.subscribe(last);

    let stream = stream! {
        for frame in replay {
            yield Ok::<Event, Infallible>(frame_event(&frame));
        }
        loop {
            match receiver.recv().await {
                Ok(frame) => yield Ok(frame_event(&frame)),
                Err(broadcast::error::RecvError::Lagged(_)) => break,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new().interval(Duration::from_secs(15)).text("ping"),
    ))
}

#[derive(Deserialize)]
struct HistoryQuery {
    #[serde(rename = "sessionId")]
    session_id: String,
    #[serde(rename = "lastSeq")]
    last_seq: Option<u64>,
}

#[derive(Deserialize)]
struct CaptureCreate {
    kind: Option<String>,
    text: Option<String>,
    source: Option<String>,
    #[serde(rename = "filePath")]
    file_path: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    mime: Option<String>,
    bytes: Option<u64>,
}

fn mime_for_path(path: &str) -> &'static str {
    if path.ends_with(".png") {
        "image/png"
    } else if path.ends_with(".webp") {
        "image/webp"
    } else if path.ends_with(".gif") {
        "image/gif"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        "application/octet-stream"
    }
}

fn image_data_urls(store: &Store, capture_ids: &[String]) -> Vec<String> {
    const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
    let mut urls = Vec::new();
    for id in capture_ids {
        let Some(capture) = store.capture(id) else { continue };
        if capture.kind != "image" || capture.file_path.trim().is_empty() {
            continue;
        }
        let file = store.resolve_file(&capture.file_path);
        let Ok(bytes) = std::fs::read(&file) else { continue };
        if bytes.len() > MAX_IMAGE_BYTES {
            continue;
        }
        let mime = if capture.mime.is_empty() {
            mime_for_path(&capture.file_path)
        } else {
            capture.mime.as_str()
        };
        urls.push(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        ));
    }
    urls
}

/// Image metadata embedded in a `user/message` frame. Only paths relative to
/// the data dir are recorded, so a message never depends on a `content://`
/// URI or an external absolute path. Legacy paths that cannot be made relative
/// yield an empty `path`, which the UI renders as a placeholder.
fn capture_attachments(store: &Store, capture_ids: &[String]) -> Vec<Value> {
    let mut attachments = Vec::new();
    for id in capture_ids {
        let Some(capture) = store.capture(id) else { continue };
        if capture.kind != "image" {
            continue;
        }
        let relative = store.public_path(&capture.file_path).unwrap_or_default();
        let mime = if capture.mime.is_empty() {
            mime_for_path(&capture.file_path)
        } else {
            capture.mime.as_str()
        };
        attachments.push(json!({
            "id": &capture.id,
            "path": relative,
            "mime": mime,
            "width": capture.width,
            "height": capture.height,
            "bytes": capture.bytes,
        }));
    }
    attachments
}

fn capture_value(capture: &Capture) -> Value {
    json!({
        "id": capture.id,
        "kind": capture.kind,
        "text": capture.text,
        "source": capture.source,
        "filePath": capture.file_path,
        "width": capture.width,
        "height": capture.height,
        "mime": capture.mime,
        "bytes": capture.bytes,
        "created": capture.created,
    })
}

/// Stores a share/notification/screenshot capture. Captures are local-only and
/// become task material once the user decides to hand one to the agent.
async fn capture_create(
    State(state): State<AppState>,
    Json(body): Json<CaptureCreate>,
) -> Result<Json<Value>, ApiError> {
    let kind = body.kind.unwrap_or_else(|| "text".into());
    if !matches!(kind.as_str(), "text" | "image" | "link" | "notification") {
        return Err(ApiError::bad_request("bad-kind", "unsupported capture kind"));
    }
    let text: String = body.text.unwrap_or_default().trim().chars().take(20_000).collect();
    let file_path = body.file_path.unwrap_or_default();
    if text.is_empty() && file_path.trim().is_empty() {
        return Err(ApiError::bad_request("empty-capture", "capture needs text or a file"));
    }
    let source: String = body
        .source
        .unwrap_or_else(|| "share".into())
        .trim()
        .chars()
        .take(80)
        .collect();
    let capture = Capture {
        id: format!("cap_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
        kind,
        text,
        source: if source.is_empty() { "share".into() } else { source },
        file_path,
        width: body.width.unwrap_or(0),
        height: body.height.unwrap_or(0),
        mime: body.mime.unwrap_or_default().chars().take(80).collect(),
        bytes: body.bytes.unwrap_or(0),
        created: crate::session::now_ms(),
    };
    state.hub.store.insert_capture(&capture);
    log::info!("capture {} ({}) stored", capture.id, capture.kind);
    Ok(ok(capture_value(&capture)))
}

#[derive(Deserialize)]
struct CaptureQuery {
    limit: Option<usize>,
    id: Option<String>,
}

#[derive(Deserialize)]
struct DeleteBody {
    id: String,
    /// Only set when the UI drops an unsent draft; sent messages own their
    /// attachment files and are cleaned up through `message.delete`.
    #[serde(rename = "purgeFile")]
    purge_file: Option<bool>,
}

async fn task_delete(
    State(state): State<AppState>,
    Json(body): Json<DeleteBody>,
) -> Result<Json<Value>, ApiError> {
    if state.hub.store.delete_task(&body.id) {
        Ok(ok(json!({ "deleted": true })))
    } else {
        Err(ApiError::conflict(
            "task-delete-failed",
            "任务不存在或仍在运行",
        ))
    }
}

/// Deletes an attachment's bytes only when no persisted frame still references
/// it. Sent messages own their files, so dropping the capture row alone must
/// never remove them.
fn purge_unreferenced_attachment(store: &Store, capture: &Capture) {
    let Some(relative) = store.public_path(&capture.file_path) else { return };
    if relative.starts_with("attachments/") && !store.attachment_referenced(&relative) {
        store.delete_attachment_files(&[relative]);
    }
}

async fn capture_delete(
    State(state): State<AppState>,
    Json(body): Json<DeleteBody>,
) -> Result<Json<Value>, ApiError> {
    let pending = state.hub.store.capture(&body.id);
    if state.hub.store.delete_capture(&body.id) {
        if body.purge_file.unwrap_or(false) {
            if let Some(capture) = pending {
                purge_unreferenced_attachment(&state.hub.store, &capture);
            }
        }
        Ok(ok(json!({ "deleted": true })))
    } else {
        Err(ApiError::conflict("capture-delete-failed", "捕获不存在"))
    }
}

async fn capture_file(
    State(state): State<AppState>,
    Query(query): Query<CaptureQuery>,
) -> Result<Response, ApiError> {
    let Some(id) = query.id.as_deref() else {
        return Err(ApiError::bad_request("missing-id", "capture id required"));
    };
    let Some(capture) = state.hub.store.capture(id) else {
        return Err(ApiError::not_found(format!("unknown capture {id}")));
    };
    if capture.file_path.trim().is_empty() {
        return Err(ApiError::not_found("capture has no file"));
    }
    let path = state.hub.store.resolve_file(&capture.file_path);
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| ApiError::not_found(format!("cannot read capture: {error}")))?;
    let mime = if capture.mime.is_empty() {
        mime_for_path(&capture.file_path)
    } else {
        capture.mime.as_str()
    };
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(mime)
            .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
    );
    Ok(response)
}

#[derive(Deserialize)]
struct AttachmentQuery {
    path: Option<String>,
}

/// Serves persisted attachment bytes by their data-dir-relative path. This is
/// what history replays use, so rendering never talks to MediaStore.
async fn attachment_file(
    State(state): State<AppState>,
    Query(query): Query<AttachmentQuery>,
) -> Result<Response, ApiError> {
    let Some(path) = query.path.as_deref() else {
        return Err(ApiError::bad_request("missing-path", "attachment path required"));
    };
    let safe = (path.starts_with("attachments/") || path.starts_with("captures/"))
        && !path.contains("..")
        && !path.contains('\\');
    if !safe {
        return Err(ApiError::bad_request("bad-path", "attachment path is not allowed"));
    }
    let file = state.hub.store.root().join(path);
    let bytes = tokio::fs::read(&file)
        .await
        .map_err(|error| ApiError::not_found(format!("cannot read attachment: {error}")))?;
    let mut response = bytes.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(mime_for_path(path)),
    );
    Ok(response)
}

async fn capture_list(
    State(state): State<AppState>,
    Query(query): Query<CaptureQuery>,
) -> Json<Value> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let captures: Vec<Value> =
        state.hub.store.captures(limit).iter().map(capture_value).collect();
    ok(json!({ "captures": captures }))
}

#[derive(Deserialize)]
struct TaskCreate {
    goal: Option<String>,
    #[serde(rename = "captureIds")]
    capture_ids: Option<Vec<String>>,
    executor: Option<String>,
    #[serde(rename = "deadlineSeconds")]
    deadline_seconds: Option<u64>,
    #[serde(rename = "maxSteps")]
    max_steps: Option<u64>,
    #[serde(rename = "parentSessionId")]
    parent_session_id: Option<String>,
}

fn task_value(task: &Task) -> Value {
    json!({
        "id": task.id,
        "goal": task.goal,
        "status": task.status,
        "captureIds": task.capture_ids,
        "executor": task.executor,
        "sessionId": task.session_id,
        "result": task.result,
        "parentSessionId": task.parent_session_id,
        "deadlineAt": task.deadline_at,
        "maxSteps": task.max_steps,
        "steps": task.steps,
        "artifacts": task.artifacts,
        "attempts": task.attempts,
        "retryAt": task.retry_at,
        "created": task.created,
        "updated": task.updated,
    })
}

async fn task_create(
    State(state): State<AppState>,
    Json(body): Json<TaskCreate>,
) -> Result<Json<Value>, ApiError> {
    let mut capture_ids = Vec::new();
    let mut material = String::new();
    for id in body.capture_ids.unwrap_or_default() {
        if let Some(capture) = state.hub.store.capture(&id) {
            if material.is_empty() {
                material = capture.text.clone();
            }
            capture_ids.push(id);
        }
    }
    let mut goal = body.goal.unwrap_or_default().trim().to_string();
    if goal.is_empty() {
        goal = material.trim().chars().take(200).collect();
    }
    if goal.is_empty() {
        return Err(ApiError::bad_request("empty-goal", "task needs a goal or a capture"));
    }
    let goal: String = goal.chars().take(2_000).collect();
    let now = crate::session::now_ms();
    let parent_session_id = match body.parent_session_id {
        Some(id) if !id.trim().is_empty() => id,
        _ => state.hub.current_main_session().id.clone(),
    };
    let task = Task {
        id: format!("task_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
        goal,
        status: "queued".to_string(),
        capture_ids,
        executor: body.executor.unwrap_or_else(|| "local".into()),
        session_id: String::new(),
        result: String::new(),
        parent_session_id,
        deadline_at: {
            let seconds = body.deadline_seconds.unwrap_or(0).clamp(0, 24 * 60 * 60);
            if seconds == 0 {
                0
            } else {
                now + seconds * 1000
            }
        },
        max_steps: body.max_steps.unwrap_or(0).clamp(0, 200),
        steps: 0,
        artifacts: Vec::new(),
        attempts: 0,
        retry_at: 0,
        created: now,
        updated: now,
    };
    state.hub.store.insert_task(&task);
    log::info!("task {} created ({} captures)", task.id, task.capture_ids.len());
    Ok(ok(task_value(&task)))
}

#[derive(Deserialize)]
struct TaskRef {
    #[serde(rename = "taskId")]
    task_id: String,
}

fn arm_deadline(hub: Arc<Hub>, session: Arc<Session>, deadline_at: u64) {
    if deadline_at == 0 {
        return;
    }
    tokio::spawn(async move {
        let now = crate::session::now_ms();
        if deadline_at > now {
            tokio::time::sleep(std::time::Duration::from_millis(deadline_at - now)).await;
        }
        let task_id = session.task_id();
        if task_id.is_empty() {
            return;
        }
        let Some(task) = hub.store.task(&task_id) else { return };
        if task.status != "running" {
            return;
        }
        log::warn!("task {task_id} deadline reached; cancelling");
        session.cancel();
        if let Some(remote) = hub.remote.as_ref() {
            remote.cancel_session(&session.id);
        }
        session.finish_task("timeout");
    });
}

pub async fn dispatch_task(
    hub: &Arc<Hub>,
    task: &Task,
) -> Result<(String, String), ApiError> {
    if task.executor == "remote" {
        let Some(remote) = hub.remote.clone() else {
            return Err(ApiError::bad_request(
                "remote-unavailable",
                "远程派发未启用（需要先配置 SSH）",
            ));
        };
        let session_id = remote
            .dispatch(
                hub.clone(),
                task.clone(),
                image_data_urls(&hub.store, &task.capture_ids),
            )
            .await
            .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, "remote-failed", error))?;
        if let Some(session) = hub.get(&session_id) {
            arm_deadline(hub.clone(), session, task.deadline_at);
        }
        return Ok((session_id, String::new()));
    }

    let title: String = task.goal.replace('\n', " ").chars().take(24).collect();
    let parent_id = if task.parent_session_id.is_empty() {
        hub.current_main_session().id.clone()
    } else {
        task.parent_session_id.clone()
    };
    let session = hub.create_child(
        &parent_id,
        if title.is_empty() { "任务".into() } else { title },
    );
    session.set_task_id(&task.id);
    hub.store.update_task_running(&task.id, &session.id);
    arm_deadline(hub.clone(), session.clone(), task.deadline_at);
    session.publish(
        "task/status",
        json!({
            "taskId": task.id,
            "status": "running",
            "sessionId": session.id,
            "goal": task.goal,
            "executor": task.executor,
            "parentSessionId": parent_id,
        }),
    );

    let mut text = task.goal.clone();
    let mut materials = String::new();
    for capture_id in &task.capture_ids {
        if let Some(capture) = hub.store.capture(capture_id) {
            materials.push_str(&format!(
                "\n\n---\n[{} · {}] {}",
                capture.kind,
                capture.source,
                capture.text
            ));
            if !capture.file_path.is_empty() {
                materials.push_str(&format!("\n（文件：{}）", capture.file_path));
            }
        }
    }
    if !materials.is_empty() {
        text.push_str("\n\n捕获的材料：");
        text.push_str(&materials);
    }

    let message_id = agent::start_turn_with_images(
        hub.clone(),
        session.clone(),
        text,
        uuid::Uuid::new_v4().simple().to_string(),
        image_data_urls(&hub.store, &task.capture_ids),
        capture_attachments(&hub.store, &task.capture_ids),
        None,
    )
    .await?;
    Ok((session.id.clone(), message_id))
}

async fn task_dispatch(
    State(state): State<AppState>,
    Json(body): Json<TaskRef>,
) -> Result<Json<Value>, ApiError> {
    let Some(task) = state.hub.store.task(&body.task_id) else {
        return Err(ApiError::not_found(format!("unknown task {}", body.task_id)));
    };
    if task.status == "running" {
        return Err(ApiError::conflict("task-running", "task is already running"));
    }
    let (session_id, message_id) = dispatch_task(&state.hub, &task).await?;
    Ok(ok(json!({
        "taskId": task.id,
        "sessionId": session_id,
        "messageId": message_id,
        "attempts": task.attempts + 1,
    })))
}

async fn task_dispatch_worker(hub: Arc<Hub>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let now = now_ms();
        let mut task_ids = hub.take_due_tasks(now);
        task_ids.extend(hub.store.due_retry_tasks(now).into_iter().map(|task| task.id));
        for task_id in task_ids {
            let Some(task) = hub.store.task(&task_id) else { continue };
            if task.status == "running" {
                continue;
            }
            if let Err(error) = dispatch_task(&hub, &task).await {
                log::warn!("queued task {task_id} dispatch failed: {}", error.message);
            }
        }
    }
}
async fn task_cancel(
    State(state): State<AppState>,
    Json(body): Json<TaskRef>,
) -> Result<Json<Value>, ApiError> {
    let Some(task) = state.hub.store.task(&body.task_id) else {
        return Err(ApiError::not_found(format!("unknown task {}", body.task_id)));
    };
    if !task.session_id.is_empty() {
        if let Ok(session) = state.hub.require(&task.session_id) {
            session.cancel();
            session.publish(
                "task/status",
                json!({ "taskId": task.id, "status": "cancelled" }),
            );
        }
    }
    state.hub.store.update_task_status(&task.id, "cancelled", "用户取消");
    Ok(ok(json!({ "taskId": task.id, "status": "cancelled" })))
}

async fn task_list(State(state): State<AppState>) -> Json<Value> {
    let tasks: Vec<Value> = state.hub.store.tasks(50).iter().map(task_value).collect();
    ok(json!({ "tasks": tasks }))
}

/// Clears pinned SSH host keys. Used after the user confirms a host key change
/// (or when rotating a test host). The next connection re-runs TOFU.
async fn ssh_forget(State(state): State<AppState>) -> Json<Value> {
    state.hub.store.forget_meta_prefix("ssh.hostkey.");
    log::warn!("pinned SSH host keys cleared");
    ok(json!({ "cleared": true }))
}

async fn ssh_status(State(state): State<AppState>) -> Json<Value> {
    let ssh = state
        .hub
        .machine_pool()
        .and_then(|pool| pool.resolve(None).map(|(_, manager)| manager));
    let value = match ssh {
        Some(ssh) => json!({
            "configured": true,
            "target": ssh.label(),
            "fingerprint": ssh.fingerprint(),
        }),
        None => json!({ "configured": false }),
    };
    ok(value)
}

/// Fixed-command connectivity probe used by the settings screen.
async fn ssh_ping(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let Some(ssh) = state.hub.machine_pool().and_then(|pool| pool.resolve(None).map(|(_, manager)| manager)) else {
        return Err(ApiError::bad_request("ssh-not-configured", "没有配置 SSH 主机"));
    };
    match ssh.exec("whoami", Duration::from_secs(10)).await {
        Ok(result) => Ok(ok(json!({
            "target": ssh.label(),
            "active": ssh.active_host(),
            "fingerprint": ssh.fingerprint(),
            "exitStatus": result.exit_status,
            "output": result.combined(),
        }))),
        Err(error) => Err(ApiError::new(StatusCode::BAD_GATEWAY, "ssh-failed", error)),
    }
}

fn native_ui_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-nearby-ui")
        .and_then(|value| value.to_str().ok())
        == Some("native")
}

fn purge_session_permanently(hub: &Arc<Hub>, session: &Arc<Session>) -> Result<(), ApiError> {
    let summary = session.summary();
    let mut attachments = Vec::new();
    for frame in session.inner.lock().unwrap().frames.clone() {
        if let Some(items) = frame.data.get("attachments").and_then(Value::as_array) {
            for item in items {
                if let Some(path) = item.get("path").and_then(Value::as_str) {
                    if path.starts_with("attachments/") && !attachments.iter().any(|p| p == path) {
                        attachments.push(path.to_string());
                    }
                }
            }
        }
    }
    let log_path = hub.store.root().join("purge-audit.log");
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "purge-audit-failed",
                error.to_string(),
            )
        })?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "purge-audit-failed",
                error.to_string(),
            )
        })?;
    writeln!(
        file,
        "{} purge {} {}",
        crate::session::now_ms(),
        session.id,
        summary.title.replace('\n', " ")
    )
    .map_err(|error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "purge-audit-failed",
            error.to_string(),
        )
    })?;
    hub.purge_session(session);
    for path in attachments {
        if !hub.store.attachment_referenced(&path) {
            hub.store.delete_attachment_files(&[path]);
        }
    }
    Ok(())
}

fn ensure_openable(session: &Arc<Session>) -> Result<(), ApiError> {
    let summary = session.summary();
    if summary.deleted_at > 0 {
        return Err(ApiError::conflict(
            "deleted",
            "该会话已在回收站，请先在设置中恢复",
        ));
    }
    if summary.archived {
        return Err(ApiError::conflict(
            "archived",
            "该会话已归档，请先在设置中恢复",
        ));
    }
    Ok(())
}

async fn history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let session = state.hub.require(&query.session_id)?;
    ensure_openable(&session)?;
    let last = query.last_seq.unwrap_or(0);
    let frames: Vec<Frame> = session
        .inner
        .lock()
        .unwrap()
        .frames
        .iter()
        .filter(|frame| frame.seq > last)
        .cloned()
        .collect();
    Ok(ok(json!({ "frames": frames })))
}

async fn rpc(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let hub = &state.hub;
    match method.as_str() {
        "session.create" => {
            let title = body.get("title").and_then(Value::as_str).unwrap_or("新会话");
            let session = hub.create(title.to_string());
            Ok(ok(serde_json::to_value(session.summary()).unwrap_or_default()))
        }
        "session.list" => {
            let include_archived = body
                .get("includeArchived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let sessions = if include_archived {
                hub.list()
            } else {
                hub.list_active()
            };
            Ok(ok(serde_json::to_value(sessions).unwrap_or_default()))
        }
        "session.set_main" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let previous = hub.current_main_session();
            let target = state.hub.set_main_session(&session.id)?;
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                &previous.id,
                "set_main",
                &target.id,
                &previous.id,
                &target.id,
            );
            Ok(ok(json!({
                "sessionId": target.id,
                "previousMainSessionId": previous.id,
                "summary": target.summary(),
            })))
        }
        "session.digest" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let mut opts = DigestOptions::default();
            opts.offset = body
                .get("offset")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            opts.limit = body
                .get("limit")
                .or_else(|| body.get("tail"))
                .and_then(Value::as_u64)
                .unwrap_or(DIGEST_SEGMENT_DEFAULT as u64) as usize;
            opts.recent = body
                .get("recent")
                .and_then(Value::as_u64)
                .unwrap_or(DIGEST_RECENT_DEFAULT as u64) as usize;
            opts.recent_chars = body
                .get("recentChars")
                .and_then(Value::as_u64)
                .unwrap_or(DIGEST_RECENT_CHARS_DEFAULT as u64) as usize;
            opts.max_chars = (hub.config.tool_output_chars.max(2_000) as usize)
                .min(DIGEST_MAX_CHARS);
            Ok(ok(session_digest_value(&hub, &session, &opts)))
        }
        "session.handoff" => {
            let from = hub.require(
                body.get("fromSessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let from_id = from.id.clone();
            let from_title = from.summary().title;
            let target = hub.create(format!("接管 · {from_title}"));
            target.push_message(json!({
                "role": "system",
                "content": format!(
                    "[主会话接管] 你是新的主会话。之前的历史保存在会话 {from_id}（{from_title}）中，没有自动灌入本会话。先调用 session_digest(sessionId=\"{from_id}\") 扫分段摘要，再按需用 session_read_messages 深读关键段落；不要假装记得未读取的内容。"
                ),
            }));
            hub.set_main_session(&target.id)?;
            let prompt = format!(
                "请用 session_digest 了解会话 {from_id} 的历史，然后告诉我你已知悉哪些关键信息。"
            );
            let hub_for_turn = state.hub.clone();
            let target_for_turn = target.clone();
            let prompt_for_turn = prompt.clone();
            tokio::spawn(async move {
                let _ = crate::agent::start_turn(
                    hub_for_turn,
                    target_for_turn,
                    prompt_for_turn,
                    uuid::Uuid::new_v4().simple().to_string(),
                )
                .await;
            });
            Ok(ok(json!({
                "sessionId": target.id,
                "fromSessionId": from_id,
                "prompt": prompt,
                "summary": target.summary(),
            })))
        }
        "plan.list" => Ok(ok(json!({
            "plans": hub.store.plans().iter().map(|plan| plan_json(&hub, plan)).collect::<Vec<_>>()
        }))),
        "plan.delete" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                return Err(ApiError::bad_request("missing-plan", "id is required"));
            }
            state.hub.store.delete_plan(id);
            Ok(ok(json!({ "id": id, "deleted": true })))
        }        "plan.add" | "plan.update" | "plan.section" => {
            let actor_id = body
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| hub.current_main_session().id.clone());
            let actor = hub.require(&actor_id)?;
            if !hub.is_current_main(&actor.id) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "main-only",
                    "只有主会话可以维护全局计划",
                ));
            }
            if method == "plan.add" {
                let text = body
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if text.is_empty() {
                    return Err(ApiError::bad_request("plan-text", "计划内容不能为空"));
                }
                let section = normalize_plan_section(
                    body.get("section").and_then(Value::as_str).unwrap_or("planned"),
                );
                let now = crate::session::now_ms();
                let plan = crate::store::Plan {
                    id: format!("plan_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                    text,
                    section: section.to_string(),
                    note: body.get("note").and_then(Value::as_str).unwrap_or("").to_string(),
                    invalidated_reason: String::new(),
                    source_session: body
                        .get("sourceSession")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    created_at: now,
                    updated_at: now,
                };
                hub.store.insert_plan(&plan);
                return Ok(ok(plan_json(&hub, &plan)));
            }
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            let section = body
                .get("section")
                .and_then(Value::as_str)
                .map(normalize_plan_section);
            if !hub.store.update_plan(
                id,
                body.get("text").and_then(Value::as_str),
                section,
                body.get("note").and_then(Value::as_str),
            ) {
                return Err(ApiError::not_found("计划不存在"));
            }
            let plan = hub.store.plans().into_iter().find(|plan| plan.id == id);
            Ok(ok(plan.map(|plan| plan_json(&hub, &plan)).unwrap_or(Value::Null)))
        }
        "step.list" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            Ok(ok(json!({
                "sessionId": session.id,
                "steps": hub.store.steps(&session.id).iter().map(step_json).collect::<Vec<_>>()
            })))
        }
        "step.add" | "step.update" | "step.done" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            if method == "step.add" {
                let text = body
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if text.is_empty() {
                    return Err(ApiError::bad_request("step-text", "进度内容不能为空"));
                }
                let status = normalize_step_status(
                    body.get("status").and_then(Value::as_str).unwrap_or("todo"),
                );
                let index = hub.store.add_step(&session.id, &text, status);
                return Ok(ok(json!({
                    "sessionId": session.id,
                    "idx": index,
                    "text": text,
                    "status": status,
                })));
            }
            let index = body.get("idx").and_then(Value::as_i64).unwrap_or(-1);
            let status = if method == "step.done" {
                Some(if body.get("done").and_then(Value::as_bool).unwrap_or(true) {
                    "done"
                } else {
                    "todo"
                })
            } else {
                body.get("status").and_then(Value::as_str).map(normalize_step_status)
            };
            if !hub.store.update_step(
                &session.id,
                index,
                body.get("text").and_then(Value::as_str),
                status,
            ) {
                return Err(ApiError::not_found("会话进度不存在"));
            }
            Ok(ok(json!({ "sessionId": session.id, "idx": index, "updated": true })))
        }
        "session.pin" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let pinned = body.get("pinned").and_then(Value::as_bool).unwrap_or(false);
            session.set_pinned(pinned);
            Ok(ok(
                serde_json::to_value(session.summary()).unwrap_or_default()
            ))
        }
        "session.rename" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let title = body
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                return Err(ApiError::bad_request("empty-title", "title is required"));
            }
            let title: String = title.chars().take(80).collect();
            let before = session.summary().title;
            session.set_title(&title);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                &body
                    .get("actorSessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| state.hub.current_main_session().id.clone()),
                "rename",
                &session.id,
                &before,
                &title,
            );
            Ok(ok(
                serde_json::to_value(session.summary()).unwrap_or_default()
            ))
        }
        "session.archive" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let archived = body.get("archived").and_then(Value::as_bool).unwrap_or(true);
            let before = if session.summary().archived { "1" } else { "0" };
            session.set_archived(archived);
            if archived {
                state.hub.current_main_session();
            }
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                &body
                    .get("actorSessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| state.hub.current_main_session().id.clone()),
                "archive",
                &session.id,
                before,
                if archived { "1" } else { "0" },
            );
            Ok(ok(
                serde_json::to_value(session.summary()).unwrap_or_default()
            ))
        }
        "session.delete" => {
            if !native_ui_request(&headers) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "user-only",
                    "删除会话只能由用户在设置页手动确认",
                ));
            }
            if !body.get("confirmed").and_then(Value::as_bool).unwrap_or(false) {
                return Err(ApiError::bad_request(
                    "confirm-required",
                    "删除会话需要二次确认",
                ));
            }
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            if hub.is_current_main(&session.id) {
                return Err(ApiError::bad_request(
                    "main-protected",
                    "主会话不能删除；可以归档或清空上下文",
                ));
            }
            let id = session.id.clone();
            purge_session_permanently(&state.hub, &session)?;
            Ok(ok(json!({ "id": id, "deleted": true })))
        }
        "session.restore_archived" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            session.set_archived(false);
            Ok(ok(
                serde_json::to_value(session.summary()).unwrap_or_default()
            ))
        }
        "session.archived" => {
            let sessions: Vec<Arc<Session>> =
                state.hub.sessions.lock().unwrap().values().cloned().collect();
            let mut archived = Vec::new();
            for session in sessions {
                let summary = session.summary();
                if summary.kind == "repair" || !summary.archived || summary.deleted_at > 0 {
                    continue;
                }
                archived.push(json!({
                    "sessionId": summary.id,
                    "title": summary.title,
                    "kind": summary.kind,
                    "updatedAt": summary.updated_at,
                    "archivedAt": summary.archived_at,
                    "messages": session.messages().len(),
                }));
            }
            Ok(ok(json!({ "archived": archived })))
        }
        "session.restore_all" => {
            let sessions: Vec<Arc<Session>> =
                state.hub.sessions.lock().unwrap().values().cloned().collect();
            let mut restored = 0usize;
            for session in sessions {
                let summary = session.summary();
                if summary.kind == "repair" || !summary.archived || summary.deleted_at > 0 {
                    continue;
                }
                session.set_archived(false);
                restored += 1;
            }
            Ok(ok(json!({ "restored": restored })))
        }
        "session.delete_archived_all" => {
            if !native_ui_request(&headers) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "user-only",
                    "清空已归档只能由用户在设置页手动确认",
                ));
            }
            if !body.get("confirmed").and_then(Value::as_bool).unwrap_or(false) {
                return Err(ApiError::bad_request(
                    "confirm-required",
                    "清空已归档需要二次确认",
                ));
            }
            let sessions: Vec<Arc<Session>> =
                state.hub.sessions.lock().unwrap().values().cloned().collect();
            let mut deleted = Vec::new();
            for session in sessions {
                let summary = session.summary();
                if summary.kind == "repair" || !summary.archived || summary.deleted_at > 0 {
                    continue;
                }
                deleted.push(session.id.clone());
                purge_session_permanently(&state.hub, &session)?;
            }
            Ok(ok(json!({ "deleted": deleted })))
        }
        "session.undo" => {
            let actor = body
                .get("actorSessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| state.hub.current_main_session().id.clone());
            let Some(entry) = state.hub.store.last_audit(&actor) else {
                return Err(ApiError::not_found("没有可撤销的操作"));
            };
            let session = state.hub.require(&entry.target)?;
            match entry.action.as_str() {
                "rename" => session.set_title(&entry.before),
                "archive" => session.set_archived(entry.before == "1"),
                _ => {}
            }
            state.hub.store.delete_audit(&entry.id);
            Ok(ok(json!({
                "action": entry.action,
                "target": entry.target,
                "undone": true,
            })))
        }
        "session.merge" => {            let source = hub.require(
                body.get("sourceSessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let target = hub.require(
                body.get("targetSessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let actor = body
                .get("actorSessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| state.hub.current_main_session().id.clone());
            Ok(ok(merge_sessions(&state.hub, &source, &target, &actor)?))
        }
        "session.repair_mode" | "session.safe_mode" => {
            let requested = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let target = if requested.kind() == "repair" {
                let parent = requested.summary().parent_id;
                if parent.is_empty() {
                    requested
                } else {
                    hub.require(&parent).unwrap_or(requested)
                }
            } else {
                requested
            };
            let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if enabled {
                let backup = backup_session(&state.hub, &target, "repair")?;
                let doctor = target.doctor(true);
                let repair_session = state
                    .hub
                    .repair_session_for(&target.id)
                    .unwrap_or_else(|| {
                        state.hub.create_repair_session(
                            &target.id,
                            format!("修复 · {}", target.summary().title),
                        )
                    });
                let diagnosis = diagnose_sessions(&state.hub);
                repair_session.project("repairDiagnosis", json!(diagnosis));
                repair_session.publish(
                    "repair/diagnosis",
                    json!({ "text": diagnosis }),
                );
                state.hub.set_repair_mode(true);
                state.hub.store.record_audit(
                    &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                    body.get("actorSessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("user"),
                    "repair_mode_on",
                    &target.id,
                    "off",
                    &repair_session.id,
                );
                return Ok(ok(json!({
                    "sessionId": target.id,
                    "repairSessionId": repair_session.id,
                    "safeMode": true,
                    "repairMode": true,
                    "global": true,
                    "backup": backup,
                    "doctor": doctor,
                    "diagnosis": diagnosis,
                })));
            }

            let repairs: Vec<Arc<Session>> = state
                .hub
                .sessions
                .lock()
                .unwrap()
                .values()
                .filter(|session| session.inner.lock().unwrap().kind == "repair")
                .cloned()
                .collect();
            let mut backups = Vec::new();
            for repair in &repairs {
                if let Ok(name) = backup_session(&state.hub, repair, "repair-session") {
                    backups.push(name);
                }
            }
            let cleaned = state.hub.purge_repair_sessions();
            state.hub.set_repair_mode(false);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                "repair_mode_off",
                &target.id,
                "on",
                "off",
            );
            Ok(ok(json!({
                "sessionId": target.id,
                "safeMode": false,
                "repairMode": false,
                "global": true,
                "backups": backups,
                "cleaned": cleaned,
            })))
        }
        "session.backup" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let name = backup_session(&state.hub, &session, "manual")?;
            Ok(ok(json!({ "sessionId": session.id, "backup": name })))
        }
        "session.backups" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let backups = list_session_backups(&state.hub, &session.id);
            Ok(ok(json!({
                "sessionId": session.id,
                "backups": backups,
                "count": backups.len(),
            })))
        }
        "session.restore_latest" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let Some(path) = latest_session_backup(&state.hub, &session.id) else {
                return Err(ApiError::not_found("没有可用备份"));
            };
            let raw = std::fs::read_to_string(&path).map_err(|error| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "restore-failed",
                    error.to_string(),
                )
            })?;
            let value: Value = serde_json::from_str(&raw).map_err(|error| {
                ApiError::bad_request("bad-backup", format!("备份损坏：{error}"))
            })?;
            let Some(messages) = value.get("messages").and_then(Value::as_array) else {
                return Err(ApiError::bad_request("bad-backup", "备份缺少 messages"));
            };
            session.replace_messages(messages);
            state.hub.set_repair_mode(true);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                "restore_backup",
                &session.id,
                path.file_name().and_then(|name| name.to_str()).unwrap_or(""),
                "restored",
            );
            Ok(ok(json!({
                "sessionId": session.id,
                "backup": path.file_name().and_then(|name| name.to_str()).unwrap_or(""),
                "messages": messages.len(),
                "safeMode": true,
            })))
        }
        "memory.extract" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let candidates = extract_memories(&state.hub, &session);
            Ok(ok(json!({ "candidates": candidates, "sessionId": session.id })))
        }
        "memory.summarize" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let summary = summarize_session(&state.hub, &session);
            let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            state
                .hub
                .store
                .replace_session_memory(&id, &session.id, &summary);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                "memory_summarize",
                &session.id,
                "",
                &summary,
            );
            Ok(ok(json!({
                "id": id,
                "sessionId": session.id,
                "text": summary,
                "scope": "session",
            })))
        }
        "memory.list" => {
            let status = body.get("status").and_then(Value::as_str);
            let entries: Vec<Value> = state
                .hub
                .store
                .memories(status)
                .into_iter()
                .map(|memory| {
                    json!({
                        "id": memory.id,
                        "scope": memory.scope,
                        "text": memory.text,
                        "status": memory.status,
                        "sourceSessionId": memory.source_session,
                        "confidence": memory.confidence,
                    })
                })
                .collect();
            Ok(ok(json!({ "memories": entries })))
        }
        "memory.search" => {
            let query = body.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
            let entries: Vec<Value> = state
                .hub
                .store
                .search_memories(query, limit)
                .into_iter()
                .map(|memory| {
                    json!({
                        "id": memory.id,
                        "scope": memory.scope,
                        "text": memory.text,
                        "status": memory.status,
                        "sourceSessionId": memory.source_session,
                    })
                })
                .collect();
            Ok(ok(json!({ "memories": entries, "query": query })))
        }
        "memory.approve" | "memory.reject" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            let status = if method == "memory.approve" { "active" } else { "rejected" };
            state.hub.store.set_memory_status(id, status);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                if status == "active" { "memory_approve" } else { "memory_reject" },
                id,
                "candidate",
                status,
            );
            Ok(ok(json!({ "id": id, "status": status })))
        }
        "memory.write" => {
            let text = body.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if text.is_empty() {
                return Err(ApiError::bad_request("empty-memory", "text is required"));
            }
            let scope = body.get("scope").and_then(Value::as_str).unwrap_or("global");
            let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            state
                .hub
                .store
                .insert_memory(&id, scope, &text, "active", "", 0.9);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                "memory_write",
                &id,
                "",
                &text,
            );
            Ok(ok(json!({ "id": id, "scope": scope, "text": text, "status": "active" })))
        }
        "memory.forget" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            state.hub.store.delete_memory(id);
            state.hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                body.get("actorSessionId")
                    .and_then(Value::as_str)
                    .unwrap_or("user"),
                "memory_forget",
                id,
                "active",
                "deleted",
            );
            Ok(ok(json!({ "id": id, "deleted": true })))
        }
        "session.doctor" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let repair = body.get("repair").and_then(Value::as_bool).unwrap_or(true);
            if repair {
                let _ = backup_session(&state.hub, &session, "doctor")?;
            }
            let result = session.doctor(repair);
            if repair && !validate_session_history(&session) {
                if let Ok(_) = restore_latest_backup(&state.hub, &session) {
                    publish_rollback(&session, "doctor 校验未通过");
                }
                return Ok(ok(json!({
                    "sessionId": session.id,
                    "rolledBack": true,
                    "message": "本次修复未生效，已自动回滚",
                })));
            }
            Ok(ok(result))
        }
        "session.compact" => {
            let session = hub.require(
                body.get("sessionId").and_then(Value::as_str).unwrap_or(""),
            )?;
            let _ = backup_session(&state.hub, &session, "compact")?;
            let target = state.hub.config.context_window.saturating_mul(55) / 100;
            let regenerate = body.get("regenerate").and_then(Value::as_bool).unwrap_or(false);
            let dropped = if regenerate {
                session.compaction_prompt_all(target)
            } else {
                session.compaction_prompt(target)
            };
            let mut summary: Option<String> = None;
            let model_used = state.hub.config.model.clone();
            if let Some(prompt) = dropped.as_deref() {
                session.publish(
                    "context/summarizing",
                    json!({ "active": true, "message": "正在总结历史…" }),
                );
                match crate::context::summarize_with_model(&state.hub.config, prompt).await {
                    Ok(generated) => summary = Some(generated),
                    Err(error) => {
                        session.publish(
                            "context/summarizing",
                            json!({ "active": false, "error": &error }),
                        );
                        return Err(ApiError::new(
                            StatusCode::BAD_GATEWAY,
                            "summary-failed",
                            format!("摘要失败：{error}，历史未改动"),
                        ));
                    }
                }
                session.publish(
                    "context/summarizing",
                    json!({ "active": false }),
                );
            }
            let report = match summary {
                Some(summary) => {
                    if regenerate {
                        session.clear_compaction();
                    }
                    session.compact_now_with(target, summary, &model_used)
                }
                None => crate::context::CompactReport::default(),
            };
            if report.compacted {
                session.publish(
                    "context/compacted",
                    json!({
                        "before": report.before_tokens,
                        "after": report.after_tokens,
                        "boundarySeq": report.boundary,
                        "droppedCount": report.dropped_messages,
                        "summaryText": report.summary,
                        "forced": true,
                        "source": "model",
                        "model": model_used,
                    }),
                );
            }
            Ok(ok(json!({
                "sessionId": session.id,
                "compacted": report.compacted,
                "beforeTokens": report.before_tokens,
                "afterTokens": report.after_tokens,
                "boundarySeq": report.boundary,
                "droppedCount": report.dropped_messages,
                "summaryText": report.summary,
                "contextWindow": state.hub.config.context_window,
                "model": model_used,
            })))
        }
        "ssh.machines" => {
            let value = state
                .hub.machine_pool()
                .map(|pool| pool.list_value())
                .unwrap_or_else(|| json!([]));
            Ok(ok(value))
        }
        "ssh.use" => {
            let selector = body.get("machine").and_then(Value::as_str).unwrap_or("");
            let pool = state
                .hub.machine_pool()
                .ok_or_else(|| ApiError::bad_request("ssh-not-configured", "没有配置 SSH 机器"))?;
            let id = pool.use_machine(selector).map_err(|error| {
                ApiError::not_found(error)
            })?;
            Ok(ok(json!({ "machineId": id })))
        }
        "machines.reload" => {
            let machines = crate::config::machines_from_value(&body);
            crate::ssh::MachineManager::validate(&machines, &state.hub.config.data_dir)
                .map_err(|error| ApiError::bad_request("machines-invalid", error))?;
            let new_pool = crate::ssh::MachineManager::new(
                &machines,
                state.hub.store.clone(),
                &state.hub.config.data_dir,
            ).map(Arc::new);
            state.hub.replace_machine_pool(new_pool.clone());
            let value = new_pool
                .as_ref()
                .map(|pool| pool.list_value())
                .unwrap_or_else(|| json!([]));
            Ok(ok(json!({ "machines": value, "reloaded": true })))
        }
        "schedule.create" => {
            let text = body
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() {
                return Err(ApiError::bad_request("empty-schedule", "text is required"));
            }
            let delay = body
                .get("delaySecs")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .unwrap_or(60);
            let every = body
                .get("everySecs")
                .and_then(Value::as_u64)
                .filter(|value| *value >= 60)
                .unwrap_or(0);
            let now = now_ms();
            let next = now + if every > 0 { every } else { delay } * 1000;
            let id = format!("sch_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
            state
                .hub
                .store
                .create_schedule(&id, &text, next, every, now);
            Ok(ok(json!({
                "id": id,
                "text": text,
                "nextAt": next,
                "everySecs": every,
            })))
        }
        "schedule.list" => {
            let schedules: Vec<Value> = state
                .hub
                .store
                .schedules()
                .into_iter()
                .map(|schedule| {
                    json!({
                        "id": schedule.id,
                        "text": schedule.text,
                        "nextAt": schedule.next_at,
                        "everySecs": schedule.every_secs,
                        "enabled": schedule.enabled,
                    })
                })
                .collect();
            Ok(ok(json!({ "schedules": schedules })))
        }
        "schedule.enable" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            let Some(schedule) = state.hub.store.schedules().into_iter().find(|item| item.id == id) else {
                return Err(ApiError::not_found(format!("unknown schedule {id}")));
            };
            let now = now_ms();
            let seconds = if schedule.every_secs > 0 { schedule.every_secs } else { 60 };
            state.hub.store.enable_schedule(id, now + seconds * 1000);
            Ok(ok(json!({ "id": id, "enabled": true })))
        }        "schedule.cancel" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            state.hub.store.disable_schedule(id);
            Ok(ok(json!({ "id": id, "cancelled": true })))
        }
        "task.retry" => {
            let task_id = body.get("taskId").and_then(Value::as_str).unwrap_or("");
            let Some(task) = state.hub.store.task(task_id) else {
                return Err(ApiError::not_found(format!("unknown task {task_id}")));
            };
            if task.status == "running" {
                return Err(ApiError::conflict("task-running", "task is already running"));
            }
            let (session_id, message_id) = dispatch_task(&state.hub, &task).await?;
            Ok(ok(json!({
                "taskId": task.id,
                "sessionId": session_id,
                "messageId": message_id,
                "attempts": task.attempts + 1,
            })))
        }
        "session.prompt" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            ensure_openable(&session)?;
            let text = body.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if text.is_empty() {
                return Err(ApiError::bad_request("empty-prompt", "text is required"));
            }
            session.clear_resumable();
            let rpc_id = body
                .get("rpcId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
            let capture_ids: Vec<String> = body
                .get("captureIds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            if let Some(remote) = hub.remote.as_ref() {
                if remote.has_session(&session.id) {
                    if remote.send_prompt(&session.id, &text, &rpc_id) {
                        return Ok(ok(json!({ "messageId": null, "rpcId": rpc_id })));
                    }
                    return Err(ApiError::conflict(
                        "remote-closed",
                        "远程会话已断开，无法继续提问",
                    ));
                }
            }
            let (message_id, queued) = agent::submit_prompt(
                hub.clone(),
                session,
                text,
                rpc_id.clone(),
                image_data_urls(&hub.store, &capture_ids),
                capture_attachments(&hub.store, &capture_ids),
                // Optional per-turn model pin (the voice page sends qwen-flash).
                body.get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string),
            )
            .await?;
            Ok(ok(json!({
                "messageId": message_id,
                "rpcId": rpc_id,
                "queued": queued,
            })))
        }
        "approval.respond" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            let id = body.get("approvalId").and_then(Value::as_str).unwrap_or("");
            let approved = body.get("approved").and_then(Value::as_bool).unwrap_or(false);
            let found = session.resolve_approval(id, approved);
            Ok(ok(json!({ "resolved": found, "approved": approved })))
        }        "session.resume" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            if session.summary().running {
                return Err(ApiError::conflict("resume-running", "会话正在运行"));
            }
            let prompt = session
                .resume_prompt()
                .unwrap_or_else(|| "请继续上一轮被中断的任务。".into());
            session.attach_interrupted_tool_results();
            let Some(point) = session.take_resumable() else {
                return Err(ApiError::bad_request("not-resumable", "该会话没有可继续的中断"));
            };
            let message_id = match crate::agent::start_turn(
                hub.clone(),
                session.clone(),
                prompt,
                uuid::Uuid::new_v4().simple().to_string(),
            )
            .await
            {
                Ok(id) => {
                    session.clear_resumable();
                    id
                }
                Err(error) => {
                    session.set_resumable(point);
                    return Err(error);
                }
            };
            Ok(ok(json!({ "messageId": message_id, "interruptPoint": point.label() })))
        }        "session.cancel" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            if let Some(remote) = hub.remote.as_ref() {
                if remote.cancel_session(&session.id) {
                    session.cancel();
                    return Ok(ok(json!({ "cancelled": true, "remote": true })));
                }
            }
            session.cancel();
            Ok(ok(json!({ "cancelled": true })))
        }
        "capture.delete" => {
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            let purge = body.get("purgeFile").and_then(Value::as_bool).unwrap_or(false);
            let pending = hub.store.capture(id);
            if !hub.store.delete_capture(id) {
                return Err(ApiError::conflict("capture-delete-failed", "捕获不存在"));
            }
            if purge {
                if let Some(capture) = pending {
                    purge_unreferenced_attachment(&hub.store, &capture);
                }
            }
            Ok(ok(json!({ "deleted": true })))
        }
        "message.delete" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            let message_id = body.get("messageId").and_then(Value::as_str).unwrap_or("");
            if message_id.is_empty() {
                return Err(ApiError::bad_request("missing-message", "messageId is required"));
            }
            let paths = session.delete_user_message(message_id)?;
            let mut deleted = Vec::new();
            for path in paths {
                if !hub.store.attachment_referenced(&path) {
                    deleted.push(path);
                }
            }
            hub.store.delete_attachment_files(&deleted);
            log::info!("message {message_id} deleted ({} attachment(s))", deleted.len());
            Ok(ok(json!({ "deleted": true, "files": deleted })))
        }
        "question.respond" => {
            let session = hub.require(body.get("sessionId").and_then(Value::as_str).unwrap_or(""))?;
            let answers = body.get("answers").cloned().unwrap_or_else(|| json!({}));
            if !answers.is_object() {
                return Err(ApiError::bad_request("bad-answers", "answers must be an object"));
            }
            let cancelled = body.get("cancelled").and_then(Value::as_bool).unwrap_or(false);
            session.respond(
                body.get("questionId").and_then(Value::as_str).unwrap_or(""),
                json!({ "answers": answers, "cancelled": cancelled }),
            )?;
            Ok(ok(json!({ "accepted": true })))
        }
        "mesh.set" => {
            let enabled = body
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !enabled {
                let stopped = mesh_disable(&state).await;
                return Ok(ok(json!({ "enabled": false, "stopped": stopped })));
            }
            let port = body
                .get("port")
                .and_then(Value::as_u64)
                .map(|value| value as u16)
                .filter(|value| *value >= 1024)
                .unwrap_or(state.hub.config.mesh_port);
            let bind = body
                .get("bind")
                .and_then(Value::as_str)
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
                .or_else(|| state.hub.config.mesh_bind.trim().parse::<IpAddr>().ok());
            match mesh_enable(&state, port, bind).await {
                Ok(addr) => Ok(ok(json!({
                    "enabled": true,
                    "addr": addr.to_string(),
                    "port": addr.port(),
                }))),
                Err(error) => Ok(ok(json!({ "enabled": false, "error": error }))),
            }
        }
        "mesh.status" => {
            let (enabled, addr) = match state.mesh.lock().unwrap().as_ref() {
                Some(handle) => (true, handle.addr.to_string()),
                None => (false, String::new()),
            };
            Ok(ok(json!({
                "enabled": enabled,
                "addr": addr,
                "port": state.hub.config.mesh_port,
            })))
        }
        "pair.code" => {
            // Read-only view of the Host's one code. Never generate here: a
            // second code is exactly the UX bug this share fixes.
            let (code, expires_in) = match state.pair_code.read() {
                Some(shared) if state.hub.config.rhost_enabled => {
                    (shared.code.clone(), shared.expires_in_secs())
                }
                _ => (String::new(), 0),
            };
            let paired = state.pairing.paired.lock().unwrap().len();
            let mesh = state.mesh.lock().unwrap().as_ref().is_some();
            Ok(ok(json!({
                "code": code,
                "expiresIn": expires_in,
                "paired": paired,
                "mesh": mesh,
            })))
        }
        "pair.reset" => {
            // The Rust Host owns the pairing record and the long-lived token:
            // ask it first (it clears `pairing.json`, rotates the token and the
            // code), then clean the legacy encrypted prefs blob.
            let host_rotated = rotate_shared_code(&state).await;
            state.pairing.paired.lock().unwrap().clear();
            if host_rotated {
                match state.shared_pairing.read() {
                    Some(snapshot) if !snapshot.token.trim().is_empty() => {
                        *state.pairing.token.lock().unwrap() = snapshot.token;
                    }
                    _ => state.pairing.token.lock().unwrap().clear(),
                }
            } else {
                // Host not running: delete the durable document so the old
                // token cannot come back on the next Host start, and stop
                // accepting the old bearer immediately.
                if let Err(error) = state.shared_pairing.remove() {
                    log::warn!("[pair] cannot remove rhost/pairing.json: {error}");
                }
                state.pairing.token.lock().unwrap().clear();
            }
            // The prefs are not authoritative any more; clearing them is best
            // effort so a downgrade cannot resurrect the old pairing.
            let legacy = match reset_pairing_records(&state).await {
                Ok(token) => token,
                Err(error) => {
                    log::warn!("[pair] legacy prefs reset failed: {error:?}");
                    None
                }
            };
            let token_rotated = host_rotated || legacy.is_some();
            log::info!(
                "[pair] unpair all computers: records cleared, code_rotated={host_rotated} token_rotated={token_rotated}"
            );
            Ok(ok(json!({
                "unpaired": true,
                "paired": 0,
                "codeRotated": host_rotated,
                "tokenRotated": token_rotated,
                "tokensKept": false,
            })))
        }
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "unknown-method", method)),
    }
}

/// Builds the shared state and starts the background workers once. Both the
/// loopback listener and the mesh listener share this state (and the token).
fn initial_state(token: String, hub: Arc<Hub>) -> AppState {
    let queue = Arc::new(TriggerQueue::new());
    let worker_hub = hub.clone();
    let worker_queue = queue.clone();
    tokio::spawn(trigger_worker(worker_queue, worker_hub));
    let scheduler_hub = hub.clone();
    let scheduler_queue = queue.clone();
    tokio::spawn(schedule_worker(scheduler_queue, scheduler_hub));
    let task_worker_hub = hub.clone();
    tokio::spawn(task_dispatch_worker(task_worker_hub));
    // The Host owns the pairing record and token. Read them once here so a
    // restart reloads the same pairing; the legacy boot config (the encrypted
    // Android prefs) is only the migration fallback when no document exists.
    let rhost_dir = std::path::PathBuf::from(&hub.config.data_dir).join("rhost");
    let shared_pairing = SharedPairing::new(rhost_dir.clone());
    let boot_pairing = match shared_pairing.read() {
        Some(snapshot) if !snapshot.token.trim().is_empty() => snapshot,
        _ => PairingSnapshot {
            token: hub.config.pair_token.clone(),
            devices: hub.config.paired_devices.clone(),
        },
    };
    let pairing = PairingState {
        token: Arc::new(StdMutex::new(boot_pairing.token.clone())),
        paired: Arc::new(StdMutex::new(boot_pairing.devices.clone())),
        attempts: Arc::new(StdMutex::new(HashMap::new())),
    };
    let pair_code = Arc::new(SharedPairCode::new(rhost_dir.clone()));
    let control = ControlPolicy::new(rhost_dir);
    AppState {
        hub,
        token: Arc::new(token),
        queue,
        seen: Arc::new(StdMutex::new(HashMap::new())),
        mesh: Arc::new(StdMutex::new(None)),
        pairing,
        pair_code,
        shared_pairing,
        control,
    }
}

/// Routes shared by both transports. Each caller adds its own auth layer so the
/// loopback API can keep cookie/`/auth` semantics while the mesh port enforces
/// bearer-only auth.
fn base_router(config: &Config) -> Router<AppState> {
    let index = format!("{}/index.html", config.web_dir);
    let static_files = ServeDir::new(&config.web_dir).not_found_service(ServeFile::new(index));

    Router::new()
        .route("/auth", get(auth))
        .route("/api/device", get(device))
        .route("/api/pair/claim", post(pair_claim))
        .route("/api/health", get(|| async { ok(json!({ "ok": true })) }))
        .route("/api/bootstrap", get(bootstrap))
        .route("/api/trigger", post(trigger))
        .route("/api/trigger.queue", get(trigger_queue))
        .route("/api/events", get(events))
        .route("/api/session.history", get(history))
        .route("/api/capture.create", post(capture_create))
        .route("/api/capture.list", get(capture_list))
        .route("/api/capture.file", get(capture_file))
        .route("/api/capture.delete", post(capture_delete))
        .route("/api/attachment.file", get(attachment_file))
        .route("/api/task.create", post(task_create))
        .route("/api/task.dispatch", post(task_dispatch))
        .route("/api/task.cancel", post(task_cancel))
        .route("/api/task.list", get(task_list))
        .route("/api/task.delete", post(task_delete))
        .route("/api/ssh.status", get(ssh_status))
        .route("/api/ssh.ping", post(ssh_ping))
        .route("/api/ssh.forget", post(ssh_forget))
        .route("/api/{method}", post(rpc))
        .fallback_service(static_files)
}

fn loopback_router(config: &Config, state: AppState) -> Router {
    base_router(config)
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

fn mesh_router(state: &AppState) -> Router {
    base_router(&state.hub.config)
        // Mesh-only: the desktop reads this phone's live grant for itself over
        // `10.144.0.3:17873`. It sits outside `/api/` so `mesh_guard` does not
        // gate it on the very document it reports.
        .route("/peers/api/self", get(peers_self))
        .layer(middleware::from_fn_with_state(state.clone(), mesh_guard))
        .with_state(state.clone())
}

pub fn router(config: &Config, token: String, hub: Arc<Hub>) -> Router {
    loopback_router(config, initial_state(token, hub))
}

/// Serves until the listener closes. The caller binds the listener so it can
/// report the ephemeral port to the Android layer before requests arrive.
pub async fn run(config: Config, token: String, listener: TcpListener) -> anyhow::Result<()> {
    let store = Arc::new(Store::open(&config.data_dir)?);
    for (index, machine) in config.machines.iter().enumerate() {
        let hosts_json = serde_json::to_string(
            &machine
                .hosts
                .iter()
                .map(|host| {
                    serde_json::json!({
                        "label": host.label,
                        "host": host.host,
                        "port": host.port,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".into());
        store.upsert_machine(&crate::store::StoredMachine {
            id: machine.id.clone(),
            name: machine.name.clone(),
            hosts_json,
            user: machine.user.clone(),
            key_ref: machine.key_ref.clone(),
            password_ref: machine.password_ref.clone(),
            platform: machine.platform.clone(),
            shell: machine.shell.clone(),
            ordinal: index as i64,
            created_at: crate::session::now_ms(),
        });
    }
    let ssh_pool = crate::ssh::MachineManager::new(
        &config.machines,
        store.clone(),
        &config.data_dir,
    )
    .map(Arc::new);
    let ssh = ssh_pool
        .as_ref()
        .and_then(|pool| pool.resolve(None).map(|(_, manager)| manager));
    if let Some(manager) = &ssh {
        log::info!("ssh target configured: {}", manager.label());
    }
    let remote = ssh.clone().map(|manager| {
        Arc::new(crate::remote::RemoteManager::new(manager, config.clone()))
    });
    if remote.is_some() {
        log::info!("remote SSH dispatch enabled");
    }
    if let Some(pool) = ssh_pool.clone() {
        let pool_for_probe = pool.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                for info in pool_for_probe.infos() {
                    if let Some((_, manager)) = pool_for_probe.resolve(Some(&info.id)) {
                        manager.probe_primary().await;
                    }
                }
            }
        });
        log::info!("ssh multi-machine probe enabled (60s)");
    }
    let hub = Arc::new(Hub::new(
        config.clone(),
        store,
        ssh_pool,
        remote,
    ));
    let main = hub.current_main_session();
    log::info!("main session ready: {}", main.id);
    agent::drain_all_queued(hub.clone());
    if config.resume_interrupted.eq_ignore_ascii_case("auto") {
        for summary in hub.list() {
            if !summary.resumable {
                continue;
            }
            let point = match summary.interrupt_point.as_str() {
                "model_partial" => crate::session::InterruptPoint::ModelPartial,
                "tool_result_pending" => crate::session::InterruptPoint::ToolResultPending,
                _ => continue,
            };
            if !point.safe_to_auto_resume() {
                continue;
            }
            let Some(session) = hub.require(&summary.id).ok() else {
                continue;
            };
            let prompt = session
                .resume_prompt()
                .unwrap_or_else(|| "请继续上一轮被中断的任务。".into());
            session.attach_interrupted_tool_results();
            if session.take_resumable().is_none() {
                continue;
            }
            let hub_for_turn = hub.clone();
            tokio::spawn(async move {
                let _ = crate::agent::start_turn(
                    hub_for_turn,
                    session,
                    prompt,
                    uuid::Uuid::new_v4().simple().to_string(),
                )
                .await;
            });
        }
    }
    let _ = hub.list();
    let cleanup_hub = hub.clone();
    tokio::spawn(async move {
        loop {
            cleanup_snapshots(&cleanup_hub);
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    });
    let state = initial_state(token, hub);
    if config.mesh_enabled {
        let bind = config.mesh_bind.trim().parse::<IpAddr>().ok();
        match mesh_enable(&state, config.mesh_port, bind).await {
            Ok(addr) => log::info!("[mesh] restored listen={addr}"),
            Err(_) => log::warn!("[mesh] restore failed; listener stays off"),
        }
    }
    let app = loopback_router(&config, state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<PeerAddr>(),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod mesh_rules {
    use super::mesh_peer_allowed;

    #[test]
    fn mesh_source_whitelist_covers_easytier_and_loopback_only() {
        for allowed in ["10.144.0.2", "10.144.0.3", "10.144.0.254", "127.0.0.1"] {
            assert!(
                mesh_peer_allowed(allowed.parse().unwrap()),
                "{allowed} should be accepted"
            );
        }
        for rejected in ["10.144.1.3", "10.145.0.3", "192.168.1.5", "10.144.0.1.5"] {
            if let Ok(ip) = rejected.parse() {
                assert!(
                    !mesh_peer_allowed(ip),
                    "{rejected} should be rejected"
                );
            }
        }
    }
}

#[cfg(test)]
mod peer_self_rules {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentd-peer-self-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Two paired devices: the caller (10.144.0.2) gets `allow`, the other one
    /// is always allowed so a wrong row would be visible in the assertions.
    fn seed(dir: &PathBuf, allow: bool) {
        fs::write(
            dir.join("peers.json"),
            r#"{"version":1,"devices":{
                "desktop-yixin-72ac43":{"id":"desktop-yixin-72ac43","base_url":"http://10.144.0.2:17873"},
                "other-desktop-0001":{"id":"other-desktop-0001","base_url":"http://10.144.0.9:17873"}
            }}"#,
        )
        .unwrap();
        fs::write(
            dir.join("control-policy.json"),
            format!(
                r#"{{"desktop-yixin-72ac43":{{"allowInbound":{allow},"updatedAt":1}},"other-desktop-0001":{{"allowInbound":true,"updatedAt":1}}}}"#
            ),
        )
        .unwrap();
    }

    fn body(allow: bool) -> Value {
        let dir = temp_dir(if allow { "on" } else { "off" });
        seed(&dir, allow);
        let control = ControlPolicy::new(dir);
        let Ok(answer) = peer_self_body(
            "10.144.0.2".parse().unwrap(),
            "dsh-android",
            "dsh-android",
            &control,
        ) else {
            panic!("a mapped source must receive its own grant");
        };
        answer
    }

    #[test]
    fn reports_a_live_grant_as_yes() {
        let answer = body(true);
        assert_eq!(answer["ok"], true);
        assert_eq!(answer["value"]["id"], "dsh-android");
        assert_eq!(answer["value"]["name"], "dsh-android");
        assert_eq!(answer["value"]["paired"], true);
        assert_eq!(answer["value"]["youMayControl"], true);
        // The desktop parser reads the bare shape; the mirrors must agree.
        assert_eq!(answer["id"], "dsh-android");
        assert_eq!(answer["youMayControl"], true);
    }

    #[test]
    fn reports_the_callers_denial_as_no() {
        let answer = body(false);
        assert_eq!(answer["value"]["youMayControl"], false);
        assert_eq!(answer["youMayControl"], false);
        // The other device's grant is true on disk: it must not leak in.
        assert!(!answer.to_string().contains("other-desktop-0001"));
        assert_eq!(answer["value"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn an_unmapped_source_is_forbidden() {
        let dir = temp_dir("unmapped");
        seed(&dir, true);
        let control = ControlPolicy::new(dir);
        let Err(response) = peer_self_body(
            "10.144.0.3".parse().unwrap(),
            "dsh-android",
            "dsh-android",
            &control,
        ) else {
            panic!("an unmapped source must not receive a grant");
        };
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn the_route_requires_a_bearer_token() {
        // No header at all -> 401 (mesh_guard calls unauthorized()).
        assert!(!mesh_bearer_ok("tok", "pair", &HeaderMap::new()));
        let mut wrong = HeaderMap::new();
        wrong.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer nope"));
        assert!(!mesh_bearer_ok("tok", "pair", &wrong));
        let mut right = HeaderMap::new();
        right.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer tok"));
        assert!(mesh_bearer_ok("tok", "pair", &right));
        // The loopback cookie stays ignored on the mesh port.
        let mut cookie = HeaderMap::new();
        cookie.insert(header::COOKIE, HeaderValue::from_static("agentd=tok"));
        assert!(!mesh_bearer_ok("tok", "pair", &cookie));
    }
}
