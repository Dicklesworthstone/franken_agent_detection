//! Empty Claude replies can still carry billable usage and later corrections.
#![cfg(feature = "connectors")]

use std::fs::{self, OpenOptions};
use std::io::Write;

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, SourceScanHooks,
    TokenDataSource, extract_tokens_for_agent, summarize_conversation_usage,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const MODEL: &str = "claude-sonnet-4-5";
const TIME: i64 = 1_730_000_000_000;
const COMPACT_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
enum Format {
    Native,
    Snapshot,
    SdkJson,
    SdkStream,
}

impl Format {
    fn jsonl(self) -> bool {
        matches!(self, Self::Native | Self::SdkStream)
    }
}

fn fixture(records: &[Value], format: Format, compact: bool) -> (TempDir, ScanContext) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(if format.jsonl() {
        "session.jsonl"
    } else {
        "session.json"
    });
    let content = match format {
        Format::Native | Format::SdkStream => {
            let mut body = records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            body.push('\n');
            body
        }
        Format::Snapshot => {
            // Snapshot messages use a top-level reply id instead of an SDK
            // event envelope. Both layouts must deduplicate identically.
            let messages: Vec<_> = records
                .iter()
                .map(|record| {
                    let mut message = record["message"].clone();
                    for key in ["requestId", "timestamp"] {
                        if let Some(value) = record.get(key) {
                            message[key] = value.clone();
                        }
                    }
                    message
                })
                .collect();
            json!({"sessionId":"session-1", "cwd":"/project", "messages":messages}).to_string()
        }
        Format::SdkJson => Value::from(records.to_vec()).to_string(),
    };
    fs::write(&path, content).unwrap();
    if compact {
        // Keep physical JSONL records small; blank lines and trailing JSON
        // whitespace exercise the real size-dependent projection path.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        let mut remaining = COMPACT_BYTES - file.metadata().unwrap().len();
        let mut padding = [b' '; 8192];
        padding[8191] = b'\n';
        while remaining > 0 {
            let count = usize::try_from(remaining.min(padding.len() as u64)).unwrap();
            file.write_all(&padding[..count]).unwrap();
            remaining -= u64::try_from(count).unwrap();
        }
    }
    let ctx = ScanContext::with_roots(dir.path().join("state"), vec![ScanRoot::local(path)], None);
    (dir, ctx)
}

fn reply(id: &str, request: &str, usage: Value, content: Value) -> Value {
    json!({
        "type":"assistant", "sessionId":"session-1", "session_id":"session-1",
        "requestId":request, "timestamp":TIME, "cwd":"/project",
        "message":{"id":id, "role":"assistant", "model":MODEL, "usage":usage, "content":content}
    })
}

fn scan(ctx: &ScanContext) -> NormalizedConversation {
    let connector = ClaudeCodeConnector::new();
    let mut conversations = Vec::new();
    let mut completions = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |source| {
                    completions.push(source.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].conversations_emitted, 1);
    conversations.remove(0)
}

#[test]
fn native_and_snapshot_usage_only_replies_keep_counters_without_searchable_payloads() {
    let mut aborted = reply(
        "aborted",
        "req-aborted",
        json!({"input_tokens":8, "output_tokens":0}),
        json!([]),
    );
    aborted["message"]["stop_reason"] = "aborted".into();
    let rows = [
        aborted,
        reply(
            "redacted",
            "req-redacted",
            json!({"input_tokens":12, "output_tokens":6}),
            json!([{"type":"redacted_thinking", "data":"opaque-hidden-payload", "text":"not readable"}]),
        ),
        reply(
            "cache",
            "req-cache",
            json!({"cache_read_input_tokens":20, "cache_creation_input_tokens":5}),
            Value::Null,
        ),
        reply(
            "zero",
            "req-zero",
            json!({"input_tokens":0, "output_tokens":0,
            "cache_read_input_tokens":0, "cache_creation_input_tokens":0}),
            json!(" \t "),
        ),
    ];
    for format in [Format::Native, Format::Snapshot] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(&rows, format, compact);
            let conversation = scan(&ctx);
            assert_eq!(
                conversation.messages.len(),
                rows.len(),
                "{format:?}, compact={compact}"
            );
            assert_eq!(conversation.started_at, Some(TIME));
            assert_eq!(conversation.ended_at, Some(TIME));
            for (index, message) in conversation.messages.iter().enumerate() {
                assert_eq!(message.idx, i64::try_from(index).unwrap());
                assert_eq!(message.role, "assistant");
                assert_eq!(message.author.as_deref(), Some(MODEL));
                assert_eq!(message.created_at, Some(TIME));
                assert!(message.content.is_empty());
                assert!(message.invocations.is_empty());
                assert_eq!(message.extra["cass"]["usage_only"], true);
                let tokens = extract_tokens_for_agent(
                    "claude_code",
                    &message.extra,
                    &message.content,
                    &message.role,
                );
                assert_eq!(tokens.data_source, TokenDataSource::Api);
                assert_eq!(tokens.model_name.as_deref(), Some(MODEL));
                if compact {
                    assert_eq!(
                        message.extra["cass"]["message_id"],
                        rows[index]["message"]["id"]
                    );
                    assert_eq!(
                        message.extra["cass"]["request_id"],
                        rows[index]["requestId"]
                    );
                    assert!(!message.extra.to_string().contains("opaque-hidden-payload"));
                }
            }
            let summary = summarize_conversation_usage(&conversation).unwrap();
            assert_eq!(summary.api.input_tokens, Some(20));
            assert_eq!(summary.api.output_tokens, Some(6));
            assert_eq!(summary.api.cache_read_tokens, Some(20));
            assert_eq!(summary.api.cache_creation_tokens, Some(5));
            assert_eq!(summary.api.total_tokens().unwrap(), Some(51));
            assert_eq!(summary.api_records, 4);
            assert_eq!(summary.estimated_records, 0);
            assert_eq!(summary.unmeasured_records, 0);
        }
    }
}

