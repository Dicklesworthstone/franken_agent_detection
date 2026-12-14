//! Native normalization resumes with its lifecycle state and original replay keys.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, ImportedMessage, ImportedObservation, NativeTranscriptFormat,
    NormalizedGapKind, NormalizedImportOptions, NormalizedPageOptions, NormalizedTranscriptCursor,
    NormalizedTranscriptEvent, NormalizedTranscriptGap, NormalizedTranscriptOutcome,
    stream_normalized_jsonl, stream_normalized_jsonl_file_page, stream_normalized_jsonl_page,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity,
    TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};

fn source(provider: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "selected-archive".into(),
            principal_id: "archive-owner".into(),
            revision: "immutable-snapshot-1".into(),
            provider: provider.into(),
            provider_version: "producer-version-1".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn options(format: NativeTranscriptFormat, lines_per_page: u64) -> NormalizedPageOptions {
    NormalizedPageOptions {
        import: NormalizedImportOptions {
            format,
            ..NormalizedImportOptions::default()
        },
        lines_per_page,
    }
}

fn project_options(lines_per_page: u64) -> NormalizedPageOptions {
    options(NativeTranscriptFormat::ClaudeCodeProject, lines_per_page)
}

fn claude(session: Option<&str>, role: &str, content: Value) -> Value {
    let mut record = json!({
        "type": role, "timestamp": 1_730_000_000_000_i64,
        "cwd": "/native/cannot-override",
        "message": {"role": role, "content": content},
    });
    if let Some(session) = session {
        record["sessionId"] = session.into();
    }
    if role == "assistant" {
        record["message"]["model"] = "claude-sonnet-4-5".into();
        record["message"]["usage"] = json!({"input_tokens": 8, "output_tokens": 3});
    }
    record
}

fn sdk_init(session: &str, model: &str) -> Value {
    json!({"type":"system", "subtype":"init", "session_id":session,
        "model":model, "cwd":"/native/cannot-override"})
}

fn sdk_message(session: &str, role: &str, text: &str) -> Value {
    let mut record = claude(None, role, json!(text));
    record["session_id"] = session.into();
    record["parent_tool_use_id"] = Value::Null;
    record
}

fn sdk_result(session: &str, text: &str) -> Value {
    json!({"type":"result", "subtype":"success", "session_id":session,
        "is_error":false, "num_turns":1, "duration_ms":20, "duration_api_ms":10,
        "result":text, "usage":{"input_tokens":999, "output_tokens":888}})
}

fn header(session: &str) -> Value {
    json!({"type":"thread.started", "thread_id":session})
}

fn start() -> Value {
    json!({"type":"turn.started"})
}

fn end() -> Value {
    json!({"type":"turn.completed",
        "usage":{"input_tokens":10, "cached_input_tokens":2, "output_tokens":3}})
}

fn item(event: &str, value: Value) -> Value {
    json!({"type":event, "item":value})
}

fn text(id: &str, value: &str) -> Value {
    json!({"id":id, "type":"agent_message", "text":value})
}

fn plan(value: &str, completed: bool) -> Value {
    json!({"id":"plan", "type":"todo_list",
        "items":[{"text":value, "completed":completed}]})
}

fn command(status: &str, output: &str) -> Value {
    json!({"id":"command", "type":"command_execution", "command":"cargo test",
        "status":status, "aggregated_output":output,
        "exit_code": if status == "completed" { json!(0) } else { Value::Null }})
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

#[derive(Default)]
struct Events {
    ordered: Vec<Value>,
    messages: Vec<ImportedMessage>,
    observations: Vec<ImportedObservation>,
    gaps: Vec<NormalizedTranscriptGap>,
    ends: Vec<NormalizedTranscriptOutcome>,
}

impl Events {
    fn accept(&mut self, event: NormalizedTranscriptEvent) -> anyhow::Result<()> {
        if !matches!(event, NormalizedTranscriptEvent::End(_)) {
            self.ordered.push(serde_json::to_value(&event)?);
        }
        match event {
            NormalizedTranscriptEvent::Message(message) => self.messages.push(message),
            NormalizedTranscriptEvent::Observation(observation) => {
                self.observations.push(observation);
            }
            NormalizedTranscriptEvent::Gap(gap) => self.gaps.push(gap),
            NormalizedTranscriptEvent::End(end) => self.ends.push(end),
        }
        Ok(())
    }
}

struct CountedReader {
    inner: Cursor<Vec<u8>>,
    chunk: usize,
    reads: Vec<(u64, usize)>,
    seeks: usize,
}

impl CountedReader {
    fn new(bytes: &[u8], chunk: usize) -> Self {
        Self {
            inner: Cursor::new(bytes.to_vec()),
            chunk,
            reads: Vec::new(),
            seeks: 0,
        }
    }
}

impl Read for CountedReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let position = self.inner.position();
        let size = self.chunk.min(output.len());
        let count = self.inner.read(&mut output[..size])?;
        self.reads.push((position, count));
        Ok(count)
    }
}

impl Seek for CountedReader {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.seeks += 1;
        self.inner.seek(position)
    }
}

