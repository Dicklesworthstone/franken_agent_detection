//! Selected Codex rollout imports retain the scanner's native reconstruction
//! while exposing bounded, replayable observations of the original source.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read};

use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, ImportedMessage, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, NormalizedPageOptions, NormalizedTranscriptCursor,
    NormalizedTranscriptEvent, NormalizedTranscriptOutcome, collect_normalized_jsonl,
    stream_normalized_jsonl, stream_normalized_jsonl_file_page, stream_normalized_jsonl_page,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity,
    TranscriptSource, TranscriptStatus,
};
use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const THREAD: &str = "thread-selected-rollout";
const STAMP: &str = "2026-11-01T12:00:00Z";

fn source() -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "selected-native-rollout".into(),
            principal_id: "archive-owner".into(),
            revision: "snapshot-1".into(),
            provider: "codex".into(),
            provider_version: "native-contract-fixture-1".into(),
        },
        workspace: Some("/caller/selected-workspace".into()),
    }
}

fn options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::CodexRollout,
        ..NormalizedImportOptions::default()
    }
}

fn record(kind: &str, payload: Value) -> Value {
    json!({"type":kind, "timestamp":STAMP, "payload":payload})
}

fn session() -> Value {
    record(
        "session_meta",
        json!({"id":THREAD, "cwd":"/native/cannot-override", "model_provider":"openai",
            "history_mode":"paginated"}),
    )
}

fn turn(id: &str) -> Value {
    record("turn_context", json!({"turn_id":id, "model":"gpt-5.3"}))
}

fn event(kind: &str, mut payload: Value) -> Value {
    payload["type"] = kind.into();
    record("event_msg", payload)
}

fn prompt(text: &str) -> Value {
    event("user_message", json!({"message":text}))
}

fn reply(id: &str, text: &str) -> Value {
    record(
        "response_item",
        json!({"type":"message", "id":id, "role":"assistant", "phase":"final_answer",
            "content":[{"type":"output_text", "text":text}]}),
    )
}

fn completed(turn_id: &str, item: Value) -> Value {
    event(
        "item_completed",
        json!({"thread_id":THREAD, "turn_id":turn_id, "item":item,
            "started_at_ms":1_793_534_399_000_i64, "completed_at_ms":1_793_534_400_000_i64}),
    )
}

fn command(id: &str) -> Value {
    json!({"type":"CommandExecution", "id":id, "command":["sh", "-c", "printf hello"],
        "cwd":"/native/cannot-override", "parsed_cmd":[], "source":"agent", "status":"completed",
        "aggregated_output":"hello from shell", "exit_code":0})
}

fn usage(turn_id: &str, response_id: &str, output: i64) -> Value {
    record(
        "token_usage_record",
        json!({"thread_id":THREAD, "turn_id":turn_id, "response_id":response_id,
            "model":"gpt-5.4", "usage":{"input_tokens":100, "cached_input_tokens":40,
                "output_tokens":output, "reasoning_output_tokens":2, "total_tokens":100+output},
            "turn_token_usage":{"input_tokens":99999, "output_tokens":99999},
            "thread_token_usage":{"input_tokens":999999, "output_tokens":999999}}),
    )
}

