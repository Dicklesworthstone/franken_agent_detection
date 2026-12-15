//! Native journals keep generation-scoped message keys and interpreter state
//! across live appends without treating the end of a poll as a terminal capture.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use franken_agent_detection::transcript::journal::{JournalIdentity, JournalSource, JournalStatus};
use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, NormalizedJournalCursor,
    NormalizedJournalEvent, NormalizedJournalGap, NormalizedJournalMessage,
    NormalizedJournalOptions, NormalizedJournalOutcome, NormalizedJournalPoll,
    poll_normalized_jsonl_file_journal, poll_normalized_jsonl_journal,
};
use franken_agent_detection::transcript::{ImportAuthority, TranscriptGapKind};
use franken_agent_detection::{TokenDataSource, extract_tokens_for_agent};
use serde_json::{Value, json};

fn source(format: NativeTranscriptFormat) -> JournalSource {
    JournalSource {
        identity: JournalIdentity {
            source_id: "selected-live-log".into(),
            principal_id: "archive-owner".into(),
            generation: "append-generation-1".into(),
            provider: match format {
                NativeTranscriptFormat::CodexExec | NativeTranscriptFormat::CodexRollout => "codex",
                NativeTranscriptFormat::PiAgent => "pi_agent",
                NativeTranscriptFormat::OhMyPi => "omp",
                NativeTranscriptFormat::ClaudeCodeProject
                | NativeTranscriptFormat::ClaudeCodeStream => "claude_code",
            }
            .into(),
            provider_version: "producer-contract-fixture-1".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn options(format: NativeTranscriptFormat, lines_per_poll: u64) -> NormalizedJournalOptions {
    NormalizedJournalOptions {
        import: NormalizedImportOptions {
            format,
            ..NormalizedImportOptions::default()
        },
        lines_per_poll,
    }
}

fn project_options(lines: u64) -> NormalizedJournalOptions {
    options(NativeTranscriptFormat::ClaudeCodeProject, lines)
}

fn claude(session: Option<&str>, role: &str, content: Value) -> Value {
    let mut row = json!({
        "type":role, "timestamp":1_730_000_000_000_i64, "cwd":"/native/cannot-override",
        "message":{"role":role, "content":content},
    });
    if let Some(session) = session {
        row["sessionId"] = session.into();
    }
    row
}

fn sdk_init(session: &str, model: &str) -> Value {
    json!({"type":"system", "subtype":"init", "session_id":session, "model":model,
        "cwd":"/native/cannot-override"})
}

fn sdk_message(session: &str, role: &str, content: Value) -> Value {
    let mut row = claude(None, role, content);
    row["session_id"] = session.into();
    row["parent_tool_use_id"] = Value::Null;
    row
}

fn sdk_result(session: &str, text: &str) -> Value {
    json!({"type":"result", "subtype":"success", "session_id":session, "is_error":false,
        "num_turns":1, "duration_ms":20, "duration_api_ms":10, "result":text,
        "usage":{"input_tokens":999, "output_tokens":888}})
}

fn thread(id: &str) -> Value {
    json!({"type":"thread.started", "thread_id":id})
}

fn turn() -> Value {
    json!({"type":"turn.started"})
}

fn terminal() -> Value {
    json!({"type":"turn.completed",
        "usage":{"input_tokens":10, "cached_input_tokens":2, "output_tokens":3}})
}

fn item(event: &str, item: Value) -> Value {
    json!({"type":event, "item":item})
}

fn text(id: &str, text: &str) -> Value {
    json!({"id":id, "type":"agent_message", "text":text})
}

fn plan(text: &str, completed: bool) -> Value {
    json!({"id":"plan", "type":"todo_list", "items":[{"text":text, "completed":completed}]})
}

fn command(status: &str, output: &str) -> Value {
    json!({"id":"command", "type":"command_execution", "command":"cargo test",
        "status":status, "aggregated_output":output,
        "exit_code":if status == "completed" {json!(0)} else {Value::Null}})
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn append(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn reload(cursor: &NormalizedJournalCursor) -> NormalizedJournalCursor {
    serde_json::from_slice(&serde_json::to_vec(cursor).unwrap()).unwrap()
}

#[derive(Default)]
struct Events {
    all: Vec<Value>,
    ordered: Vec<Value>,
    messages: Vec<NormalizedJournalMessage>,
    observations: Vec<Value>,
    gaps: Vec<NormalizedJournalGap>,
    ends: Vec<NormalizedJournalOutcome>,
}

impl Events {
    fn accept(&mut self, event: NormalizedJournalEvent) -> anyhow::Result<()> {
        let encoded = serde_json::to_value(&event)?;
        self.all.push(encoded.clone());
        if !matches!(&event, NormalizedJournalEvent::PollEnd(_)) {
            self.ordered.push(encoded);
        }
        match event {
            NormalizedJournalEvent::Message(message) => self.messages.push(message),
            NormalizedJournalEvent::Observation(observation) => {
                self.observations.push(serde_json::to_value(observation)?);
            }
            NormalizedJournalEvent::Gap(gap) => self.gaps.push(gap),
            NormalizedJournalEvent::PollEnd(outcome) => self.ends.push(outcome),
        }
        Ok(())
    }
}

fn poll(
    reader: &mut (impl Read + Seek),
    selected: &JournalSource,
    options: NormalizedJournalOptions,
    cursor: Option<&NormalizedJournalCursor>,
) -> (NormalizedJournalPoll, Events) {
    let mut events = Events::default();
    let result = poll_normalized_jsonl_journal(reader, selected, options, cursor, &mut |event| {
        events.accept(event)
    })
    .unwrap();
    assert_eq!(events.ends, [result.outcome.clone()]);
    (result, events)
}

fn original_record(bytes: &[u8], message: &NormalizedJournalMessage) -> Value {
    let span = message.id.record.span;
    serde_json::from_slice(
        &bytes[usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()],
    )
    .unwrap()
}

#[test]
fn empty_and_repeated_eof_polls_keep_live_cursors_without_native_completion_gaps() {
    assert!(
        !NormalizedJournalOptions::default()
            .import
            .transcript
            .allow_unterminated_final_record
    );
    for format in [
        NativeTranscriptFormat::ClaudeCodeProject,
        NativeTranscriptFormat::ClaudeCodeStream,
        NativeTranscriptFormat::CodexExec,
    ] {
        let selected = source(format);
        let mut reader = Cursor::new(Vec::<u8>::new());
        let (first, events) = poll(&mut reader, &selected, options(format, 10), None);
        assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
        assert!(first.outcome.caught_up);
        assert_eq!(first.outcome.pending_bytes, Some(0));
        assert_eq!(first.outcome.records_observed, 0);
        assert_eq!(first.outcome.messages_emitted, 0);
        assert!(events.ordered.is_empty());
        let saved = first.continuation.unwrap();
        assert_eq!(saved.byte_offset(), 0);
        assert_eq!(saved.lines_consumed(), 0);
        assert_eq!(saved.records_observed(), 0);
        assert_eq!(saved.messages_emitted(), 0);
        assert_eq!(saved.gaps(), 0);
        for _ in 0..2 {
            let (unchanged, events) = poll(
                &mut reader,
                &selected,
                options(format, 10),
                Some(&reload(&saved)),
            );
            assert!(events.ordered.is_empty());
            assert_eq!(unchanged.outcome, first.outcome);
            assert_eq!(
                serde_json::to_value(unchanged.continuation.unwrap()).unwrap(),
                serde_json::to_value(&saved).unwrap()
            );
        }
    }
}

#[test]
fn claude_appends_continue_message_indices_and_generation_keys_without_duplicates() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let mut reader = Cursor::new(jsonl(&[
        claude(Some("same"), "user", json!("First")),
        claude(Some("same"), "assistant", json!("Answer")),
    ]));
    reader.set_position(7);
    let (first, events) = poll(&mut reader, &selected, project_options(10), None);
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(first.outcome.records_observed, 2);
    assert_eq!(first.outcome.messages_emitted, 2);
    assert_eq!(events.messages.len(), 2);
    for (index, message) in events.messages.iter().enumerate() {
        assert_eq!(message.message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.id.record.source, selected.identity);
        assert_eq!(message.conversation.source, selected.identity);
        assert_eq!(message.workspace, selected.workspace);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert!(message.supporting_records.is_empty());
        assert_eq!(message.line, u64::try_from(index).unwrap() + 1);
        assert_eq!(message.source_ordinal, u64::try_from(index).unwrap());
        let identity = serde_json::to_value(&message.id.record.source).unwrap();
        assert_eq!(identity["generation"], "append-generation-1");
        assert!(identity.get("revision").is_none());
        assert_eq!(
            original_record(reader.get_ref(), message)["message"]["content"],
            message.message.content
        );
    }
    assert_ne!(events.messages[0].id, events.messages[1].id);
    let saved = reload(&first.continuation.unwrap());
    let (unchanged, events) = poll(&mut reader, &selected, project_options(10), Some(&saved));
    assert!(events.ordered.is_empty());
    assert_eq!(unchanged.outcome.messages_emitted, 2);
    reader.get_mut().extend(jsonl(&[
        claude(Some("same"), "user", json!("Next")),
        claude(None, "user", json!("Source-local session")),
    ]));
    let (next, events) = poll(&mut reader, &selected, project_options(10), Some(&saved));
    assert_eq!(events.messages.len(), 2);
    assert_eq!(events.messages[0].message.idx, 2);
    assert_eq!(events.messages[1].message.idx, 0);
    assert!(events.messages[1].conversation.native_session_id.is_none());
    assert_eq!(events.messages[0].source_ordinal, 2);
    assert_eq!(events.messages[0].line, 3);
    assert_eq!(events.messages[0].id.record.span.start, saved.byte_offset());
    assert_eq!(next.outcome.messages_emitted, 4);
    assert_eq!(
        next.continuation.unwrap().byte_offset(),
        u64::try_from(reader.get_ref().len()).unwrap()
    );
}

#[test]
fn split_utf8_and_complete_json_without_newline_stay_pending_until_committed() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let prefix = jsonl(&[claude(Some("run"), "user", json!("Committed"))]);
    let next = jsonl(&[claude(Some("run"), "assistant", json!("雪🙂 answer"))]);
    let snow = next
        .windows("雪".len())
        .position(|part| part == "雪".as_bytes())
        .unwrap();
    let split = snow + 2;
    let mut bytes = prefix.clone();
    bytes.extend_from_slice(&next[..split]);
    let mut reader = Cursor::new(bytes);
    let (first, events) = poll(&mut reader, &selected, project_options(10), None);
    assert_eq!(events.messages.len(), 1);
    assert!(events.gaps.is_empty());
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(
        first.outcome.pending_bytes,
        Some(u64::try_from(split).unwrap())
    );
    let saved = reload(&first.continuation.unwrap());
    assert_eq!(saved.byte_offset(), u64::try_from(prefix.len()).unwrap());
    reader
        .get_mut()
        .extend_from_slice(&next[split..next.len() - 1]);
    let (pending, events) = poll(&mut reader, &selected, project_options(10), Some(&saved));
    assert!(events.ordered.is_empty());
    assert_eq!(pending.outcome.gaps, 0);
    assert_eq!(pending.outcome.records_observed, 1);
    assert_eq!(
        serde_json::to_value(pending.continuation.unwrap()).unwrap(),
        serde_json::to_value(&saved).unwrap()
    );
    reader.get_mut().push(b'\n');
    let (committed, events) = poll(&mut reader, &selected, project_options(10), Some(&saved));
    assert_eq!(events.messages.len(), 1);
    assert_eq!(events.messages[0].message.content, "雪🙂 answer");
    assert_eq!(events.messages[0].message.idx, 1);
    assert_eq!(events.messages[0].line, 2);
    assert_eq!(events.messages[0].source_ordinal, 1);
    assert_eq!(events.messages[0].id.record.span.start, saved.byte_offset());
    assert_eq!(committed.outcome.pending_bytes, Some(0));
    assert_eq!(committed.outcome.status, JournalStatus::CaughtUp);
}

#[test]
fn replacing_an_uncommitted_tail_does_not_create_a_native_message_or_gap_for_the_old_tail() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let prefix = jsonl(&[claude(Some("run"), "user", json!("Committed"))]);
    let mut bytes = prefix.clone();
    bytes.extend_from_slice(b"{\"type\":\"assistant\",\"message\":{\"content\":\"old unfinished");
    let mut reader = Cursor::new(bytes);
    let (first, _) = poll(&mut reader, &selected, project_options(10), None);
    let saved = first.continuation.unwrap();
    reader.get_mut().truncate(prefix.len());
    reader.get_mut().extend(jsonl(&[claude(
        Some("run"),
        "assistant",
        json!("Replacement"),
    )]));
    let (next, events) = poll(&mut reader, &selected, project_options(10), Some(&saved));
    assert_eq!(next.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 1);
    assert_eq!(events.messages[0].message.content, "Replacement");
    assert_eq!(events.messages[0].message.idx, 1);
    assert_eq!(events.messages[0].id.record.span.start, saved.byte_offset());
}

#[test]
fn sdk_interleaving_terminal_dedup_and_reinitialization_survive_live_polls() {
    let format = NativeTranscriptFormat::ClaudeCodeStream;
    let selected = source(format);
    let settings = options(format, 100);
    let mut answer = sdk_message("a", "assistant", json!("Answer A"));
    answer["message"]["model"] = json!("response-model-a");
    answer["message"]["usage"] = json!({"input_tokens":7, "output_tokens":3});
    let mut reader = Cursor::new(jsonl(&[
        sdk_init("a", "model-a"),
        answer,
        sdk_init("b", "model-b"),
        sdk_message("b", "user", json!("Question B")),
    ]));
    let (first, first_events) = poll(&mut reader, &selected, settings, None);
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    assert!(first_events.gaps.is_empty());
    assert_eq!(first_events.messages.len(), 2);
    assert_eq!(
        first_events.messages[0].message.author.as_deref(),
        Some("response-model-a")
    );
    assert_eq!(
        extract_tokens_for_agent(
            "claude_code",
            &first_events.messages[0].message.extra,
            &first_events.messages[0].message.content,
            &first_events.messages[0].message.role,
        )
        .model_name
        .as_deref(),
        Some("response-model-a")
    );
    let saved = reload(&first.continuation.unwrap());
    let (idle, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(idle.outcome.status, JournalStatus::CaughtUp);
    assert!(events.ordered.is_empty());

    let mut completed_a = sdk_result("a", "Answer A");
    completed_a["structured_output"] = json!({"ok":true});
    reader
        .get_mut()
        .extend(jsonl(&[completed_a, sdk_result("b", "Answer B")]));
    let (second, second_events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(second.outcome.status, JournalStatus::CaughtUp);
    assert!(second_events.gaps.is_empty());
    assert_eq!(second_events.messages.len(), 2);
    assert_eq!(
        second_events.messages[0].message.extra["source"],
        "claude_structured_output"
    );
    assert_eq!(
        second_events.messages[0].message.author.as_deref(),
        Some("model-a")
    );
    assert_eq!(second_events.messages[1].message.content, "Answer B");
    assert_eq!(
        second_events.messages[1].message.author.as_deref(),
        Some("model-b")
    );
    assert_eq!(second_events.messages[1].message.idx, 1);
    let charged = first_events
        .messages
        .iter()
        .chain(&second_events.messages)
        .filter(|message| {
            extract_tokens_for_agent(
                "claude_code",
                &message.message.extra,
                &message.message.content,
                &message.message.role,
            )
            .data_source
                == TokenDataSource::Api
        })
        .count();
    assert_eq!(
        charged, 1,
        "terminal aggregate usage must remain an observation"
    );
    let saved = reload(&second.continuation.unwrap());

    reader.get_mut().extend(jsonl(&[
        sdk_init("a", "model-c"),
        sdk_message("a", "assistant", json!("Next answer A")),
    ]));
    let (third, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(third.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 1);
    // Verbose messages use their own reported model. The init model is
    // retained for terminal output and does not invent missing attribution.
    assert!(events.messages[0].message.author.is_none());
    assert_eq!(events.messages[0].message.idx, 2);
    assert_eq!(
        events.messages[0].conversation,
        first_events.messages[0].conversation
    );
    assert_eq!(third.outcome.messages_emitted, 5);
    let saved = reload(&third.continuation.unwrap());

    let mut completed_a = sdk_result("a", "Next answer A");
    completed_a["structured_output"] = json!({"revision":2});
    reader.get_mut().extend(jsonl(&[completed_a]));
    let (fourth, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(fourth.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 1);
    assert_eq!(
        events.messages[0].message.extra["source"],
        "claude_structured_output"
    );
    assert_eq!(
        events.messages[0].message.author.as_deref(),
        Some("model-c")
    );
    assert_eq!(events.messages[0].message.idx, 3);
    assert_eq!(fourth.outcome.messages_emitted, 6);
}

#[test]
fn sdk_post_terminal_messages_still_require_reinitialization_but_poll_eof_adds_no_gap() {
    let format = NativeTranscriptFormat::ClaudeCodeStream;
    let selected = source(format);
    let settings = options(format, 100);
    let mut reader = Cursor::new(jsonl(&[
        sdk_init("run", "model-a"),
        sdk_message("run", "assistant", json!("First")),
        sdk_result("run", "First"),
    ]));
    let (first, _) = poll(&mut reader, &selected, settings, None);
    let saved = first.continuation.unwrap();
    reader.get_mut().extend(jsonl(&[sdk_message(
        "run",
        "assistant",
        json!("Uninitialized next capture"),
    )]));
    let (next, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(next.outcome.status, JournalStatus::Partial);
    assert_eq!(events.messages.len(), 1);
    assert!(
        events
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
    );
    assert!(
        events
            .gaps
            .iter()
            .all(|gap| gap.kind != NormalizedGapKind::IncompleteCapture)
    );
    assert!(next.continuation.is_some());
}

#[test]
fn codex_progress_is_retained_across_idle_polls_and_replaced_by_completed_output() {
    let format = NativeTranscriptFormat::CodexExec;
    let selected = source(format);
    let settings = options(format, 100);
    let mut reader = Cursor::new(jsonl(&[
        thread("run"),
        turn(),
        item(
            "item.started",
            command("in_progress", "PRIVATE_PENDING_OUTPUT"),
        ),
    ]));
    let (first, events) = poll(&mut reader, &selected, settings, None);
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    assert!(events.messages.is_empty());
    assert!(events.gaps.is_empty());
    let saved = reload(&first.continuation.unwrap());
    assert!(!format!("{saved:?}").contains("PRIVATE_PENDING_OUTPUT"));
    assert!(
        serde_json::to_string(&saved)
            .unwrap()
            .contains("PRIVATE_PENDING_OUTPUT")
    );
    let (idle, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(idle.outcome.status, JournalStatus::CaughtUp);
    assert!(events.ordered.is_empty());

    reader.get_mut().extend(jsonl(&[item(
        "item.updated",
        command("in_progress", "Updated progress"),
    )]));
    let (updated, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert!(events.messages.is_empty());
    assert!(events.gaps.is_empty());
    let saved = reload(&updated.continuation.unwrap());
    reader.get_mut().extend(jsonl(&[
        item(
            "item.completed",
            command("completed", "Final command output"),
        ),
        terminal(),
    ]));
    let (finished, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(finished.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 2);
    assert_eq!(events.messages[0].message.invocations.len(), 1);
    assert_eq!(events.messages[1].message.role, "tool");
    assert_eq!(events.messages[1].message.content, "Final command output");
    for (index, message) in events.messages.iter().enumerate() {
        assert_eq!(message.message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.source_ordinal, 4);
        assert_eq!(message.line, 5);
        assert_eq!(message.id.record.source, selected.identity);
        assert_eq!(message.id.projection_index, u32::try_from(index).unwrap());
        assert_eq!(
            original_record(reader.get_ref(), message)["type"],
            "item.completed"
        );
        assert!(!message.message.content.contains("PRIVATE_PENDING_OUTPUT"));
        assert!(!message.message.content.contains("Updated progress"));
    }
    assert_eq!(events.messages[0].id.record, events.messages[1].id.record);
    assert_ne!(events.messages[0].id, events.messages[1].id);
    let saved = reload(&finished.continuation.unwrap());
    let (idle, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(idle.outcome.messages_emitted, 2);
    assert!(events.ordered.is_empty());
}

#[test]
fn codex_terminal_turn_flushes_latest_todo_at_its_saved_origin_and_resets_item_scope() {
    let format = NativeTranscriptFormat::CodexExec;
    let selected = source(format);
    let settings = options(format, 100);
    let mut reader = Cursor::new(jsonl(&[
        thread("run"),
        turn(),
        item("item.started", plan("Old plan", false)),
    ]));
    let (first, events) = poll(&mut reader, &selected, settings, None);
    assert!(events.messages.is_empty());
    let saved = reload(&first.continuation.unwrap());
    reader.get_mut().extend(jsonl(&[
        item("item.updated", plan("Latest plan", true)),
        item("item.completed", text("answer", "Completed answer")),
    ]));
    let (second, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(second.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(events.messages.len(), 1);
    assert_eq!(events.messages[0].message.content, "Completed answer");
    let saved = reload(&second.continuation.unwrap());
    reader.get_mut().extend(jsonl(&[terminal()]));
    let (third, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(third.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 1);
    let deferred = &events.messages[0];
    assert_eq!(deferred.message.content, "[x] Latest plan");
    assert_eq!(deferred.message.idx, 1);
    assert_eq!(deferred.source_ordinal, 3);
    assert_eq!(deferred.line, 4);
    assert_eq!(
        deferred.message.extra["cass"]["exec_snapshot_complete"],
        false
    );
    assert_eq!(
        original_record(reader.get_ref(), deferred)["type"],
        "item.updated"
    );
    let previous_key = serde_json::to_value(&deferred.id).unwrap();
    let saved = reload(&third.continuation.unwrap());
    reader.get_mut().extend(jsonl(&[
        turn(),
        item("item.completed", text("answer", "Same ID in the next turn")),
        terminal(),
    ]));
    let (fourth, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(fourth.outcome.status, JournalStatus::CaughtUp);
    assert!(events.gaps.is_empty());
    assert_eq!(events.messages.len(), 1);
    assert_eq!(events.messages[0].message.idx, 2);
    assert_ne!(
        serde_json::to_value(&events.messages[0].id).unwrap(),
        previous_key
    );
}

#[test]
fn a_new_codex_thread_flushes_unfinished_old_progress_once_without_eof_finalization() {
    let format = NativeTranscriptFormat::CodexExec;
    let selected = source(format);
    let settings = options(format, 100);
    let mut reader = Cursor::new(jsonl(&[
        thread("old"),
        turn(),
        item("item.started", text("pending", "Old progress")),
    ]));
    let (first, events) = poll(&mut reader, &selected, settings, None);
    assert!(events.messages.is_empty());
    assert!(events.gaps.is_empty());
    let saved = reload(&first.continuation.unwrap());
    reader.get_mut().extend(jsonl(&[
        thread("new"),
        turn(),
        item("item.completed", text("answer", "New answer")),
        terminal(),
    ]));
    let (next, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert_eq!(next.outcome.status, JournalStatus::Partial);
    assert_eq!(events.messages.len(), 2);
    assert_eq!(events.messages[0].message.content, "Old progress");
    assert_eq!(
        events.messages[0].conversation.native_session_id.as_deref(),
        Some("old")
    );
    assert_eq!(events.messages[0].line, 3);
    assert_eq!(events.messages[1].message.content, "New answer");
    assert_eq!(
        events.messages[1].conversation.native_session_id.as_deref(),
        Some("new")
    );
    assert!(
        events
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
    let saved = reload(&next.continuation.unwrap());
    let (idle, events) = poll(&mut reader, &selected, settings, Some(&saved));
    assert!(events.ordered.is_empty());
    assert_eq!(idle.outcome.gaps, next.outcome.gaps);
    assert_eq!(idle.outcome.messages_emitted, 2);
}

#[test]
fn bounded_polls_match_one_poll_native_messages_observations_gaps_and_replay_keys() {
    let fixtures = [
        (
            NativeTranscriptFormat::ClaudeCodeProject,
            jsonl(&[
                claude(Some("run"), "user", json!("Hello 雪🙂")),
                claude(
                    Some("run"),
                    "user",
                    json!([
                        {"type":"tool_result", "tool_use_id":"call", "content":"Tool output"},
                        {"type":"text", "text":"Continue"},
                        {"type":"future_content", "text":"Unknown native block"}
                    ]),
                ),
                claude(Some("other"), "assistant", json!("Another session")),
            ]),
        ),
        (
            NativeTranscriptFormat::ClaudeCodeStream,
            jsonl(&[
                sdk_init("run", "model"),
                sdk_message("run", "assistant", json!("Answer")),
                sdk_result("run", "Answer"),
            ]),
        ),
        (
            NativeTranscriptFormat::CodexExec,
            jsonl(&[
                thread("run"),
                turn(),
                item("item.started", plan("Before", false)),
                item("item.updated", plan("Latest", true)),
                item("item.completed", text("answer", "Answer")),
                terminal(),
            ]),
        ),
    ];
    for (format, bytes) in fixtures {
        let selected = source(format);
        let (whole, expected) = poll(
            &mut Cursor::new(&bytes),
            &selected,
            options(format, 100),
            None,
        );
        for lines in [1, 2, 4] {
            let settings = options(format, lines);
            let mut cursor: Option<NormalizedJournalCursor> = None;
            let mut actual = Events::default();
            let maximum_polls = bytes.iter().filter(|byte| **byte == b'\n').count() + 1;
            let mut caught_up = false;
            for _ in 0..maximum_polls {
                let next = poll_normalized_jsonl_journal(
                    &mut Cursor::new(&bytes),
                    &selected,
                    settings,
                    cursor.as_ref(),
                    &mut |event| actual.accept(event),
                )
                .unwrap();
                assert_eq!(
                    next.outcome.messages_emitted,
                    u64::try_from(actual.messages.len()).unwrap()
                );
                assert_eq!(
                    next.outcome.observations_emitted,
                    u64::try_from(actual.observations.len()).unwrap()
                );
                assert_eq!(next.outcome.gaps, u64::try_from(actual.gaps.len()).unwrap());
                let saved = next.continuation.unwrap();
                assert_eq!(saved.records_observed(), next.outcome.records_observed);
                assert_eq!(saved.messages_emitted(), next.outcome.messages_emitted);
                assert_eq!(saved.gaps(), next.outcome.gaps);
                cursor = Some(reload(&saved));
                if next.outcome.caught_up {
                    assert_eq!(next.outcome, whole.outcome);
                    caught_up = true;
                    break;
                }
                assert_eq!(next.outcome.status, JournalStatus::Limited);
                assert_eq!(next.outcome.pending_bytes, None);
            }
            assert!(caught_up);
            assert_eq!(actual.ordered, expected.ordered);
        }
    }
}

#[test]
fn cancelling_each_native_event_preserves_the_saved_cursor_for_exact_replay() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(100);
    let prefix = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    let (first, _) = poll(&mut Cursor::new(&prefix), &selected, settings, None);
    let saved = first.continuation.unwrap();
    let encoded = serde_json::to_vec(&saved).unwrap();
    let mut bytes = prefix;
    bytes.extend(jsonl(&[
        claude(
            Some("run"),
            "user",
            json!([
                {"type":"text", "text":"Keep the readable part"},
                {"type":"future_content", "text":"Rejected part"}
            ]),
        ),
        claude(Some("run"), "assistant", json!("Later answer")),
    ]));
    let (_, expected) = poll(&mut Cursor::new(&bytes), &selected, settings, Some(&saved));
    for target in ["message", "observation", "gap", "end"] {
        let mut attempted = Events::default();
        let error = poll_normalized_jsonl_journal(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            Some(&saved),
            &mut |event| {
                let stop = matches!(
                    (&event, target),
                    (NormalizedJournalEvent::Message(_), "message")
                        | (NormalizedJournalEvent::Observation(_), "observation")
                        | (NormalizedJournalEvent::Gap(_), "gap")
                        | (NormalizedJournalEvent::PollEnd(_), "end")
                );
                attempted.accept(event)?;
                if stop {
                    return Err(
                        io::Error::new(io::ErrorKind::Interrupted, "cancel native poll").into(),
                    );
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "cancel native poll");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(serde_json::to_vec(&saved).unwrap(), encoded);
        assert_eq!(attempted.all, expected.all[..attempted.all.len()]);
        let restored: NormalizedJournalCursor = serde_json::from_slice(&encoded).unwrap();
        let (_, replayed) = poll(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            Some(&restored),
        );
        assert_eq!(replayed.all, expected.all);
    }
}

#[test]
fn cancelling_a_native_boundary_flush_retries_the_retained_snapshot_with_the_same_key() {
    let format = NativeTranscriptFormat::CodexExec;
    let selected = source(format);
    let settings = options(format, 100);
    let mut bytes = jsonl(&[
        thread("run"),
        turn(),
        item("item.started", plan("Before", false)),
        item("item.updated", plan("Latest", true)),
    ]);
    let (first, events) = poll(&mut Cursor::new(&bytes), &selected, settings, None);
    assert!(events.messages.is_empty());
    let saved = reload(&first.continuation.unwrap());
    let before = serde_json::to_vec(&saved).unwrap();
    bytes.extend(jsonl(&[terminal()]));
    let mut attempted = None;
    let error = poll_normalized_jsonl_journal(
        &mut Cursor::new(&bytes),
        &selected,
        settings,
        Some(&saved),
        &mut |event| {
            if let NormalizedJournalEvent::Message(message) = event {
                attempted = Some(serde_json::to_value(message)?);
                anyhow::bail!("cancel retained plan");
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "cancel retained plan");
    assert_eq!(serde_json::to_vec(&saved).unwrap(), before);
    let (finished, events) = poll(
        &mut Cursor::new(&bytes),
        &selected,
        settings,
        Some(&reload(&saved)),
    );
    assert_eq!(finished.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(events.messages.len(), 1);
    assert_eq!(
        Some(serde_json::to_value(&events.messages[0]).unwrap()),
        attempted
    );
    assert_eq!(events.messages[0].source_ordinal, 3);
    assert_eq!(events.messages[0].line, 4);
}

#[test]
fn native_message_session_and_fanout_limits_remain_cumulative_across_appends() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let mut bounded = project_options(100);
    bounded.import.max_messages = 2;
    let mut reader = Cursor::new(jsonl(&[claude(Some("run"), "user", json!("First"))]));
    let (first, _) = poll(&mut reader, &selected, bounded, None);
    let saved = reload(&first.continuation.unwrap());
    reader
        .get_mut()
        .extend(jsonl(&[claude(Some("run"), "assistant", json!("Second"))]));
    let (second, _) = poll(&mut reader, &selected, bounded, Some(&saved));
    assert_eq!(second.outcome.messages_emitted, 2);
    let saved = reload(&second.continuation.unwrap());
    let (idle, events) = poll(&mut reader, &selected, bounded, Some(&saved));
    assert_eq!(idle.outcome.status, JournalStatus::CaughtUp);
    assert!(events.ordered.is_empty());
    assert!(idle.continuation.is_some());
    reader
        .get_mut()
        .extend(jsonl(&[claude(Some("run"), "user", json!("Over budget"))]));
    let (limited, events) = poll(&mut reader, &selected, bounded, Some(&saved));
    assert_eq!(limited.outcome.status, JournalStatus::Limited);
    assert_eq!(limited.outcome.messages_emitted, 2);
    assert!(limited.continuation.is_none());
    assert!(events.messages.is_empty());
    assert!(
        events
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::MessageLimit)
    );

    for session_limit in [false, true] {
        let mut bounded = project_options(100);
        if session_limit {
            bounded.import.max_sessions = 1;
        } else {
            bounded.import.max_messages_per_record = 1;
        }
        let mut reader = Cursor::new(jsonl(&[claude(Some("run"), "user", json!("Seed"))]));
        let (first, _) = poll(&mut reader, &selected, bounded, None);
        let saved = reload(&first.continuation.unwrap());
        let next = if session_limit {
            claude(Some("other"), "user", json!("Second session"))
        } else {
            claude(
                Some("run"),
                "user",
                json!([
                    {"type":"tool_result", "tool_use_id":"a", "content":"One"},
                    {"type":"tool_result", "tool_use_id":"b", "content":"Two"},
                    {"type":"text", "text":"Three"}
                ]),
            )
        };
        reader.get_mut().extend(jsonl(&[next]));
        let (limited, events) = poll(&mut reader, &selected, bounded, Some(&saved));
        assert_eq!(limited.outcome.status, JournalStatus::Limited);
        assert_eq!(limited.outcome.messages_emitted, 1);
        assert!(limited.continuation.is_none());
        assert!(
            events.messages.is_empty(),
            "a refused fanout must be admitted atomically"
        );
        let expected = if session_limit {
            NormalizedGapKind::SessionLimit
        } else {
            NormalizedGapKind::MessageLimit
        };
        assert!(events.gaps.iter().any(|gap| gap.kind == expected));
    }
}

#[test]
fn codex_native_item_and_retained_byte_limits_survive_idle_eof_and_append_polls() {
    let format = NativeTranscriptFormat::CodexExec;
    let selected = source(format);
    let first_item = item("item.started", text("one", "First"));
    for item_limit in [false, true] {
        let mut bounded = options(format, 100);
        if item_limit {
            bounded.import.max_native_items = 1;
        } else {
            bounded.import.max_native_bytes = jsonl(std::slice::from_ref(&first_item)).len() - 1;
        }
        let mut reader = Cursor::new(jsonl(&[thread("run"), turn(), first_item.clone()]));
        let (first, events) = poll(&mut reader, &selected, bounded, None);
        assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
        assert!(events.messages.is_empty());
        assert!(events.gaps.is_empty());
        let saved = reload(&first.continuation.unwrap());
        let (idle, events) = poll(&mut reader, &selected, bounded, Some(&saved));
        assert!(events.ordered.is_empty());
        assert_eq!(idle.outcome.status, JournalStatus::CaughtUp);
        reader
            .get_mut()
            .extend(jsonl(&[item("item.started", text("two", "Other"))]));
        let (limited, events) = poll(&mut reader, &selected, bounded, Some(&saved));
        assert_eq!(limited.outcome.status, JournalStatus::Limited);
        assert!(limited.continuation.is_none());
        assert!(events.messages.is_empty());
        assert!(
            events
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::ItemLimit)
        );
        assert!(
            events
                .gaps
                .iter()
                .all(|gap| gap.kind != NormalizedGapKind::IncompleteCapture)
        );
    }
}

#[test]
fn framing_limits_apply_to_the_generation_and_do_not_reset_at_caught_up_eof() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let prefix = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    for kind in [
        TranscriptGapKind::SourceByteLimit,
        TranscriptGapKind::RecordByteLimit,
        TranscriptGapKind::LineLimit,
        TranscriptGapKind::RecordLimit,
    ] {
        let mut bounded = project_options(10);
        match kind {
            TranscriptGapKind::SourceByteLimit => {
                bounded.import.transcript.limits.max_source_bytes =
                    u64::try_from(prefix.len()).unwrap();
            }
            TranscriptGapKind::RecordByteLimit => {
                bounded.import.transcript.limits.max_record_bytes =
                    u64::try_from(prefix.len()).unwrap();
            }
            TranscriptGapKind::LineLimit => bounded.import.transcript.limits.max_lines = 1,
            TranscriptGapKind::RecordLimit => bounded.import.transcript.limits.max_records = 1,
            _ => unreachable!(),
        }
        let mut reader = Cursor::new(prefix.clone());
        let (first, _) = poll(&mut reader, &selected, bounded, None);
        assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
        let saved = reload(&first.continuation.unwrap());
        let (idle, events) = poll(&mut reader, &selected, bounded, Some(&saved));
        assert!(events.ordered.is_empty());
        assert!(idle.continuation.is_some());
        reader.get_mut().extend(jsonl(&[claude(
            Some("run"),
            "assistant",
            json!("Large later answer".repeat(30)),
        )]));
        let (limited, events) = poll(&mut reader, &selected, bounded, Some(&saved));
        assert_eq!(limited.outcome.status, JournalStatus::Limited);
        assert_eq!(limited.outcome.messages_emitted, 1);
        assert!(limited.continuation.is_none());
        assert!(events.messages.is_empty());
        assert!(
            events
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::Framing(kind))
        );
    }
}

#[test]
fn unknown_native_records_and_framing_losses_remain_partial_without_reemission() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let mut bytes = jsonl(&[json!({"type":"future_provider_event"})]);
    bytes.extend_from_slice(b"broken JSON\n\xff\n");
    bytes.extend(jsonl(&[claude(Some("run"), "user", json!("Readable"))]));
    let mut reader = Cursor::new(bytes);
    let (first, events) = poll(&mut reader, &selected, project_options(100), None);
    assert_eq!(first.outcome.status, JournalStatus::Partial);
    assert!(first.outcome.caught_up);
    assert_eq!(events.messages.len(), 1);
    for kind in [
        NormalizedGapKind::UnknownRecord,
        NormalizedGapKind::Framing(TranscriptGapKind::MalformedJson),
        NormalizedGapKind::Framing(TranscriptGapKind::InvalidUtf8),
    ] {
        assert!(events.gaps.iter().any(|gap| gap.kind == kind));
    }
    assert!(
        events
            .gaps
            .iter()
            .all(|gap| gap.kind != NormalizedGapKind::IncompleteCapture)
    );
    let saved = reload(&first.continuation.unwrap());
    let (idle, events) = poll(&mut reader, &selected, project_options(100), Some(&saved));
    assert_eq!(idle.outcome.status, JournalStatus::Partial);
    assert!(events.ordered.is_empty());
    assert_eq!(idle.outcome.gaps, first.outcome.gaps);
    reader
        .get_mut()
        .extend(jsonl(&[claude(Some("run"), "assistant", json!("Later"))]));
    let (next, events) = poll(&mut reader, &selected, project_options(100), Some(&saved));
    assert_eq!(next.outcome.status, JournalStatus::Partial);
    assert_eq!(next.outcome.gaps, first.outcome.gaps);
    assert_eq!(events.messages.len(), 1);
    assert_eq!(events.messages[0].message.idx, 1);
    assert!(events.gaps.is_empty());
}

struct NeverRead;

impl Read for NeverRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("invalid native journal configuration reached the source reader");
    }
}

impl Seek for NeverRead {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        panic!("invalid native journal configuration sought the source reader");
    }
}

#[test]
fn unsupported_snapshot_profiles_and_unterminated_record_policy_fail_before_source_access() {
    for case in 0..8 {
        let mut settings = project_options(10);
        let mut selected = source(NativeTranscriptFormat::ClaudeCodeProject);
        match case {
            0 => {
                settings.import.format = NativeTranscriptFormat::CodexRollout;
                selected = source(NativeTranscriptFormat::CodexRollout);
            }
            1 => settings.import.transcript.allow_unterminated_final_record = true,
            2 => settings.lines_per_poll = 0,
            3 => settings.import.transcript.limits.max_sources = 0,
            4 => selected.identity.generation.clear(),
            5 => settings.import.max_messages = u64::MAX,
            6 | 7 => {
                let format = if case == 6 {
                    NativeTranscriptFormat::PiAgent
                } else {
                    NativeTranscriptFormat::OhMyPi
                };
                settings.import.format = format;
                selected = source(format);
            }
            _ => unreachable!(),
        }
        assert!(
            poll_normalized_jsonl_journal(
                &mut NeverRead,
                &selected,
                settings,
                None,
                &mut |_| panic!("invalid native journal request delivered events"),
            )
            .is_err()
        );
    }
}

#[test]
fn saved_native_cursors_bind_source_generation_workspace_and_every_import_option() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(10);
    let bytes = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    let (first, _) = poll(&mut Cursor::new(&bytes), &selected, settings, None);
    let saved = first.continuation.unwrap();
    for changed in 0..6 {
        let mut other = selected.clone();
        match changed {
            0 => other.identity.source_id.push_str("-other"),
            1 => other.identity.principal_id.push_str("-other"),
            2 => other.identity.generation.push_str("-other"),
            3 => other.identity.provider = "codex".into(),
            4 => other.identity.provider_version.push_str("-other"),
            _ => other.workspace = None,
        }
        assert!(
            poll_normalized_jsonl_journal(
                &mut NeverRead,
                &other,
                settings,
                Some(&saved),
                &mut |_| panic!("native cursor crossed caller identity or generation"),
            )
            .is_err()
        );
    }
    for changed in 0..15 {
        let mut other = settings;
        match changed {
            0 => other.lines_per_poll += 1,
            1 => other.import.format = NativeTranscriptFormat::ClaudeCodeStream,
            2 => other.import.max_messages += 1,
            3 => other.import.max_messages_per_record += 1,
            4 => other.import.max_sessions += 1,
            5 => other.import.max_native_items += 1,
            6 => other.import.max_native_bytes += 1,
            7 => other.import.max_provenance_links += 1,
            8 => other.import.transcript.recover_torn_records = false,
            9 => other.import.transcript.allow_unterminated_final_record = true,
            10 => other.import.transcript.limits.max_source_bytes += 1,
            11 => other.import.transcript.limits.max_record_bytes += 1,
            12 => other.import.transcript.limits.max_lines += 1,
            13 => other.import.transcript.limits.max_records += 1,
            _ => other.import.transcript.limits.max_sources += 1,
        }
        assert!(
            poll_normalized_jsonl_journal(
                &mut NeverRead,
                &selected,
                other,
                Some(&saved),
                &mut |_| panic!("native cursor changed its original budgets or profile"),
            )
            .is_err()
        );
    }
}

#[test]
fn corrupt_native_counts_profiles_versions_and_prefix_hashes_are_rejected_before_delivery() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(10);
    let bytes = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    let (first, _) = poll(&mut Cursor::new(&bytes), &selected, settings, None);
    let saved = first.continuation.unwrap();
    let original = serde_json::to_value(&saved).unwrap();
    let hash_byte = original["framing"]["prefix_hash"][0].as_u64().unwrap();
    for (path, replacement) in [
        ("/cursor_version", json!(999)),
        ("/normalizer_version", json!(999)),
        ("/native/messages", json!(999)),
        ("/native/last_span/end", json!(saved.byte_offset() + 1)),
        ("/native/last_line", json!(saved.lines_consumed() + 1)),
        ("/native/projector/Claude/stream", json!(true)),
        ("/native/projector/Claude/per_record", json!(0)),
        ("/native/projector/Claude/inner/sdk", json!(true)),
        ("/framing/prefix_hash/0", json!(hash_byte ^ 1)),
    ] {
        let mut encoded = original.clone();
        *encoded.pointer_mut(path).unwrap() = replacement;
        let corrupted: NormalizedJournalCursor = serde_json::from_value(encoded).unwrap();
        assert!(
            poll_normalized_jsonl_journal(
                &mut Cursor::new(&bytes),
                &selected,
                settings,
                Some(&corrupted),
                &mut |_| panic!("corrupted native continuation delivered events: {path}"),
            )
            .is_err()
        );
    }
    let mut unknown = original.clone();
    unknown["ignored_trust_me"] = true.into();
    assert!(serde_json::from_value::<NormalizedJournalCursor>(unknown).is_err());
    let (idle, events) = poll(
        &mut Cursor::new(&bytes),
        &selected,
        settings,
        Some(&reload(&saved)),
    );
    assert_eq!(idle.outcome.messages_emitted, 1);
    assert!(events.ordered.is_empty());
    assert_eq!(serde_json::to_value(&saved).unwrap(), original);
}

#[test]
fn rewriting_or_truncating_an_accepted_reader_prefix_invalidates_the_native_cursor() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let bytes = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    let (first, _) = poll(
        &mut Cursor::new(&bytes),
        &selected,
        project_options(10),
        None,
    );
    let saved = first.continuation.unwrap();
    for truncate in [false, true] {
        let mut changed = bytes.clone();
        if truncate {
            changed.pop();
        } else {
            changed[0] = b'!';
        }
        assert!(
            poll_normalized_jsonl_journal(
                &mut Cursor::new(changed),
                &selected,
                project_options(10),
                Some(&saved),
                &mut |_| panic!("changed accepted bytes reached native callbacks"),
            )
            .is_err()
        );
    }
}

#[test]
fn appends_inside_native_message_or_poll_end_callbacks_wait_for_the_next_poll() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(10);
    let initial = jsonl(&[claude(Some("run"), "user", json!("Initial"))]);
    let later = jsonl(&[claude(Some("run"), "assistant", json!("Appended"))]);
    for append_on_end in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.jsonl");
        fs::write(&path, &initial).unwrap();
        let mut events = Events::default();
        let mut appended = false;
        let first =
            poll_normalized_jsonl_file_journal(&path, &selected, settings, None, &mut |event| {
                let target = if append_on_end {
                    matches!(&event, NormalizedJournalEvent::PollEnd(_))
                } else {
                    matches!(&event, NormalizedJournalEvent::Message(_))
                };
                if target && !appended {
                    append(&path, &later);
                    appended = true;
                }
                events.accept(event)
            })
            .unwrap();
        assert!(appended);
        assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
        assert_eq!(
            first.outcome.observed_length,
            u64::try_from(initial.len()).unwrap()
        );
        assert_eq!(first.outcome.messages_emitted, 1);
        assert_eq!(events.messages.len(), 1);
        let saved = reload(&first.continuation.unwrap());
        assert_eq!(saved.byte_offset(), u64::try_from(initial.len()).unwrap());
        let mut next_events = Events::default();
        let next = poll_normalized_jsonl_file_journal(
            &path,
            &selected,
            settings,
            Some(&saved),
            &mut |event| next_events.accept(event),
        )
        .unwrap();
        assert_eq!(next.outcome.status, JournalStatus::CaughtUp);
        assert_eq!(next.outcome.messages_emitted, 2);
        assert_eq!(next_events.messages.len(), 1);
        assert_eq!(next_events.messages[0].message.content, "Appended");
        assert_eq!(next_events.messages[0].message.idx, 1);
        assert_eq!(next_events.messages[0].source_ordinal, 1);
        assert_eq!(next_events.messages[0].line, 2);
        assert_eq!(
            next_events.messages[0].id.record.span.start,
            saved.byte_offset()
        );
    }
}

#[test]
fn file_rewrite_truncation_replacement_removal_or_path_change_rejects_saved_native_state() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(10);
    let bytes = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    for change in ["rewrite", "truncate", "replace", "remove", "path"] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.jsonl");
        fs::write(&path, &bytes).unwrap();
        let first =
            poll_normalized_jsonl_file_journal(&path, &selected, settings, None, &mut |_| Ok(()))
                .unwrap();
        let saved = reload(&first.continuation.unwrap());
        let before = serde_json::to_vec(&saved).unwrap();
        let mut requested = path.clone();
        match change {
            "rewrite" => {
                let mut changed = bytes.clone();
                changed[0] = b'!';
                fs::write(&path, changed).unwrap();
            }
            "truncate" => fs::write(&path, &bytes[..bytes.len() - 1]).unwrap(),
            "remove" => fs::remove_file(&path).unwrap(),
            "replace" | "path" => {
                let replacement = directory.path().join("replacement.jsonl");
                fs::write(&replacement, &bytes).unwrap();
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                fs::File::open(&replacement)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                if change == "replace" {
                    fs::rename(replacement, &path).unwrap();
                } else {
                    requested = replacement;
                }
            }
            _ => unreachable!(),
        }
        assert!(
            poll_normalized_jsonl_file_journal(
                &requested,
                &selected,
                settings,
                Some(&saved),
                &mut |_| panic!("native delivery after source {change}"),
            )
            .is_err()
        );
        assert_eq!(serde_json::to_vec(&saved).unwrap(), before);
    }
}

#[test]
fn reader_and_file_native_continuations_cannot_exchange_filesystem_authority() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let settings = project_options(10);
    let bytes = jsonl(&[claude(Some("run"), "user", json!("Seed"))]);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected.jsonl");
    fs::write(&path, &bytes).unwrap();
    let (reader, _) = poll(&mut Cursor::new(&bytes), &selected, settings, None);
    let reader_cursor = reader.continuation.unwrap();
    assert!(
        poll_normalized_jsonl_file_journal(
            &path,
            &selected,
            settings,
            Some(&reader_cursor),
            &mut |_| panic!("reader cursor silently acquired file authority"),
        )
        .is_err()
    );
    let file =
        poll_normalized_jsonl_file_journal(&path, &selected, settings, None, &mut |_| Ok(()))
            .unwrap();
    let file_cursor = file.continuation.unwrap();
    assert!(
        poll_normalized_jsonl_journal(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            Some(&file_cursor),
            &mut |_| panic!("file cursor bypassed its selected-file identity"),
        )
        .is_err()
    );
}

#[test]
fn same_size_prefix_rewrites_during_native_message_or_gap_delivery_withhold_continuation() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    for rewrite_on_gap in [false, true] {
        let mut bytes = Vec::new();
        if rewrite_on_gap {
            bytes.extend(jsonl(&[json!({"type":"future_provider_event"})]));
        }
        bytes.extend(jsonl(&[
            claude(Some("run"), "user", json!("First")),
            claude(Some("run"), "assistant", json!("Second")),
        ]));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.jsonl");
        fs::write(&path, &bytes).unwrap();
        let mut rewritten = false;
        let mut events = Events::default();
        let result = poll_normalized_jsonl_file_journal(
            &path,
            &selected,
            project_options(100),
            None,
            &mut |event| {
                let target = if rewrite_on_gap {
                    matches!(&event, NormalizedJournalEvent::Gap(_))
                } else {
                    matches!(&event, NormalizedJournalEvent::Message(_))
                };
                if target && !rewritten {
                    let mut changed = bytes.clone();
                    changed[0] = b'!';
                    fs::write(&path, changed)?;
                    rewritten = true;
                }
                events.accept(event)
            },
        )
        .unwrap();
        assert!(rewritten);
        assert_eq!(result.outcome.status, JournalStatus::Changed);
        assert!(!result.outcome.caught_up);
        assert!(result.continuation.is_none());
        assert_eq!(events.ends, [result.outcome]);
        assert!(events.gaps.iter().any(|gap| {
            gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)
        }));
    }
}

#[test]
fn poll_end_mutation_rejects_caught_up_line_yield_and_all_hard_limit_receipts() {
    for mode in [
        "caught_up",
        "line_yield",
        "message_limit",
        "item_limit",
        "framing_source",
        "framing_bytes",
        "framing_lines",
        "framing_records",
    ] {
        let format = if mode == "item_limit" {
            NativeTranscriptFormat::CodexExec
        } else {
            NativeTranscriptFormat::ClaudeCodeProject
        };
        let selected = source(format);
        let mut settings = options(format, 100);
        let bytes = if mode == "item_limit" {
            settings.import.max_native_items = 1;
            jsonl(&[
                thread("run"),
                turn(),
                item("item.completed", text("one", "First")),
                item("item.completed", text("two", "Refused")),
            ])
        } else {
            let first = claude(Some("run"), "user", json!("First"));
            let first_length = u64::try_from(jsonl(std::slice::from_ref(&first)).len()).unwrap();
            match mode {
                "line_yield" => settings.lines_per_poll = 1,
                "message_limit" => settings.import.max_messages = 1,
                "framing_source" => {
                    settings.import.transcript.limits.max_source_bytes = first_length + 8
                }
                "framing_bytes" => {
                    settings.import.transcript.limits.max_record_bytes = first_length
                }
                "framing_lines" => settings.import.transcript.limits.max_lines = 1,
                "framing_records" => settings.import.transcript.limits.max_records = 1,
                _ => {}
            }
            jsonl(&[first, claude(Some("run"), "assistant", json!("Second"))])
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.jsonl");
        fs::write(&path, &bytes).unwrap();
        let mut events = Events::default();
        let mut terminal_seen = false;
        let error =
            poll_normalized_jsonl_file_journal(&path, &selected, settings, None, &mut |event| {
                assert!(
                    !terminal_seen,
                    "events followed a rejected terminal callback"
                );
                if let NormalizedJournalEvent::PollEnd(outcome) = &event {
                    terminal_seen = true;
                    assert_eq!(
                        outcome.status,
                        if mode == "caught_up" {
                            JournalStatus::CaughtUp
                        } else {
                            JournalStatus::Limited
                        }
                    );
                    let mut rewritten = bytes.clone();
                    rewritten[0] = b'!';
                    fs::write(&path, rewritten)?;
                }
                events.accept(event)
            })
            .unwrap_err();
        assert!(terminal_seen);
        assert!(
            error.to_string().contains("poll-end callback"),
            "{mode}: {error:#}"
        );
        assert_eq!(events.ends.len(), 1);
        if mode == "message_limit" {
            assert!(
                events
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == NormalizedGapKind::MessageLimit)
            );
        } else if mode == "item_limit" {
            assert!(
                events
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == NormalizedGapKind::ItemLimit)
            );
        } else if mode.starts_with("framing_") {
            assert!(
                events
                    .gaps
                    .iter()
                    .any(|gap| matches!(gap.kind, NormalizedGapKind::Framing(_)))
            );
        }
    }
}

#[test]
fn cancellation_after_a_poll_end_mutation_preserves_the_callers_original_error() {
    let selected = source(NativeTranscriptFormat::ClaudeCodeProject);
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected.jsonl");
    let bytes = jsonl(&[claude(Some("run"), "user", json!("First"))]);
    fs::write(&path, &bytes).unwrap();
    let mut ends = 0;
    let error = poll_normalized_jsonl_file_journal(
        &path,
        &selected,
        project_options(10),
        None,
        &mut |event| {
            if matches!(event, NormalizedJournalEvent::PollEnd(_)) {
                ends += 1;
                fs::write(&path, b"changed")?;
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "cancel native commit").into(),
                );
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(ends, 1);
    assert_eq!(error.to_string(), "cancel native commit");
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
}

#[test]
fn a_missing_selected_live_file_is_unavailable_without_native_finalization_or_sibling_reads() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("unrelated.jsonl"),
        jsonl(&[claude(Some("run"), "user", json!("Unselected"))]),
    )
    .unwrap();
    for format in [
        NativeTranscriptFormat::ClaudeCodeProject,
        NativeTranscriptFormat::ClaudeCodeStream,
        NativeTranscriptFormat::CodexExec,
    ] {
        let mut events = Events::default();
        let result = poll_normalized_jsonl_file_journal(
            &directory.path().join("missing.jsonl"),
            &source(format),
            options(format, 10),
            None,
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert_eq!(result.outcome.status, JournalStatus::Unavailable);
        assert!(result.continuation.is_none());
        assert!(events.messages.is_empty());
        assert_eq!(events.gaps.len(), 1);
        assert_eq!(
            events.gaps[0].kind,
            NormalizedGapKind::Framing(TranscriptGapKind::ReadError)
        );
    }
}