fn assert_pages_match(
    bytes: &[u8],
    source: &TranscriptSource,
    options: NormalizedPageOptions,
    chunk: usize,
) -> (
    CollectedNormalizedTranscript,
    Vec<NormalizedTranscriptOutcome>,
) {
    let mut expected = Events::default();
    let expected_outcome = stream_normalized_jsonl(bytes, source, options.import, &mut |event| {
        expected.accept(event)
    })
    .unwrap();
    let mut reader = CountedReader::new(bytes, chunk);
    // The first request selects the whole snapshot, not the current position.
    reader
        .inner
        .set_position(u64::try_from(bytes.len() / 2).unwrap());
    let mut events = Events::default();
    let mut cursor: Option<NormalizedTranscriptCursor> = None;
    let maximum_pages = bytes.iter().filter(|byte| **byte == b'\n').count() + 2;
    for _ in 0..maximum_pages {
        let prior_ends = events.ends.len();
        let page = stream_normalized_jsonl_page(
            &mut reader,
            source,
            options,
            cursor.as_ref(),
            &mut |event| events.accept(event),
        )
        .unwrap();
        assert_eq!(&events.ends[prior_ends..], &[page.outcome.clone()]);
        assert_eq!(
            page.outcome.messages_emitted,
            u64::try_from(events.messages.len()).unwrap()
        );
        assert_eq!(
            page.outcome.observations_emitted,
            u64::try_from(events.observations.len()).unwrap()
        );
        assert_eq!(page.outcome.gaps, u64::try_from(events.gaps.len()).unwrap());
        let Some(next) = page.continuation else {
            assert_eq!(page.outcome, expected_outcome);
            assert_eq!(events.ordered, expected.ordered);
            return (
                CollectedNormalizedTranscript {
                    messages: events.messages,
                    observations: events.observations,
                    gaps: events.gaps,
                    outcome: page.outcome,
                },
                events.ends,
            );
        };
        assert_eq!(page.outcome.status, TranscriptStatus::Limited);
        assert!(!page.outcome.reached_eof);
        assert_eq!(next.byte_offset(), page.outcome.bytes_consumed);
        assert_eq!(next.records_observed(), page.outcome.records_observed);
        assert_eq!(next.messages_emitted(), page.outcome.messages_emitted);
        assert_eq!(next.gaps(), page.outcome.gaps);
        assert!(next.lines_consumed() > 0);
        let offset = usize::try_from(next.byte_offset()).unwrap();
        assert_eq!(bytes[offset - 1], b'\n');
        if let Some(previous) = &cursor {
            assert!(next.byte_offset() > previous.byte_offset());
        }
        // Every page is a persisted/reloaded checkpoint, including native state.
        cursor = Some(serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap());
    }
    panic!("native pagination made no progress");
}

#[test]
fn claude_pages_preserve_sessions_fanout_and_provenance_across_utf8_reads() {
    let first = claude(Some("run"), "user", json!("雪🙂 inspect this"));
    let fanout = claude(
        Some("run"),
        "user",
        json!([
            {"type":"tool_result", "tool_use_id":"a", "content":"First result"},
            {"type":"tool_result", "tool_use_id":"b", "content":"Second result"},
            {"type":"text", "text":"Continue"}
        ]),
    );
    let mut bytes = format!("\u{feff}  {first} \r\n\n").into_bytes();
    bytes.extend(jsonl(&[
        claude(Some("run"), "assistant", json!("Initial answer")),
        fanout,
        claude(Some("other"), "user", json!("Same display name")),
        // The source-local session has no map-compatible string identity.
        claude(None, "user", json!("Unlabelled session")),
        claude(Some("run"), "assistant", json!("Final answer")),
        claude(None, "assistant", json!("Unlabelled reply")),
    ]));
    let selected = source("claude_code");
    for lines in [1, 2, 4] {
        for chunk in [1, 3, 8192] {
            let (imported, pages) =
                assert_pages_match(&bytes, &selected, project_options(lines), chunk);
            assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
            assert!(pages.iter().all(|page| page.gaps == 0));
            let run_indices: Vec<_> = imported
                .messages
                .iter()
                .filter(|message| message.conversation.native_session_id.as_deref() == Some("run"))
                .map(|message| message.message.idx)
                .collect();
            assert_eq!(run_indices, [0, 1, 2, 3, 4, 5]);
            let unlabelled: Vec<_> = imported
                .messages
                .iter()
                .filter(|message| message.conversation.native_session_id.is_none())
                .map(|message| message.message.idx)
                .collect();
            assert_eq!(unlabelled, [0, 1]);
            for message in &imported.messages {
                assert_eq!(message.id.record.source, selected.identity);
                assert_eq!(message.workspace, selected.workspace);
                assert_eq!(message.authority, ImportAuthority::ObserveOnly);
                let span = message.id.record.span;
                let raw: Value = serde_json::from_slice(
                    &bytes
                        [usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()],
                )
                .unwrap();
                assert!(raw["message"]["role"].as_str().is_some());
            }
        }
    }
}

