//! The turn pipeline.
//!
//! One prompt produces exactly one turn, in the same order as the JS reference
//! (`packages/protocol-cli/src/host/turns.mjs::#run`):
//!
//! ```text
//! agent/inbox/spliced  (insert the user message)
//! turn/start
//! agent/inbox/spliced  (the inbox is drained)
//! step/start
//! user/message
//! assistant/chunk *        ← streaming text deltas (Rust side, see README)
//! [assistant/message + tool/call + tool/result + step/end + step/start …]
//! assistant/message
//! step/end
//! turn/end  { reason: { kind: 'completed' } }
//! ```
//!
//! A cancellable turn replaces the tail with `step/end` + `turn/end
//! { reason: { kind: 'cancelled' } }` and never emits a final `assistant/message`.
//!
//! Tool steps: the model's message for the step is recorded as
//! `assistant/message` (with `tool-call` content blocks) **before** execution,
//! then each call emits `tool/call` → `tool/result`, then `step/end`, and the
//! next step feeds the results back to the model.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::agent::{approval_reason, requires_approval, ApprovalPolicy};
use crate::llm::{ChatMessage, CompletionRequest, Llm, LlmError};
use crate::session::{PromptJob, Session};

pub(crate) fn run_session(session: Arc<Session>) {
    while let Some(job) = session.dequeue() {
        run_turn(&session, job);
    }
    session.set_running(false);
}

