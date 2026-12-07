//! Fixtures follow the native reducer (`gk0`) and stream projections
//! (`Vh`, `W86`, `H86`) in the vendor-published
//! `@sourcegraph/amp@0.0.1768996903-g592a3a` `package/dist/main.js`.
//! Tarball SHA1: `59600df6309ede2a7c92845e3b19f5d6cc2a8ac4`.
//! Native results are user content blocks with toolUseID/run, unlike the
//! tool_use_id/content shape documented for streamed JSON output.
#![cfg(feature = "connectors")]

use std::fs;

use franken_agent_detection::token_extraction::extract_tokens_for_agent;
use franken_agent_detection::{
    AmpConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, TokenDataSource,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn scan(messages: Vec<Value>) -> NormalizedConversation {
    let directory = TempDir::new().unwrap();
    let store = directory.path().join("amp/threads");
    fs::create_dir_all(&store).unwrap();
    let path = store.join("native-content.json");
    let source = json!({
        "id": "T-native-content",
        "v": 12,
        "created": 1_767_225_600_000_i64,
        "messages": messages,
    });
    let bytes = serde_json::to_vec(&source).unwrap();
    fs::write(&path, &bytes).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let ctx = ScanContext::with_roots(
        directory.path().join("unrelated"),
        vec![ScanRoot::local(path.clone())],
        None,
    );
    let mut conversations = AmpConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = conversations.pop().unwrap();
    assert_eq!(conversation.source_path, path);
    assert_eq!(conversation.metadata, source);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    conversation
}

fn user(id: u64, content: Value) -> Value {
    json!({"role": "user", "messageId": id, "content": content})
}

fn result(call_id: &str, run: Value) -> Value {
    json!({"type": "tool_result", "toolUseID": call_id, "run": run})
}

#[test]
fn native_result_only_turns_are_preserved_with_calls_and_one_usage_observation() {
    let rows = vec![
        user(0, json!([{"type": "text", "text": "Inspect this project"}])),
        json!({
            "role": "assistant",
            "messageId": 1,
            "state": {"type": "complete", "stopReason": "tool_use"},
            "usage": {
                "model": "claude-haiku-4-5-20251001",
                "inputTokens": 10, "outputTokens": 20,
                "cacheCreationInputTokens": 30, "cacheReadInputTokens": 40
            },
            "content": [
                {"type": "thinking", "thinking": "I should inspect the source first.",
                 "signature": "opaque-signature"},
                {"type": "text", "text": "Reading the files."},
                {"type": "tool_use", "id": "read-1", "name": "Read",
                 "input": {"file_path": "/work/src/main.rs"}},
                {"type": "tool_use", "id": "skill-1", "name": "skill",
                 "input": {"name": "review-code"}}
            ]
        }),
        user(
            2,
            json!([
                result(
                    "read-1",
                    json!({"status": "done", "result": {
                        "absolutePath": "/work/src/main.rs",
                        "content": "1: fn main() {}",
                        "lineCount": 1
                    }})
                ),
                result(
                    "skill-1",
                    json!({"status": "done", "result": "Review guide loaded"})
                )
            ]),
        ),
        json!({"role": "assistant", "messageId": 3,
               "content": [{"type": "text", "text": "The project has one entry point."}]}),
    ];
    let conversation = scan(rows.clone());
    assert_eq!(conversation.messages.len(), rows.len());
    assert_eq!(conversation.title.as_deref(), Some("Inspect this project"));
    for (message, raw) in conversation.messages.iter().zip(&rows) {
        assert_eq!(&message.extra, raw);
    }
    let assistant = &conversation.messages[1];
    assert!(
        assistant
            .content
            .starts_with("[Thinking]\nI should inspect")
    );
    assert!(!assistant.content.contains("opaque-signature"));
    assert_eq!(assistant.invocations.len(), 2);
    assert_eq!(assistant.invocations[0].call_id.as_deref(), Some("read-1"));
    assert_eq!(assistant.invocations[1].kind, "skill");
    assert_eq!(assistant.invocations[1].name, "review-code");
    let tools = &conversation.messages[2];
    assert_eq!(tools.role, "user");
    assert!(tools.content.starts_with("[Tool result: read-1 (done)]"));
    assert!(tools.content.contains("1: fn main() {}"));
    assert!(tools.content.contains("\"lineCount\":1"));
    assert!(
        tools
            .content
            .ends_with("[Tool result: skill-1 (done)]\nReview guide loaded")
    );
    assert!(tools.invocations.is_empty());
    let api: Vec<_> = conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent("amp", &message.extra, &message.content, &message.role)
        })
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .collect();
    assert_eq!(api.len(), 1);
    assert_eq!(api[0].total_tokens(), Some(100));
    assert_eq!(api[0].tool_call_count, 2);
}