fn notification(output: i64) -> Value {
    event(
        "token_count",
        json!({"info":{"last_token_usage":{"input_tokens":100, "cached_input_tokens":40,
            "output_tokens":output}, "total_token_usage":{"input_tokens":999999, "output_tokens":999999}}}),
    )
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn scan(bytes: &[u8]) -> NormalizedConversation {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rollout-selected.jsonl");
    fs::write(&path, bytes).unwrap();
    let context = ScanContext::with_roots(
        directory.path().join("unused-index"),
        vec![ScanRoot::local(path)],
        None,
    );
    let mut conversations = CodexConnector::new().scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.pop().unwrap()
}

fn import(bytes: &[u8]) -> CollectedNormalizedTranscript {
    collect_normalized_jsonl(bytes, &source(), options()).unwrap()
}

fn assert_scanner_parity(bytes: &[u8]) -> CollectedNormalizedTranscript {
    let imported = import(bytes);
    let native = scan(bytes);
    assert_eq!(
        imported.messages.len(),
        native.messages.len(),
        "native messages: {:#?}; import gaps: {:#?}",
        native.messages,
        imported.gaps
    );
    for (imported, native) in imported.messages.iter().zip(&native.messages) {
        assert_eq!(
            serde_json::to_value(&imported.message).unwrap(),
            serde_json::to_value(native).unwrap()
        );
    }
    imported
}

fn original_record(bytes: &[u8], message: &ImportedMessage) -> Value {
    let span = message.id.record.span;
    let start = usize::try_from(span.start).unwrap();
    let end = usize::try_from(span.end).unwrap();
    assert!(start < end && end <= bytes.len());
    assert_eq!(
        message.line,
        u64::try_from(bytes[..start].iter().filter(|byte| **byte == b'\n').count()).unwrap() + 1
    );
    serde_json::from_slice(&bytes[start..end]).unwrap()
}

fn contributing_lines(bytes: &[u8], message: &ImportedMessage) -> Vec<u64> {
    let mut lines = vec![message.line];
    let mut previous = None;
    for supporting in &message.supporting_records {
        assert_eq!(supporting.source, message.id.record.source);
        assert_eq!(
            supporting.decoder_version,
            message.id.record.decoder_version
        );
        assert_ne!(supporting, &message.id.record);
        let bounds = (supporting.span.start, supporting.span.end);
        if let Some(previous) = previous {
            assert!(
                previous < bounds,
                "supporting records must be sorted and unique"
            );
        }
        previous = Some(bounds);
        let start = usize::try_from(supporting.span.start).unwrap();
        let end = usize::try_from(supporting.span.end).unwrap();
        assert!(start < end && end <= bytes.len());
        let _: Value = serde_json::from_slice(&bytes[start..end]).unwrap();
        lines.push(
            u64::try_from(bytes[..start].iter().filter(|byte| **byte == b'\n').count()).unwrap()
                + 1,
        );
    }
    lines.sort_unstable();
    lines
}

#[derive(Default)]
struct Events {
    ordered: Vec<Value>,
    messages: Vec<ImportedMessage>,
    ends: Vec<NormalizedTranscriptOutcome>,
}

impl Events {
    fn accept(&mut self, event: NormalizedTranscriptEvent) -> anyhow::Result<()> {
        match event {
            NormalizedTranscriptEvent::End(outcome) => self.ends.push(outcome),
            event => {
                self.ordered.push(serde_json::to_value(&event)?);
                if let NormalizedTranscriptEvent::Message(message) = event {
                    self.messages.push(message);
                }
            }
        }
        Ok(())
    }
}

fn assert_pages_match(bytes: &[u8], lines_per_page: u64) -> Events {
    let selected = source();
    let mut expected = Events::default();
    let expected_outcome = stream_normalized_jsonl(bytes, &selected, options(), &mut |event| {
        expected.accept(event)
    })
    .unwrap();
    let mut reader = Cursor::new(bytes);
    let mut cursor: Option<NormalizedTranscriptCursor> = None;
    let mut actual = Events::default();
    let maximum_pages = bytes.iter().filter(|byte| **byte == b'\n').count() + 2;
    for _ in 0..maximum_pages {
        let page = stream_normalized_jsonl_page(
            &mut reader,
            &selected,
            NormalizedPageOptions {
                import: options(),
                lines_per_page,
            },
            cursor.as_ref(),
            &mut |event| actual.accept(event),
        )
        .unwrap();
        assert_eq!(actual.ends.last(), Some(&page.outcome));
        let Some(next) = page.continuation else {
            assert_eq!(page.outcome, expected_outcome);
            assert_eq!(actual.ordered, expected.ordered);
            return actual;
        };
        assert_eq!(page.outcome.status, TranscriptStatus::Limited);
        assert!(!page.outcome.reached_eof);
        assert_eq!(page.outcome.messages_emitted, 0);
        assert!(actual.messages.is_empty());
        assert_eq!(next.messages_emitted(), 0);
        if let Some(previous) = &cursor {
            assert!(next.byte_offset() > previous.byte_offset());
        }
        cursor = Some(serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap());
    }
    panic!("rollout pagination did not reach a final outcome");
}

#[test]
fn checked_in_modern_rollout_matches_scanner_tools_usage_and_source_identity() {
    let bytes = include_bytes!(
        "../fixtures/codex/sessions/2026/06/28/rollout-2026-06-28T10-00-00-modern-fixture.jsonl"
    );
    let imported = assert_scanner_parity(bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert!(imported.outcome.reached_eof);
    assert!(imported.gaps.is_empty());
    let selected = source();
    for (index, message) in imported.messages.iter().enumerate() {
        assert_eq!(message.message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.id.record.source, selected.identity);
        assert_eq!(message.conversation.source, selected.identity);
        assert_eq!(
            message.conversation.format,
            NativeTranscriptFormat::CodexRollout
        );
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some("thread-modern-1")
        );
        assert_eq!(message.workspace, selected.workspace);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert!(
            !message
                .message
                .content
                .contains("gAAAAA-opaque-no-plaintext")
        );
        assert!(matches!(
            original_record(bytes, message)["type"].as_str(),
            Some("event_msg" | "response_item")
        ));
        contributing_lines(bytes, message);
    }
    let calls: Vec<_> = imported
        .messages
        .iter()
        .flat_map(|message| &message.message.invocations)
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].name, "exec_command");
    assert_eq!(calls[1].name, "apply_patch");
    let measurements: Vec<_> = imported
        .messages
        .iter()
        .map(|message| {
            let message = &message.message;
            extract_tokens_for_agent("codex", &message.extra, &message.content, &message.role)
        })
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .collect();
    assert_eq!(measurements.len(), 1);
    assert_eq!(measurements[0].input_tokens, Some(120));
    assert_eq!(measurements[0].output_tokens, Some(45));
    for lines in [1, 2, 100] {
        assert_pages_match(bytes, lines);
    }
}

#[test]
fn duplicate_tool_representations_and_late_usage_revisions_match_native_reconstruction() {
    let raw_call = record(
        "response_item",
        json!({"type":"function_call", "id":"raw-call", "call_id":"call-a",
            "name":"functions.exec_command", "arguments":"{\"cmd\":\"printf hello\",\"yield_time_ms\":250}"}),
    );
    let raw_result = record(
        "response_item",
        json!({"type":"function_call_output", "id":"raw-output", "call_id":"call-a",
            "output":"hello from shell"}),
    );
    for raw_first in [false, true] {
        let native = completed("turn-a", command("call-a"));
        let mut rows = vec![session(), turn("turn-a")];
        if raw_first {
            rows.extend([
                raw_call.clone(),
                usage("turn-a", "response-a", 7),
                raw_result.clone(),
                native,
            ]);
        } else {
            rows.extend([
                native,
                usage("turn-a", "response-a", 7),
                raw_call.clone(),
                raw_result.clone(),
            ]);
        }
        rows.extend([notification(999), usage("turn-a", "response-a", 8)]);
        let bytes = jsonl(&rows);
        let imported = assert_scanner_parity(&bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert_eq!(imported.messages.len(), 2);
        let call = &imported.messages[0].message;
        let result = &imported.messages[1].message;
        assert_eq!(call.invocations.len(), 1);
        assert_eq!(call.invocations[0].name, "functions.exec_command");
        assert_eq!(
            call.invocations[0].arguments.as_ref().unwrap()["yield_time_ms"],
            250
        );
        assert_eq!(call.extra["cass"]["completed_item"]["id"], "call-a");
        let measured = extract_tokens_for_agent("codex", &call.extra, &call.content, &call.role);
        assert_eq!(measured.output_tokens, Some(8));
        assert_eq!(measured.input_tokens, Some(60));
        assert_eq!(measured.cache_read_tokens, Some(40));
        assert_eq!(measured.model_name.as_deref(), Some("gpt-5.4"));
        assert_eq!(measured.tool_call_count, 1);
        assert_eq!(result.role, "tool");
        assert_eq!(result.content, "hello from shell");
        assert!(result.invocations.is_empty());
        assert_eq!(imported.messages[0].line, 3);
        assert_eq!(imported.messages[1].line, if raw_first { 5 } else { 3 });
        let call_lines = contributing_lines(&bytes, &imported.messages[0]);
        assert!(
            call_lines.contains(&8),
            "late usage needs its own source record"
        );
        assert!(call_lines.contains(&if raw_first { 6 } else { 5 }));
        let result_lines = contributing_lines(&bytes, &imported.messages[1]);
        assert!(result_lines.contains(&6));
        assert_ne!(imported.messages[0].id, imported.messages[1].id);
        for lines in [1, 2, 100] {
            assert_pages_match(&bytes, lines);
        }
    }
}

#[test]
fn compaction_and_rollback_keep_archived_rows_and_their_control_provenance() {
    let rows = [
        session(),
        event("task_started", json!({"turn_id":"base"})),
        prompt("keep"),
        event("task_complete", json!({"turn_id":"base"})),
        record(
            "compacted",
            json!({"message":"summary not authored as a message"}),
        ),
        event("thread_rolled_back", json!({"num_turns":1})),
        prompt("projected"),
        record(
            "response_item",
            json!({"type":"message", "role":"user",
                "content":[{"type":"input_text", "text":"projected"}]}),
        ),
        reply("reply", "answer"),
        event("thread_rolled_back", json!({"num_turns":1})),
    ];
    let bytes = jsonl(&rows);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|message| (
                message.message.content.as_str(),
                message.message.extra["cass"]["rolled_back"]
                    .as_bool()
                    .unwrap(),
            ))
            .collect::<Vec<_>>(),
        [("keep", false), ("projected", true), ("answer", true)]
    );
    assert_eq!(imported.messages[1].line, 8);
    assert!(contributing_lines(&bytes, &imported.messages[1]).contains(&7));
    for message in &imported.messages[1..] {
        assert!(contributing_lines(&bytes, message).contains(&10));
        assert!(!message.message.content.contains("summary not authored"));
    }
    for lines in [1, 3] {
        assert_pages_match(&bytes, lines);
    }
}

