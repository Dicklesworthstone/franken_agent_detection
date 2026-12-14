//! Deferred Codex progress complements completed records without changing their keys.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, NormalizedTranscriptEvent,
    collect_normalized_jsonl, stream_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptIdentity, TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller".into(),
            revision: "immutable-snapshot".into(),
            provider: "codex".into(),
            provider_version: "captured-version".into(),
        },
        workspace: Some(PathBuf::from("/caller/workspace")),
    }
}

fn options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::CodexExec,
        ..Default::default()
    }
}

fn header(id: &str) -> Value {
    json!({"type":"thread.started","thread_id":id})
}

fn start() -> Value {
    json!({"type":"turn.started"})
}

fn end() -> Value {
    json!({"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}})
}

fn item(event: &str, value: Value) -> Value {
    json!({"type":event,"item":value})
}

fn text(id: &str, text: &str) -> Value {
    json!({"id":id,"type":"agent_message","text":text})
}

fn plan(id: &str, text: &str, completed: bool) -> Value {
    json!({"id":id,"type":"todo_list","items":[{"text":text,"completed":completed}]})
}

fn command() -> Value {
    json!({"id":"command","type":"command_execution","command":"cargo test",
        "aggregated_output":"partial output","exit_code":null,"status":"in_progress"})
}

fn bytes(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>()
        .into_bytes()
}

fn pending_rows(terminal: bool) -> Vec<Value> {
    let mut rows = vec![
        header("pending"),
        start(),
        item("item.started", plan("plan", "Before", false)),
        item("item.updated", plan("plan", "Latest plan", true)),
        item("item.started", text("progress", "Latest progress")),
    ];
    if terminal {
        rows.push(end());
    }
    rows
}

#[test]
fn terminal_plan_uses_latest_snapshot_after_completed_messages_with_original_provenance() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", plan("plan", "Before", false)),
        item("item.updated", plan("plan", "Latest", true)),
        item("item.completed", text("answer", "Completed answer")),
        end(),
    ];
    let encoded = bytes(&rows);
    let selected = source("archive");
    let imported = collect_normalized_jsonl(&encoded[..], &selected, options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[0].message.content, "Completed answer");
    assert_eq!(imported.messages[0].source_ordinal, 4);
    assert_eq!(imported.messages[0].id.projection_index, 0);
    assert_eq!(imported.messages[0].id.normalizer_version, 1);
    assert!(
        imported.messages[0].message.extra["cass"]
            .get("exec_snapshot_complete")
            .is_none()
    );
    assert_eq!(imported.messages[1].message.content, "[x] Latest");
    assert_eq!(imported.messages[1].source_ordinal, 3);
    assert_eq!(imported.messages[1].line, 4);
    assert_eq!(
        imported.messages[1].message.extra["cass"]["exec_snapshot_complete"],
        false
    );
    for (index, message) in imported.messages.iter().enumerate() {
        assert_eq!(message.message.idx, index as i64);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert_eq!(message.workspace, selected.workspace);
        assert_eq!(message.id.record.source, selected.identity);
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some("thread")
        );
        let span = message.id.record.span;
        let original: Value =
            serde_json::from_slice(&encoded[span.start as usize..span.end as usize]).unwrap();
        assert_eq!(original, rows[message.source_ordinal as usize]);
    }
    assert_eq!(
        imported.observations.last().unwrap().metadata["thread_token_usage"],
        end()["usage"]
    );
    let replay = collect_normalized_jsonl(&encoded[..], &selected, options()).unwrap();
    assert_eq!(json!(imported.messages), json!(replay.messages));
}

#[test]
fn accepted_completion_discards_provisional_snapshots_even_when_completion_is_empty() {
    for final_text in ["Final", ""] {
        let rows = [
            header("thread"),
            start(),
            item("item.started", text("answer", "Provisional text")),
            item("item.completed", text("answer", final_text)),
            end(),
        ];
        let imported =
            collect_normalized_jsonl(&bytes(&rows)[..], &source("completion"), options()).unwrap();
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert_eq!(imported.messages.len(), usize::from(!final_text.is_empty()));
        for message in &imported.messages {
            assert_eq!(message.message.content, "Final");
            assert_eq!(message.source_ordinal, 3);
            assert!(
                message.message.extra["cass"]
                    .get("exec_snapshot_complete")
                    .is_none()
            );
        }
    }
}

