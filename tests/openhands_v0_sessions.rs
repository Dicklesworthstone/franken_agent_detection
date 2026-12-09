//! Replay the native `OpenHands` 0.59 `FileStore` through public connector APIs.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;

use franken_agent_detection::{Connector, OpenHandsConnector, Origin, ScanContext, ScanRoot};
use serde_json::{Value, json};

fn write(path: &Path, event: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, event.to_string()).unwrap();
}

fn message(id: u64, text: &str) -> Value {
    json!({"id":id, "timestamp":"2025-08-02T12:00:00", "source":"user", "action":"message",
        "message":text, "args":{"content":text, "image_urls":["DO_NOT_INDEX"], "file_urls":[]}})
}

#[test]
fn replays_numeric_events_joins_native_causes_and_excludes_runtime_state() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".openhands");
    let session = store.join("sessions/native-id");
    let events = session.join("events");
    write(
        &events.join("10.json"),
        json!({"id":10, "source":"agent", "action":"finish",
        "timestamp":"2025-08-02T12:01:00", "args":{"final_thought":"Build fixed."}}),
    );
    write(&events.join("0.json"), message(0, "Fix the build"));
    write(
        &events.join("2.json"),
        json!({"id":2, "source":"agent", "action":"run",
        "args":{"command":"cargo test", "thought":"Checking the build"},
        "tool_call_metadata":{"function_name":"execute_bash", "tool_call_id":"call-1",
            "model_response":{"choices":["DO_NOT_INDEX"]}}}),
    );
    write(
        &events.join("3.json"),
        json!({"id":3, "source":"agent", "observation":"run",
        "cause":2, "success":false, "content":"build failed", "extras":{
            "metadata":{"working_dir":"/native/project","exit_code":1}, "screenshot":"DO_NOT_INDEX"}}),
    );
    write(
        &events.join("4.json"),
        json!({"id":4, "source":"agent", "action":"read",
        "args":{"path":"src/lib.rs"}}),
    );
    write(
        &events.join("5.json"),
        json!({"id":5, "source":"environment", "observation":"read",
        "cause":4, "content":"pub fn main() {}"}),
    );
    write(
        &events.join("6.json"),
        json!({"id":6, "source":"agent", "action":"change_agent_state",
        "args":{"agent_state":"running", "thought":"DO_NOT_INDEX"}}),
    );
    write(&events.join("7.json"), message(700, "DO_NOT_INDEX"));
    write(&events.join("01.json"), message(1, "DO_NOT_INDEX"));
    write(&events.join("notes.json"), message(1, "DO_NOT_INDEX"));
    write(
        &session.join("metadata.json"),
        json!({"title":"Compiler repair", "other":"DO_NOT_INDEX"}),
    );
    write(&session.join("init.json"), json!({"token":"DO_NOT_INDEX"}));
    write(
        &session.join("event_cache/0-25.json"),
        json!([message(0, "DO_NOT_INDEX")]),
    );
    let connector = OpenHandsConnector::new();
    let ctx = ScanContext::local_default(store, None);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 9);
    let chats = connector.scan(&ctx).unwrap();
    assert_eq!(chats.len(), 1);
    let chat = &chats[0];
    assert_eq!(chat.external_id.as_deref(), Some("native-id"));
    assert_eq!(chat.title.as_deref(), Some("Compiler repair"));
    assert_eq!(chat.source_path, events.join("0.json"));
    assert_eq!(
        chat.workspace.as_deref(),
        Some(Path::new("/native/project"))
    );
    assert_eq!(chat.ended_at.unwrap() - chat.started_at.unwrap(), 60_000);
    assert_eq!(
        chat.messages
            .iter()
            .map(|m| m.role.as_str())
            .collect::<Vec<_>>(),
        [
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "assistant"
        ]
    );
    assert_eq!(chat.messages[1].invocations[0].name, "execute_bash");
    assert_eq!(
        chat.messages[1].invocations[0].arguments.as_ref().unwrap()["command"],
        "cargo test"
    );
    assert_eq!(
        chat.messages[1].extra["cass"]["tool_result"],
        json!({"content":"build failed","is_error":true})
    );
    assert_eq!(chat.messages[2].extra["tool_call_id"], "call-1");
    assert_eq!(
        chat.messages[3].extra["cass"]["tool_result"]["content"],
        "pub fn main() {}"
    );
    assert_eq!(
        chat.messages[4].extra["tool_call_id"],
        chat.messages[3].invocations[0].call_id.as_deref().unwrap()
    );
    assert_eq!(chat.messages[5].content, "Build fixed.");
    assert!(
        !serde_json::to_string(chat)
            .unwrap()
            .contains("DO_NOT_INDEX")
    );

    for watched in [
        events.join("3.json"),
        events.join("1.json"),
        session.join("metadata.json"),
    ] {
        let watcher =
            ScanContext::with_roots(temp.path().into(), vec![ScanRoot::local(watched)], None);
        let scanned = connector.scan(&watcher).unwrap();
        assert_eq!(
            serde_json::to_value(scanned).unwrap(),
            serde_json::to_value(&chats).unwrap()
        );
    }
}

