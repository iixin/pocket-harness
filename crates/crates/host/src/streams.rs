//! Locally-realized mux streams.
//!
//! `mux.rs` owns the WebSocket framing; this module owns what each endpoint
//! produces. Every stream is an `mpsc::Receiver<Value>` whose values become
//! `{type:'item', streamId, value}` frames (one value = one stream frame).
//!
//! | endpoint | first frame | then |
//! |---|---|---|
//! | `session/follow` | local `snapshot` | `event` frames for the kernel's log, and official `assistant-stream` frames translated from the kernel's `assistant/chunk` events |
//! | `session/control` | `baseline` (`{projections:{}}`) | `projection` frames |
//! | `workspace/follow` | `baseline` (the Host's registry) | registry increments |
//! | `$events` | `ready` (`clientId` + `home`) | `emit` frames (`api-session/added`) |
//! | `account/watch`, `terminal/watch`, `job/list` | one degraded whole-set frame | stays open |
//! | `remoteAccess/follow` | `{type:'baseline', owner:true}` | stays open |
//!
//! **Session wire events stay contiguous.** The kernel logs one
//! `assistant/chunk` event per model delta; those events are forwarded as
//! durable `event` frames (the official client's journal requires
//! `seq + 1` continuity), and the *same* delta additionally becomes an
//! `assistant-stream` frame, which is what the official chat module renders live.
//! The assistant stream contract (`dsh-api-session-controller/lib/client.js`):
//!
//! ```text
//! {type:'assistant-stream', frame:{revision, type:'start', attemptId, startedAfterSeq, turn, step}}
//! {type:'assistant-stream', frame:{revision, type:'chunk', attemptId, index, time, chunk:{type:'text-delta', index:0, text}}}
//! {type:'assistant-stream', frame:{revision, type:'end', attemptId, index, outcome:{kind:'settled', seq, eventType:'assistant/message'}}}
//! ```
//!
//! `revision` must start at the snapshot's baseline (0) and increase by exactly
//! one per frame; a settled attempt must be announced **after** its durable
//! `assistant/message` event (the client buffers that event until the `end`
//! frame arrives), and an attempt without a message (cancelled turn) must be
//! `abandoned` before `step/end`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use dsh_kernel::{Event, Session};
use serde_json::{json, Value};

use crate::api::{RpcError, CODE_ARGUMENTS_INVALID, CODE_METHOD_UNAVAILABLE, CODE_SESSION_NOT_FOUND};
use crate::HostContext;

/// Endpoints this Host realizes itself.
pub const ENDPOINTS: &[&str] = &[
    "session/follow",
    "session/control",
    "workspace/follow",
    "$events",
    "account/watch",
    "terminal/watch",
    "job/list",
    "remoteAccess/follow",
];

pub fn is_supported(endpoint: &str) -> bool {
    ENDPOINTS.contains(&endpoint)
}

/// The `request` object of one stream open (`payload.args.request`, falling back
/// to `payload.args` itself).
pub fn request_of(args: &Value) -> &Value {
    args.get("request")
        .filter(|request| request.is_object())
        .unwrap_or(args)
}

/// `address.sessionId` first, then `sessionId`.
pub fn session_id_of(args: &Value) -> Option<String> {
    let request = request_of(args);
    request
        .get("address")
        .and_then(|address| address.get("sessionId"))
        .and_then(Value::as_str)
        .or_else(|| request.get("sessionId").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// Open one local stream. The returned receiver is drained into mux items.
pub fn open(
    endpoint: &str,
    args: &Value,
    context: &Arc<HostContext>,
    stop: Arc<AtomicBool>,
) -> Result<Receiver<Value>, RpcError> {
    match endpoint {
        "session/follow" => session_follow(args, context, stop),
        "session/control" => session_control(context),
        "workspace/follow" => workspace_follow(context),
        "$events" => dollar_events(context),
        "account/watch" => opening_then_hold(account_frame(), stop),
        "terminal/watch" => opening_then_hold(json!([]), stop),
        "job/list" => opening_then_hold(json!({ "type": "rows", "jobs": [] }), stop),
        "remoteAccess/follow" => opening_then_hold(json!({ "type": "baseline", "owner": true }), stop),
        other => Err(RpcError::new(
            CODE_METHOD_UNAVAILABLE,
            format!("{other} is not an implemented stream"),
        )),
    }
}

/// `account/watch`'s opening frame (the live Host's own links).
fn account_frame() -> Value {
    json!({
        "type": "snapshot",
        "state": {
            "status": "signed-out",
            "links": {
                "usageUrl": "https://platform.deepseek.com/usage",
                "topUpUrl": "https://platform.deepseek.com/top_up",
            },
            "attempt": null,
        },
    })
}

/// A stream that sends one opening value and then stays open until cancelled.
fn opening_then_hold(opening: Value, stop: Arc<AtomicBool>) -> Result<Receiver<Value>, RpcError> {
    let (sender, receiver) = mpsc::channel();
    sender.send(opening).ok();
    hold_open(sender, stop);
    Ok(receiver)
}

fn hold_open(sender: Sender<Value>, stop: Arc<AtomicBool>) {
    thread::Builder::new()
        .name("dsh-stream-hold".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(25));
            }
            drop(sender);
        })
        .ok();
}