#[test]
fn native_item_ids_reused_after_rollback_do_not_merge_branches_or_late_usage() {
    let rows = [
        session(),
        event("task_started", json!({"turn_id":"archived"})),
        prompt("first"),
        event("task_started", json!({"turn_id":"shared-turn"})),
        reply("shared", "old answer"),
        event("thread_rolled_back", json!({"num_turns":2})),
        event("task_started", json!({"turn_id":"shared-turn"})),
        completed(
            "shared-turn",
            json!({"type":"AgentMessage", "id":"shared",
                "content":[{"type":"Text", "text":"new answer"}]}),
        ),
        usage("archived", "archived-response", 2),
    ];
    let bytes = jsonl(&rows);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|message| (
                message.message.content.as_str(),
                message.message.extra["cass"]["rolled_back"]
                    .as_bool()
                    .unwrap(),
            ))
            .collect::<Vec<_>>(),
        [
            ("first", true),
            ("old answer", true),
            ("new answer", false),
            ("", true)
        ]
    );
    assert_eq!(imported.messages[1].line, 5);
    assert_eq!(imported.messages[2].line, 8);
    assert_eq!(imported.messages[3].line, 9);
    assert_ne!(imported.messages[1].id, imported.messages[2].id);
    assert!(contributing_lines(&bytes, &imported.messages[1]).contains(&6));
    let late = &imported.messages[3].message;
    assert_eq!(late.extra["cass"]["turn_id"], "archived");
    assert_eq!(
        extract_tokens_for_agent("codex", &late.extra, &late.content, &late.role).output_tokens,
        Some(2)
    );
    assert_pages_match(&bytes, 1);
}

#[test]
fn inherited_parent_records_cannot_supply_worker_messages_models_usage_or_rollback() {
    let owner = json!({"type":"session_meta", "ordinal":0, "payload":{
        "id":"worker", "cwd":"/native/worker", "model_provider":"child-provider",
        "thread_source":"subagent", "history_mode":"paginated", "subagent_history_start_ordinal":20}});
    let say = |ordinal: u64, role: &str, text: &str| {
        json!({"type":"response_item", "ordinal":ordinal, "payload":{"type":"message",
            "role":role, "content":[{"type":if role == "user" {"input_text"} else {"output_text"},
                "text":text}]}})
    };
    let rows = [
        owner,
        json!({"type":"session_meta", "ordinal":1, "payload":{
            "id":"parent", "cwd":"/native/parent", "model_provider":"parent-provider"}}),
        say(2, "user", "private parent question"),
        json!({"type":"turn_context", "ordinal":5, "payload":{
            "turn_id":"parent-turn", "model":"parent-model"}}),
        say(8, "assistant", "private parent answer"),
        json!({"type":"event_msg", "ordinal":9, "payload":{
            "type":"thread_rolled_back", "num_turns":1}}),
        record(
            "response_item",
            json!({"role":"user", "content":"missing native ordinal"}),
        ),
        say(20, "user", "worker question"),
        json!({"type":"turn_context", "ordinal":21, "payload":{
            "turn_id":"worker-turn", "model":"worker-model"}}),
        say(22, "assistant", "worker answer"),
        json!({"type":"token_usage_record", "ordinal":23, "payload":{
            "thread_id":"worker", "turn_id":"worker-turn", "response_id":"worker-response",
            "usage":{"input_tokens":4, "output_tokens":3}}}),
    ];
    let bytes = jsonl(&rows);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|message| message.message.content.as_str())
            .collect::<Vec<_>>(),
        ["worker question", "worker answer"]
    );
    for message in &imported.messages {
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some("worker")
        );
        assert_eq!(message.workspace, source().workspace);
        assert_eq!(message.message.extra["cass"]["thread_id"], "worker");
        assert!(message.message.extra["cass"].get("rolled_back").is_none());
        let origins = contributing_lines(&bytes, message);
        assert!(origins.iter().all(|line| *line == 1 || *line >= 8));
    }
    let answer = &imported.messages[1];
    let measured = extract_tokens_for_agent(
        "codex",
        &answer.message.extra,
        &answer.message.content,
        &answer.message.role,
    );
    assert_eq!(measured.output_tokens, Some(3));
    assert_eq!(measured.model_name.as_deref(), Some("worker-model"));
    let origins = contributing_lines(&bytes, answer);
    for line in [1, 9, 10, 11] {
        assert!(
            origins.contains(&line),
            "missing contributing line {line}: {origins:?}"
        );
    }
    for lines in [1, 4] {
        assert_pages_match(&bytes, lines);
    }
}