#[test]
fn user_scoped_server_sessions_and_flat_exact_remote_fragments_preserve_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".openhands-state");
    let events = store.join("users/a/conversations/thread/events");
    write(&events.join("0.json"), message(0, "server history"));
    let connector = OpenHandsConnector::new();
    let local = connector
        .scan(&ScanContext::local_default(store, None))
        .unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].external_id.as_deref(), Some("thread"));
    let unrelated = temp.path().join("other/sessions/unrelated/events/0.json");
    write(&unrelated, message(0, "unrelated"));
    let rejected =
        ScanContext::with_roots(temp.path().into(), vec![ScanRoot::local(unrelated)], None);
    assert!(
        connector
            .discover_source_files(&rejected)
            .unwrap()
            .is_empty()
    );

    let transport = temp.path().join("flat-transport");
    write(&transport.join("8.json"), message(8, "selected"));
    write(&transport.join("9.json"), message(9, "neighbor"));
    write(
        &transport.join("metadata.json"),
        json!({"title":"neighbor"}),
    );
    for prefix in [
        "~/.openhands/sessions/thread",
        "~/.openhands-state/users/a/conversations/thread",
    ] {
        let root = ScanRoot::remote(transport.clone(), Origin::remote("lab"), None)
            .with_mirrored_source_path(format!("{prefix}/events/8.json"));
        let ctx = ScanContext::with_roots(temp.path().into(), vec![root], None);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
        let chats = connector.scan(&ctx).unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].title.as_deref(), Some("selected"));
        assert_eq!(chats[0].external_id.as_deref(), Some("thread"));
        assert_eq!(chats[0].messages.len(), 1);
    }
}

#[test]
fn remote_home_and_user_directory_mirrors_find_only_native_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let transport = temp.path().join("transport");
    let home = transport.join("researcher");
    let base = home.join(".openhands");
    write(
        &base.join("sessions/local/events/0.json"),
        message(0, "local"),
    );
    write(
        &base.join("users/42/conversations/server/events/0.json"),
        message(0, "server"),
    );
    write(
        &base.join("users/42/drafts/noise/events/0.json"),
        message(0, "unrelated"),
    );
    let connector = OpenHandsConnector::new();
    for (container, source, expected) in [
        (
            transport.as_path(),
            "/home/researcher",
            vec!["local", "server"],
        ),
        (base.as_path(), "~/.openhands/users", vec!["server"]),
    ] {
        let root = ScanRoot::remote(container.into(), Origin::remote("lab"), None)
            .with_mirrored_source_path(source);
        let ctx = ScanContext::with_roots(temp.path().into(), vec![root], None);
        let mut names = connector
            .scan(&ctx)
            .unwrap()
            .into_iter()
            .map(|conversation| conversation.external_id.unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, expected);
        assert_eq!(
            connector.discover_source_files(&ctx).unwrap().len(),
            expected.len()
        );
    }
}
