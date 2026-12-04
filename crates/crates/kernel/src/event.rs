//! The Session wire event log.
//!
//! Shape is the reference implementation's `SessionWireEvent`
//! (`packages/protocol-cli/src/host/turns.mjs::append`, `dispatch/PROTOCOL-CONTRACT.md` §7):
//!
//! ```json
//! { "type": "turn/start", "seq": 3, "time": 1760000000000, "data": { "turn": 1 } }
//! ```
//!
//! Notes on purpose:
//!
//! * the timestamp field is **`time`** (epoch millis), not `ts` — both the JS
//!   reference and the real Host serialize `time`;
//! * `seq` is a real monotonic counter assigned under the log lock, so it stays
//!   contiguous and unique even after the bounded log trims old events (the JS
//!   demo uses `events.length`, which silently restarts after a trim);
//! * `surfaceOp` is present only for events that mutate a projection surface
//!   (`user/message`, `assistant/message`).

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Bounded log, same budget as the JS reference (trim down to 2 000 past 4 000).
const MAX_EVENTS: usize = 4_000;
const TRIM_TO: usize = 2_000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    pub seq: u64,
    pub time: i64,
    pub data: Value,
    #[serde(rename = "surfaceOp", skip_serializing_if = "Option::is_none")]
    pub surface_op: Option<String>,
}

impl Event {
    pub fn to_record(&self) -> Value {
        serde_json::json!({ "type": "event", "event": self })
    }
}

/// A durable sink for Session events (the Host's event-log writer).
///
/// The kernel calls it synchronously after an event is committed to the
/// in-memory log, in `seq` order, from the Session's own append path.
pub trait Journal: Send + Sync {
    fn append(&self, session_id: &str, event: &Event);
}

#[derive(Debug)]
struct LogInner {
    events: Vec<Event>,
    next_seq: u64,
    subscribers: Vec<Sender<Event>>,
}

#[derive(Debug, Default)]
pub struct EventLog {
    inner: Mutex<LogInner>,
}

impl Default for LogInner {
    fn default() -> Self {
        Self {
            events: Vec::new(),
            next_seq: 0,
            subscribers: Vec::new(),
        }
    }
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LogInner::default()),
        }
    }

    /// Rebuild a log from persisted events, preserving `seq` and continuing
    /// after the highest one (a restart never reuses a sequence number). The
    /// same bounded-log policy as [`Self::append`] applies.
    pub fn from_events(events: Vec<Event>) -> Self {
        let mut inner = LogInner::default();
        inner.next_seq = events
            .iter()
            .map(|event| event.seq)
            .max()
            .map(|seq| seq + 1)
            .unwrap_or(0);
        inner.events = events;
        if inner.events.len() > MAX_EVENTS {
            let excess = inner.events.len() - TRIM_TO;
            inner.events.drain(0..excess);
        }
        Self {
            inner: Mutex::new(inner),
        }
    }

    /// Append one event, fan it out to live subscribers, return it.
    pub fn append(&self, kind: &str, data: Value, surface_op: Option<&str>) -> Event {
        let mut inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let event = Event {
            kind: kind.to_string(),
            seq,
            time: now_ms(),
            data,
            surface_op: surface_op.map(str::to_string),
        };
        inner.events.push(event.clone());
        if inner.events.len() > MAX_EVENTS {
            let excess = inner.events.len() - TRIM_TO;
            inner.events.drain(0..excess);
        }
        let mut live = Vec::with_capacity(inner.subscribers.len());
        for sender in inner.subscribers.drain(..) {
            if sender.send(event.clone()).is_ok() {
                live.push(sender);
            }
        }
        inner.subscribers = live;
        event
    }

    /// All retained events, oldest first.
    pub fn events(&self) -> Vec<Event> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .events
            .clone()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .events
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Highest assigned `seq`, or `None` for an empty log.
    pub fn cursor(&self) -> Option<u64> {
        let inner = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
        inner.next_seq.checked_sub(1)
    }

    /// `session/events` semantics: page *backwards* from `before_seq`, keeping
    /// at most `max_messages` records. Returns `(records, has_more)`.
    pub fn page(&self, before_seq: Option<u64>, max_messages: Option<usize>) -> (Vec<Event>, bool) {
        let events = self.events();
        let mut kept: Vec<Event> = match before_seq {
            Some(before) => events.into_iter().filter(|event| event.seq < before).collect(),
            None => events,
        };
        let total = kept.len();
        if let Some(max) = max_messages {
            if max > 0 && kept.len() > max {
                kept = kept.split_off(total - max);
            }
        }
        let has_more = kept.len() < total;
        (kept, has_more)
    }

    /// Live events only (no replay). Callers take a snapshot first and skip
    /// events whose `seq` is at or below the snapshot cursor.
    pub fn subscribe(&self) -> Receiver<Event> {
        let (sender, receiver) = mpsc::channel();
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .subscribers
            .push(sender);
        receiver
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn seq_is_real_and_monotonic() {
        let log = EventLog::new();
        assert_eq!(log.cursor(), None);
        for index in 0..5 {
            let event = log.append("turn/start", json!({ "turn": index }), None);
            assert_eq!(event.seq, index as u64);
        }
        assert_eq!(log.cursor(), Some(4));
        assert_eq!(log.len(), 5);
    }

    #[test]
    fn wire_shape_uses_type_seq_time_data() {
        let log = EventLog::new();
        let event = log.append("turn/end", json!({ "turn": 1, "reason": { "kind": "completed" } }), None);
        let value = serde_json::to_value(&event).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["data", "seq", "time", "type"]);
        assert_eq!(object["type"], "turn/end");
        assert!(object["time"].as_i64().unwrap() > 0);
        assert!(object.get("surfaceOp").is_none(), "surfaceOp must be omitted when absent");
    }

    #[test]
    fn page_pages_backwards_and_reports_has_more() {
        let log = EventLog::new();
        for index in 0..10 {
            log.append("assistant/chunk", json!({ "index": index }), None);
        }
        let (records, has_more) = log.page(None, Some(4));
        assert_eq!(records.len(), 4);
        assert!(has_more);
        assert_eq!(records.first().unwrap().seq, 6);
        assert_eq!(records.last().unwrap().seq, 9);

        let (records, has_more) = log.page(Some(6), None);
        assert_eq!(records.len(), 6);
        assert!(!has_more);
        assert_eq!(records.last().unwrap().seq, 5);
    }

    #[test]
    fn subscribers_receive_new_events_only() {
        let log = EventLog::new();
        log.append("turn/start", json!({ "turn": 1 }), None);
        let receiver = log.subscribe();
        log.append("turn/end", json!({ "turn": 1 }), None);
        let event = receiver.recv().unwrap();
        assert_eq!(event.kind, "turn/end");
    }

    #[test]
    fn log_is_bounded_but_seq_keeps_counting() {
        let log = EventLog::new();
        for index in 0..(MAX_EVENTS + 10) {
            log.append("assistant/chunk", json!({ "index": index }), None);
        }
        assert!(
            log.len() <= TRIM_TO + 10,
            "log must stay bounded, got {}",
            log.len()
        );
        assert_eq!(log.cursor(), Some((MAX_EVENTS + 9) as u64));
        assert_eq!(log.events().last().unwrap().seq, (MAX_EVENTS + 9) as u64);
    }
}
