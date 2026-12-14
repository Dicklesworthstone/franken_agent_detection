//! Public byte-only normalization retains native semantics and import coverage.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, NormalizedTranscriptEvent,
    collect_normalized_jsonl, stream_normalized_jsonl, stream_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity,
    TranscriptSource, TranscriptStatus,
};
use franken_agent_detection::{
    ClaudeCodeConnector, Connector, NormalizedMessage, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const MODEL: &str = "claude-sonnet-4-5";
const TIME: i64 = 1_730_000_000_000;

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller-principal".into(),
            revision: "immutable-snapshot-1".into(),
            provider: "claude_code".into(),
            provider_version: "2.1.0".into(),
        },
        workspace: Some(PathBuf::from("/caller/selected-workspace")),
    }
}

fn native(session: &str, role: &str, content: Value) -> Value {
    json!({
        "type":role, "sessionId":session, "uuid":format!("{session}-{role}"),
        "timestamp":TIME, "cwd":"/untrusted/native-workspace",
        "message":{"role":role, "content":content}
    })
}

fn assistant(session: &str, content: Value) -> Value {
    let mut record = native(session, "assistant", content);
    record["requestId"] = "request-1".into();
    record["message"]["id"] = "reply-1".into();
    record["message"]["model"] = MODEL.into();
    record["message"]["usage"] = json!({"input_tokens":8,"output_tokens":3});
    record
}

fn jsonl(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn selected(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_path_buf(),
        source: source(id),
    }
}

fn sdk_options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::ClaudeCodeStream,
        ..NormalizedImportOptions::default()
    }
}

fn sdk_init(id: &str) -> Value {
    json!({"type":"system","subtype":"init","session_id":id,
        "cwd":"/native/sdk","model":MODEL,"tools":[]})
}

fn sdk_result(id: &str) -> Value {
    json!({"type":"result","subtype":"success","session_id":id,
        "is_error":false,"num_turns":1,"duration_ms":20,"duration_api_ms":10,
        "usage":{"input_tokens":999,"output_tokens":999}})
}

fn sdk_message(id: &str, role: &str, content: Value) -> Value {
    let mut message = native(id, role, content);
    message.as_object_mut().unwrap().remove("sessionId");
    message["session_id"] = id.into();
    message
}

struct Chunks<'a> {
    bytes: &'a [u8],
    size: usize,
}

impl Read for Chunks<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let size = self.size.min(self.bytes.len()).min(output.len());
        output[..size].copy_from_slice(&self.bytes[..size]);
        self.bytes = &self.bytes[size..];
        Ok(size)
    }
}

