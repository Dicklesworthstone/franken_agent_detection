//! Caller-selected Codex exec stdout keeps exact provenance and explicit loss.
//! Native contract: openai/codex@7c52dddf6dd18fe3e7f55c90ec95e436fe183c51,
//! codex-rs/exec/src/exec_events.rs.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, NormalizedTranscriptEvent, collect_normalized_jsonl,
    collect_normalized_jsonl_files, stream_normalized_jsonl, stream_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptIdentity, TranscriptSource, TranscriptStatus,
};
use franken_agent_detection::{extract_codex_tokens, summarize_conversation_usage};
use serde_json::{Value, json};

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller-principal".into(),
            revision: "immutable-snapshot".into(),
            provider: "codex".into(),
            provider_version: "caller-selected-version".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::CodexExec,
        ..NormalizedImportOptions::default()
    }
}

fn bytes(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>()
        .into_bytes()
}

fn header(id: &str) -> Value {
    json!({"type":"thread.started","thread_id":id,"workspace":"/native/cannot-override"})
}

fn start() -> Value {
    json!({"type":"turn.started"})
}

fn end() -> Value {
    json!({"type":"turn.completed","usage":{"input_tokens":73,"cached_input_tokens":7,
        "cache_write_input_tokens":3,"output_tokens":11,"reasoning_output_tokens":2}})
}

fn item(event: &str, payload: Value) -> Value {
    json!({"type":event,"item":payload})
}

fn completed(id: &str, text: &str) -> Value {
    item(
        "item.completed",
        json!({"id":id,"type":"agent_message","text":text}),
    )
}

fn command(status: &str) -> Value {
    json!({"id":"command","type":"command_execution","command":"cargo test",
        "aggregated_output":"test output","exit_code":9,"status":status})
}

fn import(rows: &[Value]) -> CollectedNormalizedTranscript {
    collect_normalized_jsonl(bytes(rows).as_slice(), &source("selected"), options()).unwrap()
}

fn gap(imported: &CollectedNormalizedTranscript, kind: &NormalizedGapKind) -> bool {
    imported.gaps.iter().any(|gap| &gap.kind == kind)
}

fn selection(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.into(),
        source: source(id),
    }
}

