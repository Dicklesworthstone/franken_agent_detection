//! Python Kimi CLI persists merged wire events from kimi_cli/wire/types.py.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, KimiConnector, NormalizedConversation, ScanContext, ScanRoot,
};
use serde_json::{Value, json};
use std::fs;

fn wire(kind: &str, payload: Value) -> Value {
    json!({"type": kind, "payload": payload})
}

fn scan(messages: &[Value]) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let session = tmp.path().join(".kimi/sessions/project-hash/chat-id");
    fs::create_dir_all(&session).unwrap();
    let path = session.join("wire.jsonl");
    let mut lines = vec![json!({"type":"metadata","protocol_version":"1.10"}).to_string()];
    for (index, message) in messages.iter().enumerate() {
        lines
            .push(json!({"timestamp": 1_700_000_000usize + index, "message": message}).to_string());
    }
    fs::write(&path, lines.join("\n")).unwrap();
    let ctx = ScanContext::with_roots(tmp.path().to_owned(), vec![ScanRoot::local(path)], None);
    let mut found = KimiConnector::new().scan(&ctx).unwrap();
    assert_eq!(found.len(), 1);
    found.pop().unwrap()
}

#[test]
fn python_wire_preserves_turns_function_calls_and_model_facing_results() {
    let conversation = scan(&[
        wire(
            "TurnBegin",
            json!({"user_input":[
                {"type":"text","text":"Inspect the manifest"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,OPAQUE_MEDIA"}}
            ]}),
        ),
        wire("StepBegin", json!({"n":1})),
        wire(
            "ContentPart",
            json!({"type":"think","think":"Check the package.","encrypted":"OPAQUE_SIGNATURE"}),
        ),
        wire(
            "ToolCall",
            json!({"type":"function","id":"read-1","function":{
                "name":"ReadFile","arguments":"{\"path\":\"Cargo.toml\"}"
            }}),
        ),
        wire(
            "ApprovalRequest",
            json!({"action":"ReadFile","description":"DUPLICATE_CALL"}),
        ),
        wire("ToolCallPart", json!({"arguments_part":"ORPHAN_FRAGMENT"})),
        wire(
            "ToolResult",
            json!({"tool_call_id":"read-1","return_value":{
                "is_error":false, "output":[{"type":"text","text":"name = 'sample'"}],
                "message":"One line read", "display":[{"type":"brief","text":"DISPLAY_COPY"}]
            }}),
        ),
        wire("SteerInput", json!({"user_input":"Check the version too"})),
        wire(
            "ContentPart",
            json!({"type":"text","text":"Version is 1.0"}),
        ),
    ]);
    assert_eq!(conversation.external_id.as_deref(), Some("chat-id"));
    assert_eq!(conversation.title.as_deref(), Some("Inspect the manifest"));
    let messages = &conversation.messages;
    let turns: Vec<_> = messages
        .iter()
        .map(|m| (m.role.as_str(), m.content.as_str()))
        .collect();
    assert_eq!(
        turns,
        [
            ("user", "Inspect the manifest"),
            ("assistant", "Check the package."),
            ("assistant", "[Tool: ReadFile - Cargo.toml]"),
            ("tool", "name = 'sample'\nOne line read"),
            ("user", "Check the version too"),
            ("assistant", "Version is 1.0"),
        ]
    );
    assert_eq!(messages[1].author.as_deref(), Some("reasoning"));
    let call = &messages[2].invocations;
    assert_eq!(call.len(), 1);
    assert_eq!(call[0].call_id.as_deref(), Some("read-1"));
    assert_eq!(call[0].name, "ReadFile");
    assert_eq!(call[0].arguments, Some(json!({"path":"Cargo.toml"})));
    assert_eq!(messages[2].extra["cass"]["tool_call_count"], 1);
    assert_eq!(
        messages[3].extra["message"]["payload"]["tool_call_id"],
        "read-1"
    );
    assert_eq!(
        messages[3].extra["message"]["payload"]["return_value"]["is_error"],
        false
    );
    assert!(messages[3].invocations.is_empty());
    assert_eq!(messages[4].created_at, Some(1_700_000_007_000));
    let dump = serde_json::to_string(messages).unwrap();
    for excluded in [
        "OPAQUE_MEDIA",
        "OPAQUE_SIGNATURE",
        "ORPHAN_FRAGMENT",
        "DISPLAY_COPY",
        "DUPLICATE_CALL",
    ] {
        assert!(!dump.contains(excluded));
    }
}

#[test]
fn incomplete_native_calls_and_unmatched_failed_results_remain_readable() {
    let conversation = scan(&[
        wire("TurnBegin", json!({"user_input":"Run check"})),
        wire(
            "ToolCall",
            json!({"type":"function","id":"interrupted","function":{
                "name":"Shell","arguments":"{\"command\":"
            }}),
        ),
        wire(
            "ToolResult",
            json!({"tool_call_id":"missing","return_value":{
                "is_error":true,"output":"","message":"Execution was denied","display":[]
            }}),
        ),
    ]);
    assert_eq!(
        conversation.messages[1].invocations[0].arguments,
        Some(json!("{\"command\":"))
    );
    let result = &conversation.messages[2];
    assert_eq!(result.role, "tool");
    assert_eq!(result.content, "Execution was denied");
    assert_eq!(
        result.extra["message"]["payload"]["tool_call_id"],
        "missing"
    );
    assert_eq!(
        result.extra["message"]["payload"]["return_value"]["is_error"],
        true
    );
}
