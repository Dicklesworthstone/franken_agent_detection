//! Prompt pairing must inspect native source parts before flattening or
//! compacting them. Native UserMessage/UserInput shapes follow openai/codex
//! c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec, protocol/src/items.rs and
//! protocol/src/user_input.rs. Display item IDs need not match raw user IDs.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{Read, Write};

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot,
};
use serde_json::{Value, json};

fn record(kind: &str, payload: Value) -> Value {
    json!({"type": kind, "timestamp": "2026-11-01T12:00:00Z", "payload": payload})
}

fn raw_user(content: Value, turn: &str) -> Value {
    record(
        "response_item",
        json!({
            "type": "message", "id": "raw-user", "role": "user", "content": content,
            "internal_chat_message_metadata_passthrough": {"turn_id": turn}
        }),
    )
}

fn completed(item: Value, turn: &str) -> Value {
    record(
        "event_msg",
        json!({
            "type": "item_completed", "thread_id": "thread", "turn_id": turn, "item": item
        }),
    )
}

fn native_user(content: Value, turn: &str) -> Value {
    completed(
        json!({"type": "UserMessage", "id": "display-user", "content": content}),
        turn,
    )
}

fn scan(rows: &[Value], compact: bool) -> NormalizedConversation {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rollout-prompt-integrity.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    for row in [
        record("session_meta", json!({"id": "thread", "cwd": "/project"})),
        record(
            "turn_context",
            json!({"turn_id": "one", "model": "gpt-5.3"}),
        ),
    ]
    .iter()
    .chain(rows)
    {
        writeln!(file, "{row}").unwrap();
    }
    if compact {
        // One ignored record crosses the established per-message compaction
        // threshold without changing the prompt records under test.
        std::io::copy(&mut std::io::repeat(b' ').take(32 * 1024 * 1024), &mut file).unwrap();
        file.write_all(b"\n").unwrap();
    }
    drop(file);
    let ctx = ScanContext::with_roots(
        directory.path().join("unused-index"),
        vec![ScanRoot::local(path)],
        None,
    );
    let mut conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = conversations.pop().unwrap();
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    conversation
}

fn ordered(raw: &Value, native: &Value, raw_first: bool) -> Vec<Value> {
    if raw_first {
        vec![raw.clone(), native.clone()]
    } else {
        vec![native.clone(), raw.clone()]
    }
}