#[test]
fn completed_items_keep_completion_order_exact_spans_and_observation_only_totals() {
    let rows = [
        header("thread-a"),
        start(),
        item("item.started", command("in_progress")),
        item("item.updated", command("in_progress")),
        completed("answer", "Completed answer before the tool result."),
        item("item.completed", command("failed")),
        item(
            "item.completed",
            json!({"id":"mcp","type":"mcp_tool_call",
            "server":"workspace","tool":"lookup","arguments":{"key":"build"},
            "status":"completed","result":{"content":[{"type":"text","text":"build 7"}],
                "structured_content":null},"error":null}),
        ),
        item(
            "item.completed",
            json!({"id":"plan","type":"todo_list",
            "items":[{"text":"Check build","completed":true}]}),
        ),
        item(
            "item.completed",
            json!({"id":"patch","type":"file_change","status":"completed",
            "changes":[{"kind":"update","path":"src/lib.rs"}]}),
        ),
        item(
            "item.completed",
            json!({"id":"search","type":"web_search","call_id":"search-call",
            "query":"Rust docs","action":{"type":"search","query":"Rust docs"},
            "results":[{"title":"Rust"}]}),
        ),
        item(
            "item.completed",
            json!({"id":"collab","type":"collab_tool_call",
            "tool":"wait","sender_thread_id":"thread-a","receiver_thread_ids":["child"],
            "prompt":null,"status":"completed",
            "agents_states":{"child":{"status":"completed","message":"Checked."}}}),
        ),
        item(
            "item.completed",
            json!({"id":"reasoning","type":"reasoning","text":"Review the result."}),
        ),
        end(),
    ];
    let encoded = bytes(&rows);
    let imported =
        collect_normalized_jsonl(encoded.as_slice(), &source("selected"), options()).unwrap();
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 13);
    assert_eq!(
        imported.messages[0].message.content,
        "Completed answer before the tool result."
    );
    assert_eq!(imported.messages[0].line, 5);
    assert_eq!(imported.messages[1].line, 6);
    assert_eq!(imported.messages[2].line, 6);
    assert_eq!(imported.messages[1].id.projection_index, 0);
    assert_eq!(imported.messages[2].id.projection_index, 1);
    assert_eq!(
        imported.messages[1].message.invocations[0].arguments,
        Some(json!({"cmd":"cargo test"}))
    );
    assert_eq!(imported.messages[2].message.extra["cass"]["is_error"], true);
    assert_eq!(imported.messages[2].message.extra["cass"]["exit_code"], 9);
    assert_eq!(
        imported.messages[3].message.invocations[0].name,
        "mcp__workspace__lookup"
    );
    assert_eq!(imported.messages[4].message.content, "build 7");
    assert_eq!(imported.messages[5].message.author.as_deref(), Some("plan"));
    assert_eq!(
        imported.messages[12].message.author.as_deref(),
        Some("reasoning")
    );
    for (index, message) in imported.messages.iter().enumerate() {
        let span = message.id.record.span;
        let raw: Value =
            serde_json::from_slice(&encoded[span.start as usize..span.end as usize]).unwrap();
        assert_eq!(raw["type"], "item.completed");
        assert_eq!(message.message.idx, index as i64);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert_eq!(
            message.workspace.as_deref(),
            Some(Path::new("/caller/workspace"))
        );
        assert_eq!(message.id.record.source, source("selected").identity);
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some("thread-a")
        );
        assert!(message.message.extra.pointer("/cass/token_usage").is_none());
    }
    assert!(
        imported
            .observations
            .iter()
            .any(|o| o.metadata["native_event"] == "item.updated")
    );
    let terminal = imported.observations.last().unwrap();
    assert_eq!(
        terminal.metadata["thread_token_usage"],
        rows.last().unwrap()["usage"]
    );
    let collected = imported.into_conversations("display-only.jsonl");
    let usage = summarize_conversation_usage(&collected.conversations[0].conversation).unwrap();
    assert_eq!(usage.api_records, 0);
    assert_eq!(
        collected.conversations[0]
            .conversation
            .messages
            .iter()
            .map(|message| extract_codex_tokens(&message.extra).tool_call_count)
            .sum::<u32>(),
        5
    );
}

#[test]
fn concatenated_threads_and_resumed_turns_keep_scoped_order_and_replay_keys() {
    let rows = [
        header("one"),
        start(),
        completed("same-id", "First thread."),
        end(),
        start(),
        completed("same-id", "Same thread, new turn."),
        end(),
        header("two"),
        start(),
        completed("same-id", "Second thread."),
        end(),
    ];
    let first = import(&rows);
    let replay = import(&rows);
    assert_eq!(first.outcome.status, TranscriptStatus::Complete);
    assert_eq!(json!(first.messages), json!(replay.messages));
    assert_ne!(first.messages[0].id, first.messages[1].id);
    assert_ne!(
        first.messages[1].conversation,
        first.messages[2].conversation
    );
    assert_eq!(
        first
            .messages
            .iter()
            .map(|m| m.message.idx)
            .collect::<Vec<_>>(),
        [0, 1, 0]
    );
    let collected = first.into_conversations("same-display-name.jsonl");
    assert_eq!(collected.conversations.len(), 2);
    assert_ne!(
        collected.conversations[0].conversation.external_id,
        collected.conversations[1].conversation.external_id
    );
}

