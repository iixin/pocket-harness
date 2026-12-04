//! End-to-end kernel behaviour: event sequence, tool loop, cancellation.
//!
//! The expected type list in `echo_turn_matches_the_reference_sequence` is the
//! exact list produced by the JS reference (`packages/protocol-cli/src/host/turns.mjs`) for
//! the same create+prompt script, minus the Rust-only `assistant/chunk` events.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dsh_kernel::{
    ApprovalPolicy, CancelToken, ChatMessage, Completion, CompletionRequest, CreateRequest, Kernel,
    KernelConfig, Llm, LlmError, MockLlm, MockStep, MockToolCall, RestoreRecord, Session, Usage,
};
use serde_json::{json, Value};

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn temp_workspace(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dsh-kernel-test-{}-{}-{}",
        tag,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn kernel_with(llm: Arc<dyn Llm>, tag: &str) -> (Kernel, std::path::PathBuf) {
    let dir = temp_workspace(tag);
    let mut config = KernelConfig::new(&dir);
    config.shell_timeout = Duration::from_secs(5);
    let kernel = Kernel::new(llm, config).unwrap();
    (kernel, dir)
}

fn prompt(session: &Arc<Session>, text: &str) -> Value {
    prompt_with(session, text, "req-test")
}

fn prompt_with(session: &Arc<Session>, text: &str, request_id: &str) -> Value {
    session.prompt(
        Some(request_id.to_string()),
        &json!([{ "type": "text", "text": text }]),
        Some("UTC".to_string()),
    )
}

fn events_of<'a>(events: &'a [dsh_kernel::Event], kind: &str) -> Vec<&'a dsh_kernel::Event> {
    events.iter().filter(|event| event.kind == kind).collect()
}

