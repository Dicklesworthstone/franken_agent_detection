//! Wire shapes from openai/codex@464d46e4, protocol/src/realtime.rs and
//! core/src/realtime_history.rs (seal_active_segment).
#![cfg(feature = "connectors")]

use std::fs;

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot,
};
use serde_json::{Value, json};

fn scan(rows: &[Value]) -> NormalizedConversation {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout-voice.jsonl");
    fs::write(
        &path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(temp.path().to_owned(), vec![ScanRoot::local(path)], None);
    CodexConnector::new().scan(&ctx).unwrap().pop().unwrap()
}

fn realtime(id: &str, mut payload: Value) -> Value {
    payload["id"] = json!(id);
    payload["realtime_session_id"] = json!("voice-1");
    json!({"type":"realtime_item","timestamp":"2025-01-01T00:00:05Z","payload":payload})
}

#[test]
fn voice_only_session_preserves_both_speakers_and_their_observation_times() {
    let conversation = scan(&[
        realtime("open", json!({"type":"realtime_session_started"})),
        realtime(
            "u",
            json!({"type":"transcript_segment","role":"user","text":"Which changes landed?"}),
        ),
        realtime(
            "a",
            json!({"type":"frame","observed_at_ms":1_735_689_606_125_i64,"channels":{
                "voice_transcript":{"role":"assistant","text":"The parser fix landed."},
                "unknown":{"encoded":"opaque-payload"}
            }}),
        ),
        realtime(
            "u2",
            json!({"type":"frame","channels":{"voice_transcript":{"role":"user","text":"Which changes landed?"}}}),
        ),
        realtime(
            "saved",
            json!({"type":"session_input_saved","input":"copy for model history"}),
        ),
        realtime(
            "promoted",
            json!({"type":"bem_item_promoted","item_id":"other"}),
        ),
        realtime(
            "bad-role",
            json!({"type":"transcript_segment","role":"system","text":"ignored"}),
        ),
        realtime(
            "blank",
            json!({"type":"transcript_segment","role":"user","text":"  "}),
        ),
    ]);
    assert_eq!(conversation.title.as_deref(), Some("Which changes landed?"));
    let rows = &conversation.messages;
    assert_eq!(
        rows.iter()
            .map(|m| (&*m.role, &*m.content))
            .collect::<Vec<_>>(),
        [
            ("user", "Which changes landed?"),
            ("assistant", "The parser fix landed."),
            ("user", "Which changes landed?")
        ]
    );
    assert_eq!(rows[0].created_at, Some(1_735_689_605_000));
    assert_eq!(rows[1].created_at, Some(1_735_689_606_125));
    assert_eq!(rows[1].extra["cass"]["item_id"], "a");
    assert_eq!(rows[1].extra["cass"]["realtime_session_id"], "voice-1");
    assert!(!rows[1].extra.to_string().contains("opaque-payload"));
    assert_eq!(rows[2].idx, 2);
}

#[test]
fn voice_does_not_own_model_usage_or_change_agent_turn_rollback() {
    let conversation = scan(&[
        json!({"type":"session_meta","payload":{"id":"thread","model_provider":"openai"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
        json!({"type":"turn_context","payload":{"turn_id":"turn","model":"agent-model"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"Model reply"}}),
        realtime(
            "a",
            json!({"type":"transcript_segment","role":"assistant","text":"Spoken reply"}),
        ),
        json!({"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":13,"output_tokens":7}}}}),
        json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}}),
        realtime(
            "u",
            json!({"type":"frame","channels":{"voice_transcript":{"role":"user","text":"Spoken question"}}}),
        ),
        json!({"type":"event_msg","payload":{"type":"thread_rolled_back","num_turns":1}}),
    ]);
    assert_eq!(conversation.messages.len(), 3);
    let model = &conversation.messages[0].extra["cass"];
    assert_eq!(model["token_usage"]["output_tokens"], 7);
    assert_eq!(model["rolled_back"], true);
    for voice in &conversation.messages[1..] {
        let extra = &voice.extra["cass"];
        assert_eq!(extra["thread_id"], "thread");
        assert_eq!(extra["rolled_back"], false);
        assert!(extra.get("turn_id").is_none());
        assert!(extra.get("model").is_none());
        assert!(extra.get("token_usage").is_none());
    }
    assert_eq!(
        conversation.metadata["codex"]["rollback"]["removed_turns"],
        1
    );
    assert_eq!(
        conversation.metadata["codex"]["rollback"]["remaining_turns"],
        0
    );
    assert_eq!(conversation.title.as_deref(), Some("Spoken question"));
}
