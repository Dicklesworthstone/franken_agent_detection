//! SDK lifecycle evidence cannot turn partial observations into completion.
#![cfg(feature = "connectors")]

use franken_agent_detection::summarize_conversation_usage;
use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, collect_normalized_jsonl,
};
use franken_agent_detection::transcript::{TranscriptIdentity, TranscriptSource, TranscriptStatus};
use serde_json::{Value, json};

fn options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::ClaudeCodeStream,
        ..NormalizedImportOptions::default()
    }
}

fn init(session: &str) -> Value {
    json!({"type":"system","subtype":"init","session_id":session,
        "model":"claude-sonnet-4-5","cwd":"/reported/workspace"})
}

fn message(session: &str, role: &str, content: Value) -> Value {
    json!({"type":role,"session_id":session,"parent_tool_use_id":null,
        "message":{"id":format!("reply-{session}"),"role":role,
            "model":"claude-sonnet-4-5","content":content}})
}

fn result(session: &str, text: Option<&str>) -> Value {
    let mut value = json!({"type":"result","subtype":"success","session_id":session,
        "is_error":false,"num_turns":1,"duration_ms":50,"duration_api_ms":40,
        "usage":{"input_tokens":999,"output_tokens":888},
        "modelUsage":{"claude-sonnet-4-5":{"inputTokens":999,"outputTokens":888,"costUSD":1.25}}});
    if let Some(text) = text {
        value["result"] = text.into();
    }
    value
}

fn import(records: &[Value], options: NormalizedImportOptions) -> CollectedNormalizedTranscript {
    let source = TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "selected-sdk-capture".into(),
            principal_id: "import-owner".into(),
            revision: "immutable-revision-1".into(),
            provider: "claude_code".into(),
            provider_version: "2.1.0".into(),
        },
        workspace: Some("/caller/workspace".into()),
    };
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    collect_normalized_jsonl(bytes.as_slice(), &source, options).unwrap()
}

fn has_gap(imported: &CollectedNormalizedTranscript, kind: &NormalizedGapKind) -> bool {
    imported.gaps.iter().any(|gap| &gap.kind == kind)
}

#[test]
fn terminal_only_capture_keeps_its_answer_without_certifying_initialization() {
    let imported = import(
        &[result("standalone", Some("Retain this answer."))],
        options(),
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].message.content, "Retain this answer.");
    assert!(has_gap(&imported, &NormalizedGapKind::InvalidRecord));
    assert!(
        imported
            .observations
            .iter()
            .any(|o| o.metadata["terminal"] == true)
    );
    let collected = imported.into_conversations("caller-display-label.jsonl");
    let usage = summarize_conversation_usage(&collected.conversations[0].conversation).unwrap();
    assert_eq!(usage.api_records, 0);
}

