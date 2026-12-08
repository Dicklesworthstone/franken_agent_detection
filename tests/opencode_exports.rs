//! OpenCode JSON ingestion through the public connector registry.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;

use franken_agent_detection::{ScanContext, ScanRoot, get_connector_factories};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

#[test]
fn base_factory_reads_legacy_session_message_and_part_files() {
    let temp = tempdir().unwrap();
    let storage = temp.path().join("storage");
    let session = storage.join("session/global/ses_one.json");
    write(
        &session,
        json!({"id":"ses_one","projectID":"global","directory":"/work","title":"History"}),
    );
    write(
        &storage.join("message/ses_one/msg_one.json"),
        json!({
            "id":"msg_one","role":"assistant","sessionID":"ses_one","modelID":"test-model",
            "providerID":"test-provider","tokens":{"input":19,"output":4}
        }),
    );
    write(
        &storage.join("part/msg_one/prt_one.json"),
        json!({
            "id":"prt_one","messageID":"msg_one","type":"text","text":"Recovered answer"
        }),
    );

    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![ScanRoot::local(storage)],
        None,
    );
    let factories = get_connector_factories();
    let connector = factories
        .iter()
        .find(|(slug, _)| *slug == "opencode")
        .unwrap()
        .1();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|file| file.source_path == session));
    let conversations = connector.scan(&ctx).unwrap();
    let conversation = conversations
        .iter()
        .find(|c| c.external_id.as_deref() == Some("ses_one"))
        .unwrap();
    assert_eq!(conversation.source_path, session);
    assert_eq!(conversation.workspace.as_deref(), Some(Path::new("/work")));
    let message = &conversation.messages[0];
    assert_eq!(message.content, "Recovered answer");
    assert_eq!(message.author.as_deref(), Some("test-model"));
    assert_eq!(message.extra["tokens"]["input"], 19);
}
