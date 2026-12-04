//! Per-session **assistant stream** state.
//!
//! The official Web client renders "the model is typing" text from transient
//! `assistant-stream` frames, and it can attach to a Session **mid-attempt**:
//! the `session/follow` snapshot carries an `assistantStream` baseline with the
//! compact prefix of the attempt that is still live
//! (`dsh-api-session-controller/src/assistant-stream.ts`):
//!
//! ```jsonc
//! "assistantStream": {
//!   "revision": 4,
//!   "activeAttempt": {
//!     "attemptId": "attempt-…", "startedAfterSeq": 7,
//!     "turn": 1, "step": 1, "nextIndex": 3,
//!     "stream": [{ "type": "text-chunks", "time0": …, "index": 0,
//!                 "dt": [12, 13], "texts": ["Hel", "lo", "!"] }]
//!   }
//! }
//! ```
//!
//! The state lives on the [`crate::session::Session`], so the snapshot and the
//! live frame sequence are produced by **one** accumulator: a follower clones
//! the state at opening time, replays the compact prefix through the snapshot,
//! and continues with `revision + 1` from the next event. Frame shapes match the
//! official wire (`SessionAssistantStreamFrame`): `start` / `chunk` / `end`,
//! with `revision` increasing by exactly one per frame.
//!
//! The compact stream form is the official `AssistantStreamRecord::text-chunks`
//! (one run per attempt, `dt` = gaps between chunk timestamps), which the client
//! expands back into individual text deltas.

use serde_json::{json, Value};

use crate::event::Event;

/// Accumulated assistant presentation state for one Session.
#[derive(Debug, Clone, Default)]
pub struct AssistantStreamState {
    revision: u64,
    last_seq: i64,
    active: Option<ActiveAttempt>,
}

#[derive(Debug, Clone)]
struct ActiveAttempt {
    attempt_id: String,
    started_after_seq: i64,
    turn: u64,
    step: u64,
    next_index: u64,
    time0: i64,
    last_time: i64,
    dt: Vec<i64>,
    texts: Vec<String>,
}

impl AssistantStreamState {
    /// Current revision (the value a snapshot advertises as its baseline).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether a model attempt is currently streaming.
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// The `assistantStream` snapshot value (`{revision, activeAttempt?}`).
    pub fn baseline_value(&self) -> Value {
        let mut value = json!({ "revision": self.revision });
        if let Some(active) = &self.active {
            let stream = if active.texts.is_empty() {
                json!([])
            } else {
                json!([{
                    "type": "text-chunks",
                    "time0": active.time0,
                    "index": 0,
                    "dt": active.dt,
                    "texts": active.texts,
                }])
            };
            value["activeAttempt"] = json!({
                "attemptId": active.attempt_id,
                "startedAfterSeq": active.started_after_seq,
                "turn": active.turn,
                "step": active.step,
                "nextIndex": active.next_index,
                "stream": stream,
            });
        }
        value
    }