#[test]
fn ordinary_forks_keep_inherited_history_in_one_owner_conversation() {
    let rows = [
        record(
            "session_meta",
            json!({"id":"fork", "cwd":"/native/fork",
            "history_mode":"paginated", "forked_from_id":"worker"}),
        ),
        json!({"type":"session_meta", "ordinal":0, "payload":{
            "id":"worker", "cwd":"/native/worker", "model_provider":"worker-provider",
            "thread_source":"subagent", "history_mode":"paginated", "subagent_history_start_ordinal":20}}),
        json!({"type":"turn_context", "ordinal":2, "payload":{
            "turn_id":"inherited-turn", "model":"inherited-model"}}),
        json!({"type":"response_item", "ordinal":3, "payload":{"type":"message", "role":"user",
            "content":[{"type":"input_text", "text":"visible in ordinary fork"}]}}),
        json!({"type":"response_item", "ordinal":4, "payload":{"type":"message", "role":"assistant",
            "content":[{"type":"output_text", "text":"inherited answer"}]}}),
    ];
    let bytes = jsonl(&rows);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 2);
    for message in &imported.messages {
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some("fork")
        );
        assert_eq!(message.workspace, source().workspace);
        assert_eq!(message.message.extra["cass"]["thread_id"], "worker");
    }
    let answer = &imported.messages[1];
    assert_eq!(answer.message.extra["cass"]["model"], "inherited-model");
    let origins = contributing_lines(&bytes, answer);
    assert!(origins.contains(&2));
    assert!(origins.contains(&3));
    assert_pages_match(&bytes, 1);
}

#[test]
fn paired_prompts_retain_response_origin_and_both_contributing_source_records() {
    let raw = record(
        "response_item",
        json!({"type":"message", "id":"raw-prompt", "role":"user",
            "content":[{"type":"input_text", "text":"Inspect 雪🙂"}],
            "internal_chat_message_metadata_passthrough":{"turn_id":"one"}}),
    );
    let native = completed(
        "one",
        json!({"type":"UserMessage", "id":"display-prompt",
            "content":[{"type":"text", "text":"Inspect 雪🙂", "text_elements":[]}]}),
    );
    let legacy = event(
        "user_message",
        json!({"message":"Inspect 雪🙂", "turn_id":"one"}),
    );
    for duplicate in [native, legacy] {
        for raw_first in [false, true] {
            let mut rows = vec![session(), turn("one")];
            if raw_first {
                rows.extend([raw.clone(), duplicate.clone()]);
            } else {
                rows.extend([duplicate.clone(), raw.clone()]);
            }
            let bytes = jsonl(&rows);
            let imported = assert_scanner_parity(&bytes);
            assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
            assert_eq!(imported.messages.len(), 1);
            let message = &imported.messages[0];
            assert_eq!(message.message.content, "Inspect 雪🙂");
            assert_eq!(message.line, if raw_first { 3 } else { 4 });
            assert_eq!(original_record(&bytes, message), raw);
            let origins = contributing_lines(&bytes, message);
            assert!(origins.contains(&3) && origins.contains(&4));
            assert_pages_match(&bytes, 1);
        }
    }
}

#[test]
fn similar_rendered_prompts_without_matching_native_parts_or_turn_scope_stay_distinct() {
    let raw = |text: &str, turn_id: &str| {
        record(
            "response_item",
            json!({"type":"message", "id":"raw-prompt", "role":"user",
            "content":[{"type":"input_text", "text":text}],
            "internal_chat_message_metadata_passthrough":{"turn_id":turn_id}}),
        )
    };
    let cases = [
        (
            raw("[Image]", "one"),
            completed(
                "one",
                json!({"type":"UserMessage", "id":"display-prompt",
                "content":[{"type":"image", "image_url":"data:image/png;base64,NATIVE_IMAGE"}]}),
            ),
        ),
        (
            raw("Again", "two"),
            completed(
                "one",
                json!({"type":"UserMessage", "id":"display-prompt",
                "content":[{"type":"text", "text":"Again", "text_elements":[]}]}),
            ),
        ),
        (
            completed(
                "one",
                json!({"type":"UserMessage", "id":"prompt-a",
                "content":[{"type":"text", "text":"Again", "text_elements":[]}]}),
            ),
            completed(
                "one",
                json!({"type":"UserMessage", "id":"prompt-b",
                "content":[{"type":"text", "text":"Again", "text_elements":[]}]}),
            ),
        ),
    ];
    for (first, second) in cases {
        for reverse in [false, true] {
            let rows = if reverse {
                vec![session(), turn("one"), second.clone(), first.clone()]
            } else {
                vec![session(), turn("one"), first.clone(), second.clone()]
            };
            let bytes = jsonl(&rows);
            let imported = assert_scanner_parity(&bytes);
            assert_eq!(imported.messages.len(), 2);
            assert_ne!(imported.messages[0].id, imported.messages[1].id);
            assert!(
                imported
                    .messages
                    .iter()
                    .all(|message| { !message.message.content.contains("NATIVE_IMAGE") })
            );
            assert_pages_match(&bytes, 1);
        }
    }
}

#[test]
fn malformed_physical_lines_break_reply_adjacency_even_when_record_ordinals_are_adjacent() {
    let legacy = event(
        "agent_message",
        json!({"message":"done", "phase":"final_answer"}),
    );
    let raw = reply("answer", "done");
    let mut bytes = jsonl(&[session(), turn("one"), legacy.clone()]);
    bytes.extend_from_slice(b"{malformed\n");
    bytes.extend(jsonl(std::slice::from_ref(&raw)));
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[0].line, 3);
    assert_eq!(imported.messages[1].line, 5);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| matches!(gap.kind, NormalizedGapKind::Framing(_)))
    );
    assert_pages_match(&bytes, 1);

    // Without that physical separation, only the first position survives,
    // enriched by the raw reply's identity and source record.
    let bytes = jsonl(&[session(), turn("one"), legacy, raw]);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].line, 3);
    assert_eq!(
        imported.messages[0].message.extra["cass"]["item_id"],
        "answer"
    );
    let origins = contributing_lines(&bytes, &imported.messages[0]);
    assert!(origins.contains(&3) && origins.contains(&4));
    assert_pages_match(&bytes, 1);
}

