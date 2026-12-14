//! Completed API work can be billable without producing readable content.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;

use franken_agent_detection::{
    Connector, NormalizedConversation, OpenCodeConnector, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent, summarize_conversation_usage,
};
use serde_json::{Value, json};

fn write(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    OpenCodeConnector::new()
        .scan(&ScanContext::with_roots(
            path.to_owned(),
            vec![ScanRoot::local(path.to_owned())],
            None,
        ))
        .unwrap()
}

fn cases() -> Vec<Value> {
    vec![
        json!({"id":"msg_billed","sessionID":"ses_usage","role":"assistant","type":"assistant","modelID":"billing-model","providerID":"billing-provider","model":{"id":"billing-model","providerID":"billing-provider"},"tokens":{"input":17,"output":4,"reasoning":2,"cache":{"read":9,"write":3}},"content":[]}),
        json!({"id":"msg_second","sessionID":"ses_usage","role":"assistant","type":"assistant","modelID":"second-model","model":{"id":"second-model"},"tokens":{"input":0,"output":2},"content":[]}),
        // Native zero-initialized counters alone do not prove completed work.
        json!({"id":"msg_pending","sessionID":"ses_usage","role":"assistant","type":"assistant","tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"content":[]}),
        json!({"id":"msg_invalid","sessionID":"ses_usage","role":"assistant","type":"assistant","tokens":{"input":-1,"output":"7"},"content":[]}),
        json!({"id":"msg_empty","sessionID":"ses_usage","role":"assistant","type":"assistant","content":[]}),
        json!({"id":"msg_user","sessionID":"ses_usage","role":"user","type":"user","tokens":{"input":9999,"output":9999},"text":""}),
    ]
}

fn assert_measured_replies(conversations: &[NormalizedConversation]) {
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some("ses_usage"));
    assert_eq!(conversation.messages.len(), 2);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert!(message.content.is_empty());
        assert!(message.invocations.is_empty());
        assert_eq!(message.role, "assistant");
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.extra["cass"]["usage_only"], true);
        assert_eq!(
            message.extra["message_id"],
            ["msg_billed", "msg_second"][index]
        );
        assert_eq!(
            message.author.as_deref(),
            Some(["billing-model", "second-model"][index])
        );
        let usage =
            extract_tokens_for_agent("opencode", &message.extra, &message.content, &message.role);
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }
    assert_eq!(
        conversation.messages[0].extra["providerID"],
        "billing-provider"
    );
    let totals = summarize_conversation_usage(conversation).unwrap();
    assert_eq!(totals.api_records, 2);
    assert_eq!(totals.estimated_records, 0);
    assert_eq!(totals.api.input_tokens, Some(17));
    assert_eq!(totals.api.output_tokens, Some(6));
    assert_eq!(totals.api.cache_read_tokens, Some(9));
    assert_eq!(totals.api.cache_creation_tokens, Some(3));
    assert_eq!(totals.api.thinking_tokens, Some(2));
    assert_eq!(totals.api.total_tokens().unwrap(), Some(35));
}

#[test]
fn legacy_files_keep_measured_empty_replies_and_exclude_pending_messages() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    write(
        &storage.join("session/global/ses_usage.json"),
        &json!({"id":"ses_usage","projectID":"global","directory":"/work"}),
    );
    for (index, mut message) in cases().into_iter().enumerate() {
        message["time"] = json!({"created":index + 1});
        write(
            &storage.join(format!(
                "message/ses_usage/{}.json",
                message["id"].as_str().unwrap()
            )),
            &message,
        );
    }
    assert_measured_replies(&scan(&storage));
}

#[test]
fn both_export_generations_keep_api_work_without_visible_parts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("export.json");
    for legacy in [true, false] {
        let rows: Vec<_> = cases()
            .into_iter()
            .map(|message| {
                if legacy {
                    json!({"info":message,"parts":[]})
                } else {
                    message
                }
            })
            .collect();
        write(
            &path,
            &json!({
                "info":{"id":"ses_usage","projectID":"global","time":{"created":1}},
                "messages":rows,
            }),
        );
        assert_measured_replies(&scan(&path));
    }
}

#[test]
fn visible_replies_and_tool_invocations_do_not_acquire_the_usage_only_marker() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("export.json");
    write(
        &path,
        &json!({
            "info":{"id":"ses_usage","projectID":"global","time":{"created":1}},
            "messages":[
                {"id":"msg_text","type":"assistant","tokens":{"input":1,"output":2},"content":[{"type":"text","text":"visible"}]},
                {"id":"msg_tool","type":"assistant","tokens":{"input":3,"output":4},"content":[{"type":"tool","id":"call_1","name":"read","state":{"input":{"path":"lib.rs"},"content":[]}}]},
            ],
        }),
    );
    let conversations = scan(&path);
    assert_eq!(conversations[0].messages.len(), 2);
    for message in &conversations[0].messages {
        assert!(!message.content.is_empty());
        assert!(message.extra["cass"]["usage_only"].is_null());
    }
    assert_eq!(conversations[0].messages[1].invocations.len(), 1);
    assert_eq!(
        summarize_conversation_usage(&conversations[0])
            .unwrap()
            .api
            .total_tokens()
            .unwrap(),
        Some(10)
    );
}