    /// Fold one durable Session event, returning the transient frames it
    /// produces (in wire order, each already carrying its `revision`).
    pub fn observe(&mut self, event: &Event) -> Vec<Value> {
        let mut out = Vec::new();
        match event.kind.as_str() {
            "assistant/chunk" => {
                let text = event
                    .data
                    .get("delta")
                    .filter(|delta| delta.get("type").and_then(Value::as_str) == Some("text"))
                    .and_then(|delta| delta.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                if text.is_empty() {
                    // Non-text deltas (tool/thinking) do not reach the
                    // assistant stream; they stay durable-only.
                } else {
                    let attempt_id = event
                        .data
                        .get("attemptId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let turn = event.data.get("turn").and_then(Value::as_u64).unwrap_or(0);
                    let step = event.data.get("step").and_then(Value::as_u64).unwrap_or(0);
                    let restart = self
                        .active
                        .as_ref()
                        .map(|active| active.attempt_id != attempt_id)
                        .unwrap_or(true);
                    if restart {
                        if let Some(previous) = self.active.take() {
                            out.push(self.end_frame(previous, json!({ "kind": "abandoned" })));
                        }
                        let revision = self.next_revision();
                        out.push(json!({
                            "revision": revision,
                            "type": "start",
                            "attemptId": attempt_id,
                            "startedAfterSeq": self.last_seq.max(0),
                            "turn": turn,
                            "step": step,
                        }));
                        self.active = Some(ActiveAttempt {
                            attempt_id: attempt_id.clone(),
                            started_after_seq: self.last_seq.max(0),
                            turn,
                            step,
                            next_index: 0,
                            time0: event.time,
                            last_time: event.time,
                            dt: Vec::new(),
                            texts: Vec::new(),
                        });
                    }
                    let index = {
                        let active = self.active.as_mut().expect("started above");
                        let index = active.next_index;
                        active.next_index += 1;
                        if index == 0 {
                            active.time0 = event.time;
                            active.last_time = event.time;
                        } else {
                            active.dt.push(event.time.saturating_sub(active.last_time));
                            active.last_time = event.time;
                        }
                        active.texts.push(text.clone());
                        index
                    };
                    let revision = self.next_revision();
                    out.push(json!({
                        "revision": revision,
                        "type": "chunk",
                        "attemptId": attempt_id,
                        "index": index,
                        "time": event.time,
                        "chunk": { "type": "text-delta", "index": 0, "text": text },
                    }));
                }
            }
            "assistant/message" => {
                let turn = event.data.get("turn").and_then(Value::as_u64).unwrap_or(0);
                let step = event.data.get("step").and_then(Value::as_u64).unwrap_or(0);
                let matches = self
                    .active
                    .as_ref()
                    .map(|active| active.turn == turn && active.step == step)
                    .unwrap_or(false);
                if matches && event.surface_op.as_deref() == Some("append") {
                    let active = self.active.take().expect("checked above");
                    out.push(self.end_frame(
                        active,
                        json!({
                            "kind": "settled",
                            "seq": event.seq,
                            "eventType": "assistant/message",
                        }),
                    ));
                }
            }
            "step/end" | "turn/end" => {
                if let Some(active) = self.active.take() {
                    out.push(self.end_frame(active, json!({ "kind": "abandoned" })));
                }
            }
            _ => {}
        }
        self.last_seq = event.seq as i64;
        out
    }

    /// Rebuild the state from a durable event slice. `keep_trailing` keeps an
    /// attempt that has chunks but no settlement yet; a restored Session passes
    /// `false`, because the turn thread that owned the attempt died with the
    /// previous process.
    pub fn replay(events: &[Event], keep_trailing: bool) -> Self {
        let mut state = Self::default();
        for event in events {
            let _ = state.observe(event);
        }
        if !keep_trailing {
            state.active = None;
        }
        state
    }

    fn next_revision(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    fn end_frame(&mut self, active: ActiveAttempt, outcome: Value) -> Value {
        let revision = self.next_revision();
        json!({
            "revision": revision,
            "type": "end",
            "attemptId": active.attempt_id,
            "index": active.next_index,
            "outcome": outcome,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Event;
    use serde_json::json;

    fn event(seq: u64, kind: &str, data: Value, surface_op: Option<&str>) -> Event {
        Event {
            kind: kind.into(),
            seq,
            time: 1_000 + seq as i64,
            data,
            surface_op: surface_op.map(str::to_string),
        }
    }

    #[test]
    fn chunks_produce_start_and_chunk_frames_with_contiguous_revisions() {
        let mut state = AssistantStreamState::default();
        assert_eq!(state.baseline_value(), json!({ "revision": 0 }));
        let first = event(
            1,
            "assistant/chunk",
            json!({ "attemptId": "attempt-a", "turn": 1, "step": 1, "delta": { "type": "text", "text": "Hel" } }),
            None,
        );
        let frames = state.observe(&first);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["type"], "start");
        assert_eq!(frames[0]["revision"], 1);
        assert_eq!(frames[0]["startedAfterSeq"], 0);
        assert_eq!(frames[1]["type"], "chunk");
        assert_eq!(frames[1]["revision"], 2);
        assert_eq!(frames[1]["index"], 0);
        assert_eq!(frames[1]["chunk"]["text"], "Hel");

        let second = event(
            2,
            "assistant/chunk",
            json!({ "attemptId": "attempt-a", "turn": 1, "step": 1, "delta": { "type": "text", "text": "lo" } }),
            None,
        );
        let frames = state.observe(&second);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["revision"], 3);
        assert_eq!(frames[0]["index"], 1);

        let baseline = state.baseline_value();
        assert_eq!(baseline["revision"], 3);
        let active = &baseline["activeAttempt"];
        assert_eq!(active["attemptId"], "attempt-a");
        assert_eq!(active["nextIndex"], 2);
        assert_eq!(active["startedAfterSeq"], 0);
        assert_eq!(active["stream"][0]["type"], "text-chunks");
        assert_eq!(active["stream"][0]["texts"], json!(["Hel", "lo"]));
        assert_eq!(active["stream"][0]["dt"], json!([1]));
    }

    #[test]
    fn settlement_clears_the_attempt_and_mentions_the_durable_seq() {
        let mut state = AssistantStreamState::default();
        state.observe(&event(
            2,
            "assistant/chunk",
            json!({ "attemptId": "attempt-a", "turn": 1, "step": 1, "delta": { "type": "text", "text": "ok" } }),
            None,
        ));
        let frames = state.observe(&event(
            3,
            "assistant/message",
            json!({ "turn": 1, "step": 1 }),
            Some("append"),
        ));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "end");
        assert_eq!(frames[0]["outcome"]["kind"], "settled");
        assert_eq!(frames[0]["outcome"]["seq"], 3);
        assert_eq!(frames[0]["index"], 1);
        assert!(state.baseline_value().get("activeAttempt").is_none());
    }

    #[test]
    fn replay_keeps_or_drops_a_trailing_attempt() {
        let events = vec![
            event(
                2,
                "assistant/chunk",
                json!({ "attemptId": "attempt-a", "turn": 1, "step": 1, "delta": { "type": "text", "text": "half" } }),
                None,
            ),
            event(3, "step/end", json!({ "turn": 1, "step": 1 }), None),
            event(
                5,
                "assistant/chunk",
                json!({ "attemptId": "attempt-b", "turn": 2, "step": 1, "delta": { "type": "text", "text": "live" } }),
                None,
            ),
        ];
        let kept = AssistantStreamState::replay(&events, true);
        assert!(kept.is_active(), "trailing attempt must be replayable");
        assert_eq!(kept.baseline_value()["activeAttempt"]["stream"][0]["texts"], json!(["live"]));
        let restored = AssistantStreamState::replay(&events, false);
        assert!(!restored.is_active(), "a restored process has no live turn");
        assert!(restored.baseline_value().get("activeAttempt").is_none());
    }
}