#[test]
fn sdk_pages_retain_terminal_dedup_initial_models_and_interleaved_sessions() {
    let mut terminal = sdk_result("run", "Final answer");
    terminal["structured_output"] = json!({"ok": true});
    let rows = [
        sdk_init("run", "model-a"),
        sdk_message("run", "assistant", "Final answer"),
        sdk_init("other", "model-b"),
        sdk_message("other", "user", "Independent request"),
        terminal,
        sdk_result("other", "Independent answer"),
    ];
    let selected = source("claude_code");
    for lines in [1, 2, 4] {
        let (imported, pages) = assert_pages_match(
            &jsonl(&rows),
            &selected,
            options(NativeTranscriptFormat::ClaudeCodeStream, lines),
            2,
        );
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(pages.iter().all(|page| page.gaps == 0));
        assert_eq!(imported.messages.len(), 4);
        assert_eq!(
            imported
                .messages
                .iter()
                .filter(|message| message.message.content == "Final answer")
                .count(),
            1
        );
        assert_eq!(
            imported.messages[2].message.author.as_deref(),
            Some("model-a")
        );
        assert_eq!(
            imported.messages[2].message.extra["source"],
            "claude_structured_output"
        );
        assert_eq!(
            imported.messages[3].message.author.as_deref(),
            Some("model-b")
        );
        assert!(imported.messages[3].message.extra.get("usage").is_none());
    }
}

#[test]
fn sdk_incomplete_lifecycle_is_reported_only_at_the_real_end_of_the_snapshot() {
    let rows = [
        sdk_init("complete", "model-a"),
        sdk_message("complete", "assistant", "Completed answer"),
        sdk_init("unfinished", "model-b"),
        sdk_message("unfinished", "assistant", "Interrupted answer"),
        sdk_result("complete", "Completed answer"),
    ];
    let (imported, pages) = assert_pages_match(
        &jsonl(&rows),
        &source("claude_code"),
        options(NativeTranscriptFormat::ClaudeCodeStream, 1),
        1,
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(pages[..pages.len() - 1].iter().all(|page| page.gaps == 0));
    assert_eq!(imported.gaps.len(), 1);
    assert_eq!(imported.gaps[0].kind, NormalizedGapKind::IncompleteCapture);
    assert_eq!(imported.gaps[0].line, 4);
}

#[test]
fn codex_pages_keep_item_lifecycle_tool_results_and_terminal_plans() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", command("in_progress", "")),
        item("item.updated", command("in_progress", "Partial output")),
        item("item.completed", text("answer", "Before tool completion")),
        item("item.completed", command("completed", "Final output")),
        item("item.started", plan("Before", false)),
        item("item.updated", plan("Latest", true)),
        end(),
        start(),
        // Reusing an item ID in a later turn is valid, unlike duplicate completion.
        item("item.completed", text("answer", "Next turn")),
        end(),
    ];
    for lines in [1, 3, 5] {
        let (imported, pages) = assert_pages_match(
            &jsonl(&rows),
            &source("codex"),
            options(NativeTranscriptFormat::CodexExec, lines),
            3,
        );
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(pages.iter().all(|page| page.gaps == 0));
        assert_eq!(imported.messages.len(), 5);
        assert_eq!(
            imported.messages[0].message.content,
            "Before tool completion"
        );
        assert_eq!(imported.messages[1].id.projection_index, 0);
        assert_eq!(imported.messages[2].id.projection_index, 1);
        assert_eq!(
            imported.messages[1].id.record,
            imported.messages[2].id.record
        );
        assert_eq!(imported.messages[2].message.content, "Final output");
        assert_eq!(imported.messages[3].message.content, "[x] Latest");
        assert_eq!(imported.messages[3].source_ordinal, 7);
        assert_eq!(imported.messages[4].message.idx, 4);
    }
}