#[test]
fn terminal_dedup_and_structured_output_do_not_rebill_run_usage() {
    let mut reply = message(
        "run",
        "assistant",
        json!([{"type":"text","text":"Final answer."}]),
    );
    reply["requestId"] = "request-1".into();
    reply["message"]["usage"] = json!({"input_tokens":7,"output_tokens":3});
    let mut terminal = result("run", Some("Final answer."));
    terminal["structured_output"] = json!({"ok":true,"count":2});
    let imported = import(&[init("run"), reply, terminal], options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(imported.messages[0].message.content, "Final answer.");
    assert_eq!(
        serde_json::from_str::<Value>(&imported.messages[1].message.content).unwrap(),
        json!({"ok":true,"count":2})
    );
    assert_eq!(
        imported.messages[1].message.extra["source"],
        "claude_structured_output"
    );
    assert_eq!(
        (imported.messages[0].line, imported.messages[1].line),
        (2, 3)
    );
    assert_ne!(
        imported.messages[0].id.record,
        imported.messages[1].id.record
    );
    let terminal = imported
        .observations
        .iter()
        .find(|o| o.metadata["terminal"] == true)
        .unwrap();
    assert_eq!(
        terminal.metadata["sdk_result"]["usage"]["input_tokens"],
        999
    );
    assert_eq!(
        terminal.metadata["sdk_result"]["modelUsage"]["claude-sonnet-4-5"]["costUSD"],
        1.25
    );
    let collected = imported.into_conversations("display.jsonl");
    let usage = summarize_conversation_usage(&collected.conversations[0].conversation).unwrap();
    assert_eq!(usage.api_records, 1);
    assert_eq!(usage.api.input_tokens, Some(7));
    assert_eq!(usage.api.output_tokens, Some(3));
}

#[test]
fn failed_capture_preserves_error_and_structured_results_without_rebilling_totals() {
    let mut reply = message("failed", "assistant", json!([]));
    reply["message"]["usage"] = json!({"input_tokens":5,"output_tokens":0});
    let mut terminal = result("failed", Some("Model failed."));
    terminal["subtype"] = "error_during_execution".into();
    terminal["is_error"] = true.into();
    terminal["structured_output"] = json!({"code":"E_REQUEST"});
    terminal["errors"] = json!(["Model failed.", "Retry exhausted."]);
    let imported = import(&[init("failed"), reply, terminal], options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 4);
    assert_eq!(
        imported.messages[0].message.extra["cass"]["usage_only"],
        true
    );
    let messages = &imported.messages[1..];
    assert!(messages.iter().all(|m| m.message.role == "system"));
    assert_eq!(messages[0].message.content, "Model failed.");
    assert_eq!(
        serde_json::from_str::<Value>(&messages[1].message.content).unwrap(),
        json!({"code":"E_REQUEST"})
    );
    assert_eq!(messages[2].message.content, "Retry exhausted.");
    for (index, message) in messages.iter().enumerate() {
        assert_eq!(message.line, 3);
        assert_eq!(message.id.projection_index, u32::try_from(index).unwrap());
    }
    let collected = imported.into_conversations("display.jsonl");
    let usage = summarize_conversation_usage(&collected.conversations[0].conversation).unwrap();
    assert_eq!(usage.api_records, 1);
    assert_eq!(usage.api.input_tokens, Some(5));
    assert_eq!(usage.api.output_tokens, Some(0));
}

#[test]
fn a_child_result_cannot_close_the_root_capture() {
    let mut child = message("root", "assistant", json!("Child observations."));
    child["parent_tool_use_id"] = "delegation-call".into();
    child["agent_id"] = "worker".into();
    let mut child_result = result("root", Some("Child finished."));
    child_result["parent_tool_use_id"] = "delegation-call".into();
    let records = [init("root"), child, child_result];
    let imported = import(&records, options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(
        imported.messages[0].message.extra["parent_tool_use_id"],
        "delegation-call"
    );
    assert!(has_gap(&imported, &NormalizedGapKind::InvalidRecord));
    assert!(has_gap(&imported, &NormalizedGapKind::IncompleteCapture));
    assert!(
        imported
            .observations
            .iter()
            .all(|o| o.metadata["terminal"] != true)
    );
    let mut completed = records.to_vec();
    completed.push(result("root", Some("Root finished.")));
    let imported = import(&completed, options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert!(!has_gap(&imported, &NormalizedGapKind::IncompleteCapture));
    assert_eq!(
        imported.messages.last().unwrap().message.content,
        "Root finished."
    );
}

#[test]
fn incremental_or_unknown_sdk_events_remain_explicit_gaps_after_a_terminal() {
    for event_type in ["content_block_delta", "future_provider_event"] {
        let incremental = json!({"type":"stream_event","session_id":"run",
            "event":{"type":event_type,"delta":{"type":"text_delta","text":"unreconciled"}}});
        let imported = import(
            &[
                init("run"),
                incremental,
                message("run", "assistant", json!("Completed answer.")),
                result("run", Some("Completed answer.")),
            ],
            options(),
        );
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert_eq!(imported.messages.len(), 1);
        assert_eq!(imported.messages[0].message.content, "Completed answer.");
        assert!(has_gap(&imported, &NormalizedGapKind::UnknownRecord));
        assert!(!has_gap(&imported, &NormalizedGapKind::IncompleteCapture));
    }
}

#[test]
fn a_new_capture_requires_reinitialization_after_the_previous_terminal() {
    let first = [
        init("run"),
        message("run", "assistant", json!("First response.")),
        result("run", Some("First response.")),
    ];
    let mut without_init = first.to_vec();
    without_init.push(message(
        "run",
        "assistant",
        json!("Unfinished next response."),
    ));
    let imported = import(&without_init, options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.messages.len(), 2);
    assert!(has_gap(&imported, &NormalizedGapKind::InvalidRecord));
    assert!(has_gap(&imported, &NormalizedGapKind::IncompleteCapture));
    let mut with_init = first.to_vec();
    with_init.extend([
        init("run"),
        message("run", "assistant", json!("Second response.")),
        result("run", Some("Second response.")),
    ]);
    let imported = import(&with_init, options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(
        (
            imported.messages[0].message.idx,
            imported.messages[1].message.idx
        ),
        (0, 1)
    );
    assert_eq!(
        imported.messages[0].conversation,
        imported.messages[1].conversation
    );
    assert_ne!(imported.messages[0].id, imported.messages[1].id);
}

#[test]
fn unfinished_session_gaps_are_deterministic_and_locate_each_sessions_last_record() {
    let records = [
        init("zeta"),
        init("alpha"),
        message("zeta", "assistant", json!("Saved zeta reply.")),
        init("middle"),
    ];
    let imported = import(&records, options());
    assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
    assert_eq!(imported.gaps.len(), 3);
    assert!(
        imported
            .gaps
            .iter()
            .all(|g| g.kind == NormalizedGapKind::IncompleteCapture)
    );
    assert_eq!(
        imported.gaps.iter().map(|gap| gap.line).collect::<Vec<_>>(),
        [2, 4, 3]
    );
    let replay = import(&records, options());
    assert_eq!(json!(imported.gaps), json!(replay.gaps));
    assert_eq!(json!(imported.messages), json!(replay.messages));
}

#[test]
fn oversized_identity_and_actor_labels_are_rejected_before_message_delivery() {
    let oversized = "x".repeat(4097);
    for field in [
        "session_id",
        "agent_id",
        "parent_tool_use_id",
        "model",
        "tool_name",
        "tool_id",
    ] {
        let mut record = message(
            "run",
            "assistant",
            json!([
                {"type":"tool_use","name":"Read","id":"call","input":{"file_path":"/inert"}}
            ]),
        );
        match field {
            "model" => record["message"]["model"] = oversized.clone().into(),
            "tool_name" => record["message"]["content"][0]["name"] = oversized.clone().into(),
            "tool_id" => record["message"]["content"][0]["id"] = oversized.clone().into(),
            _ => record[field] = oversized.clone().into(),
        }
        let imported = import(&[init("run"), record, result("run", None)], options());
        assert_eq!(
            imported.outcome.status,
            TranscriptStatus::Partial,
            "{field}"
        );
        assert!(imported.messages.is_empty(), "{field}");
        assert!(
            has_gap(&imported, &NormalizedGapKind::InvalidRecord),
            "{field}"
        );
        assert!(
            !json!(imported.observations)
                .to_string()
                .contains(&oversized)
        );
        assert!(!json!(imported.gaps).to_string().contains(&oversized));
    }
}

#[test]
fn sdk_fanout_and_terminal_outputs_are_refused_atomically_when_over_budget() {
    let mut fanout = message(
        "run",
        "user",
        json!([
            {"type":"tool_result","tool_use_id":"one","content":"First result."},
            {"type":"tool_result","tool_use_id":"two","content":"Second result."},
            {"type":"text","text":"Continue."}
        ]),
    );
    fanout["parent_tool_use_id"] = "p".repeat(4096).into();
    let mut terminal = result("run", Some("Failed answer."));
    terminal["subtype"] = "error_during_execution".into();
    terminal["is_error"] = true.into();
    terminal["structured_output"] = json!({"code":1});
    terminal["errors"] = json!(["A separate error."]);
    for record in [fanout, terminal] {
        let imported = import(
            &[init("run"), record],
            NormalizedImportOptions {
                max_messages_per_record: 2,
                ..options()
            },
        );
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert!(imported.messages.is_empty());
        assert_eq!(imported.outcome.messages_emitted, 0);
        assert!(has_gap(&imported, &NormalizedGapKind::MessageLimit));
        assert!(imported.observations.iter().all(|o| o.line == 1));
    }
}

#[test]
fn malformed_user_thinking_cannot_escape_a_zero_message_budget() {
    let imported = import(
        &[
            init("run"),
            message(
                "run",
                "user",
                json!([{"type":"thinking","thinking":"Readable payload."}]),
            ),
        ],
        NormalizedImportOptions {
            max_messages: 0,
            ..options()
        },
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    assert!(imported.messages.is_empty());
    assert!(has_gap(&imported, &NormalizedGapKind::MessageLimit));
    assert!(has_gap(&imported, &NormalizedGapKind::UnknownRecord));
}