#[test]
fn results_mixed_with_a_prompt_keep_native_order_and_use_authored_title() {
    let row = user(
        1,
        json!([
            result("prior-call", json!({"status": "done", "result": "Previous output"})),
            {"type": "text", "text": "Now check the tests\nThen summarize."},
            result("another-call", json!({"status": "done", "result": "Another output"}))
        ]),
    );
    let conversation = scan(vec![row.clone()]);
    assert_eq!(conversation.messages.len(), 1);
    assert_eq!(conversation.messages[0].role, "user");
    assert_eq!(conversation.messages[0].extra, row);
    assert_eq!(conversation.title.as_deref(), Some("Now check the tests"));
    assert_eq!(
        conversation.messages[0].content,
        "[Tool result: prior-call (done)]\nPrevious output\nNow check the tests\nThen summarize.\n[Tool result: another-call (done)]\nAnother output"
    );
}

#[test]
fn terminal_errors_and_unfinished_statuses_remain_distinguishable() {
    let cases = [
        (
            json!({"status": "error", "error": "Permission denied"}),
            "Permission denied",
        ),
        (
            json!({"status": "error", "error": {"message": "File is missing", "absolutePath": "/work/missing.rs"}}),
            "File is missing",
        ),
        (json!({"status": "error"}), "Tool execution error"),
        (
            json!({"status": "cancelled", "reason": "user:interrupted"}),
            "Tool execution cancelled: user:interrupted",
        ),
        (
            json!({"status": "cancelled"}),
            "Tool execution cancelled: Unknown reason",
        ),
        (
            json!({"status": "rejected-by-user", "reason": "Do not change production"}),
            "Tool execution rejected by user: Do not change production",
        ),
        (
            json!({"status": "rejected-by-user"}),
            "Tool execution rejected by user: User declined permission",
        ),
        (
            json!({"status": "in-progress", "progress": "Unfinished progress", "result": "Stale result"}),
            "[Tool result: call-7 (in-progress)]",
        ),
        (
            json!({"status": "blocked-on-user"}),
            "[Tool result: call-8 (blocked-on-user)]",
        ),
    ];
    let rows = cases
        .iter()
        .enumerate()
        .map(|(index, (run, _))| {
            user(
                index as u64,
                json!([result(&format!("call-{index}"), run.clone())]),
            )
        })
        .collect();
    let conversation = scan(rows);
    assert_eq!(conversation.messages.len(), cases.len());
    assert!(conversation.title.is_none());
    for (index, (message, (run, expected))) in conversation.messages.iter().zip(cases).enumerate() {
        let status = run["status"].as_str().unwrap();
        assert!(
            message
                .content
                .starts_with(&format!("[Tool result: call-{index} ({status})]"))
        );
        assert!(message.content.contains(expected), "{}", message.content);
    }
    let unfinished = &conversation.messages[7];
    assert!(!unfinished.content.contains("Unfinished progress"));
    assert!(!unfinished.content.contains("Stale result"));
}