#[test]
fn codex_pending_snapshots_wait_for_eof_and_keep_the_latest_original_record() {
    let rows = [
        header("thread"),
        start(),
        item("item.started", text("progress", "First snapshot")),
        item("item.completed", text("done", "Completed answer")),
        item("item.updated", text("progress", "Latest snapshot")),
    ];
    let mut bytes = jsonl(&rows);
    bytes.push(b'\n');
    let (imported, pages) = assert_pages_match(
        &bytes,
        &source("codex"),
        options(NativeTranscriptFormat::CodexExec, 1),
        1,
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(pages[..pages.len() - 1].iter().all(|page| page.gaps == 0));
    assert!(
        pages[..pages.len() - 1]
            .iter()
            .all(|page| page.messages_emitted <= 1)
    );
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[1].message.content, "Latest snapshot");
    assert_eq!(imported.messages[1].source_ordinal, 4);
    assert_eq!(imported.messages[1].line, 5);
    assert_eq!(
        imported.messages[1].message.extra["cass"]["exec_snapshot_complete"],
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
fn codex_duplicate_completions_and_thread_transitions_keep_replay_semantics() {
    let rows = [
        header("old"),
        start(),
        item("item.started", text("pending", "Old progress")),
        header("new"),
        start(),
        item("item.completed", text("answer", "New answer")),
        item("item.completed", text("answer", "Must not duplicate")),
        end(),
    ];
    let (imported, _) = assert_pages_match(
        &jsonl(&rows),
        &source("codex"),
        options(NativeTranscriptFormat::CodexExec, 1),
        5,
    );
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
    assert_eq!(imported.messages[1].message.content, "New answer");
    assert_eq!(imported.messages[1].message.idx, 0);
    assert!(
        imported
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
    );
}

#[test]
fn framing_recovery_utf8_and_unknown_native_gaps_remain_cumulative() {
    let first = claude(Some("run"), "user", json!("First"));
    let second = claude(Some("run"), "assistant", json!("Recovered 雪"));
    let third = claude(Some("run"), "user", json!("After recovery"));
    let mut bytes = jsonl(&[first]);
    bytes.extend_from_slice(b"broken JSON\n\xff\n{\"type\":\"future_provider_event\"}\n");
    bytes.extend(format!("torn prefix {second}{third}\n").as_bytes());
    bytes.extend_from_slice(b"{\"unfinished\":");
    for lines in [1, 2, 4] {
        let (imported, _) =
            assert_pages_match(&bytes, &source("claude_code"), project_options(lines), 1);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert_eq!(imported.messages.len(), 3);
        for kind in [
            NormalizedGapKind::Framing(TranscriptGapKind::MalformedJson),
            NormalizedGapKind::Framing(TranscriptGapKind::InvalidUtf8),
            NormalizedGapKind::Framing(TranscriptGapKind::TruncatedTail),
            NormalizedGapKind::UnknownRecord,
        ] {
            assert!(imported.gaps.iter().any(|gap| gap.kind == kind));
        }
        assert_eq!(imported.messages[1].line, imported.messages[2].line);
    }
}

#[test]
fn native_message_fanout_and_session_limits_stop_at_the_same_record_as_one_shot() {
    let rows = [
        claude(Some("run"), "user", json!("First")),
        claude(Some("run"), "assistant", json!("Second")),
        claude(
            Some("run"),
            "user",
            json!([
                {"type":"tool_result", "tool_use_id":"a", "content":"Result"},
                {"type":"text", "text":"Continue"}
            ]),
        ),
        claude(Some("other"), "user", json!("Another session")),
        claude(Some("run"), "assistant", json!("Must remain unread")),
    ];
    for bound in ["messages", "fanout", "sessions"] {
        let mut options = project_options(1);
        let kind = match bound {
            "messages" => {
                options.import.max_messages = 3;
                NormalizedGapKind::MessageLimit
            }
            "fanout" => {
                options.import.max_messages_per_record = 1;
                NormalizedGapKind::MessageLimit
            }
            _ => {
                options.import.max_sessions = 1;
                NormalizedGapKind::SessionLimit
            }
        };
        let (imported, _) = assert_pages_match(&jsonl(&rows), &source("claude_code"), options, 2);
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert!(imported.gaps.iter().any(|gap| gap.kind == kind));
        assert!(
            imported
                .messages
                .iter()
                .all(|message| message.message.content != "Must remain unread")
        );
    }
}

#[test]
fn codex_native_item_and_retained_byte_budgets_are_shared_by_all_pages() {
    let first = item("item.started", text("one", "First progress"));
    let second = item("item.started", text("two", "Second progress"));
    let rows = [header("thread"), start(), first.clone(), second, end()];
    for bound in ["items", "bytes"] {
        let mut options = options(NativeTranscriptFormat::CodexExec, 1);
        if bound == "items" {
            options.import.max_native_items = 1;
        } else {
            options.import.max_native_bytes = first.to_string().len();
        }
        let (imported, _) = assert_pages_match(&jsonl(&rows), &source("codex"), options, 1);
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert_eq!(imported.outcome.records_observed, 4);
        assert!(imported.messages.is_empty());
        assert!(
            imported
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::ItemLimit)
        );
    }
}

#[test]
fn framing_hard_limits_and_unterminated_tail_policies_match_full_normalization() {
    let rows = [
        claude(Some("run"), "user", json!("One")),
        claude(Some("run"), "assistant", json!("Two")),
        claude(Some("run"), "user", json!("Three")),
        claude(Some("run"), "assistant", json!("Four")),
    ];
    let bytes = jsonl(&rows);
    for bound in ["bytes", "lines", "records", "record_size"] {
        let mut options = project_options(1);
        match bound {
            "bytes" => {
                options.import.transcript.limits.max_source_bytes =
                    u64::try_from(jsonl(&rows[..2]).len() + 1).unwrap();
            }
            "lines" => options.import.transcript.limits.max_lines = 2,
            "records" => options.import.transcript.limits.max_records = 2,
            _ => options.import.transcript.limits.max_record_bytes = 8,
        }
        let (imported, _) = assert_pages_match(&bytes, &source("claude_code"), options, 3);
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    }
    for committed in [false, true] {
        let mut options = project_options(1);
        options.import.transcript.allow_unterminated_final_record = committed;
        assert_pages_match(
            &bytes[..bytes.len() - 1],
            &source("claude_code"),
            options,
            1,
        );
    }
    for format in [
        NativeTranscriptFormat::ClaudeCodeProject,
        NativeTranscriptFormat::ClaudeCodeStream,
        NativeTranscriptFormat::CodexExec,
    ] {
        let provider = if format == NativeTranscriptFormat::CodexExec {
            "codex"
        } else {
            "claude_code"
        };
        assert_pages_match(b"", &source(provider), options(format, 1), 1);
    }
}

fn saved_cursor() -> (Cursor<Vec<u8>>, NormalizedTranscriptCursor) {
    let bytes = jsonl(&[
        claude(Some("run"), "user", json!("One")),
        claude(Some("run"), "assistant", json!("Two")),
        claude(Some("run"), "user", json!("Three")),
    ]);
    let mut reader = Cursor::new(bytes);
    let cursor = stream_normalized_jsonl_page(
        &mut reader,
        &source("claude_code"),
        project_options(1),
        None,
        &mut |_| Ok(()),
    )
    .unwrap()
    .continuation
    .unwrap();
    (reader, cursor)
}

#[test]
fn cursor_identity_options_versions_and_snapshot_length_are_checked_before_delivery() {
    let (mut reader, cursor) = saved_cursor();
    for field in [
        "source",
        "principal",
        "revision",
        "provider",
        "version",
        "workspace",
    ] {
        let mut changed = source("claude_code");
        match field {
            "source" => changed.identity.source_id = "changed".into(),
            "principal" => changed.identity.principal_id = "changed".into(),
            "revision" => changed.identity.revision = "changed".into(),
            "provider" => changed.identity.provider = "codex".into(),
            "version" => changed.identity.provider_version = "changed".into(),
            _ => changed.workspace = Some("/changed".into()),
        }
        assert!(
            stream_normalized_jsonl_page(
                &mut reader,
                &changed,
                project_options(1),
                Some(&cursor),
                &mut |_| panic!("delivered after changing {field}"),
            )
            .is_err()
        );
    }
    for field in [
        "page", "format", "messages", "sessions", "items", "bytes", "framing",
    ] {
        let mut changed = project_options(1);
        match field {
            "page" => changed.lines_per_page = 2,
            "format" => changed.import.format = NativeTranscriptFormat::ClaudeCodeStream,
            "messages" => changed.import.max_messages -= 1,
            "sessions" => changed.import.max_sessions -= 1,
            "items" => changed.import.max_native_items -= 1,
            "bytes" => changed.import.max_native_bytes -= 1,
            _ => changed.import.transcript.recover_torn_records = false,
        }
        assert!(
            stream_normalized_jsonl_page(
                &mut reader,
                &source("claude_code"),
                changed,
                Some(&cursor),
                &mut |_| panic!("delivered after changing {field}"),
            )
            .is_err()
        );
    }
    for field in ["cursor_version", "normalizer_version"] {
        let mut encoded = serde_json::to_value(&cursor).unwrap();
        assert!(encoded.get(field).is_some());
        encoded[field] = json!(999);
        let changed = serde_json::from_value(encoded).unwrap();
        assert!(
            stream_normalized_jsonl_page(
                &mut reader,
                &source("claude_code"),
                project_options(1),
                Some(&changed),
                &mut |_| panic!("delivered with an unsupported {field}"),
            )
            .is_err()
        );
    }
    reader.get_mut().push(b'\n');
    assert!(
        stream_normalized_jsonl_page(
            &mut reader,
            &source("claude_code"),
            project_options(1),
            Some(&cursor),
            &mut |_| panic!("delivered after snapshot growth"),
        )
        .is_err()
    );
}

fn assert_corrupt_native_state_rejected(
    bytes: &[u8],
    source: &TranscriptSource,
    options: NormalizedPageOptions,
    encoded: Value,
    changed: &str,
) {
    let cursor: NormalizedTranscriptCursor = serde_json::from_value(encoded).unwrap();
    assert!(
        stream_normalized_jsonl_page(
            &mut Cursor::new(bytes),
            source,
            options,
            Some(&cursor),
            &mut |_| panic!("delivered after native checkpoint {changed} changed"),
        )
        .is_err()
    );
}

#[test]
fn serialized_claude_profile_and_limits_cannot_diverge_from_the_bound_options() {
    let bytes = jsonl(&[
        sdk_init("run", "model-a"),
        sdk_message("run", "assistant", "Unfinished answer"),
    ]);
    let source = source("claude_code");
    let options = options(NativeTranscriptFormat::ClaudeCodeStream, 1);
    let cursor = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &source,
        options,
        None,
        &mut |_| Ok(()),
    )
    .unwrap()
    .continuation
    .unwrap();
    let encoded = serde_json::to_value(&cursor).unwrap();
    for (path, replacement) in [
        ("/native/projector/Claude/stream", json!(false)),
        ("/native/projector/Claude/inner/sdk", json!(false)),
        (
            "/native/projector/Claude/per_record",
            json!(options.import.max_messages_per_record + 1),
        ),
        (
            "/native/projector/Claude/inner/max_sessions",
            json!(options.import.max_sessions + 1),
        ),
    ] {
        let mut corrupted = encoded.clone();
        *corrupted.pointer_mut(path).unwrap() = replacement;
        assert_corrupt_native_state_rejected(&bytes, &source, options, corrupted, path);
    }
    // The genuine checkpoint must still require the SDK's terminal result.
    let final_page = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &source,
        options,
        Some(&cursor),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(final_page.outcome.status, TranscriptStatus::Partial);
    assert_eq!(final_page.outcome.gaps, 1);
}