#[test]
fn raw_retained_record_and_byte_budgets_are_cumulative_across_pages() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        prompt("bounded input"),
        reply(
            "answer",
            "This answer must wait for a complete bounded snapshot.",
        ),
    ]);
    for limited in [
        NormalizedImportOptions {
            max_native_items: 2,
            ..options()
        },
        NormalizedImportOptions {
            max_native_bytes: 32,
            ..options()
        },
    ] {
        let selected = source();
        let imported = collect_normalized_jsonl(bytes.as_slice(), &selected, limited).unwrap();
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert!(imported.messages.is_empty());
        assert!(
            imported
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::ItemLimit)
        );

        let mut cursor: Option<NormalizedTranscriptCursor> = None;
        let mut events = Events::default();
        let mut reached_limit = false;
        for _ in 0..6 {
            let page = stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &selected,
                NormalizedPageOptions {
                    import: limited,
                    lines_per_page: 1,
                },
                cursor.as_ref(),
                &mut |event| events.accept(event),
            )
            .unwrap();
            assert!(events.messages.is_empty());
            assert_eq!(page.outcome.status, TranscriptStatus::Limited);
            if let Some(next) = page.continuation {
                cursor = Some(serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap());
            } else {
                assert_eq!(page.outcome, imported.outcome);
                reached_limit = true;
                break;
            }
        }
        assert!(
            reached_limit,
            "native state limits must not return an endless continuation"
        );
    }
}

#[test]
fn reduced_tool_fanout_respects_message_and_per_record_limits_without_a_continuation() {
    let bytes = jsonl(&[session(), turn("one"), completed("one", command("call"))]);
    for limited in [
        NormalizedImportOptions {
            max_messages: 1,
            ..options()
        },
        NormalizedImportOptions {
            max_messages_per_record: 1,
            ..options()
        },
    ] {
        let mut events = Events::default();
        let page = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &source(),
            NormalizedPageOptions {
                import: limited,
                lines_per_page: 100,
            },
            None,
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert_eq!(page.outcome.status, TranscriptStatus::Limited);
        assert!(page.continuation.is_none());
        assert!(events.messages.len() <= 1);
        if limited.max_messages_per_record == 1 {
            assert!(
                events.messages.is_empty(),
                "one native record's fanout is admitted atomically"
            );
        }
        assert!(events.ordered.iter().any(|event| {
            serde_json::from_value::<NormalizedTranscriptEvent>(event.clone()).is_ok_and(|event| {
                matches!(event, NormalizedTranscriptEvent::Gap(gap)
                    if gap.kind == NormalizedGapKind::MessageLimit)
            })
        }));
    }
}

struct FailingRead<'a> {
    bytes: &'a [u8],
    position: usize,
    failure_at: usize,
}

impl Read for FailingRead<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.position >= self.failure_at {
            return Err(io::Error::other(
                "fixture failed before the native snapshot ended",
            ));
        }
        let count = output.len().min(self.failure_at - self.position);
        output[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

#[test]
fn read_failure_cannot_publish_messages_before_later_native_rollback_is_known() {
    let prefix = jsonl(&[
        session(),
        turn("one"),
        prompt("old question"),
        reply("old", "old answer"),
    ]);
    let mut bytes = prefix.clone();
    bytes.extend(jsonl(&[
        event("thread_rolled_back", json!({"num_turns":1})),
        prompt("replacement question"),
        reply("new", "replacement answer"),
    ]));
    let reader = FailingRead {
        bytes: &bytes,
        position: 0,
        failure_at: prefix.len(),
    };
    let imported = collect_normalized_jsonl(reader, &source(), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(!imported.outcome.reached_eof);
    assert!(imported.messages.is_empty());
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.detail.contains("fixture failed"))
    );
    // A retry against the complete snapshot produces the scanner's final view.
    let retried = assert_scanner_parity(&bytes);
    assert_eq!(retried.outcome.status, TranscriptStatus::Complete);
    assert_eq!(retried.messages.len(), 4);
    assert_eq!(
        retried.messages[0].message.extra["cass"]["rolled_back"],
        true
    );
    assert_eq!(
        retried.messages[3].message.extra["cass"]["rolled_back"],
        false
    );
}

#[test]
fn cancellation_during_eof_delivery_replays_the_original_keys_and_supporting_records() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply("answer", "I will run the command"),
        completed("one", command("call")),
    ]);
    let selected = source();
    let paged = NormalizedPageOptions {
        import: options(),
        lines_per_page: 3,
    };
    let mut prefix = Events::default();
    let first = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &selected,
        paged,
        None,
        &mut |event| prefix.accept(event),
    )
    .unwrap();
    assert!(prefix.messages.is_empty());
    let checkpoint = first.continuation.unwrap();
    let saved = serde_json::to_vec(&checkpoint).unwrap();
    let mut expected = Events::default();
    let finished = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &selected,
        paged,
        Some(&checkpoint),
        &mut |event| expected.accept(event),
    )
    .unwrap();
    assert!(finished.continuation.is_none());
    assert_eq!(finished.outcome.status, TranscriptStatus::Complete);
    assert_eq!(expected.messages.len(), 3);

    for cancel_on_end in [false, true] {
        let mut cancelled = Events::default();
        let failure = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            paged,
            Some(&checkpoint),
            &mut |event| {
                let stop = if cancel_on_end {
                    matches!(&event, NormalizedTranscriptEvent::End(_))
                } else {
                    matches!(&event, NormalizedTranscriptEvent::Message(_))
                };
                cancelled.accept(event)?;
                if stop {
                    anyhow::bail!("caller stopped delivery");
                }
                Ok(())
            },
        );
        assert!(failure.is_err());
        assert_eq!(serde_json::to_vec(&checkpoint).unwrap(), saved);
        assert_eq!(
            cancelled.ordered,
            expected.ordered[..cancelled.ordered.len()],
            "the failed attempt must be a prefix of the same deterministic events"
        );
        let restored: NormalizedTranscriptCursor = serde_json::from_slice(&saved).unwrap();
        let mut retry = Events::default();
        let page = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            paged,
            Some(&restored),
            &mut |event| retry.accept(event),
        )
        .unwrap();
        assert_eq!(page.outcome, finished.outcome);
        assert!(page.continuation.is_none());
        assert_eq!(retry.ordered, expected.ordered);
        for message in &retry.messages {
            contributing_lines(&bytes, message);
        }
    }
}