#[test]
fn empty_and_scalar_completed_results_are_not_discarded() {
    let cases = [
        (json!(""), ""),
        (json!(" \n"), " \n"),
        (json!(false), "false"),
        (json!(0), "0"),
        (json!(null), "null"),
        (json!([]), "[]"),
        (json!({}), "{}"),
    ];
    let mut rows: Vec<_> = cases
        .iter()
        .enumerate()
        .map(|(index, (value, _))| {
            user(
                index as u64,
                json!([result(
                    &format!("call-{index}"),
                    json!({"status": "done", "result": value})
                )]),
            )
        })
        .collect();
    rows.push(user(
        7,
        json!([result("no-output", json!({"status": "done"}))]),
    ));
    let conversation = scan(rows);
    assert_eq!(conversation.messages.len(), cases.len() + 1);
    for (index, (_, expected)) in cases.iter().enumerate() {
        let mut rendered = format!("[Tool result: call-{index} (done)]");
        if !expected.is_empty() {
            rendered.push('\n');
            rendered.push_str(expected);
        }
        assert_eq!(conversation.messages[index].content, rendered);
    }
    assert_eq!(
        conversation.messages[7].content,
        "[Tool result: no-output (done)]"
    );
}

#[test]
fn readable_reasoning_survives_without_usage_but_redacted_payloads_do_not_render() {
    let rows = vec![
        json!({"role": "assistant", "messageId": 0, "content": [
            {"type": "thinking", "thinking": "Inspect the dependency graph.",
             "signature": "signature-must-stay-opaque"},
            {"type": "redacted_thinking", "data": "redacted-must-stay-opaque", "text": "Not public text"}
        ]}),
        user(1, json!([{"type": "text", "text": "The actual prompt"}])),
        json!({"role": "assistant", "messageId": 2, "usage": {"outputTokens": 0},
               "content": [{"type": "redacted_thinking", "data": "redacted-usage-payload"}]}),
        json!({"role": "assistant", "messageId": 3,
               "content": [{"type": "redacted_thinking", "data": "redacted-no-usage"}]}),
    ];
    let conversation = scan(rows.clone());
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.title.as_deref(), Some("The actual prompt"));
    assert_eq!(
        conversation.messages[0].content,
        "[Thinking]\nInspect the dependency graph."
    );
    assert_eq!(conversation.messages[0].extra, rows[0]);
    assert!(conversation.messages[2].content.is_empty());
    assert_eq!(conversation.messages[2].extra, rows[2]);
    for message in &conversation.messages {
        assert!(!message.content.contains("opaque"));
        assert!(!message.content.contains("redacted-"));
        assert!(!message.content.contains("Not public text"));
    }
    let usage = extract_tokens_for_agent("amp", &conversation.messages[2].extra, "", "assistant");
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.output_tokens, Some(0));
}

#[test]
fn native_image_results_keep_metadata_without_indexing_encoded_content() {
    // Amp's Read producer returns this exact isImage/imageInfo shape.
    let row = user(
        1,
        json!([result(
            "read-image",
            json!({
                "status": "done",
                "result": {
                    "absolutePath": "/work/screenshot.png",
                    "content": "b3BhcXVlLWltYWdlLXBheWxvYWQ=",
                    "isImage": true,
                    "imageInfo": {"mimeType": "image/png", "size": 20}
                }
            })
        )]),
    );
    let conversation = scan(vec![row.clone()]);
    let message = &conversation.messages[0];
    assert!(message.content.contains("[Tool result: read-image (done)]"));
    assert!(message.content.contains("/work/screenshot.png"));
    assert!(message.content.contains("image/png"));
    assert!(!message.content.contains("b3BhcXVlLWltYWdlLXBheWxvYWQ="));
    assert_eq!(message.extra, row);
}

#[test]
fn malformed_native_blocks_do_not_discard_neighboring_legacy_text() {
    let conversation = scan(vec![
        user(
            0,
            json!([
                {"type": "tool_result", "toolUseID": "missing-run"},
                {"type": "tool_result", "run": {"status": 7}},
                {"type": "thinking", "thinking": {"unexpected": "object"}},
                {"type": "text", "text": "Keep this ordinary text"}
            ]),
        ),
        json!({"speaker": "human", "text": "Legacy text field"}),
        json!({"type": "assistantMsg", "body": "Legacy body field"}),
    ]);
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.messages[0].content, "Keep this ordinary text");
    assert_eq!(conversation.messages[1].content, "Legacy text field");
    assert_eq!(conversation.messages[2].content, "Legacy body field");
}