#[test]
fn serialized_codex_configuration_cannot_reset_the_native_budgets() {
    let bytes = jsonl(&[
        header("thread"),
        start(),
        item("item.started", text("pending", "Pending snapshot")),
        item("item.completed", text("pending", "Completed answer")),
        end(),
    ]);
    let source = source("codex");
    let options = options(NativeTranscriptFormat::CodexExec, 3);
    let cursor = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &source,
        options,
        None,
        &mut |_| Ok(()),
    )
    .unwrap()
    .continuation
    .unwrap();
    let encoded = serde_json::to_value(&cursor).unwrap();
    for (path, replacement) in [
        (
            "/native/projector/Codex/max_sessions",
            options.import.max_sessions + 1,
        ),
        (
            "/native/projector/Codex/max_items",
            options.import.max_native_items + 1,
        ),
        (
            "/native/projector/Codex/max_bytes",
            options.import.max_native_bytes + 1,
        ),
        (
            "/native/projector/Codex/per_record",
            options.import.max_messages_per_record + 1,
        ),
    ] {
        let mut corrupted = encoded.clone();
        *corrupted.pointer_mut(path).unwrap() = json!(replacement);
        assert_corrupt_native_state_rejected(&bytes, &source, options, corrupted, path);
    }
    let final_page = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &source,
        options,
        Some(&cursor),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(final_page.outcome.status, TranscriptStatus::Complete);
    assert_eq!(final_page.outcome.messages_emitted, 1);
}

