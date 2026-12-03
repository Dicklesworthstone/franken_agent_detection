//! Reconstruct the OpenHands SDK's selected branch instead of merging rewinds.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{Connector, OpenHandsConnector, ScanContext, ScanRoot};
use serde_json::{Value, json};

struct Fixture {
    temp: tempfile::TempDir,
    conversations: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let conversations = temp.path().join(".openhands/conversations");
        Self {
            temp,
            conversations,
        }
    }

    fn session(&self, id: &str) -> PathBuf {
        let path = self.conversations.join(id);
        fs::create_dir_all(path.join("events")).unwrap();
        path
    }

    fn context(&self) -> ScanContext {
        ScanContext::with_roots(
            self.temp.path().join("unused-index"),
            vec![ScanRoot::local(self.conversations.clone())],
            None,
        )
    }
}

fn event(directory: &Path, ordinal: usize, value: &Value) -> PathBuf {
    let path = directory.join(format!("events/event-{ordinal:05}-fixture.json"));
    fs::write(&path, value.to_string()).unwrap();
    path
}

fn message(id: Option<&str>, parent: Option<&str>, text: &str) -> Value {
    let mut event = json!({
        "kind": "MessageEvent",
        "source": "user",
        "timestamp": "2026-11-01T12:00:00Z",
        "llm_message": {
            "role": "user", "content": [{"type": "text", "text": text}],
        },
    });
    if let Some(id) = id {
        event["id"] = json!(id);
    }
    if let Some(parent) = parent {
        event["parent_id"] = json!(parent);
    }
    event
}

fn head(directory: &Path, leaf: Option<&str>, empty: bool) {
    fs::write(
        directory.join("base_state.json"),
        json!({
            "id": directory.file_name().unwrap().to_str().unwrap(),
            "leaf_event_id": leaf,
            "head_is_empty": empty,
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn legacy_idless_events_remain_linear_and_trailing_artifacts_do_not_reset_head() {
    let fixture = Fixture::new();
    let directory = fixture.session("legacy");
    let first = event(&directory, 0, &message(None, None, "legacy prompt"));
    let corrupt = event(&directory, 1, &json!({}));
    fs::write(corrupt, "{interrupted write").unwrap();
    event(&directory, 2, &json!(["not an event"]));
    event(&directory, 3, &json!({"id": "not-an-event"}));
    event(&directory, 4, &message(None, None, "legacy answer"));
    event(
        &directory,
        5,
        &json!({
            "id": "state-artifact", "parent_id": "__root__",
            "kind": "ConversationStateUpdateEvent", "key": "agent_status", "value": "idle",
        }),
    );
    event(
        &directory,
        6,
        &json!({
            "id": "error-artifact", "parent_id": "state-artifact",
            "kind": "ConversationErrorEvent", "detail": "interrupted startup",
        }),
    );

    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.source_path, first);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["legacy prompt", "legacy answer"]
    );
    assert!(conversation.metadata["cass"]["active_leaf_event_id"].is_null());
    assert_eq!(conversation.metadata["cass"]["archived_event_count"], 2);
}

#[test]
fn persisted_leaf_selects_each_branch_and_rewind_without_archived_messages() {
    let fixture = Fixture::new();
    let directory = fixture.session("branching");
    let events = [
        ("root", "__root__", "shared prompt"),
        ("original", "root", "original answer"),
        ("original-follow", "original", "abandoned follow-up"),
        ("alternative", "root", "revised answer"),
        ("alternative-follow", "alternative", "active follow-up"),
    ];
    for (ordinal, (id, parent, text)) in events.iter().enumerate() {
        event(&directory, ordinal, &message(Some(id), Some(parent), text));
    }
    let connector = OpenHandsConnector::new();
    for (leaf, expected) in [
        ("original", vec!["shared prompt", "original answer"]),
        ("alternative", vec!["shared prompt", "revised answer"]),
        (
            "alternative-follow",
            vec!["shared prompt", "revised answer", "active follow-up"],
        ),
        ("root", vec!["shared prompt"]),
    ] {
        head(&directory, Some(leaf), false);
        let conversations = connector.scan(&fixture.context()).unwrap();
        assert_eq!(conversations.len(), 1, "head {leaf}");
        let conversation = &conversations[0];
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            expected,
            "head {leaf}"
        );
        assert_eq!(conversation.metadata["cass"]["active_leaf_event_id"], leaf);
        assert_eq!(
            conversation.metadata["cass"]["archived_event_count"],
            events.len() - expected.len()
        );
    }
}

#[test]
fn explicit_root_after_navigation_does_not_inherit_previous_conversation_branch() {
    let fixture = Fixture::new();
    let directory = fixture.session("new-root");
    for (ordinal, (id, parent, text)) in [
        ("old-root", "__root__", "old prompt"),
        ("old-answer", "old-root", "old answer"),
        ("new-root", "__root__", "new prompt"),
        ("new-answer", "new-root", "new answer"),
    ]
    .iter()
    .enumerate()
    {
        event(&directory, ordinal, &message(Some(id), Some(parent), text));
    }
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0]
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        vec!["new prompt", "new answer"]
    );
    assert_eq!(
        conversations[0].metadata["cass"]["active_leaf_event_id"],
        "new-answer"
    );
    assert_eq!(conversations[0].metadata["cass"]["archived_event_count"], 2);
}