#[test]
fn mixed_attachments_and_unknown_parts_do_not_pair_by_rendered_text() {
    let cases = [
        (
            Some(json!({"type": "input_image", "image_url": "data:image/png;base64,RAW_IMAGE"})),
            None,
        ),
        (
            Some(json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,RAW_AUDIO"})),
            None,
        ),
        (
            Some(json!({"type": "future_input", "data": "raw future part"})),
            None,
        ),
        (
            None,
            Some(json!({"type": "image", "image_url": "data:image/png;base64,NATIVE_IMAGE"})),
        ),
        (
            None,
            Some(json!({"type": "local_audio", "path": "/remote/recording.wav"})),
        ),
        (
            None,
            Some(json!({"type": "skill", "name": "review", "path": "/remote/SKILL.md"})),
        ),
        (
            None,
            Some(json!({"type": "future_input", "data": "native future part"})),
        ),
    ];
    for (case, (raw_part, native_part)) in cases.into_iter().enumerate() {
        let mut raw_content = vec![json!({"type": "input_text", "text": "Inspect"})];
        raw_content.extend(raw_part);
        let mut native_content =
            vec![json!({"type": "text", "text": "Inspect", "text_elements": []})];
        native_content.extend(native_part);
        let raw = raw_user(json!(raw_content), "one");
        let native = native_user(json!(native_content), "one");
        for raw_first in [false, true] {
            let conversation = scan(&ordered(&raw, &native, raw_first), false);
            assert_eq!(
                conversation.messages.len(),
                2,
                "case={case}, raw_first={raw_first}"
            );
            let raw_message = conversation
                .messages
                .iter()
                .find(|message| message.extra["cass"]["record_type"] == "response_item")
                .unwrap();
            let native_message = conversation
                .messages
                .iter()
                .find(|message| message.extra["cass"]["record_type"] == "item_completed")
                .unwrap();
            assert_eq!(raw_message.extra["payload"], raw["payload"]);
            assert_eq!(native_message.extra["payload"], native["payload"]);
            assert!(
                conversation
                    .messages
                    .iter()
                    .all(|message| message.role == "user")
            );
        }
    }
}

#[test]
fn ordinary_text_only_prompt_copies_still_pair_in_both_orders() {
    for raw_content in [
        json!("Inspect"),
        json!([{"type": "input_text", "text": "Inspect"}]),
    ] {
        let raw = raw_user(raw_content, "one");
        let native = native_user(
            json!([{"type": "text", "text": "Inspect", "text_elements": []}]),
            "one",
        );
        let legacy = record(
            "event_msg",
            json!({"type": "user_message", "message": "Inspect", "turn_id": "one"}),
        );
        for event in [&native, &legacy] {
            for raw_first in [false, true] {
                let conversation = scan(&ordered(&raw, event, raw_first), false);
                assert_eq!(conversation.messages.len(), 1);
                assert_eq!(conversation.messages[0].content, "Inspect");
                assert_eq!(conversation.messages[0].extra["payload"], raw["payload"]);
            }
        }
    }
}

#[test]
fn a_media_placeholder_is_not_a_literal_authored_prompt() {
    let raw = raw_user(json!([{"type": "input_text", "text": "[Image]"}]), "one");
    let native = native_user(
        json!([
            {"type": "image", "image_url": "data:image/png;base64,NATIVE_IMAGE"}
        ]),
        "one",
    );
    for raw_first in [false, true] {
        let conversation = scan(&ordered(&raw, &native, raw_first), false);
        assert_eq!(conversation.messages.len(), 2);
        assert!(
            conversation
                .messages
                .iter()
                .any(|message| message.extra["payload"] == raw["payload"])
        );
        assert!(
            conversation
                .messages
                .iter()
                .any(|message| message.extra["payload"] == native["payload"])
        );
    }
}

#[test]
fn native_turn_scope_and_independent_same_turn_prompts_remain_distinct() {
    let raw = raw_user(json!([{"type": "input_text", "text": "Again"}]), "two");
    let native = native_user(json!([{"type": "text", "text": "Again"}]), "one");
    for raw_first in [false, true] {
        let conversation = scan(&ordered(&raw, &native, raw_first), false);
        assert_eq!(conversation.messages.len(), 2);
        assert!(
            conversation
                .messages
                .iter()
                .any(|message| message.extra["cass"]["turn_id"] == "two")
        );
        assert!(
            conversation
                .messages
                .iter()
                .any(|message| message.extra["cass"]["turn_id"] == "one")
        );
    }
    let mut independent = native.clone();
    independent["payload"]["item"]["id"] = "independent-prompt".into();
    let conversation = scan(&[native, independent], false);
    assert_eq!(conversation.messages.len(), 2);
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| message.content == "Again")
    );
}

#[test]
fn manual_shell_activity_is_not_a_display_copy_of_an_authored_prompt() {
    let raw = raw_user(json!([{"type": "input_text", "text": "pwd"}]), "one");
    let shell = completed(
        json!({
            "type": "CommandExecution", "id": "manual-shell", "source": "user_shell",
            "command": ["pwd"], "cwd": "/project", "parsed_cmd": [],
            "status": "completed", "aggregated_output": "/project", "exit_code": 0
        }),
        "one",
    );
    for raw_first in [false, true] {
        let conversation = scan(&ordered(&raw, &shell, raw_first), false);
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(
            conversation
                .messages
                .iter()
                .filter(|message| message.role == "user")
                .count(),
            2
        );
        let command = conversation
            .messages
            .iter()
            .find(|message| message.author.as_deref() == Some("shell"))
            .unwrap();
        assert_eq!(command.role, "user");
        assert_eq!(command.content, "pwd");
        assert_eq!(
            command.extra["cass"]["completed_item"]["id"],
            "manual-shell"
        );
        assert!(
            conversation
                .messages
                .iter()
                .any(|message| message.role == "tool" && message.content == "/project")
        );
    }
}

#[test]
fn mixed_source_prompt_gate_applies_before_large_rollout_metadata_compaction() {
    let raw = raw_user(
        json!([
            {"type": "input_text", "text": "Inspect"},
            {"type": "input_image", "image_url": "data:image/png;base64,RAW_IMAGE"}
        ]),
        "one",
    );
    let native = native_user(json!([{"type": "text", "text": "Inspect"}]), "one");
    for raw_first in [false, true] {
        let conversation = scan(&ordered(&raw, &native, raw_first), true);
        assert_eq!(conversation.messages.len(), 2);
        assert!(
            conversation
                .messages
                .iter()
                .all(|message| message.extra.get("payload").is_none())
        );
        let mut ids: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| message.extra["cass"]["item_id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["display-user", "raw-user"]);
    }
}