#[test]
fn a_serialized_projector_cannot_switch_the_bound_native_format() {
    let snapshots = [
        (
            jsonl(&[
                sdk_init("run", "model-a"),
                sdk_result("run", "Completed answer"),
            ]),
            source("claude_code"),
            options(NativeTranscriptFormat::ClaudeCodeStream, 1),
        ),
        (
            jsonl(&[header("thread"), start(), end()]),
            source("codex"),
            options(NativeTranscriptFormat::CodexExec, 1),
        ),
    ];
    let encoded: Vec<_> = snapshots
        .iter()
        .map(|(bytes, source, options)| {
            let cursor = stream_normalized_jsonl_page(
                &mut Cursor::new(bytes),
                source,
                *options,
                None,
                &mut |_| Ok(()),
            )
            .unwrap()
            .continuation
            .unwrap();
            serde_json::to_value(cursor).unwrap()
        })
        .collect();
    for (index, (bytes, source, options)) in snapshots.iter().enumerate() {
        let mut corrupted = encoded[index].clone();
        corrupted["native"]["projector"] = encoded[1 - index]["native"]["projector"].clone();
        assert_corrupt_native_state_rejected(bytes, source, *options, corrupted, "format");
    }
}

#[test]
fn invalid_requests_do_not_read_input_and_resumption_never_reparses_the_prefix() {
    for options in [
        project_options(0),
        NormalizedPageOptions {
            import: NormalizedImportOptions {
                max_messages: u64::MAX,
                ..NormalizedImportOptions::default()
            },
            ..project_options(1)
        },
    ] {
        let mut reader = CountedReader::new(b"", 8192);
        assert!(
            stream_normalized_jsonl_page(
                &mut reader,
                &source("claude_code"),
                options,
                None,
                &mut |_| panic!("delivered an invalid request"),
            )
            .is_err()
        );
        assert_eq!(reader.seeks, 0);
        assert!(reader.reads.is_empty());
    }
    let rows = vec![claude(Some("run"), "user", json!("saved prompt ".repeat(24))); 200];
    let bytes = jsonl(&rows);
    let mut reader = CountedReader::new(&bytes, 8192);
    let first = stream_normalized_jsonl_page(
        &mut reader,
        &source("claude_code"),
        project_options(50),
        None,
        &mut |_| Ok(()),
    )
    .unwrap();
    let cursor = first.continuation.unwrap();
    assert_eq!(cursor.messages_emitted(), 50);
    assert!(cursor.byte_offset() > 8192);
    reader.reads.clear();
    let mut first_next = None;
    let next = stream_normalized_jsonl_page(
        &mut reader,
        &source("claude_code"),
        project_options(50),
        Some(&cursor),
        &mut |event| {
            if let NormalizedTranscriptEvent::Message(message) = event {
                first_next.get_or_insert(message);
            }
            Ok(())
        },
    )
    .unwrap();
    let message = first_next.unwrap();
    assert_eq!(message.message.idx, 50);
    assert_eq!(message.source_ordinal, 50);
    assert_eq!(message.line, 51);
    assert_eq!(message.id.record.span.start, cursor.byte_offset());
    assert_eq!(next.outcome.messages_emitted, 100);
    assert_eq!(reader.reads[0], (cursor.byte_offset() - 1, 1));
    assert!(
        reader.reads[1..]
            .iter()
            .all(|(offset, _)| *offset >= cursor.byte_offset())
    );
}