fn run_turn(session: &Arc<Session>, job: PromptJob) {
    let turn = session.bump_turn();
    let generation = session.generation();
    let cancel = session.cancel_token();
    // Record the user message in the model history now, so a queued prompt that
    // arrives while an earlier turn is running keeps its conversation order.
    session.push_message(ChatMessage::user_with_images(
        job.text.clone(),
        job.images.clone(),
    ));

    let message_id = crate::ids::new_id("msg");
    let mut content: Vec<Value> = Vec::new();
    if !job.text.is_empty() {
        content.push(json!({ "type": "text", "text": job.text }));
    }
    // A durable attachment reference is what the official UI renders (and what
    // `session/attachment` serves); the model gets the bytes from the Host's
    // attachment reader when history is replayed. An image without a durable
    // reference (an older wire caller) keeps its inline base64 block instead.
    for (index, image) in job.images.iter().enumerate() {
        match job.image_refs.get(index).filter(|reference| reference.is_object()) {
            Some(reference) => content.push(json!({
                "type": "image",
                "attachment": reference,
            })),
            None => content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": image.media_type,
                    "data": image.data,
                }
            })),
        }
    }
    for reference in &job.file_refs {
        content.push(json!({ "type": "file", "attachment": reference }));
    }
    let content = json!(content);
    let mut source = json!({ "kind": "user", "rpcId": job.request_id });
    if let Some(time_zone) = &job.client_time_zone {
        source["clientTimeZone"] = json!(time_zone);
    }
    let user_message = json!({
        "content": content,
        "source": source,
        "role": "user",
        "id": message_id,
    });

    session.append(
        "agent/inbox/spliced",
        json!({ "target": "next-turn", "start": 0, "inserted": [user_message.clone()] }),
        None,
    );
    session.append("turn/start", json!({ "turn": turn }), None);
    session.append(
        "agent/inbox/spliced",
        json!({ "target": "next-turn", "start": 0, "removedCount": 1, "inserted": [] }),
        None,
    );

    if cancelled(session, &cancel, generation) {
        end_cancelled(session, turn, None);
        return;
    }

    let mut step: u32 = 0;
    let max_steps = session.settings().max_steps;
    loop {
        step += 1;
        // `0` = unlimited (official agent-loop parity). Only an explicitly
        // configured positive cap stops here, and it must say so visibly.
        if max_steps > 0 && step as usize > max_steps {
            session.append(
                "turn/end",
                json!({
                    "turn": turn,
                    "reason": {
                        "kind": "error",
                        "error": {
                            "message": format!(
                                "已达到本机设置的步数上限（{max_steps} 步），本轮停止。官方 DSH 默认不限制步数；把 max_steps 设为 0 即可关闭此限制。"
                            ),
                            "code": "STEP_LIMIT",
                        }
                    }
                }),
                None,
            );
            return;
        }

        session.append("step/start", json!({ "turn": turn, "step": step }), None);
        if step == 1 {
            session.append("user/message", user_message.clone(), Some("append"));
        }

        // Context budget: replace the oldest history with a textual summary and
        // record the official `compaction/*` audit triplet when the window is
        // over budget.
        if let Some(report) = session.compact_if_needed() {
            let compaction_id = crate::ids::new_id("compaction");
            session.append(
                "compaction/start",
                json!({ "compactionId": compaction_id, "turn": turn }),
                None,
            );
            session.append(
                "compaction/summary",
                json!({
                    "compactionId": compaction_id,
                    "turn": turn,
                    "summary": [{ "type": "text", "text": report.summary }],
                    "rawOutput": [{ "type": "text", "text": report.summary }],
                    "shadowedRange": { "start": 0, "end": session.cursor() },
                    "shadowedSeqs": [],
                    "shadowedTokenCount": report.tokens_before.saturating_sub(report.tokens_after),
                    "provider": "kernel",
                    "model": "truncate-summary",
                }),
                None,
            );
            session.append(
                "compaction/end",
                json!({ "compactionId": compaction_id, "turn": turn }),
                None,
            );
        }

        let attempt_id = crate::ids::new_id("attempt");
        let mut revision: u64 = 0;
        let request = CompletionRequest {
            messages: session.request_messages(),
            // The advertised set follows the runtime: `device_*` only appears
            // when a device bridge is attached (never on the desktop build).
            tools: session.tools.specs(),
        };
        let llm: &dyn Llm = session.llm.as_ref();
        let completion = llm.complete(
            &request,
            &mut |delta: &str| {
                revision += 1;
                session.append(
                    "assistant/chunk",
                    json!({
                        "turn": turn,
                        "step": step,
                        "attemptId": attempt_id,
                        "revision": revision,
                        "delta": { "type": "text", "text": delta },
                    }),
                    None,
                );
            },
            &cancel,
        );

        if cancelled(session, &cancel, generation) {
            end_cancelled(session, turn, Some(step));
            return;
        }

        let completion = match completion {
            Ok(completion) => completion,
            Err(LlmError::Cancelled) => {
                end_cancelled(session, turn, Some(step));
                return;
            }
            Err(error) => {
                session.append(
                    "assistant/message",
                    json!({
                        "turn": turn,
                        "step": step,
                        "message": {
                            "role": "assistant",
                            "content": [{ "type": "text", "text": format!("[kernel error] {error}") }],
                            "source": { "kind": "model", "provider": "kernel", "model": "error" },
                            "id": crate::ids::new_id("msg"),
                        },
                        "usage": {
                            "inputTokens": 0, "outputTokens": 0, "cacheReadTokens": 0,
                            "cacheWriteTokens": 0, "totalTokens": 0
                        },
                        "stream": [],
                    }),
                    Some("append"),
                );
                session.append("step/end", json!({ "turn": turn, "step": step }), None);
                session.append(
                    "turn/end",
                    json!({
                        "turn": turn,
                        "reason": {
                            "kind": "error",
                            "error": { "name": "kernel/llm-error", "message": error.to_string() },
                        }
                    }),
                    None,
                );
                return;
            }
        };

        // The model message for this step: text (possibly empty) + tool-call blocks.
        // The block id field is `id` on the wire: `@deepseek-ai/dsh-client-ui-chat`'s
        // `toAssistantBlock` reads `block.id` for `type:'tool-call'`.
        let mut blocks: Vec<Value> = Vec::new();
        if !completion.text.is_empty() {
            blocks.push(json!({ "type": "text", "text": completion.text }));
        }
        for call in &completion.tool_calls {
            blocks.push(json!({
                "type": "tool-call",
                "id": call.id,
                "callId": call.id,
                "name": call.name,
                "arguments": call.arguments,
            }));
        }
        session.append(
            "assistant/message",
            json!({
                "turn": turn,
                "step": step,
                "message": {
                    "role": "assistant",
                    "content": blocks,
                    "source": {
                        "kind": "model",
                        "provider": completion.usage.provider,
                        "model": completion.usage.model,
                    },
                    "id": crate::ids::new_id("msg"),
                },
                "usage": completion.usage.to_wire(),
                "stream": [],
            }),
            Some("append"),
        );

        let tool_calls = completion.tool_calls.clone();
        session.push_assistant(&completion.text, (!tool_calls.is_empty()).then(|| tool_calls.clone()));

        if tool_calls.is_empty() {
            session.append("step/end", json!({ "turn": turn, "step": step }), None);
            session.append(
                "turn/end",
                json!({ "turn": turn, "reason": { "kind": "completed" } }),
                None,
            );
            return;
        }

        for call in &tool_calls {
            if cancelled(session, &cancel, generation) {
                end_cancelled(session, turn, Some(step));
                return;
            }
            session.append(
                "tool/call",
                json!({
                    "turn": turn,
                    "step": step,
                    "callId": call.id,
                    "name": call.name,
                    "arguments": call.arguments,
                }),
                None,
            );
            // Approval audit pair (`dsh-user-approval` vocabulary). This host
            // has no interactive answerer, so its local auto-answerer grants
            // exactly this call once; the pair stays durable and auditable.
            if session.settings().approval_policy == ApprovalPolicy::Ask
                && requires_approval(&call.name)
            {
                let approval_id = crate::ids::new_id("approval");
                session.append(
                    "approval/asked",
                    json!({
                        "id": approval_id,
                        "toolName": call.name,
                        "callId": call.id,
                        "reason": approval_reason(&call.name),
                    }),
                    None,
                );
                session.append(
                    "approval/decided",
                    json!({ "id": approval_id, "outcome": "allowed-once" }),
                    None,
                );
            }
            let started = Instant::now();
            let outcome = session.tools.execute(&call.name, &call.arguments);
            let mut data = json!({
                "turn": turn,
                "step": step,
                "message": {
                    "role": "tool",
                    // The official UI reads the call id from `message.source.callId`
                    // (`dsh-client-ui-chat` tool-result node, trajectory, deliverables).
                    "source": { "kind": "tool", "callId": call.id },
                    "toolCallId": call.id,
                    "content": [{ "type": "text", "text": outcome.text }],
                    "isError": outcome.is_error,
                },
                "meta": { "durationMs": started.elapsed().as_millis() as u64 },
            });
            if outcome.is_error {
                data["error"] = json!({
                    "name": "tool/failed",
                    "message": outcome.text,
                });
            }
            // `tool/result` is a surface event: the official client requires a
            // `surfaceOp` on every member of its SURFACE_EVENT_TYPES set
            // (`tool/result` included) and rejects the whole history otherwise.
            session.append("tool/result", data, Some("append"));
            session.push_tool(&call.id, &outcome.text);
        }
        session.append("step/end", json!({ "turn": turn, "step": step }), None);
    }
}

fn cancelled(session: &Session, cancel: &crate::cancel::CancelToken, generation: u64) -> bool {
    cancel.is_cancelled() || session.generation() != generation
}

fn end_cancelled(session: &Session, turn: u32, step: Option<u32>) {
    if let Some(step) = step {
        session.append("step/end", json!({ "turn": turn, "step": step }), None);
    }
    session.append(
        "turn/end",
        json!({ "turn": turn, "reason": { "kind": "cancelled" } }),
        None,
    );
}