#[test]
fn native_archive_eof_does_not_require_a_stdout_turn_completion_record() {
    for rows in [
        vec![session()],
        vec![session(), turn("still-open")],
        vec![
            session(),
            turn("still-open"),
            reply("answer", "saved before another turn"),
        ],
    ] {
        let bytes = jsonl(&rows);
        let imported = import(&bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(imported.outcome.reached_eof);
        assert!(imported.gaps.is_empty());
        assert_pages_match(&bytes, 1);
    }
}

#[test]
fn model_usage_and_reconciliation_provenance_survives_conversation_conversion() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply("answer", "saved answer"),
        usage("one", "response", 5),
    ]);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.messages.len(), 1);
    let message = &imported.messages[0];
    assert_eq!(message.line, 3);
    let origins = contributing_lines(&bytes, message);
    for line in [1, 2, 3, 4] {
        assert!(
            origins.contains(&line),
            "missing source of native context or usage: {origins:?}"
        );
    }
    let expected_supporting = serde_json::to_value(&message.supporting_records).unwrap();
    let expected_identity = serde_json::to_value(&message.id).unwrap();
    let converted = imported.into_conversations("/display-only/does-not-need-to-exist.jsonl");
    assert_eq!(converted.conversations.len(), 1);
    let conversation = &converted.conversations[0].conversation;
    assert_eq!(conversation.workspace, source().workspace);
    assert_eq!(
        conversation.messages[0].extra["cass"]["import"]["id"],
        expected_identity
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["import"]["supporting_records"],
        expected_supporting
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["import"]["authority"],
        "observe_only"
    );
}

#[test]
fn same_stream_duplicates_distinct_turns_and_idless_items_do_not_collapse_globally() {
    let native = |turn_id: &str, id: &str| {
        completed(
            turn_id,
            json!({"type":"AgentMessage", "id":id,
            "content":[{"type":"Text", "text":"Continue"}]}),
        )
    };
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply("shared", "Continue"),
        native("one", "shared"),
        reply("independent", "Continue"),
        reply("independent", "Continue"),
        turn("two"),
        native("two", "shared"),
        reply("shared", "Continue"),
        reply("", "Continue"),
        native("two", ""),
    ]);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 6);
    assert!(
        imported
            .messages
            .iter()
            .all(|message| message.message.content == "Continue")
    );
    let keys: std::collections::HashSet<_> = imported
        .messages
        .iter()
        .map(|message| &message.id)
        .collect();
    assert_eq!(keys.len(), imported.messages.len());
    assert_eq!(imported.messages[0].message.extra["cass"]["turn_id"], "one");
    assert_eq!(imported.messages[3].message.extra["cass"]["turn_id"], "two");
    assert_pages_match(&bytes, 1);
}

#[test]
fn provenance_link_budget_fails_closed_before_publishing_reconstructed_messages() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply(
            "answer",
            "context and usage need their original source records",
        ),
        usage("one", "response", 5),
    ]);
    let limited = NormalizedImportOptions {
        max_provenance_links: 0,
        ..options()
    };
    let imported = collect_normalized_jsonl(bytes.as_slice(), &source(), limited).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    assert!(imported.messages.is_empty());
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::ProvenanceLimit)
    );

    let mut cursor: Option<NormalizedTranscriptCursor> = None;
    let mut events = Events::default();
    let mut stopped = false;
    for _ in 0..6 {
        let page = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &source(),
            NormalizedPageOptions {
                import: limited,
                lines_per_page: 1,
            },
            cursor.as_ref(),
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert!(events.messages.is_empty());
        if let Some(next) = page.continuation {
            cursor = Some(serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap());
        } else {
            assert_eq!(page.outcome, imported.outcome);
            assert_eq!(page.outcome.status, TranscriptStatus::Limited);
            stopped = true;
            break;
        }
    }
    assert!(
        stopped,
        "exhausted contributor storage cannot return a usable continuation"
    );
}

#[test]
fn final_coalescing_counts_existing_support_on_later_unpaired_rows() {
    // Different renderings prevent the adjacent plain-reply fast path. These
    // matching native item IDs are coalesced only in the final history pass.
    let bytes = jsonl(&[
        reply("same", "paired short reply"),
        event(
            "item_completed",
            json!({"item":{"type":"AgentMessage", "id":"same",
                "content":[{"type":"Text", "text":"paired short reply with native detail"}]}}),
        ),
        reply("other", "unrelated answer"),
        notification(3),
    ]);
    for cap in [1, 2] {
        let bounded = NormalizedImportOptions {
            max_provenance_links: cap,
            ..options()
        };
        let selected = source();
        let imported = collect_normalized_jsonl(bytes.as_slice(), &selected, bounded).unwrap();
        if cap == 1 {
            assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
            assert!(imported.messages.is_empty());
            assert!(
                imported
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == NormalizedGapKind::ProvenanceLimit)
            );
        } else {
            assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
            assert!(imported.gaps.is_empty());
            assert_eq!(imported.messages.len(), 2);
            assert_eq!(contributing_lines(&bytes, &imported.messages[0]), [1, 2]);
            assert_eq!(contributing_lines(&bytes, &imported.messages[1]), [3, 4]);
            assert_eq!(imported.messages[0].line, 1);
            assert_eq!(imported.messages[1].line, 3);
            let counted = &imported.messages[1].message;
            assert_eq!(
                extract_tokens_for_agent("codex", &counted.extra, &counted.content, &counted.role,)
                    .output_tokens,
                Some(3)
            );
        }

        let paged = NormalizedPageOptions {
            import: bounded,
            lines_per_page: 3,
        };
        let mut events = Events::default();
        let first = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            paged,
            None,
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert!(events.messages.is_empty());
        let saved = serde_json::to_vec(&first.continuation.unwrap()).unwrap();
        let checkpoint: NormalizedTranscriptCursor = serde_json::from_slice(&saved).unwrap();
        let final_page = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            paged,
            Some(&checkpoint),
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert!(final_page.continuation.is_none());
        assert_eq!(final_page.outcome, imported.outcome);
        assert_eq!(
            serde_json::to_value(&events.messages).unwrap(),
            serde_json::to_value(&imported.messages).unwrap()
        );
    }
}

