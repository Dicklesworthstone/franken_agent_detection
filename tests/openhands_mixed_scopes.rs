//! Mixed OpenHands scopes preserve admitted metadata under the narrowest owner.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::{
    Connector, OpenHandsConnector, Origin, Platform, ScanContext, ScanRoot, UnreadSources,
};
use serde_json::json;

fn write_head(path: &Path, leaf: &str) {
    fs::write(
        path,
        json!({
            "id": "stored-id",
            "leaf_event_id": leaf,
            "agent": {"llm": {"model": "copied-model"}},
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn mixed_scopes_monitor_owned_head_changes_and_keep_exact_event_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let transport = temp.path().join("transport");
    let directory = transport.join("selected");
    let events = directory.join("events");
    fs::create_dir_all(&events).unwrap();
    for (ordinal, id, parent, role, text) in [
        (0, "question", "__root__", "user", "shared prompt"),
        (1, "old-head", "question", "assistant", "original answer"),
        (2, "new-head", "question", "assistant", "revised answer"),
    ] {
        fs::write(
            events.join(format!("event-{ordinal:05}-fixture.json")),
            json!({
                "kind": "MessageEvent",
                "id": id,
                "parent_id": parent,
                "source": if role == "assistant" { "agent" } else { "user" },
                "llm_message": {
                    "role": role, "content": [{"type": "text", "text": text}],
                },
            })
            .to_string(),
        )
        .unwrap();
    }
    let state = directory.join("base_state.json");
    write_head(&state, "old-head");

    let exact_path = events.join("event-00001-fixture.json");
    let broad = ScanRoot::remote(transport, Origin::remote("broad-copy"), None)
        .with_mirrored_source_path("~/.openhands/conversations/selected");
    let exact = ScanRoot::remote(events, Origin::remote("exact-owner"), Some(Platform::Linux))
        .with_mirrored_source_path(
            "~/.openhands/conversations/selected/events/event-00001-fixture.json",
        );
    let ctx = ScanContext::with_roots(temp.path().join("unused-index"), vec![exact, broad], None);
    let connector = OpenHandsConnector::new();
    let before = connector.scan(&ctx).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(
        before[0].metadata["cass"]["active_leaf_event_id"],
        "old-head"
    );
    assert_eq!(before[0].messages[1].content, "original answer");

    let changed_state = state.clone();
    let changed_once = AtomicBool::new(false);
    let changing = ctx.clone().with_progress_tick(Arc::new(move || {
        if !changed_once.swap(true, Ordering::SeqCst) {
            write_head(&changed_state, "new-head");
        }
    }));
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&changing, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert!(delivered.is_empty(), "changed branch must not be emitted");
    assert!(format!("{error:#}").contains(state.to_str().unwrap()));
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));

    let retried = connector.scan(&ctx).unwrap();
    assert_eq!(retried.len(), 1);
    assert_eq!(retried[0].external_id.as_deref(), Some("stored-id"));
    assert_eq!(retried[0].metadata["model"], "copied-model");
    assert_eq!(
        retried[0].metadata["cass"]["active_leaf_event_id"],
        "new-head"
    );
    assert_eq!(
        retried[0]
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        ["shared prompt", "revised answer"],
    );

    // The exact owner survives even when its event is archived by the head.
    // The broader input still owns the metadata and all three event fragments.
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 4);
    assert!(discovered.iter().any(|source| source.source_path == state));
    assert!(discovered.iter().all(|source| {
        source.scan_root == exact_path
            && source.origin == Origin::remote("exact-owner")
            && source.platform == Some(Platform::Linux)
    }));
}