#[test]
fn echo_turn_matches_the_reference_sequence() {
    let (kernel, _dir) = kernel_with(Arc::new(MockLlm::echo()), "echo");
    let created = kernel.create(CreateRequest::default());
    assert!(created.session_id.starts_with("session-"));
    let session = kernel.require(&created.session_id).unwrap();

    let ack = prompt(&session, "compare-shapes: hello");
    assert_eq!(ack, json!({ "accepted": true }));
    assert!(session.wait_idle(Duration::from_secs(5)), "turn did not settle");

    let events = session.events();
    // Real seq: contiguous from 0, one per event.
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event.seq, index as u64, "seq must be contiguous");
        assert!(event.time > 0, "time must be a real timestamp");
    }

    let without_chunks: Vec<String> = events
        .iter()
        .filter(|event| event.kind != "assistant/chunk")
        .map(|event| event.kind.clone())
        .collect();
    assert_eq!(
        without_chunks,
        vec![
            "permission/preset",
            "sandbox/mode",
            "approval/policy",
            "agent/inbox/spliced",
            "turn/start",
            "agent/inbox/spliced",
            "step/start",
            "user/message",
            "assistant/message",
            "step/end",
            "turn/end",
        ],
        "event type sequence must match the JS reference"
    );

    // Streaming: at least one chunk, all carrying deltas that concatenate to the reply.
    let chunks = events_of(&events, "assistant/chunk");
    assert!(!chunks.is_empty(), "streaming must emit assistant/chunk");
    let streamed: String = chunks
        .iter()
        .map(|event| event.data["delta"]["text"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(streamed, "【本地回显】compare-shapes: hello");
    assert_eq!(chunks[0].data["turn"], 1);
    assert_eq!(chunks[0].data["revision"], 1);

    let start = events_of(&events, "turn/start")[0];
    let user = events_of(&events, "user/message")[0];
    let assistant = events_of(&events, "assistant/message")[0];
    let end = events_of(&events, "turn/end")[0];
    assert!(start.seq < user.seq && user.seq < assistant.seq && assistant.seq < end.seq);

    assert_eq!(start.data, json!({ "turn": 1 }));
    assert_eq!(user.data["role"], "user");
    assert_eq!(user.data["content"][0]["type"], "text");
    assert_eq!(user.data["content"][0]["text"], "compare-shapes: hello");
    assert_eq!(user.data["source"]["kind"], "user");
    assert!(user.data["source"]["rpcId"].is_string());
    assert_eq!(user.surface_op.as_deref(), Some("append"));

    assert_eq!(assistant.data["turn"], 1);
    assert_eq!(assistant.data["step"], 1);
    assert_eq!(assistant.data["message"]["role"], "assistant");
    assert_eq!(assistant.data["message"]["content"][0]["type"], "text");
    assert_eq!(
        assistant.data["message"]["content"][0]["text"],
        "【本地回显】compare-shapes: hello"
    );
    assert_eq!(assistant.data["message"]["source"]["kind"], "model");
    assert_eq!(assistant.data["stream"], json!([]));
    assert_eq!(
        assistant
            .data
            .get("usage")
            .and_then(|usage| usage.as_object())
            .map(|object| object.len()),
        Some(5)
    );

    assert_eq!(end.data["turn"], 1);
    assert_eq!(end.data["reason"]["kind"], "completed");
    assert!(!session.is_running());
}

#[test]
fn tool_calls_run_and_feed_the_next_step() {
    let llm = Arc::new(MockLlm::scripted(vec![
        MockStep::Tools(vec![
            MockToolCall {
                name: "fs_write".into(),
                arguments: json!({ "path": "notes/demo.txt", "content": "one\ntwo\n" }),
            },
            MockToolCall {
                name: "fs_read".into(),
                arguments: json!({ "path": "notes/demo.txt" }),
            },
            MockToolCall {
                name: "shell".into(),
                arguments: json!({ "command": if cfg!(windows) { "echo shell-ok" } else { "printf shell-ok" } }),
            },
        ]),
        MockStep::Reply("tool loop done".into()),
    ]));
    let (kernel, dir) = kernel_with(llm.clone(), "tools");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();

    prompt(&session, "please use tools");
    assert!(session.wait_idle(Duration::from_secs(10)), "turn did not settle");

    // Filesystem side effect really happened.
    assert_eq!(
        std::fs::read_to_string(dir.join("notes/demo.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(llm.calls(), 2, "two model steps: tool call, then final answer");

    let events = session.events();
    let calls = events_of(&events, "tool/call");
    let results = events_of(&events, "tool/result");
    assert_eq!(calls.len(), 3);
    assert_eq!(results.len(), 3);
    assert_eq!(calls[0].data["name"], "fs_write");
    assert_eq!(calls[1].data["name"], "fs_read");
    assert_eq!(calls[2].data["name"], "shell");
    for call in &calls {
        assert_eq!(call.data["turn"], 1);
        assert_eq!(call.data["step"], 1);
        assert!(call.data["callId"].as_str().unwrap().starts_with("call-"));
        assert!(call.data["arguments"].is_string(), "arguments is a JSON string");
    }
    for result in &results {
        assert_eq!(result.data["turn"], 1);
        assert_eq!(result.data["step"], 1);
        assert_eq!(result.data["message"]["role"], "tool");
        assert!(result.data["message"]["toolCallId"].is_string());
        // The official UI reads the call id from `message.source.callId`.
        assert_eq!(
            result.data["message"]["source"]["callId"],
            result.data["message"]["toolCallId"]
        );
        assert_eq!(result.data["message"]["source"]["kind"], "tool");
        assert!(result.data["message"]["content"][0]["text"].is_string());
        assert!(result.data.get("error").is_none(), "successful tools have no error");
    }
    // The tool-call content blocks carry `id` (the field the chat module's
    // `toAssistantBlock` reads for `type:'tool-call'`).
    let mut tool_blocks: Vec<Value> = Vec::new();
    for event in events_of(&events, "assistant/message") {
        for block in event.data["message"]["content"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            if block["type"] == "tool-call" {
                tool_blocks.push(block);
            }
        }
    }
    assert_eq!(tool_blocks.len(), 3);
    for block in tool_blocks {
        assert!(block["id"].as_str().unwrap().starts_with("call-"), "{block}");
        assert_eq!(block["id"], block["callId"]);
        assert!(block["arguments"].is_string());
    }
    let read_text = results[1].data["message"]["content"][0]["text"].as_str().unwrap();
    assert!(read_text.contains("one"), "{read_text}");
    let shell_text = results[2].data["message"]["content"][0]["text"].as_str().unwrap();
    assert!(shell_text.contains("shell-ok"), "{shell_text}");

    // Step bookkeeping: step 1 runs tools, step 2 answers, exactly one turn/end.
    let steps: Vec<u64> = events_of(&events, "step/start")
        .iter()
        .map(|event| event.data["step"].as_u64().unwrap())
        .collect();
    assert_eq!(steps, vec![1, 2]);
    let ends = events_of(&events, "turn/end");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].data["reason"]["kind"], "completed");
    let final_message = events_of(&events, "assistant/message")
        .last()
        .unwrap()
        .data["message"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(final_message, "tool loop done");

    // The user message appears exactly once, at the head of the turn.
    assert_eq!(events_of(&events, "user/message").len(), 1);
}

#[test]
fn failing_tool_marks_result_as_error_and_keeps_the_turn_alive() {
    let llm = Arc::new(MockLlm::scripted(vec![
        MockStep::Tools(vec![MockToolCall {
            name: "fs_read".into(),
            arguments: json!({ "path": "missing.txt" }),
        }]),
        MockStep::Reply("recovered".into()),
    ]));
    let (kernel, _dir) = kernel_with(llm, "tool-error");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "read a missing file");
    assert!(session.wait_idle(Duration::from_secs(10)));

    let events = session.events();
    let result = events_of(&events, "tool/result")[0];
    assert_eq!(result.data["message"]["isError"], true);
    assert_eq!(result.data["error"]["name"], "tool/failed");
    let ends = events_of(&events, "turn/end");
    let end = *ends.last().unwrap();
    assert_eq!(end.data["reason"]["kind"], "completed");
}

#[test]
fn cancel_stops_the_turn_and_ends_it_as_cancelled() {
    let long = "cancelled-mid-stream-".repeat(40);
    let llm = Arc::new(
        MockLlm::scripted(vec![MockStep::Reply(long)])
            .with_delay(Duration::from_millis(15)),
    );
    let (kernel, _dir) = kernel_with(llm, "cancel");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();

    prompt(&session, "cancel me");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !events_of(&session.events(), "assistant/chunk").is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !events_of(&session.events(), "assistant/chunk").is_empty(),
        "streaming never started"
    );

    let ack = session.cancel();
    assert_eq!(ack, json!({ "accepted": true }));
    assert!(session.wait_idle(Duration::from_secs(5)), "cancel did not settle the turn");

    let events = session.events();
    let last = events.last().unwrap();
    assert_eq!(last.kind, "turn/end");
    assert_eq!(last.data["reason"]["kind"], "cancelled");
    assert!(
        events_of(&events, "assistant/message").is_empty(),
        "a cancelled turn must not produce a final assistant message"
    );
    assert!(!session.is_running());

    // A cancelled session can still take the next prompt.
    session.prompt(
        Some("req-after-cancel".to_string()),
        &json!([{ "type": "text", "text": "after cancel" }]),
        None,
    );
    assert!(session.wait_idle(Duration::from_secs(10)));
    let events = session.events();
    assert_eq!(
        events.last().unwrap().data["reason"]["kind"], "completed",
        "the next turn must complete normally"
    );
    assert_eq!(session.turn(), 2);
}

#[test]
fn cancel_before_the_model_returns_still_ends_the_turn() {
    let llm = Arc::new(
        MockLlm::scripted(vec![MockStep::Reply("never".into())])
            .with_delay(Duration::from_millis(200)),
    );
    let (kernel, _dir) = kernel_with(llm, "cancel-early");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "cancel immediately");

    // Wait until the turn has started, so the cancel lands inside the model call
    // rather than before the pipeline dequeued the prompt.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !events_of(&session.events(), "turn/start").is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    session.cancel();
    assert!(session.wait_idle(Duration::from_secs(5)));

    let events = session.events();
    assert_eq!(events.last().unwrap().kind, "turn/end");
    assert_eq!(events.last().unwrap().data["reason"]["kind"], "cancelled");
    assert!(events_of(&events, "assistant/message").is_empty());
}

