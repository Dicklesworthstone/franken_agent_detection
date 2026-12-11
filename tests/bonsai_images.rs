//! Historical Bonsai v4 transactions retain image-only conversation turns.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    BonsaiConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const SESSION_ID: &str = "01234567-89ab-4cde-8f01-23456789abcd";
const PAYLOAD: &str = "PRIVATE_IMAGE_BYTES_NOT_FOR_INDEXING";

fn image(mime: &str) -> Value {
    json!({"type":"image","mimeType":mime,"data":PAYLOAD})
}

fn entry(seq: u64, id: &str, parent: Option<&str>, message: Value) -> Value {
    json!({"kind":"entry","seq":seq,"id":id,"parentId":parent,
        "type":"message","timestamp":1_795_867_201_000_u64 + seq,"message":message})
}

fn write_session(root: &Path, writes: &[Value]) -> PathBuf {
    let path = root.join(format!(
        "Bonsai/config/agent/sessions/project/2026-12-01T10-00-00-000Z_{SESSION_ID}.jsonl"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let header = json!({"v":4,"kind":"header","id":SESSION_ID,"storageVersion":1,
        "createdAt":1_795_867_200_000_i64,"cwd":"/work/images"});
    let mut text = format!("{header}\n");
    for write in writes {
        text.push_str(&write.to_string());
        text.push('\n');
    }
    fs::write(&path, text).unwrap();
    path
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    let before = fs::read(path).unwrap();
    let context = ScanContext::with_roots(
        path.with_file_name("unselected-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    );
    let connector = BonsaiConnector::new();
    let collected = connector.scan(&context).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&context, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&collected).unwrap()
    );
    assert_eq!(fs::read(path).unwrap(), before);
    collected
}

#[test]
fn image_only_sessions_are_retained_without_encoded_payloads() {
    for role in ["user", "toolResult"] {
        let temp = tempfile::tempdir().unwrap();
        let path = write_session(
            temp.path(),
            &[entry(
                1,
                "image-turn",
                None,
                json!({"role":role,"content":[image("image/png")]}),
            )],
        );
        let conversations = scan(&path);
        assert_eq!(conversations.len(), 1, "{role}");
        let conversation = &conversations[0];
        assert_eq!(conversation.messages.len(), 1);
        let message = &conversation.messages[0];
        assert_eq!(message.content, "[image: image/png]");
        assert_eq!(message.extra["cass"]["entry_id"], "image-turn");
        assert_eq!(
            message.extra["cass"]["attachments"],
            json!([
                {"type":"image","mimeType":"image/png","content_index":0}
            ])
        );
        assert!(
            !serde_json::to_string(conversation)
                .unwrap()
                .contains(PAYLOAD)
        );
        if role == "user" {
            assert_eq!(conversation.title.as_deref(), Some("[image: image/png]"));
        } else {
            assert_eq!(message.role, "tool");
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn mixed_images_preserve_branch_order_tool_results_and_single_usage_observation() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_session(
        temp.path(),
        &[
            entry(
                1,
                "prompt",
                None,
                json!({"role":"user","content":[
                    {"type":"ignored","text":"DO_NOT_PROJECT"}, image("image/png"),
                    {"type":"text","text":"Compare this with the screenshot"}
                ]}),
            ),
            entry(
                2,
                "call",
                Some("prompt"),
                json!({"role":"assistant",
            "model":"vision-model","provider":"custom-provider",
            "usage":{"input":12,"output":4,"cacheRead":3,"cacheWrite":1},
            "content":[{"type":"thinking","thinking":"Inspecting the screen","thinkingSignature":"PRIVATE_SIGNATURE"},
                {"type":"toolCall","id":"screen-1","name":"screenshot","arguments":{"window":"editor"}}]}),
            ),
            json!({"kind":"usage","id":"bill","seq":3,"entryId":"call","adjustment":false,
            "usage":{"input":12,"output":4,"cacheRead":3,"cacheWrite":1}}),
            entry(
                4,
                "result",
                Some("call"),
                json!({"role":"toolResult","toolName":"screenshot",
            "toolCallId":"screen-1","isError":false,"content":[
                {"type":"image","mimeType":"image/png","data":""},
                image("image/jpeg"), {"type":"text","text":"Screen captured"}, image("image/webp")]}),
            ),
            entry(
                5,
                "abandoned",
                Some("prompt"),
                json!({"role":"user","content":[image("image/gif")]}),
            ),
            json!({"kind":"value","op":"set","seq":6,"namespace":"pi.branch.tip","key":"main","value":"result"}),
        ],
    );
    let conversations = scan(&path);
    let conversation = &conversations[0];
    let messages: Vec<_> = conversation
        .messages
        .iter()
        .filter(|message| message.extra["cass"]["entry_kind"] != "usage")
        .collect();
    assert_eq!(messages.len(), 4);
    let ids: Vec<_> = messages
        .iter()
        .map(|message| message.extra["cass"]["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["prompt", "call", "result", "abandoned"]);
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "result");
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    for (index, message) in messages.iter().enumerate() {
        assert_eq!(message.extra["cass"]["on_active_branch"], index != 3);
        assert_eq!(message.extra["cass"]["in_active_context"], index != 3);
    }
    assert_eq!(
        messages[0].content,
        "[image: image/png]\nCompare this with the screenshot"
    );
    assert_eq!(
        messages[0].extra["cass"]["attachments"][0]["content_index"],
        1
    );
    let result = messages[2];
    assert_eq!(result.role, "tool");
    assert_eq!(
        result.content,
        "[image: image/jpeg]\nScreen captured\n[image: image/webp]"
    );
    assert_eq!(result.extra["message"]["toolCallId"], "screen-1");
    assert_eq!(result.extra["message"]["toolName"], "screenshot");
    assert_eq!(result.extra["message"]["isError"], false);
    assert_eq!(
        result.extra["cass"]["attachments"],
        json!([
            {"type":"image","mimeType":"image/jpeg","content_index":1},
            {"type":"image","mimeType":"image/webp","content_index":3}
        ])
    );
    let usage: Vec<_> = conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent("bonsai", &message.extra, &message.content, &message.role)
        })
        .collect();
    let billed: Vec<_> = usage
        .iter()
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .collect();
    assert_eq!(billed.len(), 1);
    assert_eq!(billed[0].total_tokens(), Some(20));
    assert_eq!(billed[0].model_name.as_deref(), Some("vision-model"));
    assert_eq!(billed[0].provider.as_deref(), Some("custom-provider"));
    assert_eq!(
        usage.iter().map(|usage| usage.tool_call_count).sum::<u32>(),
        1
    );
    let serialized = serde_json::to_string(conversation).unwrap();
    assert!(!serialized.contains(PAYLOAD));
    assert!(!serialized.contains("PRIVATE_SIGNATURE"));
    assert!(!serialized.contains("DO_NOT_PROJECT"));
}

#[test]
fn invalid_image_only_turns_remain_empty_and_do_not_hide_billed_replies() {
    let temp = tempfile::tempdir().unwrap();
    let invalid = json!([
        {"type":"image","mimeType":"image/png","data":""},
        {"type":"image","mimeType":"image/png\nPRIVATE_LABEL","data":PAYLOAD},
        {"type":"image","url":"data:image/png;base64,PRIVATE_IMAGE"}
    ]);
    let path = write_session(
        temp.path(),
        &[
            entry(1, "invalid", None, json!({"role":"user","content":invalid})),
            entry(
                2,
                "billed",
                Some("invalid"),
                json!({"role":"assistant","content":invalid,
            "model":"vision-model","provider":"custom-provider","usage":{"input":7,"output":0}}),
            ),
            json!({"kind":"usage","id":"bill","seq":3,"entryId":"billed","adjustment":false,
            "usage":{"input":7,"output":0,"cacheRead":0,"cacheWrite":0}}),
        ],
    );
    let conversations = scan(&path);
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages.len(), 2);
    let message = conversations[0]
        .messages
        .iter()
        .find(|message| message.extra["cass"]["entry_kind"] == "message")
        .unwrap();
    assert!(message.content.is_empty());
    assert_eq!(message.extra["cass"]["usage_only"], true);
    assert!(message.extra["cass"].get("attachments").is_none());
    let usage = extract_tokens_for_agent("bonsai", &message.extra, &message.content, &message.role);
    assert_eq!(usage.data_source, TokenDataSource::Suppressed);
    let billing = conversations[0]
        .messages
        .iter()
        .find(|message| message.extra["cass"]["entry_kind"] == "usage")
        .unwrap();
    let usage = extract_tokens_for_agent("bonsai", &billing.extra, &billing.content, &billing.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(7));
}