#[test]
fn deliberately_empty_head_stays_empty_and_explicit_leaf_takes_precedence() {
    let fixture = Fixture::new();
    let directory = fixture.session("empty-head");
    event(
        &directory,
        0,
        &message(Some("root"), Some("__root__"), "saved history"),
    );
    let connector = OpenHandsConnector::new();

    head(&directory, None, true);
    assert!(connector.scan(&fixture.context()).unwrap().is_empty());

    head(&directory, Some("root"), true);
    let conversations = connector.scan(&fixture.context()).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "saved history");
    assert_eq!(
        conversations[0].metadata["cass"]["active_leaf_event_id"],
        "root"
    );

    head(&directory, None, false);
    assert_eq!(connector.scan(&fixture.context()).unwrap().len(), 1);
}

#[test]
fn missing_leaf_and_parent_recover_surviving_history_without_using_trailing_artifact() {
    let fixture = Fixture::new();
    let directory = fixture.session("recovered");
    event(
        &directory,
        0,
        &message(Some("root"), Some("__root__"), "root prompt"),
    );
    event(
        &directory,
        1,
        &message(Some("middle"), Some("root"), "surviving parent"),
    );
    let lost = event(&directory, 2, &json!({}));
    fs::write(lost, "\u{feff}{\"kind\":").unwrap();
    event(
        &directory,
        4,
        &json!({
            "id": "artifact", "parent_id": "__root__", "kind": "ConversationErrorEvent",
            "detail": "do not make this the head",
        }),
    );
    head(&directory, Some("deleted-leaf"), false);

    for parent in [Some("deleted-parent"), None] {
        let mut child = message(Some("survivor"), parent, "surviving answer");
        if parent.is_none() {
            child["parent_id"] = Value::Null;
        }
        event(&directory, 3, &child);
        let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0]
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["root prompt", "surviving parent", "surviving answer"]
        );
        assert_eq!(
            conversations[0].metadata["cass"]["active_leaf_event_id"],
            "survivor"
        );
        assert_eq!(conversations[0].metadata["cass"]["archived_event_count"], 1);
    }
}