#[test]
fn queued_prompts_run_one_at_a_time_in_order() {
    let llm = Arc::new(MockLlm::echo().with_delay(Duration::from_millis(10)));
    let (kernel, _dir) = kernel_with(llm, "queue");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();

    // The second prompt is admitted while the first turn is still streaming.
    prompt_with(&session, "first", "req-first");
    prompt_with(&session, "second", "req-second");
    assert!(session.wait_idle(Duration::from_secs(15)), "turns did not settle");

    let events = session.events();
    let end_of_turn_one = events
        .iter()
        .position(|event| event.kind == "turn/end")
        .expect("first turn/end");
    let start_of_turn_two = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.kind == "turn/start")
        .nth(1)
        .map(|(index, _)| index)
        .expect("second turn/start");
    assert!(
        end_of_turn_one < start_of_turn_two,
        "turn 2 must not start before turn 1 ends"
    );
    assert_eq!(session.turn(), 2);

    let user_messages = events_of(&events, "user/message");
    assert_eq!(user_messages.len(), 2);
    assert_eq!(user_messages[0].data["content"][0]["text"], "first");
    assert_eq!(user_messages[0].data["source"]["rpcId"], "req-first");
    assert_eq!(user_messages[1].data["content"][0]["text"], "second");
    assert_eq!(user_messages[1].data["source"]["rpcId"], "req-second");
    // Each turn has exactly one assistant/message and one turn/end.
    assert_eq!(events_of(&events, "assistant/message").len(), 2);
    assert_eq!(events_of(&events, "turn/end").len(), 2);
}