#[test]
fn empty_plan_replacement_or_completion_clears_earlier_steps() {
    for event in ["item.updated", "item.completed"] {
        let rows = [
            header("thread"),
            start(),
            item("item.started", plan("plan", "Must disappear", false)),
            item(event, json!({"id":"plan","type":"todo_list","items":[]})),
            end(),
        ];
        let imported =
            collect_normalized_jsonl(&bytes(&rows)[..], &source("empty-plan"), options()).unwrap();
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(imported.messages.is_empty());
    }
}

#[test]
fn eof_retains_latest_progress_after_completed_items_and_reports_incomplete_coverage() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", text("progress", "First")),
        item("item.completed", text("completed", "Already completed")),
        item("item.updated", text("progress", "Latest progress")),
    ];
    let imported = collect_normalized_jsonl(&bytes(&rows)[..], &source("eof"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(imported.outcome.reached_eof);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[0].message.content, "Already completed");
    assert_eq!(imported.messages[0].source_ordinal, 3);
    assert_eq!(imported.messages[1].message.content, "Latest progress");
    assert_eq!(imported.messages[1].source_ordinal, 4);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture && gap.line == 5)
    );
}

#[test]
fn failed_capture_keeps_latest_plan_and_capture_failed_without_duplicate_error_messages() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", plan("plan", "Before", false)),
        item("item.updated", plan("plan", "Latest", true)),
        json!({"type":"error","message":"Provider failed"}),
        json!({"type":"turn.failed","error":{"message":"Provider failed"}}),
    ];
    let imported =
        collect_normalized_jsonl(&bytes(&rows)[..], &source("failed"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[0].message.content, "Provider failed");
    assert_eq!(imported.messages[0].source_ordinal, 4);
    assert_eq!(imported.messages[1].message.content, "[x] Latest");
    assert_eq!(imported.messages[1].source_ordinal, 3);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::CaptureFailed)
    );
    assert!(
        !imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
}

#[test]
fn interrupted_thread_retains_old_snapshot_identity_without_routing_it_to_the_new_header() {
    let rows = [
        header("old"),
        start(),
        item("item.started", text("same", "Old progress")),
        header("new"),
        start(),
        item("item.completed", text("same", "New completed")),
        end(),
    ];
    let imported =
        collect_normalized_jsonl(&bytes(&rows)[..], &source("boundary"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(
        imported.messages[0]
            .conversation
            .native_session_id
            .as_deref(),
        Some("old")
    );
    assert_eq!(imported.messages[0].source_ordinal, 2);
    assert_eq!(
        imported.messages[1]
            .conversation
            .native_session_id
            .as_deref(),
        Some("new")
    );
    assert_eq!(imported.messages[1].message.idx, 0);
    assert_ne!(imported.messages[0].id, imported.messages[1].id);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
}

#[test]
fn unfinished_tool_snapshot_keeps_the_call_without_fabricating_a_completed_result() {
    let rows = [header("thread"), start(), item("item.started", command())];
    let imported = collect_normalized_jsonl(&bytes(&rows)[..], &source("tool"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 1);
    let message = &imported.messages[0];
    assert_eq!(message.source_ordinal, 2);
    assert_eq!(message.message.role, "assistant");
    assert_eq!(message.message.invocations[0].name, "exec_command");
    assert_eq!(
        message.message.invocations[0].arguments,
        Some(json!({"cmd":"cargo test"}))
    );
    assert_eq!(message.message.extra["cass"]["status"], "in_progress");
    assert_eq!(
        message.message.extra["cass"]["exec_snapshot_complete"],
        false
    );
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
}

#[test]
fn deferred_delivery_cannot_rewind_unfinished_session_control_locations() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", plan("plan", "Progress", false)),
        start(),
    ];
    let imported =
        collect_normalized_jsonl(&bytes(&rows)[..], &source("control"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].source_ordinal, 2);
    let gap = imported
        .gaps
        .iter()
        .rev()
        .find(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
        .unwrap();
    assert_eq!(gap.line, 4);
    assert_eq!(gap.span, imported.observations.last().unwrap().id.span);
}

struct Chunks<'a> {
    bytes: &'a [u8],
    size: usize,
}

impl Read for Chunks<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self.size.min(self.bytes.len()).min(output.len());
        output[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];
        Ok(count)
    }
}

