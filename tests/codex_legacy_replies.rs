//! Producer contract: openai/codex@cf3c50ff, rollout/src/policy.rs and
//! app-server-protocol/src/protocol/thread_history.rs (handle_agent_message).
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};
use std::fs;

fn scan(rows: &[Value]) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-legacy.jsonl");
    fs::write(
        &path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(tmp.path().to_owned(), vec![ScanRoot::local(path)], None);
    CodexConnector::new().scan(&ctx).unwrap().pop().unwrap()
}

fn event(text: &str) -> Value {
    json!({"type":"event_msg","payload":{"type":"agent_message","message":text,"phase":"final_answer"}})
}

fn response(text: &str) -> Value {
    json!({"type":"response_item","payload":{"type":"message","id":"a1","role":"assistant",
        "phase":"final_answer","content":[{"type":"output_text","text":text}]}})
}

fn counts() -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "last_token_usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}}})
}

#[test]
fn legacy_event_only_answers_are_searchable_with_routing_and_usage() {
    let conversation = scan(&[
        json!({"type":"session_meta","payload":{"id":"thread","model_provider":"openai"}}),
        json!({"type":"turn_context","payload":{"turn_id":"t","model":"gpt-test"}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"First"}}),
        event("A1"),
        counts(),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"  "}}),
    ]);
    assert_eq!(conversation.messages.len(), 2);
    let answer = &conversation.messages[1];
    assert_eq!(answer.idx, 1);
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.content, "A1");
    assert_eq!(answer.extra["cass"]["phase"], "final_answer");
    assert_eq!(answer.extra["cass"]["turn_id"], "t");
    let usage = extract_tokens_for_agent("codex", &answer.extra, &answer.content, &answer.role);
    assert_eq!(usage.output_tokens, Some(3));
    assert_eq!(usage.model_name.as_deref(), Some("gpt-test"));
}

#[test]
fn duplicate_answer_projections_keep_raw_identity_and_one_usage_charge_in_either_order() {
    for rows in [
        [event("done"), response("done")],
        [response("done"), event("done")],
    ] {
        let mut rows = rows.to_vec();
        rows.push(counts());
        let conversation = scan(&rows);
        assert_eq!(conversation.messages.len(), 1);
        let answer = &conversation.messages[0];
        assert_eq!(answer.extra["cass"]["item_id"], "a1");
        assert_eq!(answer.extra["cass"]["record_type"], "response_item");
        assert_eq!(answer.extra["cass"]["phase"], "final_answer");
        assert_eq!(
            extract_tokens_for_agent("codex", &answer.extra, &answer.content, &answer.role)
                .output_tokens,
            Some(3)
        );
    }
}

#[test]
fn identical_answers_require_adjacent_compatible_projections_and_consumable_pairs() {
    let mut other_phase = response("done");
    other_phase["payload"]["phase"] = json!("commentary");
    assert_eq!(scan(&[event("done"), other_phase]).messages.len(), 2);
    assert_eq!(
        scan(&[event("done"), counts(), response("done")])
            .messages
            .len(),
        2
    );
    assert_eq!(
        scan(&[event("done"), response("done"), event("done")])
            .messages
            .len(),
        2
    );
    let mut earlier = event("done");
    earlier["timestamp"] = json!("2025-01-01T12:00:00Z");
    let mut later = response("done");
    later["timestamp"] = json!("2025-01-01T12:01:00Z");
    assert_eq!(scan(&[earlier, later]).messages.len(), 2);
    let mut moderated = event("done");
    moderated["payload"]["moderation"] = json!({"item_id":"other"});
    assert_eq!(scan(&[moderated, response("done")]).messages.len(), 2);
}