#[test]
fn rejected_oversize_context_cannot_leave_later_messages_in_the_old_native_scope() {
    let oversized = "oversized-native-label-".repeat(220);
    assert!(oversized.len() > 4096);
    let rejected = [
        (
            record(
                "turn_context",
                json!({"turn_id":"new-turn", "model":oversized}),
            ),
            vec![("model", "gpt-5.3"), ("turn_id", "old-turn")],
        ),
        (
            record(
                "turn_context",
                json!({"turn_id":oversized, "model":"new-model"}),
            ),
            vec![("model", "gpt-5.3"), ("turn_id", "old-turn")],
        ),
        (
            record(
                "session_meta",
                json!({"id":oversized, "model_provider":"new-provider"}),
            ),
            vec![
                ("thread_id", THREAD),
                ("turn_id", "old-turn"),
                ("model", "gpt-5.3"),
                ("provider", "openai"),
            ],
        ),
        (
            record(
                "session_meta",
                json!({"id":"new-thread", "model_provider":oversized}),
            ),
            vec![
                ("thread_id", THREAD),
                ("turn_id", "old-turn"),
                ("model", "gpt-5.3"),
                ("provider", "openai"),
            ],
        ),
    ];
    for (rejected, stale_labels) in rejected {
        let bytes = jsonl(&[
            session(),
            turn("old-turn"),
            reply("before", "before rejected context"),
            rejected,
            reply("after", "after rejected context"),
        ]);
        let imported = import(&bytes);
        assert_ne!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(
            imported
                .gaps
                .iter()
                .any(|gap| { gap.kind == NormalizedGapKind::InvalidRecord && gap.line == 4 })
        );
        // Failing closed is valid. If a future implementation salvages later
        // records, it must explicitly invalidate every rejected native scope.
        for message in imported
            .messages
            .iter()
            .filter(|message| message.message.content == "after rejected context")
        {
            for (key, stale) in &stale_labels {
                assert_ne!(
                    message.message.extra["cass"][*key].as_str(),
                    Some(*stale),
                    "rejected context retained stale {key}: {:#?}",
                    message.message
                );
            }
        }
        assert_pages_match(&bytes, 1);
    }
}

#[test]
fn framing_rejection_of_oversized_context_does_not_publish_a_tentative_prefix() {
    let bytes = jsonl(&[
        session(),
        turn("old-turn"),
        reply("before", "before oversized context"),
        record(
            "turn_context",
            json!({"turn_id":"new-turn", "model":"new-model", "padding":"x".repeat(4096)}),
        ),
        reply("after", "after oversized context"),
    ]);
    let mut bounded = options();
    bounded.transcript.limits.max_record_bytes = 512;
    let imported = collect_normalized_jsonl(bytes.as_slice(), &source(), bounded).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    assert!(!imported.outcome.reached_eof);
    assert!(imported.messages.is_empty());
    assert!(imported.gaps.iter().any(|gap| {
        gap.line == 4
            && gap.kind
                == NormalizedGapKind::Framing(
                    franken_agent_detection::transcript::TranscriptGapKind::RecordByteLimit,
                )
    }));
}

#[test]
fn historical_bare_header_rollout_matches_scanner_and_keeps_original_source_records() {
    // Native v0.2-v0.20 JSONL contract also exercised by codex_historical_rollouts:
    // a bare first header opts in to bare response items and private state rows.
    const HISTORICAL_ID: &str = "5973b6c0-94b8-487b-a530-2aeb6098ae0e";
    let rows = [
        json!({"id":HISTORICAL_ID, "timestamp":"2025-05-07T17:24:21.597Z",
            "instructions":"private initialization text"}),
        json!({"type":"message", "id":null, "role":"user",
            "content":[{"type":"input_text", "text":"Inspect the build output"}]}),
        json!({"type":"function_call", "name":"build",
            "arguments":"{\"target\":\"lib\"}", "call_id":"build-1"}),
        json!({"type":"function_call_output", "call_id":"build-1",
            "output":"Compiled the library"}),
        json!({"type":"local_shell_call", "id":"old-shell", "status":"completed",
            "action":{"type":"exec", "command":["pwd"]}}),
        json!({"type":"reasoning", "id":"reasoning-visible",
            "summary":[{"type":"summary_text", "text":"Checked the output"}],
            "encrypted_content":"opaque-provider-secret"}),
        json!({"type":"reasoning", "id":"reasoning-opaque", "summary":[],
            "encrypted_content":"opaque-provider-secret"}),
        json!({"type":"message", "id":"answer", "role":"assistant",
            "content":[{"type":"output_text", "text":"The build passed"}]}),
        json!({"record_type":"state", "content":"private internal state"}),
    ];
    let bytes = jsonl(&rows);
    let imported = assert_scanner_parity(&bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert!(imported.outcome.reached_eof);
    assert!(imported.gaps.is_empty());
    assert_eq!(imported.messages.len(), 6);
    for (message, line) in imported.messages.iter().zip([2, 3, 4, 5, 6, 8]) {
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some(HISTORICAL_ID)
        );
        assert_eq!(message.workspace, source().workspace);
        assert_eq!(message.line, line);
        assert_eq!(message.source_ordinal, line - 1);
        assert_eq!(
            original_record(&bytes, message),
            rows[usize::try_from(line - 1).unwrap()]
        );
        assert!(contributing_lines(&bytes, message).contains(&1));
        assert!(message.message.created_at.is_none());
        let canonical = serde_json::to_string(&message.message).unwrap();
        assert!(!canonical.contains("private initialization text"));
        assert!(!canonical.contains("private internal state"));
        assert!(!canonical.contains("opaque-provider-secret"));
    }
    let call = &imported.messages[1].message;
    assert_eq!(call.invocations[0].arguments, Some(json!({"target":"lib"})));
    assert_eq!(call.invocations[0].call_id.as_deref(), Some("build-1"));
    assert_eq!(
        imported.messages[2].message.extra["cass"]["call_id"],
        "build-1"
    );
    assert_eq!(
        imported.messages[3].message.invocations[0].name,
        "local_shell"
    );
    assert_eq!(
        imported.messages[3].message.invocations[0]
            .call_id
            .as_deref(),
        Some("old-shell")
    );
    assert_eq!(
        imported.messages[4].message.author.as_deref(),
        Some("reasoning")
    );
    for lines in [1, 3] {
        assert_pages_match(&bytes, lines);
    }
}