#[test]
fn unsupported_or_malformed_content_never_certifies_complete_coverage() {
    let cases = [
        (
            json!({"type":"future.event","text":"unknown"}),
            NormalizedGapKind::UnknownRecord,
        ),
        (
            json!({"type":"response_item","payload":{"type":"message","role":"assistant"}}),
            NormalizedGapKind::UnknownRecord,
        ),
        (
            item(
                "item.completed",
                json!({"id":"new","type":"future_item","text":"unknown"}),
            ),
            NormalizedGapKind::UnknownRecord,
        ),
        (
            item(
                "item.completed",
                json!({"id":"bad","type":"agent_message","text":17}),
            ),
            NormalizedGapKind::InvalidRecord,
        ),
        (
            item("item.completed", command("in_progress")),
            NormalizedGapKind::InvalidRecord,
        ),
    ];
    for (bad, wanted) in cases {
        let imported = import(&[
            header("thread"),
            start(),
            bad,
            completed("healthy", "Keep later content."),
            end(),
        ]);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert!(gap(&imported, &wanted));
        assert!(
            imported
                .messages
                .iter()
                .any(|m| m.message.content == "Keep later content.")
        );
    }
    let imported = import(&[
        header("thread"),
        start(),
        item(
            "item.completed",
            json!({"id":"todo","type":"todo_list","items":[
                {"text":"Retain valid step","completed":true},{"text":"missing completed"}
            ]}),
        ),
        item(
            "item.completed",
            json!({"id":"patch","type":"file_change","status":"completed",
            "changes":[{"path":"ok.rs","kind":"update"},{"path":"missing-kind.rs"}]}),
        ),
        item(
            "item.completed",
            json!({"id":"mcp","type":"mcp_tool_call","server":"s","tool":"t",
            "status":"completed","arguments":{},"error":null,
            "result":{"content":[{"type":"image","data":"BINARY_MUST_NOT_LEAK"},
                {"type":"text","text":"Retain text result."}],"structured_content":{"also":"reported"}}}),
        ),
        end(),
    ]);
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(gap(&imported, &NormalizedGapKind::InvalidRecord));
    assert!(gap(&imported, &NormalizedGapKind::UnknownRecord));
    assert!(
        imported
            .messages
            .iter()
            .any(|m| m.message.content.contains("Retain valid step"))
    );
    assert!(
        imported
            .messages
            .iter()
            .any(|m| m.message.content == "Retain text result.")
    );
    assert!(!json!(imported).to_string().contains("BINARY_MUST_NOT_LEAK"));
}

#[test]
fn unfinished_failed_and_repeated_items_remain_explicit() {
    for rows in [
        vec![],
        vec![header("thread")],
        vec![
            header("thread"),
            start(),
            item("item.started", command("in_progress")),
        ],
        vec![
            header("thread"),
            start(),
            item("item.started", command("in_progress")),
            end(),
        ],
        vec![
            header("one"),
            start(),
            header("two"),
            start(),
            completed("done", "second"),
            end(),
        ],
    ] {
        let imported = import(&rows);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert!(gap(&imported, &NormalizedGapKind::IncompleteCapture));
    }
    let missing_header = import(&[start(), completed("reply", "Still searchable."), end()]);
    assert_eq!(missing_header.messages.len(), 1);
    assert!(gap(&missing_header, &NormalizedGapKind::InvalidRecord));
    let duplicate = completed("reply", "Once.");
    let imported = import(&[
        header("thread"),
        start(),
        duplicate.clone(),
        duplicate,
        end(),
    ]);
    assert_eq!(imported.messages.len(), 1);
    assert!(gap(&imported, &NormalizedGapKind::InvalidRecord));
    let imported = import(&[
        header("thread"),
        start(),
        json!({"type":"error","message":"Provider unavailable."}),
        json!({"type":"turn.failed","error":{"message":"Provider unavailable."}}),
    ]);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].message.role, "system");
    assert_eq!(
        imported.messages[0].message.content,
        "Provider unavailable."
    );
    assert!(gap(&imported, &NormalizedGapKind::CaptureFailed));
    assert!(!gap(&imported, &NormalizedGapKind::IncompleteCapture));
    assert_eq!(
        imported.observations.last().unwrap().metadata["turn_status"],
        "failed"
    );
}