#[test]
fn byte_only_streaming_and_collecting_agree_across_utf8_boundaries() {
    let first = native("session", "user", json!("雪🙂 inspect the source"));
    let second = assistant("session", json!([{"type":"text","text":"Read it."}]));
    let text = format!("\u{feff}  {first} \r\n\n {second}\n");
    let source = source("selected-archive");
    let expected =
        collect_normalized_jsonl(text.as_bytes(), &source, NormalizedImportOptions::default())
            .unwrap();

    assert_eq!(expected.outcome.status, TranscriptStatus::Complete);
    assert!(expected.outcome.reached_eof);
    assert_eq!(expected.messages.len(), 2);
    assert_eq!(expected.outcome.records_observed, 2);
    assert_eq!(expected.outcome.messages_emitted, 2);
    assert_eq!(expected.outcome.bytes_consumed, text.len() as u64);
    assert_eq!(expected.messages[0].line, 1);
    assert_eq!(expected.messages[1].line, 3);
    assert_eq!(expected.messages[0].id.record.span.start, 5);
    for (index, imported) in expected.messages.iter().enumerate() {
        let span = imported.id.record.span;
        let original: Value = serde_json::from_slice(
            &text.as_bytes()
                [usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()],
        )
        .unwrap();
        let expected_record = if index == 0 { &first } else { &second };
        assert_eq!(&original, expected_record);
        assert_eq!(imported.source_ordinal, index as u64);
        assert_eq!(imported.authority, ImportAuthority::ObserveOnly);
        assert_eq!(imported.workspace, source.workspace);
        assert_eq!(imported.id.record.source, source.identity);
        assert_eq!(imported.conversation.source, source.identity);
        assert_eq!(
            imported.conversation.native_session_id.as_deref(),
            Some("session")
        );
    }

    for size in [1, 2, 3, 4, 7, 31, text.len()] {
        let mut messages = Vec::new();
        let mut observations = Vec::new();
        let mut gaps = Vec::new();
        let mut ends = Vec::new();
        let outcome = stream_normalized_jsonl(
            Chunks {
                bytes: text.as_bytes(),
                size,
            },
            &source,
            NormalizedImportOptions::default(),
            &mut |event| {
                match event {
                    NormalizedTranscriptEvent::Message(message) => {
                        messages.push(serde_json::to_value(message).unwrap());
                    }
                    NormalizedTranscriptEvent::Observation(observation) => {
                        observations.push(serde_json::to_value(observation).unwrap());
                    }
                    NormalizedTranscriptEvent::Gap(gap) => {
                        gaps.push(serde_json::to_value(gap).unwrap());
                    }
                    NormalizedTranscriptEvent::End(end) => {
                        ends.push(serde_json::to_value(end).unwrap());
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(json!(messages), json!(expected.messages));
        assert_eq!(json!(observations), json!(expected.observations));
        assert_eq!(json!(gaps), json!(expected.gaps));
        assert_eq!(json!(outcome), json!(expected.outcome));
        assert_eq!(ends, [json!(outcome)]);
    }
}

#[test]
fn one_native_record_has_distinct_stable_ids_for_its_tool_results_and_prompt() {
    let record = native(
        "fanout",
        "user",
        json!([
            {"type":"text","text":"Continue after those results."},
            {"type":"tool_result","tool_use_id":"call-a","content":"first result"},
            {"type":"tool_result","tool_use_id":"call-b","content":"second result"}
        ]),
    );
    let bytes = jsonl(&[record]);
    let source = source("fanout");
    let result = collect_normalized_jsonl(
        bytes.as_slice(),
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Complete);
    assert_eq!(result.outcome.records_observed, 1);
    assert_eq!(result.outcome.messages_emitted, 3);
    assert_eq!(result.messages.len(), 3);
    assert_eq!(
        result
            .messages
            .iter()
            .map(|m| m.message.role.as_str())
            .collect::<Vec<_>>(),
        ["tool", "tool", "user"]
    );
    for (index, message) in result.messages.iter().enumerate() {
        assert_eq!(message.id.projection_index, u32::try_from(index).unwrap());
        assert_eq!(message.id.record, result.messages[0].id.record);
        assert_eq!(message.source_ordinal, 0);
        assert_eq!(message.line, 1);
    }
    assert_eq!(result.messages[0].message.extra["tool_use_id"], "call-a");
    assert_eq!(result.messages[1].message.extra["tool_use_id"], "call-b");
    let replay = collect_normalized_jsonl(
        Chunks {
            bytes: &bytes,
            size: 1,
        },
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(json!(result.messages), json!(replay.messages));
}

fn semantic_message(message: &NormalizedMessage) -> Value {
    json!({"role":message.role,"author":message.author,
        "created_at":message.created_at,"content":message.content,
        "invocations":message.invocations,"snippets":message.snippets})
}

#[test]
fn public_import_reuses_native_claude_message_and_tool_projection() {
    let records = [
        native(
            "session",
            "user",
            json!([{"type":"text","text":"Inspect it."}]),
        ),
        assistant(
            "session",
            json!([
                {"type":"thinking","thinking":"Read the selected file.","signature":"opaque"},
                {"type":"tool_use","id":"call-1","name":"Skill","input":{"skill":"review"}},
                {"type":"text","text":"Done."}
            ]),
        ),
        native(
            "session",
            "user",
            json!([
                {"type":"tool_result","tool_use_id":"call-1","content":"review results"}
            ]),
        ),
    ];
    let bytes = jsonl(&records);
    let imported = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("same-native-data"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("selected.jsonl");
    fs::write(&path, &bytes).unwrap();
    let context = ScanContext::with_roots(
        dir.path().join("unused-index"),
        vec![ScanRoot::local(path)],
        None,
    );
    let scanned = ClaudeCodeConnector::new().scan(&context).unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|m| semantic_message(&m.message))
            .collect::<Vec<_>>(),
        scanned[0]
            .messages
            .iter()
            .map(semantic_message)
            .collect::<Vec<_>>(),
    );
    assert!(!dir.path().join("unused-index").exists());
}

#[test]
fn framing_and_native_refusals_preserve_later_records_and_preclude_complete_coverage() {
    let first = native("one", "user", json!("keep first"));
    let foreign = json!({"type":"session","version":999,"id":"foreign","cwd":"/foreign"});
    let unknown = json!({"type":"unknown_provider_extension","sessionId":"one"});
    let last = native("one", "user", json!("keep last"));
    let bytes = format!("{first}\n{{broken}}\n{foreign}\n{unknown}\n{last}\n{{\"tail\":");
    let result = collect_normalized_jsonl(
        bytes.as_bytes(),
        &source("refusals"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert_eq!(
        result
            .messages
            .iter()
            .map(|m| m.message.content.as_str())
            .collect::<Vec<_>>(),
        ["keep first", "keep last"]
    );
    assert!(result.gaps.iter().any(|gap| matches!(
        gap.kind,
        NormalizedGapKind::Framing(TranscriptGapKind::MalformedJson)
    )));
    assert!(result.gaps.iter().any(|gap| matches!(
        gap.kind,
        NormalizedGapKind::Framing(TranscriptGapKind::TruncatedTail)
    )));
    for line in [3, 4] {
        let gap = result.gaps.iter().find(|gap| gap.line == line).unwrap();
        assert!(matches!(
            gap.kind,
            NormalizedGapKind::UnknownRecord
                | NormalizedGapKind::UnsupportedVersion
                | NormalizedGapKind::InvalidRecord
        ));
        let rejected: Value = serde_json::from_slice(
            &bytes.as_bytes()
                [usize::try_from(gap.span.start).unwrap()..usize::try_from(gap.span.end).unwrap()],
        )
        .unwrap();
        let expected_record = if line == 3 { &foreign } else { &unknown };
        assert_eq!(&rejected, expected_record);
    }
    assert_eq!(result.outcome.gaps, result.gaps.len() as u64);
    assert_eq!(result.messages[1].line, 5);
    assert_eq!(
        result.messages[1].conversation.native_session_id.as_deref(),
        Some("one")
    );
}

#[test]
fn unknown_content_reports_a_gap_without_hiding_known_text() {
    let bytes = jsonl(&[assistant(
        "mixed",
        json!([
            {"type":"text","text":"Known text remains."},
            {"type":"future_hologram","text":"Do not invent a projection for this."}
        ]),
    )]);
    let result = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("mixed"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert_eq!(result.messages.len(), 1);
    assert_eq!(result.messages[0].message.content, "Known text remains.");
    assert!(!result.gaps.is_empty());
    assert!(result.gaps.iter().all(|gap| gap.line == 1));
}

#[test]
fn replay_keys_include_source_principal_revision_and_provider_version() {
    let bytes = jsonl(&[
        native(
            "same-native-id",
            "user",
            json!("same display name and time"),
        ),
        native(
            "same-native-id",
            "user",
            json!("same display name and time"),
        ),
    ]);
    let original = source("left-root");
    let baseline = collect_normalized_jsonl(
        bytes.as_slice(),
        &original,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(baseline.messages.len(), 2);
    assert_ne!(
        json!(baseline.messages[0].id),
        json!(baseline.messages[1].id)
    );
    let replay = collect_normalized_jsonl(
        bytes.as_slice(),
        &original,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(json!(baseline.messages), json!(replay.messages));

    let mut variants = Vec::new();
    let mut different = original.clone();
    different.identity.source_id = "right-root".into();
    variants.push(different);
    let mut different = original.clone();
    different.identity.principal_id = "another-principal".into();
    variants.push(different);
    let mut different = original.clone();
    different.identity.revision = "immutable-snapshot-2".into();
    variants.push(different);
    let mut different = original.clone();
    different.identity.provider_version = "2.1.1".into();
    variants.push(different);
    for source in variants {
        let changed = collect_normalized_jsonl(
            bytes.as_slice(),
            &source,
            NormalizedImportOptions::default(),
        )
        .unwrap();
        assert_eq!(changed.outcome.status, TranscriptStatus::Complete);
        assert_ne!(
            json!(baseline.messages[0].id),
            json!(changed.messages[0].id)
        );
        assert_ne!(
            json!(baseline.messages[0].conversation),
            json!(changed.messages[0].conversation)
        );
    }
}

#[test]
fn multiple_native_sessions_and_source_local_records_keep_separate_ownership() {
    let mut anonymous = native("removed", "user", json!("source-local prompt"));
    anonymous.as_object_mut().unwrap().remove("sessionId");
    let bytes = jsonl(&[
        anonymous,
        native("alpha", "user", json!("first session")),
        native("beta", "user", json!("second session")),
        assistant("alpha", json!("first session reply")),
    ]);
    let source = source("multi-session");
    let result = collect_normalized_jsonl(
        bytes.as_slice(),
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        result
            .messages
            .iter()
            .map(|m| m.conversation.native_session_id.as_deref())
            .collect::<Vec<_>>(),
        [None, Some("alpha"), Some("beta"), Some("alpha")]
    );
    assert!(
        result
            .messages
            .iter()
            .all(|m| m.conversation.source == source.identity)
    );
    assert!(
        result
            .messages
            .iter()
            .all(|m| m.workspace == source.workspace)
    );
}

#[test]
fn measured_empty_replies_and_sanitized_server_results_survive_import() {
    let empty = assistant("usage", json!([]));
    let server = assistant(
        "usage",
        json!([{
            "type":"web_fetch_tool_result","tool_use_id":"server-call",
            "content":{"type":"web_fetch_result","content":{
                "type":"document","source":{"type":"base64","data":"opaque-secret-payload"}
            }}
        }]),
    );
    let bytes = jsonl(&[empty, server]);
    let result = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("usage"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.messages.len(), 2);
    for imported in &result.messages {
        let message = &imported.message;
        assert!(message.content.is_empty());
        assert_eq!(message.extra["cass"]["usage_only"], true);
        let tokens = extract_tokens_for_agent(
            "claude_code",
            &message.extra,
            &message.content,
            &message.role,
        );
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.total_tokens(), Some(11));
    }
    assert!(
        !result.messages[1]
            .message
            .extra
            .to_string()
            .contains("opaque-secret-payload")
    );
    assert_eq!(
        result.messages[1].message.extra["cass"]["server_tool_results"][0]["tool_use_id"],
        "server-call"
    );
}

#[test]
fn sdk_capture_needs_its_own_terminal_result_even_after_readable_messages() {
    for wrong_result in [false, true] {
        let mut records = vec![
            sdk_init("active"),
            sdk_message("active", "assistant", json!("saved prefix")),
        ];
        if wrong_result {
            records.push(sdk_result("different-session"));
        }
        let bytes = jsonl(&records);
        let result =
            collect_normalized_jsonl(bytes.as_slice(), &source("sdk-open"), sdk_options()).unwrap();
        assert_eq!(result.outcome.status, TranscriptStatus::Partial);
        assert!(
            result
                .messages
                .iter()
                .any(|m| m.message.content == "saved prefix")
        );
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| matches!(gap.kind, NormalizedGapKind::IncompleteCapture))
        );
    }
}

#[test]
fn completed_interleaved_sdk_sessions_preserve_child_tool_ownership() {
    let mut child = sdk_message(
        "beta",
        "assistant",
        json!([
            {"type":"tool_use","name":"Read","id":"child-call","input":{"file_path":"/inert/path"}}
        ]),
    );
    child["parent_tool_use_id"] = "delegation-1".into();
    child["agent_id"] = "native-child".into();
    let mut tool = sdk_message(
        "beta",
        "user",
        json!([
            {"type":"tool_result","tool_use_id":"child-call","content":"child result"}
        ]),
    );
    tool["parent_tool_use_id"] = "delegation-1".into();
    tool["agent_id"] = "native-child".into();
    let bytes = jsonl(&[
        sdk_init("alpha"),
        sdk_message("alpha", "user", json!("root prompt")),
        sdk_init("beta"),
        child,
        sdk_result("alpha"),
        tool,
        sdk_result("beta"),
    ]);
    let source = source("sdk-interleaved");
    let result = collect_normalized_jsonl(bytes.as_slice(), &source, sdk_options()).unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Complete);
    assert_eq!(result.messages.len(), 3);
    let children = result
        .messages
        .iter()
        .filter(|m| m.conversation.native_session_id.as_deref() == Some("beta"))
        .collect::<Vec<_>>();
    assert_eq!(children.len(), 2);
    for message in children {
        assert_eq!(message.message.extra["parent_tool_use_id"], "delegation-1");
        assert_eq!(message.message.extra["agent_id"], "native-child");
        assert_eq!(
            message.conversation.source.principal_id,
            source.identity.principal_id
        );
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert!(message.message.extra.get("usage").is_none());
    }
    assert!(!result.observations.is_empty());
    assert_eq!(
        result.outcome.observations_emitted,
        result.observations.len() as u64
    );
}

#[test]
fn normalized_message_and_session_budgets_have_explicit_limited_outcomes() {
    let bytes = jsonl(&[
        native("a", "user", json!("one")),
        native("b", "user", json!("two")),
        native("c", "user", json!("three")),
    ]);
    let message_limited = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("message-limit"),
        NormalizedImportOptions {
            max_messages: 1,
            ..NormalizedImportOptions::default()
        },
    )
    .unwrap();
    assert_eq!(message_limited.outcome.status, TranscriptStatus::Limited);
    assert_eq!(message_limited.messages.len(), 1);
    assert!(
        message_limited
            .gaps
            .iter()
            .any(|gap| matches!(gap.kind, NormalizedGapKind::MessageLimit))
    );

    let session_limited = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("session-limit"),
        NormalizedImportOptions {
            max_sessions: 2,
            ..NormalizedImportOptions::default()
        },
    )
    .unwrap();
    assert_eq!(session_limited.outcome.status, TranscriptStatus::Limited);
    assert!(
        session_limited
            .messages
            .iter()
            .all(|m| m.conversation.native_session_id.as_deref() != Some("c"))
    );
    assert!(
        session_limited
            .gaps
            .iter()
            .any(|gap| matches!(gap.kind, NormalizedGapKind::SessionLimit))
    );

    let fanout = jsonl(&[native(
        "fanout",
        "user",
        json!([
            {"type":"tool_result","tool_use_id":"a","content":"result a"},
            {"type":"tool_result","tool_use_id":"b","content":"result b"},
            {"type":"text","text":"prompt"}
        ]),
    )]);
    let per_record = collect_normalized_jsonl(
        fanout.as_slice(),
        &source("fanout-limit"),
        NormalizedImportOptions {
            max_messages_per_record: 1,
            ..NormalizedImportOptions::default()
        },
    )
    .unwrap();
    assert_eq!(per_record.outcome.status, TranscriptStatus::Limited);
    assert!(per_record.messages.len() <= 1);
    assert!(
        per_record
            .gaps
            .iter()
            .any(|gap| matches!(gap.kind, NormalizedGapKind::MessageLimit))
    );
}

#[test]
fn exact_file_selections_preserve_identity_and_leave_imported_tool_text_inert() {
    let dir = TempDir::new().unwrap();
    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    let left_path = left.join("same-name.jsonl");
    let right_path = right.join("same-name.jsonl");
    let must_not_exist = dir.path().join("must-not-be-created");
    let mut record = assistant(
        "same-native-id",
        json!([
            {"type":"tool_use","name":"Bash","id":"call-1",
                "input":{"command":format!("touch {}", must_not_exist.display())}}
        ]),
    );
    record["principal_id"] = "spoofed-principal".into();
    record["authority"] = "execute".into();
    fs::write(&left_path, jsonl(&[record.clone()])).unwrap();
    fs::write(&right_path, jsonl(&[record])).unwrap();
    fs::write(
        left.join("unselected.jsonl"),
        jsonl(&[native(
            "unselected",
            "user",
            json!("unselected sibling must not be discovered"),
        )]),
    )
    .unwrap();
    let selections = [
        selected(&left_path, "left-root"),
        selected(&right_path, "right-root"),
    ];
    let mut messages = Vec::new();
    let mut ends = Vec::new();
    let outcomes = stream_normalized_jsonl_files(
        &selections,
        NormalizedImportOptions::default(),
        &mut |event| {
            match event {
                NormalizedTranscriptEvent::Message(message) => messages.push(message),
                NormalizedTranscriptEvent::End(end) => ends.push(end),
                NormalizedTranscriptEvent::Gap(gap) => panic!("unexpected gap: {gap:?}"),
                NormalizedTranscriptEvent::Observation(_) => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| outcome.status == TranscriptStatus::Complete)
    );
    assert_eq!(json!(ends), json!(outcomes));
    assert_ne!(json!(messages[0].id), json!(messages[1].id));
    assert!(!must_not_exist.exists());
    for (message, selection) in messages.iter().zip(&selections) {
        assert_eq!(message.id.record.source, selection.source.identity);
        assert_eq!(message.conversation.source, selection.source.identity);
        assert_eq!(message.workspace, selection.source.workspace);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert_eq!(message.message.invocations[0].name, "Bash");
    }
}

#[test]
fn unreadable_selections_report_coverage_and_do_not_hide_healthy_sources() {
    let dir = TempDir::new().unwrap();
    let healthy = dir.path().join("healthy.jsonl");
    fs::write(
        &healthy,
        jsonl(&[native("healthy", "user", json!("survives"))]),
    )
    .unwrap();
    let selections = [
        selected(&dir.path().join("missing.jsonl"), "missing"),
        selected(dir.path(), "directory"),
        selected(&healthy, "healthy"),
    ];
    let mut messages = Vec::new();
    let mut gaps = Vec::new();
    let outcomes = stream_normalized_jsonl_files(
        &selections,
        NormalizedImportOptions::default(),
        &mut |event| {
            match event {
                NormalizedTranscriptEvent::Message(message) => messages.push(message),
                NormalizedTranscriptEvent::Gap(gap) => gaps.push(gap),
                _ => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        outcomes.iter().map(|o| o.status).collect::<Vec<_>>(),
        [
            TranscriptStatus::Unavailable,
            TranscriptStatus::Unavailable,
            TranscriptStatus::Complete
        ]
    );
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].message.content, "survives");
    assert_eq!(gaps.len(), 2);
    assert!(gaps.iter().all(|gap| matches!(
        gap.kind,
        NormalizedGapKind::Framing(TranscriptGapKind::ReadError)
    )));
}

struct BrokenTail<'a>(&'a [u8]);

impl Read for BrokenTail<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source disappeared",
            ));
        }
        let count = self.0.len().min(output.len());
        output[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(count)
    }
}