#[test]
fn usage_only_corrections_revise_one_reply_in_raw_and_compact_histories() {
    let rows = [
        reply(
            "reply-1",
            "req-1",
            json!({"input_tokens":100, "output_tokens":9,
            "cache_read_input_tokens":3, "cache_creation_input_tokens":2}),
            json!("Final answer."),
        ),
        reply("reply-1", "req-1", json!({"output_tokens":14}), json!([])),
        reply(
            "reply-1",
            "req-1",
            json!({"input_tokens":-1, "output_tokens":0}),
            json!([{"type":"redacted_thinking", "data":"opaque"}]),
        ),
        reply(
            "reply-1",
            "req-1",
            json!({"input_tokens":80, "cache_read_input_tokens":0,
            "output_tokens":"invalid"}),
            Value::Null,
        ),
    ];
    for format in [Format::Native, Format::Snapshot] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(&rows, format, compact);
            let conversation = scan(&ctx);
            assert_eq!(
                conversation.messages.len(),
                4,
                "{format:?}, compact={compact}"
            );
            assert_eq!(conversation.messages[0].content, "Final answer.");
            assert!(conversation.messages[0].extra["cass"]["usage_only"].is_null());
            assert!(
                conversation.messages[1..]
                    .iter()
                    .all(|message| message.content.is_empty()
                        && message.extra["cass"]["usage_only"] == true)
            );
            let summary = summarize_conversation_usage(&conversation).unwrap();
            assert_eq!(summary.api.input_tokens, Some(80));
            assert_eq!(summary.api.output_tokens, Some(0));
            assert_eq!(summary.api.cache_read_tokens, Some(0));
            assert_eq!(summary.api.cache_creation_tokens, Some(2));
            assert_eq!(summary.api.total_tokens().unwrap(), Some(82));
            assert_eq!(summary.api_records, 1);
            assert_eq!(summary.duplicate_records, 3);
            assert_eq!(summary.estimated_records, 0);
        }
    }
}

#[test]
fn invalid_usage_and_empty_non_assistant_records_do_not_create_accounting_turns() {
    let mut rows = vec![reply(
        "visible",
        "req",
        json!({}),
        json!("Keep this reply."),
    )];
    for usage in [
        Value::Null,
        json!({}),
        json!({"service_tier":"standard"}),
        json!({"input_tokens":-1, "output_tokens":-2, "cache_read_input_tokens":-3,
            "cache_creation_input_tokens":-4}),
        json!({"input_tokens":"12", "output_tokens":true, "cache_read_input_tokens":1.5,
            "cache_creation_input_tokens":u64::MAX}),
    ] {
        rows.push(reply("empty", "req", usage, json!([])));
    }
    for role in ["user", "tool", "system"] {
        let mut other = reply("other", "req", json!({"input_tokens":10}), json!([]));
        other["type"] = role.into();
        other["message"]["role"] = role.into();
        rows.push(other);
    }
    let mut marker_without_counts = reply("empty", "req", json!({}), json!([]));
    marker_without_counts["cass"] = json!({"token_usage":{"data_source":"api"}});
    rows.push(marker_without_counts);
    for format in [Format::Native, Format::Snapshot] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(&rows, format, compact);
            let conversation = scan(&ctx);
            assert_eq!(conversation.messages.len(), 1);
            assert_eq!(conversation.messages[0].content, "Keep this reply.");
            let summary = summarize_conversation_usage(&conversation).unwrap();
            assert_eq!(summary.api_records, 0);
            assert_eq!(summary.estimated_records, 1);
        }
    }
}