#[test]
fn final_file_delivery_rejects_mutation_in_canonical_messages_or_terminal_callback() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply("first", "first saved answer"),
        reply("second", "second saved answer"),
    ]);
    for resumed in [false, true] {
        for mutate_on_end in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("rollout-selected.jsonl");
            fs::write(&path, &bytes).unwrap();
            let selection = SelectedTranscriptFile {
                path: path.clone(),
                source: source(),
            };
            let paged = NormalizedPageOptions {
                import: options(),
                lines_per_page: if resumed { 3 } else { 100 },
            };
            let checkpoint = if resumed {
                let mut prefix = Events::default();
                let first =
                    stream_normalized_jsonl_file_page(&selection, paged, None, &mut |event| {
                        prefix.accept(event)
                    })
                    .unwrap();
                assert!(prefix.messages.is_empty());
                Some(first.continuation.unwrap())
            } else {
                None
            };
            let saved = checkpoint
                .as_ref()
                .map(|cursor| serde_json::to_vec(cursor).unwrap());
            let mut events = Events::default();
            let mut changed = false;
            let result = stream_normalized_jsonl_file_page(
                &selection,
                paged,
                checkpoint.as_ref(),
                &mut |event| {
                    if changed {
                        assert!(
                            !matches!(&event, NormalizedTranscriptEvent::Message(_)),
                            "source mutation must stop the remaining reconstructed messages"
                        );
                        if mutate_on_end {
                            panic!("nothing may follow the rejected End callback");
                        }
                    }
                    let mutate = if mutate_on_end {
                        matches!(&event, NormalizedTranscriptEvent::End(_))
                    } else {
                        matches!(&event, NormalizedTranscriptEvent::Message(_))
                    };
                    if mutate {
                        changed = true;
                        let mut replacement = bytes.clone();
                        replacement.push(b'\n');
                        fs::write(&path, replacement)?;
                    }
                    events.accept(event)
                },
            );
            assert!(
                changed,
                "the requested final-delivery callback was never reached"
            );
            assert_eq!(events.ends.len(), 1);
            if mutate_on_end {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("completion callback"));
                assert_eq!(events.messages.len(), 2);
                assert_eq!(events.ends[0].status, TranscriptStatus::Complete);
            } else {
                let page = result.unwrap();
                assert_eq!(page.outcome.status, TranscriptStatus::Changed);
                assert_eq!(page.outcome.messages_emitted, 1);
                assert!(page.continuation.is_none());
                assert_eq!(events.messages.len(), 1);
                assert_eq!(events.ends, [page.outcome]);
                assert!(events.ordered.iter().any(|event| {
                    serde_json::from_value::<NormalizedTranscriptEvent>(event.clone())
                        .is_ok_and(|event| matches!(event, NormalizedTranscriptEvent::Gap(gap)
                            if gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)))
                }));
            }
            if let Some(checkpoint) = &checkpoint {
                assert_eq!(serde_json::to_vec(checkpoint).unwrap(), saved.unwrap());
                assert!(
                    stream_normalized_jsonl_file_page(
                        &selection,
                        paged,
                        Some(checkpoint),
                        &mut |_| panic!("a changed file accepted its old native checkpoint"),
                    )
                    .is_err()
                );
            }
        }
    }
}

#[test]
fn corrupted_pending_rollout_state_is_rejected_before_any_resume_delivery() {
    let bytes = jsonl(&[
        session(),
        turn("one"),
        reply("first", "first"),
        reply("other", "other"),
    ]);
    let selected = source();
    let paged = NormalizedPageOptions {
        import: options(),
        lines_per_page: 3,
    };
    let checkpoint = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &selected,
        paged,
        None,
        &mut |event| {
            assert!(!matches!(event, NormalizedTranscriptEvent::Message(_)));
            Ok(())
        },
    )
    .unwrap()
    .continuation
    .unwrap();
    let encoded = serde_json::to_value(&checkpoint).unwrap();
    let pending = &encoded["native"]["projector"]["CodexRollout"];
    assert_eq!(pending["records"].as_array().unwrap().len(), 3);
    let pending_bytes = pending["bytes"].as_u64().unwrap();
    let first_end = pending["records"][0]["span"]["end"].as_u64().unwrap();

    for (path, replacement) in [
        (
            "/native/projector/CodexRollout/options/max_provenance_links",
            json!(options().max_provenance_links + 1),
        ),
        (
            "/native/projector/CodexRollout/source/source_id",
            json!("another-source"),
        ),
        ("/native/projector/CodexRollout/source", Value::Null),
        (
            "/native/projector/CodexRollout/bytes",
            json!(pending_bytes + 1),
        ),
        ("/native/projector/CodexRollout/owner", json!(1)),
        ("/native/projector/CodexRollout/historical", json!(true)),
        (
            "/native/projector/CodexRollout/records/0/span/start",
            json!(first_end),
        ),
        ("/native/projector/CodexRollout/records/1/ordinal", json!(0)),
        ("/native/projector/CodexRollout/records/2/line", json!(0)),
        ("/native/projector/CodexRollout/records/0/value", json!([])),
        (
            "/native/projector/CodexRollout/records/2/ordinal",
            json!(checkpoint.records_observed()),
        ),
        (
            "/native/projector/CodexRollout/records/2/line",
            json!(checkpoint.lines_consumed() + 1),
        ),
    ] {
        let mut corrupted = encoded.clone();
        *corrupted.pointer_mut(path).unwrap() = replacement;
        let candidate: NormalizedTranscriptCursor = serde_json::from_value(corrupted).unwrap();
        assert!(
            stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &selected,
                paged,
                Some(&candidate),
                &mut |_| panic!("corrupt pending state reached delivery: {path}"),
            )
            .is_err(),
            "corrupt pending state was accepted: {path}"
        );
    }

    // Keep the native byte sum and monotonic order self-consistent while
    // relocating the final staged record into the still-unread fourth row.
    let mut corrupted = encoded.clone();
    let last = &mut corrupted["native"]["projector"]["CodexRollout"]["records"][2];
    let length = last["span"]["end"].as_u64().unwrap() - last["span"]["start"].as_u64().unwrap();
    last["span"]["start"] = json!(checkpoint.byte_offset());
    last["span"]["end"] = json!(checkpoint.byte_offset() + length);
    assert!(checkpoint.byte_offset() + length <= u64::try_from(bytes.len()).unwrap());
    let candidate: NormalizedTranscriptCursor = serde_json::from_value(corrupted).unwrap();
    assert!(
        stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            paged,
            Some(&candidate),
            &mut |_| panic!("unread source bytes acquired native message provenance"),
        )
        .is_err()
    );

    assert_eq!(serde_json::to_value(&checkpoint).unwrap(), encoded);
    let mut accepted = Events::default();
    let final_page = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &selected,
        paged,
        Some(&checkpoint),
        &mut |event| accepted.accept(event),
    )
    .unwrap();
    assert_eq!(final_page.outcome.status, TranscriptStatus::Complete);
    assert!(final_page.continuation.is_none());
    assert_eq!(
        serde_json::to_value(accepted.messages).unwrap(),
        serde_json::to_value(import(&bytes).messages).unwrap()
    );
}