#[test]
fn cancel_after_a_completed_turn_is_a_no_op() {
    let (kernel, _dir) = kernel_with(Arc::new(MockLlm::echo()), "cancel-late");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "finish first");
    assert!(session.wait_idle(Duration::from_secs(5)));
    let before = session.events().len();
    assert_eq!(
        session.events().last().unwrap().data["reason"]["kind"],
        "completed"
    );

    session.cancel();
    std::thread::sleep(Duration::from_millis(30));
    assert_eq!(session.events().len(), before, "cancel must not append events");
    assert_eq!(
        session.events().last().unwrap().data["reason"]["kind"],
        "completed"
    );
    assert!(!session.is_running());
}

#[test]
fn event_page_pages_backwards_from_a_seq() {
    let (kernel, _dir) = kernel_with(Arc::new(MockLlm::echo()), "page");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "page me");
    assert!(session.wait_idle(Duration::from_secs(5)));

    let all = session.events();
    let page = session.events_page(None, Some(3));
    assert_eq!(page.records.len(), 3);
    assert!(page.has_more);
    assert_eq!(page.cursor, all.len() as i64 - 1);
    assert_eq!(page.records[2]["event"]["seq"], json!(all.len() - 1));
    assert_eq!(page.records[0]["type"], "event");

    let older = session.events_page(Some(3), None);
    assert_eq!(older.records.len(), 3);
    assert!(!older.has_more);
    assert_eq!(older.records.last().unwrap()["event"]["seq"], json!(2));
}

#[test]
fn snapshot_and_headers_match_the_reference_shape() {
    let (kernel, dir) = kernel_with(Arc::new(MockLlm::echo()), "snapshot");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "snapshot me");
    assert!(session.wait_idle(Duration::from_secs(5)));

    let snapshot = session.snapshot().to_wire();
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["header"]["version"], 4);
    assert_eq!(snapshot["header"]["id"], created.session_id);
    assert_eq!(snapshot["header"]["origin"], "user");
    assert_eq!(snapshot["header"]["delegationDepth"], 0);
    assert_eq!(snapshot["header"]["agentPreset"], "standard");
    assert_eq!(snapshot["header"]["cwd"], dir.to_string_lossy().as_ref());
    assert_eq!(
        snapshot["assistantStream"]["revision"], 5,
        "start + 3 chunk frames + settled end = 5 frames for this reply"
    );
    assert!(
        snapshot["assistantStream"].get("activeAttempt").is_none(),
        "a settled turn has no active attempt: {snapshot}"
    );
    assert_eq!(snapshot["hasMore"], false);
    assert_eq!(snapshot["projections"]["asOfSeq"], snapshot["cursor"]);
    assert_eq!(snapshot["projections"]["values"]["permissions"]["currentValue"], "danger-full-access");
    assert_eq!(snapshot["projections"]["values"]["agentPreset"], "standard");
    assert_eq!(snapshot["projections"]["values"]["sessionStats"]["turns"], 1);
    assert_eq!(snapshot["records"].as_array().unwrap().len(), session.events().len());

    let list = kernel.list();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["sessionId"], created.session_id);
    assert_eq!(list[0]["projections"]["kind"], "sequenced");
    assert_eq!(list[0]["blank"], false);
}

#[test]
fn empty_content_still_produces_a_user_message_with_no_parts() {
    let (kernel, _dir) = kernel_with(Arc::new(MockLlm::echo()), "empty");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    session.prompt(Some("req-empty".into()), &json!([]), None);
    assert!(session.wait_idle(Duration::from_secs(5)));
    let events = session.events();
    let user = events_of(&events, "user/message")[0];
    assert_eq!(user.data["content"], json!([]));
    assert_eq!(
        events_of(&events, "assistant/message")[0].data["message"]["content"][0]["text"],
        "（本地回显：空消息）"
    );
}