#[test]
fn atomic_record_limits_stop_fanout_and_reset_for_the_next_selected_file() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    fs::write(
        &first,
        bytes(&[
            header("same"),
            start(),
            item("item.completed", command("completed")),
            end(),
        ]),
    )
    .unwrap();
    fs::write(
        &second,
        bytes(&[
            header("same"),
            start(),
            completed("answer", "Healthy sibling."),
            end(),
        ]),
    )
    .unwrap();
    let limited_options = NormalizedImportOptions {
        max_messages_per_record: 1,
        ..options()
    };
    let imported = collect_normalized_jsonl_files(
        &[selection(&first, "first"), selection(&second, "second")],
        limited_options,
    )
    .unwrap();
    assert_eq!(imported[0].outcome.status, TranscriptStatus::Limited);
    assert!(imported[0].messages.is_empty());
    assert!(gap(&imported[0], &NormalizedGapKind::MessageLimit));
    assert_eq!(imported[1].outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported[1].messages[0].message.content, "Healthy sibling.");
    assert_eq!(imported[1].messages[0].message.idx, 0);
    let encoded = bytes(&[
        header("one"),
        start(),
        completed("reply", "One"),
        end(),
        header("two"),
    ]);
    let limited = collect_normalized_jsonl(
        encoded.as_slice(),
        &source("one"),
        NormalizedImportOptions {
            max_sessions: 1,
            ..options()
        },
    )
    .unwrap();
    assert_eq!(limited.outcome.status, TranscriptStatus::Limited);
    assert!(gap(&limited, &NormalizedGapKind::SessionLimit));
    assert_eq!(limited.messages.len(), 1);
}

#[test]
fn consumer_cancellation_preserves_replay_keys_and_stops_sibling_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.jsonl");
    let second = dir.path().join("second.jsonl");
    let encoded = bytes(&[
        header("thread"),
        start(),
        item("item.completed", command("completed")),
        end(),
    ]);
    fs::write(&first, &encoded).unwrap();
    fs::write(
        &second,
        bytes(&[
            header("later"),
            start(),
            completed("later", "Must not arrive."),
            end(),
        ]),
    )
    .unwrap();
    let mut ids = Vec::new();
    let mut ends = 0;
    let error = stream_normalized_jsonl_files(
        &[selection(&first, "first"), selection(&second, "second")],
        options(),
        &mut |event| {
            match event {
                NormalizedTranscriptEvent::Message(message) => {
                    ids.push(message.id);
                    if ids.len() == 2 {
                        return Err(anyhow::Error::new(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "stop",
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
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(ends, 0);
    let replay = collect_normalized_jsonl(encoded.as_slice(), &source("first"), options()).unwrap();
    assert_eq!(
        ids,
        replay
            .messages
            .into_iter()
            .map(|m| m.id)
            .collect::<Vec<_>>()
    );
}

#[test]
fn native_item_tracking_is_bounded_even_without_completed_messages() {
    let mut rows = vec![header("thread"), start()];
    for i in 0..16_385 {
        rows.push(item(
            "item.started",
            json!({"id":format!("item-{i}"),
            "type":"agent_message","text":"provisional"}),
        ));
    }
    let imported = import(&rows);
    assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    assert!(gap(&imported, &NormalizedGapKind::ItemLimit));
    assert!(imported.messages.is_empty());
    assert!(!imported.outcome.reached_eof);
}

#[test]
fn profile_provider_mismatch_is_refused_before_any_delivery() {
    let mut wrong = source("wrong");
    wrong.identity.provider = "claude_code".into();
    let mut callbacks = 0;
    let error = stream_normalized_jsonl(
        bytes(&[header("thread")]).as_slice(),
        &wrong,
        options(),
        &mut |_| {
            callbacks += 1;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("requires provider codex"));
    assert_eq!(callbacks, 0);
}