#[test]
fn reader_failure_keeps_normalized_prefix_with_partial_coverage() {
    let bytes = jsonl(&[native("prefix", "user", json!("saved before the failure"))]);
    let result = collect_normalized_jsonl(
        BrokenTail(&bytes),
        &source("read-error"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(result.messages.len(), 1);
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert!(!result.outcome.reached_eof);
    assert!(result.gaps.iter().any(|gap| matches!(
        gap.kind,
        NormalizedGapKind::Framing(TranscriptGapKind::ReadError)
    )));
}

#[test]
fn consumer_cancellation_stops_fanout_and_siblings_without_an_end_event() {
    let dir = TempDir::new().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    let bytes = jsonl(&[native(
        "first",
        "user",
        json!([
            {"type":"tool_result","tool_use_id":"a","content":"result a"},
            {"type":"tool_result","tool_use_id":"b","content":"result b"},
            {"type":"text","text":"prompt after results"}
        ]),
    )]);
    fs::write(&first, &bytes).unwrap();
    fs::write(
        &second,
        jsonl(&[native("second", "user", json!("never delivered"))]),
    )
    .unwrap();
    let selections = [
        selected(&first, "first-source"),
        selected(&second, "second-source"),
    ];
    let mut ids = Vec::new();
    let mut ends = 0;
    let error = stream_normalized_jsonl_files(
        &selections,
        NormalizedImportOptions::default(),
        &mut |event| {
            match event {
                NormalizedTranscriptEvent::Message(message) => {
                    ids.push(json!(message.id));
                    if ids.len() == 2 {
                        return Err(anyhow::Error::new(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "consumer stopped",
                        )));
                    }
                }
                NormalizedTranscriptEvent::End(_) => ends += 1,
                _ => {}
            }
            Ok(())
        },
    )
    .unwrap_err();
    let underlying = error.downcast_ref::<io::Error>().unwrap();
    assert_eq!(underlying.kind(), io::ErrorKind::Interrupted);
    assert_eq!(underlying.to_string(), "consumer stopped");
    assert_eq!(ids.len(), 2);
    assert_eq!(ends, 0);
    let replay = collect_normalized_jsonl(
        bytes.as_slice(),
        &selections[0].source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(
        ids,
        replay.messages[..2]
            .iter()
            .map(|message| json!(message.id))
            .collect::<Vec<_>>()
    );
}

#[test]
fn source_mutation_in_the_final_message_callback_withholds_complete_coverage() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("selected.jsonl");
    fs::write(
        &path,
        jsonl(&[native("session", "user", json!("last message"))]),
    )
    .unwrap();
    let mut messages = 0;
    let mut ends = Vec::new();
    let mut gaps = Vec::new();
    let outcomes = stream_normalized_jsonl_files(
        &[selected(&path, "changing")],
        NormalizedImportOptions::default(),
        &mut |event| {
            match event {
                NormalizedTranscriptEvent::Message(_) => {
                    messages += 1;
                    fs::write(&path, b"changed")?;
                }
                NormalizedTranscriptEvent::Gap(gap) => gaps.push(gap),
                NormalizedTranscriptEvent::End(end) => ends.push(end),
                NormalizedTranscriptEvent::Observation(_) => {}
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(messages, 1);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert_eq!(json!(ends), json!(outcomes));
    assert!(gaps.iter().any(|gap| matches!(
        gap.kind,
        NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)
    )));
}