// ---------------------------------------------------------------------------
// workspace/follow
// ---------------------------------------------------------------------------

fn workspace_follow(context: &Arc<HostContext>) -> Result<Receiver<Value>, RpcError> {
    let (sender, receiver) = mpsc::channel();
    sender.send(context.state.baseline_frame()).ok();
    context.state.subscribe_workspace(sender);
    Ok(receiver)
}

// ---------------------------------------------------------------------------
// session/control
// ---------------------------------------------------------------------------

/// The `session/control` baseline over every Session this Host knows.
pub fn control_baseline(context: &HostContext) -> Value {
    let mut projections = serde_json::Map::new();
    for summary in context.kernel.list() {
        let Some(session_id) = summary.get("sessionId").and_then(Value::as_str) else {
            continue;
        };
        let value = summary
            .get("projections")
            .cloned()
            .unwrap_or_else(|| json!({ "kind": "sequenced", "asOfSeq": -1, "values": {} }));
        projections.insert(session_id.to_string(), value);
    }
    json!({ "type": "baseline", "value": { "projections": projections } })
}

fn session_control(context: &Arc<HostContext>) -> Result<Receiver<Value>, RpcError> {
    let (sender, receiver) = mpsc::channel();
    sender.send(control_baseline(context)).ok();
    context.state.subscribe_control(sender);
    Ok(receiver)
}

// ---------------------------------------------------------------------------
// $events
// ---------------------------------------------------------------------------

fn dollar_events(context: &Arc<HostContext>) -> Result<Receiver<Value>, RpcError> {
    let (sender, receiver) = mpsc::channel();
    sender
        .send(json!({
            "type": "ready",
            "clientId": dsh_kernel::new_id("events"),
            "host": { "home": context.state.home() },
        }))
        .ok();
    context.state.subscribe_host(sender);
    Ok(receiver)
}

// ---------------------------------------------------------------------------
// session/follow
// ---------------------------------------------------------------------------

fn session_follow(
    args: &Value,
    context: &Arc<HostContext>,
    stop: Arc<AtomicBool>,
) -> Result<Receiver<Value>, RpcError> {
    let session_id = session_id_of(args).ok_or_else(|| {
        RpcError::new(
            CODE_ARGUMENTS_INVALID,
            "session/follow requires payload.args.request.address.sessionId",
        )
    })?;
    let session = context.kernel.get(&session_id).ok_or_else(|| {
        RpcError::with_details(
            CODE_SESSION_NOT_FOUND,
            format!("no session {session_id}"),
            json!({ "sessionId": session_id, "endpoint": "session/follow" }),
        )
    })?;
    let (sender, receiver) = mpsc::channel();
    // Subscribe first, then take the snapshot and the matching assistant-stream
    // state under the Session's append lock: events appended in between are
    // queued (and skipped by `seq`), so a mid-attempt join sees a consistent
    // durable cut and live prefix.
    let events = session.subscribe();
    let (snapshot, state) = session.follow_opening();
    let min_seq = snapshot.cursor;
    sender.send(snapshot.to_wire()).ok();
    let follow_context = Arc::clone(context);
    thread::Builder::new()
        .name(format!("dsh-follow-{session_id}"))
        .spawn(move || follow_loop(sender, events, state, min_seq, stop, follow_context))
        .ok();
    Ok(receiver)
}

fn follow_loop(
    sender: Sender<Value>,
    events: Receiver<Event>,
    mut state: dsh_kernel::AssistantStreamState,
    min_seq: i64,
    stop: Arc<AtomicBool>,
    context: Arc<HostContext>,
) {
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => {
                if event.seq as i64 <= min_seq {
                    // Already covered by the opening snapshot/baseline.
                    continue;
                }
                let event_frame = json!({ "type": "event", "event": event });
                // Abandonment frames must precede their `step/end` /
                // `turn/end`; settlement and chunk frames follow the durable
                // event that caused them.
                let frames_first = matches!(event.kind.as_str(), "step/end" | "turn/end");
                let frames = state.observe(&event);
                if !frames_first && sender.send(event_frame.clone()).is_err() {
                    return;
                }
                for frame in frames {
                    // `assistantStreamFrames` in `GET /__host/stats` counts the
                    // live-text frames this endpoint produces, whether they go
                    // to a browser mux or the CLI.
                    context.record_assistant_stream_frame();
                    let value = json!({ "type": "assistant-stream", "frame": frame });
                    if sender.send(value).is_err() {
                        return;
                    }
                }
                if frames_first && sender.send(event_frame).is_err() {
                    return;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// `session/control` projection frame for one changed Session.
pub fn projection_frame(session: &Session, seq: i64) -> Value {
    let values = session.projection_values();
    json!({
        "type": "projection",
        "sessionId": session.id,
        "seq": seq,
        "changes": [{
            "key": "sessionListMetadata",
            "val": values.get("sessionListMetadata").cloned().unwrap_or(Value::Null),
        }],
    })
}