#[test]
fn corrupt_native_ancestor_keeps_its_identity_instead_of_importing_an_abandoned_sibling() {
    const ROOT: &str = "11111111-1111-4111-8111-111111111111";
    const DAMAGED: &str = "22222222-2222-4222-8222-222222222222";
    const SIBLING: &str = "33333333-3333-4333-8333-333333333333";
    const CHILD: &str = "44444444-4444-4444-8444-444444444444";
    const DAMAGED_TAIL: &str = "55555555-5555-4555-8555-555555555555";

    // Native event_store indexes these filenames before decoding JSON. A
    // stand-in for DAMAGED has ROOT as its preceding event even though the
    // child's preceding physical file belongs to the abandoned sibling.
    for corrupt in [
        b"{torn JSON".as_slice(),
        b"\xff\xfe".as_slice(),
        b"{}".as_slice(),
    ] {
        let fixture = Fixture::new();
        let directory = fixture.session("corrupt-ancestor");
        for (ordinal, id, parent, text) in [
            (0, ROOT, "__root__", "shared prompt"),
            (2, SIBLING, ROOT, "abandoned answer"),
            (3, CHILD, DAMAGED, "active answer"),
        ] {
            fs::write(
                directory.join(format!("events/event-{ordinal:05}-{id}.json")),
                message(Some(id), Some(parent), text).to_string(),
            )
            .unwrap();
        }
        fs::write(
            directory.join(format!("events/event-00001-{DAMAGED}.json")),
            corrupt,
        )
        .unwrap();
        fs::write(
            directory.join(format!("events/event-00004-{DAMAGED_TAIL}.json")),
            corrupt,
        )
        .unwrap();

        let connector = OpenHandsConnector::new();
        for leaf in [Some(CHILD), None] {
            head(&directory, leaf, false);
            let conversations = connector.scan(&fixture.context()).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(
                conversations[0]
                    .messages
                    .iter()
                    .map(|message| message.content.as_str())
                    .collect::<Vec<_>>(),
                vec!["shared prompt", "active answer"]
            );
            assert_eq!(
                conversations[0].metadata["cass"]["active_leaf_event_id"],
                CHILD
            );
            // Corrupt records retain ancestry but are not valid archived
            // events; the only archived readable event is SIBLING.
            assert_eq!(conversations[0].metadata["cass"]["archived_event_count"], 1);
        }

        // A saved head naming a corrupt-but-present native file must also
        // stop at that stand-in, not repair to the physically latest branch.
        head(&directory, Some(DAMAGED), false);
        let conversations = connector.scan(&fixture.context()).unwrap();
        assert_eq!(conversations[0].messages.len(), 1);
        assert_eq!(conversations[0].messages[0].content, "shared prompt");
        assert_eq!(
            conversations[0].metadata["cass"]["active_leaf_event_id"],
            DAMAGED
        );
        assert_eq!(conversations[0].metadata["cass"]["archived_event_count"], 2);
    }
}

#[test]
fn cyclic_or_duplicate_event_identity_fails_the_session_while_healthy_siblings_stream() {
    for duplicate in [false, true] {
        let fixture = Fixture::new();
        let broken = fixture.session("a-broken");
        if duplicate {
            event(
                &broken,
                0,
                &message(Some("duplicate"), Some("__root__"), "first"),
            );
            event(
                &broken,
                1,
                &message(Some("duplicate"), Some("__root__"), "second"),
            );
            // An ambiguous archived ID is still invalid even when the selected
            // leaf would not otherwise walk through it.
            event(
                &broken,
                2,
                &message(Some("leaf"), Some("__root__"), "selected"),
            );
            head(&broken, Some("leaf"), false);
        } else {
            event(&broken, 0, &message(Some("a"), Some("b"), "cyclic first"));
            event(&broken, 1, &message(Some("b"), Some("a"), "cyclic second"));
            head(&broken, Some("b"), false);
        }
        let healthy = fixture.session("b-healthy");
        event(&healthy, 0, &message(None, None, "healthy history"));
        let connector = OpenHandsConnector::new();
        let mut emitted = Vec::new();
        let error = connector
            .scan_with_callback(&fixture.context(), &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].external_id.as_deref(), Some("b-healthy"));
        assert_eq!(emitted[0].messages[0].content, "healthy history");
        let report = format!("{error:#}");
        assert!(
            report.contains(if duplicate { "duplicate" } else { "cycle" }),
            "{report}"
        );
        assert!(report.contains(broken.to_str().unwrap()), "{report}");
        assert!(connector.scan(&fixture.context()).is_err());

        let cancelled = connector
            .scan_with_callback(&fixture.context(), &mut |_| {
                anyhow::bail!("consumer stopped")
            })
            .unwrap_err();
        assert!(format!("{cancelled:#}").contains("consumer stopped"));
    }
}