// ---------------------------------------------------------------------------
// Agent semantics: system prompt, approval audit, compaction
// ---------------------------------------------------------------------------

/// A model double that records the exact requests the pipeline made.
struct RecordingLlm {
    requests: Mutex<Vec<Vec<ChatMessage>>>,
    reply: String,
}

impl RecordingLlm {
    fn new(reply: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            reply: reply.to_string(),
        }
    }

    fn requests(&self) -> Vec<Vec<ChatMessage>> {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }
}

impl Llm for RecordingLlm {
    fn complete(
        &self,
        request: &CompletionRequest,
        on_text: &mut dyn FnMut(&str),
        cancel: &CancelToken,
    ) -> Result<Completion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(request.messages.clone());
        on_text(&self.reply);
        Ok(Completion {
            text: self.reply.clone(),
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
}

fn run_one_prompt(llm: Arc<dyn Llm>, config: KernelConfig, tag: &str) -> Arc<Session> {
    let kernel = Kernel::new(llm, config).expect("kernel");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).expect("session");
    prompt(&session, "hello prompt");
    assert!(session.wait_idle(Duration::from_secs(5)), "{tag}: did not settle");
    session
}

#[test]
fn the_system_prompt_follows_the_preset_and_an_explicit_override() {
    // Standard preset: the prompt names the agent, the tools and the workspace.
    let dir = temp_workspace("prompt-standard");
    let recorder = Arc::new(RecordingLlm::new("ok"));
    let config = KernelConfig::new(&dir);
    run_one_prompt(Arc::clone(&recorder) as Arc<dyn Llm>, config, "standard");
    let request = recorder.requests().remove(0);
    assert_eq!(request[0].role, "system", "{request:?}");
    let prompt = request[0].content.as_deref().unwrap_or_default();
    assert!(prompt.contains("coding agent"), "{prompt}");
    assert!(prompt.contains("fs_read"), "{prompt}");
    assert!(prompt.contains(&dir.to_string_lossy().to_string()), "{prompt}");
    assert_eq!(request[1].role, "user");

    // Minimal preset: a shorter prompt.
    let dir = temp_workspace("prompt-minimal");
    let recorder = Arc::new(RecordingLlm::new("ok"));
    let mut config = KernelConfig::new(&dir);
    config.agent_preset = "minimal".into();
    run_one_prompt(Arc::clone(&recorder) as Arc<dyn Llm>, config, "minimal");
    let request = recorder.requests().remove(0);
    let prompt = request[0].content.as_deref().unwrap_or_default();
    assert!(prompt.contains("concise"), "{prompt}");

    // Explicit override wins over the preset.
    let dir = temp_workspace("prompt-override");
    let recorder = Arc::new(RecordingLlm::new("ok"));
    let mut config = KernelConfig::new(&dir);
    config.agent_preset = "minimal".into();
    config.system_prompt = Some("CUSTOM SYSTEM PROMPT".into());
    run_one_prompt(Arc::clone(&recorder) as Arc<dyn Llm>, config, "override");
    let request = recorder.requests().remove(0);
    assert_eq!(request[0].content.as_deref(), Some("CUSTOM SYSTEM PROMPT"));

    // `none` injects no system message at all.
    let dir = temp_workspace("prompt-none");
    let recorder = Arc::new(RecordingLlm::new("ok"));
    let mut config = KernelConfig::new(&dir);
    config.agent_preset = "none".into();
    run_one_prompt(Arc::clone(&recorder) as Arc<dyn Llm>, config, "none");
    let request = recorder.requests().remove(0);
    assert_eq!(request[0].role, "user", "no system prompt for preset=none");
}

#[test]
fn the_ask_policy_records_an_approval_pair_around_a_sensitive_tool() {
    let dir = temp_workspace("approval");
    let mut config = KernelConfig::new(&dir);
    config.approval_policy = ApprovalPolicy::Ask;
    let llm = Arc::new(MockLlm::scripted(vec![
        MockStep::Tools(vec![MockToolCall {
            name: "fs_write".into(),
            arguments: json!({ "path": "approval.txt", "content": "approved" }),
        }]),
        MockStep::Reply("wrote it".into()),
    ]));
    let kernel = Kernel::new(llm, config).unwrap();
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "write the file");
    assert!(session.wait_idle(Duration::from_secs(5)));