#[test]
fn bom_crlf_and_utf8_chunks_do_not_change_deferred_replay_keys_or_byte_spans() {
    let rows = [
        header("unicode"),
        start(),
        item("item.started", text("answer", "雪 first")),
        item("item.updated", text("answer", "雪🙂 latest")),
    ];
    let encoded = format!(
        "\u{feff}  {}\r\n\n{}",
        rows[0],
        rows[1..]
            .iter()
            .map(|row| format!("  {row} \r\n"))
            .collect::<String>()
    );
    let raw = encoded.as_bytes();
    let selected = source("unicode");
    let expected = collect_normalized_jsonl(raw, &selected, options()).unwrap();
    assert_eq!(expected.outcome.status, TranscriptStatus::Partial);
    assert_eq!(expected.messages[0].source_ordinal, 3);
    assert_eq!(expected.messages[0].line, 5);
    let span = expected.messages[0].id.record.span;
    assert_eq!(
        serde_json::from_slice::<Value>(&raw[span.start as usize..span.end as usize]).unwrap(),
        rows[3]
    );
    for size in [1, 2, 3, 7, raw.len()] {
        let actual =
            collect_normalized_jsonl(Chunks { bytes: raw, size }, &selected, options()).unwrap();
        assert_eq!(json!(actual), json!(expected));
    }
}

#[test]
fn a_read_failure_keeps_accepted_progress_and_explicitly_incomplete_source_coverage() {
    struct FailsAfter(io::Cursor<Vec<u8>>);
    impl Read for FailsAfter {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if self.0.position() < self.0.get_ref().len() as u64 {
                self.0.read(output)
            } else {
                Err(io::Error::other("source read failed"))
            }
        }
    }
    let rows = [
        header("thread"),
        start(),
        item("item.started", text("progress", "Keep progress")),
    ];
    let imported = collect_normalized_jsonl(
        FailsAfter(io::Cursor::new(bytes(&rows))),
        &source("failed-read"),
        options(),
    )
    .unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(!imported.outcome.reached_eof);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].message.content, "Keep progress");
    assert_eq!(imported.messages[0].source_ordinal, 2);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| matches!(gap.kind, NormalizedGapKind::Framing(_)))
    );
}

#[test]
fn consumer_error_during_eof_progress_stops_without_end_or_later_file_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first.jsonl");
    let second = temp.path().join("second.jsonl");
    fs::write(&first, bytes(&pending_rows(false))).unwrap();
    fs::write(
        &second,
        bytes(&[
            header("later"),
            start(),
            item("item.completed", text("answer", "Never delivered")),
            end(),
        ]),
    )
    .unwrap();
    let selected = [
        SelectedTranscriptFile {
            path: first,
            source: source("first"),
        },
        SelectedTranscriptFile {
            path: second,
            source: source("second"),
        },
    ];
    let mut messages = 0;
    let mut ends = 0;
    let mut observations = Vec::new();
    let error = stream_normalized_jsonl_files(&selected, options(), &mut |event| {
        match event {
            NormalizedTranscriptEvent::Message(_) => {
                messages += 1;
                anyhow::bail!("consumer stopped");
            }
            NormalizedTranscriptEvent::End(_) => ends += 1,
            NormalizedTranscriptEvent::Observation(observation) => {
                observations.push(observation.id.source.source_id)
            }
            NormalizedTranscriptEvent::Gap(_) => {}
        }
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("consumer stopped"));
    assert_eq!(messages, 1);
    assert_eq!(ends, 0);
    assert!(observations.iter().all(|source| source == "first"));
}