#[test]
fn sdk_json_and_stream_captures_keep_usage_and_child_ownership_without_adding_run_totals() {
    let mut child = reply(
        "child-reply",
        "child-request",
        json!({"input_tokens":5, "output_tokens":3}),
        json!([{"type":"redacted_thinking", "data":"hidden-child-content"}]),
    );
    child["parent_tool_use_id"] = "agent-call".into();
    child["agent_id"] = "worker-1".into();
    let rows = [
        json!({"type":"system", "subtype":"init", "session_id":"session-1", "cwd":"/project"}),
        reply(
            "root-reply",
            "root-request",
            json!({"input_tokens":30, "output_tokens":4}),
            json!([]),
        ),
        child,
        json!({"type":"result", "subtype":"success", "is_error":false,
            "duration_ms":840, "duration_api_ms":600, "num_turns":1, "session_id":"session-1",
            "usage":{"input_tokens":99999, "output_tokens":99999}, "result":""}),
    ];
    for format in [Format::SdkJson, Format::SdkStream] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(&rows, format, compact);
            let conversation = scan(&ctx);
            assert_eq!(conversation.metadata["source"], "claude_code_headless");
            assert_eq!(
                conversation.metadata["headless_result"]["usage"]["input_tokens"],
                99999
            );
            assert_eq!(conversation.messages.len(), 2);
            assert!(
                conversation
                    .messages
                    .iter()
                    .all(|message| message.content.is_empty()
                        && message.extra["cass"]["usage_only"] == true)
            );
            let child = &conversation.messages[1];
            assert_eq!(child.extra["parent_tool_use_id"], "agent-call");
            assert_eq!(child.extra["agent_id"], "worker-1");
            let summary = summarize_conversation_usage(&conversation).unwrap();
            assert_eq!(summary.api.input_tokens, Some(35));
            assert_eq!(summary.api.output_tokens, Some(7));
            assert_eq!(summary.api_records, 2);
            assert_eq!(summary.estimated_records, 0);
        }
    }
    let (_dir, ctx) = fixture(&rows[..rows.len() - 1], Format::SdkStream, false);
    let mut completions = 0;
    let mut emitted = 0;
    ClaudeCodeConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completions += 1;
                    Ok(())
                }),
            },
            &mut |_| {
                emitted += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!((emitted, completions), (0, 0));
}

#[test]
fn sdk_failed_run_preserves_aborted_reply_usage() {
    let rows = [
        json!({"type":"system", "subtype":"init", "session_id":"session-1"}),
        reply(
            "aborted",
            "req",
            json!({"input_tokens":10, "output_tokens":0}),
            json!([]),
        ),
        json!({"type":"result", "subtype":"error_during_execution", "is_error":true,
            "duration_ms":840, "duration_api_ms":600, "num_turns":1, "session_id":"session-1",
            "errors":["Request interrupted"], "usage":{"input_tokens":10, "output_tokens":0}}),
    ];
    for format in [Format::SdkJson, Format::SdkStream] {
        let (_dir, ctx) = fixture(&rows, format, false);
        let conversation = scan(&ctx);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].extra["cass"]["usage_only"], true);
        assert_eq!(conversation.messages[1].role, "system");
        assert_eq!(conversation.messages[1].content, "Request interrupted");
        let summary = summarize_conversation_usage(&conversation).unwrap();
        assert_eq!(summary.api.input_tokens, Some(10));
        assert_eq!(summary.api.output_tokens, Some(0));
        assert_eq!(summary.api_records, 1);
    }
}

#[test]
fn envelope_ids_cannot_replace_missing_reply_identity_for_deduplication() {
    let mut first = reply("reply", "req", json!({"input_tokens":5}), json!([]));
    first["id"] = "reused-envelope-id".into();
    first["message"].as_object_mut().unwrap().remove("id");
    let mut second = first.clone();
    second["message"]["usage"]["input_tokens"] = 7.into();
    let rows = [first, second];
    for compact in [false, true] {
        let (_dir, ctx) = fixture(&rows, Format::Native, compact);
        let conversation = scan(&ctx);
        let summary = summarize_conversation_usage(&conversation).unwrap();
        assert_eq!(summary.api.input_tokens, Some(12));
        assert_eq!(summary.api_records, 2);
        assert_eq!(summary.duplicate_records, 0);
    }
}

#[test]
fn unreadable_server_results_keep_usage_without_restoring_elided_payloads() {
    let record = reply(
        "server-reply",
        "server-request",
        json!({"input_tokens":20, "output_tokens":5}),
        json!([{
            "type":"web_fetch_tool_result", "tool_use_id":"server-call",
            "content":{"type":"web_fetch_result", "content":{
                "type":"document",
                "source":{"type":"base64", "data":"opaque-document-payload"}
            }}
        }]),
    );
    for format in [Format::Native, Format::Snapshot] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(std::slice::from_ref(&record), format, compact);
            let conversation = scan(&ctx);
            assert_eq!(conversation.messages.len(), 1);
            let message = &conversation.messages[0];
            assert!(message.content.is_empty());
            assert_eq!(message.extra["cass"]["usage_only"], true);
            assert_eq!(message.extra["cass"]["message_id"], "server-reply");
            assert_eq!(message.extra["cass"]["request_id"], "server-request");
            assert_eq!(
                message.extra["cass"]["server_tool_results"][0]["tool_use_id"],
                "server-call"
            );
            assert!(
                !message
                    .extra
                    .to_string()
                    .contains("opaque-document-payload")
            );
            let summary = summarize_conversation_usage(&conversation).unwrap();
            assert_eq!(summary.api.total_tokens().unwrap(), Some(25));
            assert_eq!(summary.api_records, 1);
        }
    }
}