    let events = session.events();
    // The opening policy event reflects the configured policy.
    let policy = events_of(&events, "approval/policy");
    assert_eq!(policy.len(), 1);
    assert_eq!(policy[0].data["policy"], "ask");

    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    let call = kinds.iter().position(|kind| *kind == "tool/call").unwrap();
    let asked = kinds.iter().position(|kind| *kind == "approval/asked").unwrap();
    let decided = kinds.iter().position(|kind| *kind == "approval/decided").unwrap();
    let result = kinds.iter().position(|kind| *kind == "tool/result").unwrap();
    assert!(call < asked && asked < decided && decided < result, "{kinds:?}");

    let call_event = events_of(&events, "tool/call")[0];
    let asked_event = events_of(&events, "approval/asked")[0];
    let decided_event = events_of(&events, "approval/decided")[0];
    assert_eq!(asked_event.data["toolName"], "fs_write");
    assert_eq!(asked_event.data["callId"], call_event.data["callId"]);
    assert!(asked_event.data["reason"].is_string());
    assert_eq!(decided_event.data["id"], asked_event.data["id"]);
    assert_eq!(decided_event.data["outcome"], "allowed-once");
    // The tool still ran (local auto-answerer), so the file exists.
    assert!(dir.join("approval.txt").is_file());
}

#[test]
fn over_budget_context_is_compacted_with_the_audit_triplet() {
    let dir = temp_workspace("compaction");
    let mut config = KernelConfig::new(&dir);
    config.context_budget_tokens = 60;
    let kernel = Kernel::new(Arc::new(MockLlm::echo()), config).unwrap();
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    let long = "x".repeat(180);
    prompt(&session, &long);
    assert!(session.wait_idle(Duration::from_secs(5)));
    prompt(&session, &long);
    assert!(session.wait_idle(Duration::from_secs(5)));

    let events = session.events();
    let starts = events_of(&events, "compaction/start");
    let summaries = events_of(&events, "compaction/summary");
    let ends = events_of(&events, "compaction/end");
    assert_eq!(starts.len(), 1, "one compaction expected: {events:#?}");
    assert_eq!(summaries.len(), 1);
    assert_eq!(ends.len(), 1);
    assert_eq!(starts[0].data["compactionId"], summaries[0].data["compactionId"]);
    assert_eq!(ends[0].data["compactionId"], summaries[0].data["compactionId"]);
    assert_eq!(summaries[0].data["turn"], 2);
    let summary_text = summaries[0].data["summary"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(summary_text.starts_with("[compaction]"), "{summary_text}");
    assert!(summaries[0].data["shadowedTokenCount"].as_u64().unwrap() > 0);
    // The turn still completes after compaction.
    assert_eq!(events.last().unwrap().kind, "turn/end");
}

// ---------------------------------------------------------------------------
// Restore + mid-attempt baseline
// ---------------------------------------------------------------------------

#[test]
fn a_restored_session_keeps_its_history_and_continues_sequence_numbers() {
    let (kernel, dir) = kernel_with(Arc::new(MockLlm::echo()), "restore");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "first prompt");
    assert!(session.wait_idle(Duration::from_secs(5)));
    let meta = session.meta();
    let mut events = session.events();
    // A crash tail: a chunk landed but never settled.
    let tail_seq = events.last().unwrap().seq + 1;
    events.push(dsh_kernel::Event {
        kind: "assistant/chunk".into(),
        seq: tail_seq,
        time: 1_700_000_000_000,
        data: json!({
            "turn": 1, "step": 1, "attemptId": "attempt-crash",
            "revision": 1,
            "delta": { "type": "text", "text": "half of a reply" },
        }),
        surface_op: None,
    });
    let record = RestoreRecord {
        session_id: created.session_id.clone(),
        cwd: dir.clone(),
        agent_preset: "standard".into(),
        workspace_id: None,
        title: Some("Restored".into()),
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        last_prompt_at: meta.last_prompt_at,
        blank: meta.blank,
        events: events.clone(),
    };

    let kernel = Kernel::new(Arc::new(MockLlm::echo()), KernelConfig::new(&dir)).unwrap();
    let restored = kernel.restore(record);
    assert_eq!(kernel.list().len(), 1);
    assert_eq!(restored.cursor(), tail_seq as i64);
    assert_eq!(restored.events().len(), events.len());
    assert_eq!(restored.turn(), 1);
    assert_eq!(restored.summary()["projections"]["values"]["title"], "Restored");
    // The dead process had no live attempt: the snapshot must not claim one.
    let snapshot = restored.snapshot();
    assert!(snapshot.assistant_stream.get("activeAttempt").is_none());
    assert_eq!(snapshot.records.len(), events.len());
    assert!(
        snapshot.assistant_stream["revision"].as_u64().unwrap() > 0,
        "the baseline still counts the frames the crashed attempt produced"
    );

    // The model history was rebuilt from the durable events, so a new prompt
    // continues the same conversation with continuing seq numbers.
    prompt(&restored, "second prompt");
    assert!(restored.wait_idle(Duration::from_secs(5)));
    let after = restored.events();
    assert!(after.len() > events.len());
    assert_eq!(after[events.len()].seq, tail_seq + 1, "seq continues after the restore");
    let user_texts: Vec<Value> = events_of(&after, "user/message")
        .iter()
        .map(|event| event.data["content"][0]["text"].clone())
        .collect();
    assert_eq!(user_texts, vec![json!("first prompt"), json!("second prompt")]);
    let assistant_text = events_of(&after, "assistant/message")
        .last()
        .unwrap()
        .data["message"]["content"][0]["text"]
        .clone();
    assert!(assistant_text.as_str().unwrap().contains("second prompt"));
    assert_eq!(restored.turn(), 2);
}

