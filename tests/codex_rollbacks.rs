//! Display-history regression cases adapted from openai/codex@cf3c50ff,
//! app-server-protocol/src/protocol/thread_history.rs and its reducer tests.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};
use std::fs;

fn scan(records: &[Value]) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-rollback.jsonl");
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(tmp.path().to_owned(), vec![ScanRoot::local(path)], None);
    CodexConnector::new().scan(&ctx).unwrap().pop().unwrap()
}

fn event(kind: &str, value: Value) -> Value {
    let mut payload = value;
    payload["type"] = json!(kind);
    json!({"type":"event_msg","payload":payload})
}

fn prompt(text: &str) -> Value {
    event("user_message", json!({"message":text}))
}

fn answer(text: &str) -> Value {
    event("agent_message", json!({"message":text}))
}

fn start(id: &str) -> Value {
    event("task_started", json!({"turn_id":id}))
}

fn rewind(turns: u32) -> Value {
    event("thread_rolled_back", json!({"num_turns":turns}))
}

fn membership(conv: &NormalizedConversation) -> Vec<(&str, bool)> {
    conv.messages
        .iter()
        .enumerate()
        .map(|(idx, message)| {
            assert_eq!(usize::try_from(message.idx).unwrap(), idx);
            (
                message.content.as_str(),
                message.extra["cass"]["rolled_back"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[test]
fn rewinding_twice_removes_only_surviving_turns_and_keeps_archive_and_cost() {
    let usage = event(
        "token_count",
        json!({"info":{"last_token_usage":{
        "input_tokens":4,"output_tokens":3,"total_tokens":7}}}),
    );
    let conv = scan(&[
        prompt("first"),
        answer("one"),
        usage,
        prompt("second"),
        answer("two"),
        rewind(1),
        prompt("third"),
        answer("three"),
        rewind(20),
        prompt("replacement"),
        answer("four"),
    ]);
    assert_eq!(
        membership(&conv),
        vec![
            ("first", true),
            ("one", true),
            ("second", true),
            ("two", true),
            ("third", true),
            ("three", true),
            ("replacement", false),
            ("four", false)
        ]
    );
    assert_eq!(
        conv.metadata["codex"]["rollback"],
        json!({"events":2,"removed_turns":3,"remaining_turns":1})
    );
    assert_eq!(conv.title.as_deref(), Some("replacement"));
    let archived = &conv.messages[1];
    assert_eq!(
        extract_tokens_for_agent("codex", &archived.extra, &archived.content, &archived.role)
            .output_tokens,
        Some(3)
    );
    assert_eq!(conv.messages[4].extra["cass"]["rollback_generation"], 1);
    assert_eq!(conv.messages[7].extra["cass"]["rollback_generation"], 2);
}

#[test]
fn explicit_empty_turns_and_steering_use_native_turn_boundaries() {
    let conv = scan(&[
        start("t1"),
        prompt("first"),
        prompt("steering"),
        answer("one"),
        start("empty"),
        rewind(1),
        start("t3"),
        prompt("third"),
        rewind(1),
        prompt("fourth"),
    ]);
    assert_eq!(
        membership(&conv),
        vec![
            ("first", false),
            ("steering", false),
            ("one", false),
            ("third", true),
            ("fourth", false)
        ]
    );
    assert_eq!(
        conv.metadata["codex"]["rollback"],
        json!({"events":2,"removed_turns":2,"remaining_turns":2})
    );
    assert!(conv.messages.last().unwrap().extra["cass"]["turn_id"].is_null());
}

#[test]
fn compaction_only_turn_and_adjacent_projected_prompt_count_once_each() {
    let user_item = json!({"type":"response_item","payload":{"type":"message","role":"user",
        "content":[{"type":"input_text","text":"projected"}]}});
    let conv = scan(&[
        start("base"),
        prompt("keep"),
        event("task_complete", json!({"turn_id":"base"})),
        json!({"type":"compacted","payload":{"message":"summary"}}),
        rewind(1),
        prompt("projected"),
        user_item,
        answer("reply"),
        rewind(1),
    ]);
    assert_eq!(
        membership(&conv),
        vec![("keep", false), ("projected", true), ("reply", true)]
    );
    assert_eq!(
        conv.metadata["codex"]["rollback"],
        json!({"events":2,"removed_turns":2,"remaining_turns":1})
    );
}

#[test]
fn reused_native_ids_do_not_join_different_branches_and_late_usage_keeps_original_turn() {
    let session = json!({"type":"session_meta","payload":{"id":"thread"}});
    let raw = json!({"type":"response_item","payload":{"type":"message","id":"shared","role":"assistant",
        "content":[{"type":"output_text","text":"old answer"}]}});
    let completed = event(
        "item_completed",
        json!({"turn_id":"shared-turn","item":{
        "type":"AgentMessage","id":"shared","content":[{"type":"Text","text":"new answer"}]}}),
    );
    let late = json!({"type":"token_usage_record","payload":{"thread_id":"thread","turn_id":"archived",
        "response_id":"r1","usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9}}});
    let conv = scan(&[
        session,
        start("archived"),
        prompt("first"),
        start("shared-turn"),
        raw,
        rewind(2),
        start("shared-turn"),
        completed,
        late,
    ]);
    assert_eq!(
        membership(&conv),
        vec![
            ("first", true),
            ("old answer", true),
            ("new answer", false),
            ("", true)
        ]
    );
    let accounting = &conv.messages[3];
    assert_eq!(accounting.extra["cass"]["usage_only"], true);
    assert_eq!(
        extract_tokens_for_agent("codex", &accounting.extra, "", "assistant").total_tokens(),
        Some(9)
    );
    assert_eq!(conv.metadata["codex"]["rollback"]["remaining_turns"], 1);
}

#[test]
fn malformed_markers_leave_history_intact_and_fully_rewound_threads_keep_no_stale_title() {
    let invalid = event("thread_rolled_back", json!({"num_turns":-1}));
    let conv = scan(&[prompt("original"), invalid]);
    assert!(conv.metadata.pointer("/codex/rollback").is_none());
    assert!(
        conv.messages[0]
            .extra
            .pointer("/cass/rolled_back")
            .is_none()
    );
    let cleared = scan(&[prompt("archived title"), rewind(1)]);
    assert!(cleared.title.is_none());
    assert_eq!(membership(&cleared), vec![("archived title", true)]);
}