#[test]
fn cancelling_each_event_leaves_the_saved_native_state_unchanged_for_exact_replay() {
    let rows = [
        claude(Some("run"), "user", json!("Seed")),
        claude(
            Some("run"),
            "user",
            json!([
                {"type":"text", "text":"Keep the readable part"},
                {"type":"future_content", "text":"Refused content"}
            ]),
        ),
        claude(Some("run"), "assistant", json!("Later")),
    ];
    for cancelled_kind in ["message", "observation", "gap", "end"] {
        let mut reader = Cursor::new(jsonl(&rows));
        let cursor = stream_normalized_jsonl_page(
            &mut reader,
            &source("claude_code"),
            project_options(1),
            None,
            &mut |_| Ok(()),
        )
        .unwrap()
        .continuation
        .unwrap();
        let before = serde_json::to_value(&cursor).unwrap();
        let mut attempted = Vec::new();
        let cancelled = stream_normalized_jsonl_page(
            &mut reader,
            &source("claude_code"),
            project_options(1),
            Some(&cursor),
            &mut |event| {
                let encoded = serde_json::to_value(event)?;
                let cancel = encoded["event"] == cancelled_kind;
                attempted.push(encoded);
                if cancel {
                    anyhow::bail!("cancel native page");
                }
                Ok(())
            },
        );
        assert_eq!(cancelled.unwrap_err().to_string(), "cancel native page");
        assert_eq!(serde_json::to_value(&cursor).unwrap(), before);
        let mut replayed = Vec::new();
        let replay = stream_normalized_jsonl_page(
            &mut reader,
            &source("claude_code"),
            project_options(1),
            Some(&cursor),
            &mut |event| {
                replayed.push(serde_json::to_value(event)?);
                Ok(())
            },
        )
        .unwrap();
        assert!(replay.continuation.is_some());
        assert_eq!(attempted, replayed[..attempted.len()]);
    }
}

#[test]
fn cancelling_deferred_eof_output_does_not_consume_the_saved_snapshot() {
    let mut bytes = jsonl(&[
        header("thread"),
        start(),
        item("item.started", text("pending", "Saved progress")),
    ]);
    bytes.push(b'\n');
    let mut reader = Cursor::new(bytes);
    let source = source("codex");
    let options = options(NativeTranscriptFormat::CodexExec, 3);
    let cursor = stream_normalized_jsonl_page(&mut reader, &source, options, None, &mut |_| Ok(()))
        .unwrap()
        .continuation
        .unwrap();
    let before = serde_json::to_value(&cursor).unwrap();
    let mut cancelled_message = None;
    let cancelled =
        stream_normalized_jsonl_page(&mut reader, &source, options, Some(&cursor), &mut |event| {
            if let NormalizedTranscriptEvent::Message(message) = event {
                cancelled_message = Some(serde_json::to_value(message)?);
                anyhow::bail!("cancel deferred output");
            }
            Ok(())
        });
    assert_eq!(cancelled.unwrap_err().to_string(), "cancel deferred output");
    assert_eq!(serde_json::to_value(&cursor).unwrap(), before);
    let mut replayed = Events::default();
    let final_page =
        stream_normalized_jsonl_page(&mut reader, &source, options, Some(&cursor), &mut |event| {
            replayed.accept(event)
        })
        .unwrap();
    assert_eq!(final_page.outcome.status, TranscriptStatus::Partial);
    assert!(final_page.continuation.is_none());
    assert_eq!(replayed.messages.len(), 1);
    assert_eq!(
        Some(serde_json::to_value(&replayed.messages[0]).unwrap()),
        cancelled_message
    );
}

fn selection(path: &Path, provider: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_owned(),
        source: source(provider),
    }
}

#[test]
fn exact_file_pages_preserve_scope_and_refuse_cursors_from_a_different_reader_kind() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("selected.jsonl");
    let bytes = jsonl(&[
        claude(Some("run"), "user", json!("Selected prompt")),
        claude(Some("run"), "assistant", json!("Selected reply")),
    ]);
    fs::write(&path, &bytes).unwrap();
    fs::write(
        tmp.path().join("sibling.jsonl"),
        jsonl(&[claude(
            Some("run"),
            "user",
            json!("Must not discover sibling"),
        )]),
    )
    .unwrap();
    let selection = selection(&path, "claude_code");
    let mut events = Events::default();
    let first =
        stream_normalized_jsonl_file_page(&selection, project_options(1), None, &mut |event| {
            events.accept(event)
        })
        .unwrap();
    let cursor: NormalizedTranscriptCursor =
        serde_json::from_slice(&serde_json::to_vec(&first.continuation.unwrap()).unwrap()).unwrap();
    assert!(
        stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selection.source,
            project_options(1),
            Some(&cursor),
            &mut |_| panic!("file cursor bypassed metadata verification"),
        )
        .is_err()
    );
    let generic = stream_normalized_jsonl_page(
        &mut Cursor::new(&bytes),
        &selection.source,
        project_options(1),
        None,
        &mut |_| Ok(()),
    )
    .unwrap()
    .continuation
    .unwrap();
    assert!(
        stream_normalized_jsonl_file_page(
            &selection,
            project_options(1),
            Some(&generic),
            &mut |_| panic!("generic cursor acquired file authority"),
        )
        .is_err()
    );
    let final_page = stream_normalized_jsonl_file_page(
        &selection,
        project_options(1),
        Some(&cursor),
        &mut |event| events.accept(event),
    )
    .unwrap();
    let mut expected = Events::default();
    let expected_outcome = stream_normalized_jsonl(
        bytes.as_slice(),
        &selection.source,
        NormalizedImportOptions::default(),
        &mut |event| expected.accept(event),
    )
    .unwrap();
    assert_eq!(events.ordered, expected.ordered);
    assert_eq!(final_page.outcome, expected_outcome);
    assert!(final_page.continuation.is_none());
}