#[test]
fn follow_opening_replays_the_half_written_assistant_text() {
    let reply = "MIDJOIN-ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789-abcdefghijklmnopqrstuvwxyz";
    let llm = Arc::new(
        MockLlm::scripted(vec![MockStep::Reply(reply.into())])
            .with_delay(Duration::from_millis(40)),
    );
    let (kernel, _dir) = kernel_with(llm, "midjoin");
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "stream slowly");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let current = session.events();
        let chunks = events_of(&current, "assistant/chunk");
        if chunks.len() >= 2 && session.is_running() {
            break;
        }
        assert!(Instant::now() < deadline, "the slow attempt never started streaming");
        std::thread::sleep(Duration::from_millis(5));
    }
    let (snapshot, state) = session.follow_opening();
    let baseline = &snapshot.assistant_stream;
    let active = &baseline["activeAttempt"];
    assert!(active.is_object(), "a running attempt must be in the baseline: {baseline}");
    assert_eq!(active["turn"], 1);
    assert_eq!(active["step"], 1);
    assert!(active["attemptId"].as_str().unwrap().starts_with("attempt-"));
    let texts: Vec<String> = active["stream"][0]["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    let prefix = texts.join("");
    assert!(!prefix.is_empty(), "the baseline must carry the half text");
    assert!(reply.starts_with(&prefix), "prefix {prefix:?} must match the reply");
    assert_eq!(active["nextIndex"], texts.len() as u64);
    let first_chunk_seq = events_of(&session.events(), "assistant/chunk")[0].seq as i64;
    assert_eq!(
        active["startedAfterSeq"].as_i64().unwrap(),
        first_chunk_seq - 1,
        "startedAfterSeq is the durable seq before the attempt"
    );
    assert_eq!(state.revision(), baseline["revision"].as_u64().unwrap());

    assert!(session.wait_idle(Duration::from_secs(10)));
    let (settled, state) = session.follow_opening();
    assert!(
        settled.assistant_stream.get("activeAttempt").is_none(),
        "a settled attempt leaves no activeAttempt: {}",
        settled.assistant_stream
    );
    assert_eq!(state.revision(), settled.assistant_stream["revision"].as_u64().unwrap());
    assert!(state.revision() > baseline["revision"].as_u64().unwrap());
}