#[test]
fn file_mutation_replacement_or_path_change_invalidates_a_saved_native_cursor() {
    for change in ["append", "truncate", "remove", "replace", "path"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("selected.jsonl");
        let bytes = jsonl(&[
            claude(Some("run"), "user", json!("First")),
            claude(Some("run"), "assistant", json!("Second")),
        ]);
        fs::write(&path, &bytes).unwrap();
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        let mut selection = selection(&path, "claude_code");
        let cursor = stream_normalized_jsonl_file_page(
            &selection,
            project_options(1),
            None,
            &mut |_| Ok(()),
        )
        .unwrap()
        .continuation
        .unwrap();
        match change {
            "append" => fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"\n")
                .unwrap(),
            "truncate" => fs::write(&path, b"\n").unwrap(),
            "remove" => fs::remove_file(&path).unwrap(),
            _ => {
                let replacement = tmp.path().join("replacement.jsonl");
                fs::write(&replacement, &bytes).unwrap();
                fs::File::options()
                    .write(true)
                    .open(&replacement)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(stamp))
                    .unwrap();
                if change == "path" {
                    selection.path = replacement;
                } else {
                    fs::rename(replacement, &path).unwrap();
                }
            }
        }
        assert!(
            stream_normalized_jsonl_file_page(
                &selection,
                project_options(1),
                Some(&cursor),
                &mut |_| panic!("delivered after source {change}"),
            )
            .is_err()
        );
    }
}

#[test]
fn file_changes_inside_page_end_reject_both_intermediate_and_final_receipts() {
    for lines in [1, 10] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("selected.jsonl");
        fs::write(
            &path,
            jsonl(&[
                claude(Some("run"), "user", json!("First")),
                claude(Some("run"), "assistant", json!("Second")),
            ]),
        )
        .unwrap();
        let mut ends = 0;
        let changed = stream_normalized_jsonl_file_page(
            &selection(&path, "claude_code"),
            project_options(lines),
            None,
            &mut |event| {
                if matches!(event, NormalizedTranscriptEvent::End(_)) {
                    ends += 1;
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&path)?
                        .write_all(b"\n")?;
                }
                Ok(())
            },
        );
        assert!(changed.is_err());
        assert_eq!(ends, 1);
    }
}

#[test]
fn deferred_file_mutation_yields_changed_coverage_without_a_continuation() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("selected.jsonl");
    let mut bytes = jsonl(&[
        header("thread"),
        start(),
        item("item.started", text("pending", "Saved progress")),
    ]);
    bytes.push(b'\n');
    fs::write(&path, bytes).unwrap();
    let selection = selection(&path, "codex");
    let options = options(NativeTranscriptFormat::CodexExec, 3);
    let cursor = stream_normalized_jsonl_file_page(&selection, options, None, &mut |_| Ok(()))
        .unwrap()
        .continuation
        .unwrap();
    let mut events = Events::default();
    let final_page =
        stream_normalized_jsonl_file_page(&selection, options, Some(&cursor), &mut |event| {
            if matches!(event, NormalizedTranscriptEvent::Message(_)) {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"\n")?;
            }
            events.accept(event)
        })
        .unwrap();
    assert_eq!(events.messages.len(), 1);
    assert_eq!(final_page.outcome.status, TranscriptStatus::Changed);
    assert!(final_page.continuation.is_none());
    assert!(
        events.gaps.iter().any(|gap| {
            gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)
        })
    );
    assert_eq!(events.ends, [final_page.outcome]);
}

#[test]
fn a_missing_initial_file_has_an_unavailable_outcome_without_native_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let mut events = Events::default();
    let page = stream_normalized_jsonl_file_page(
        &selection(&tmp.path().join("missing.jsonl"), "claude_code"),
        project_options(1),
        None,
        &mut |event| events.accept(event),
    )
    .unwrap();
    assert_eq!(page.outcome.status, TranscriptStatus::Unavailable);
    assert!(page.continuation.is_none());
    assert!(events.messages.is_empty());
    assert_eq!(events.gaps.len(), 1);
    assert_eq!(
        events.gaps[0].kind,
        NormalizedGapKind::Framing(TranscriptGapKind::ReadError)
    );
    assert_eq!(events.ends, [page.outcome]);
}