#[test]
fn agent_preset_is_session_scoped_and_locked_after_the_first_turn() {
    let (kernel, _dir) = kernel_with(Arc::new(MockLlm::echo()), "preset-select");

    // A new Session defaults to `standard`; the mode is chosen per Session.
    let first = kernel.create(CreateRequest::default());
    assert_eq!(first.agent_preset, "standard");
    let remote = kernel.require(&first.session_id).unwrap();
    assert_eq!(remote.agent_preset(), "standard");

    // Before the first turn the mode can be selected and it changes the prompt
    // and the projection the UI reads.
    assert_eq!(remote.select_agent_preset("remote-operator").unwrap(), "remote-operator");
    assert_eq!(remote.agent_preset(), "remote-operator");
    assert_eq!(
        remote.projection_values()["agentPreset"],
        json!("remote-operator"),
        "the header badge reads the projection"
    );
    let prompt_text = remote.settings().system_prompt.unwrap_or_default();
    assert!(prompt_text.contains("remote-operator"), "prompt: {prompt_text}");

    // A second Session keeps its own mode: no global switch.
    let second = kernel.create(CreateRequest {
        agent_preset: Some("device-operator".into()),
        ..CreateRequest::default()
    });
    assert_eq!(second.agent_preset, "device-operator");

    // Unknown ids are refused instead of silently normalising.
    assert_eq!(
        remote.select_agent_preset("does-not-exist"),
        Err(dsh_kernel::PresetSelectError::NotFound("does-not-exist".into()))
    );

    // Once the Session starts its first turn the mode is frozen.
    let ack = prompt(&remote, "preset lock probe");
    assert_eq!(ack, json!({ "accepted": true }));
    assert!(remote.wait_idle(Duration::from_secs(5)), "turn did not settle");
    assert_eq!(
        remote.select_agent_preset("device-operator"),
        Err(dsh_kernel::PresetSelectError::Locked)
    );
    assert_eq!(remote.agent_preset(), "remote-operator");

    // The selection is recorded as an event and survives a snapshot reload.
    let recorded = remote.events();
    let selected: Vec<_> = events_of(&recorded, "agent-preset/selected");
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].data["agentPreset"], json!("remote-operator"));
}

#[test]
fn a_turn_can_run_thirty_steps_without_a_hidden_cap() {
    // Regression for "手机上跑任务执行 18 条左右就停下来了": the kernel default
    // is now 0 (unlimited), matching the official agent loop, so a long tool
    // chain must keep going well past the old 8/18 caps.
    let mut steps: Vec<MockStep> = (0..29)
        .map(|_| {
            MockStep::Tools(vec![MockToolCall {
                name: "fs_read".into(),
                arguments: json!({ "path": "seed.txt" }),
            }])
        })
        .collect();
    steps.push(MockStep::Reply("long turn done".into()));
    let llm = Arc::new(MockLlm::scripted(steps));
    let (kernel, dir) = kernel_with(llm.clone(), "long-turn");
    std::fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    assert_eq!(
        dsh_kernel::SessionSettings::default().max_steps,
        0,
        "the default session must not cap steps"
    );

    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "walk many files");
    assert!(session.wait_idle(Duration::from_secs(20)), "turn did not settle");

    let events = session.events();
    assert_eq!(llm.calls(), 30, "29 tool steps + final reply");
    assert_eq!(events_of(&events, "step/start").len(), 30);
    assert_eq!(events_of(&events, "tool/call").len(), 29);
    let ends = events_of(&events, "turn/end");
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].data["reason"]["kind"], "completed");
}

#[test]
fn an_explicit_step_cap_ends_visibly_with_step_limit() {
    // Only an explicit positive cap stops the turn, and it must report why.
    let llm = Arc::new(MockLlm::scripted(
        (0..4)
            .map(|_| {
                MockStep::Tools(vec![MockToolCall {
                    name: "fs_read".into(),
                    arguments: json!({ "path": "seed.txt" }),
                }])
            })
            .collect(),
    ));
    let dir = temp_workspace("step-cap");
    std::fs::write(dir.join("seed.txt"), "seed\n").unwrap();
    let mut config = KernelConfig::new(&dir);
    config.max_steps = 2;
    config.shell_timeout = Duration::from_secs(5);
    let kernel = Kernel::new(llm.clone(), config).unwrap();
    let created = kernel.create(CreateRequest::default());
    let session = kernel.require(&created.session_id).unwrap();
    prompt(&session, "stop after two");
    assert!(session.wait_idle(Duration::from_secs(10)), "turn did not settle");

    let events = session.events();
    assert_eq!(llm.calls(), 2);
    let ends = events_of(&events, "turn/end");
    assert_eq!(ends.len(), 1);
    let reason = &ends[0].data["reason"];
    assert_eq!(reason["kind"], "error");
    assert_eq!(reason["error"]["code"], "STEP_LIMIT");
    assert!(reason["error"]["message"]
        .as_str()
        .unwrap()
        .contains("步数上限"));
}
