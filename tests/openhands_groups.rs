//! Grouped resume for `OpenHands` event histories and explicit trajectories.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use franken_agent_detection::{
    Connector, NormalizedConversation, OpenHandsConnector, ScanContext, ScanRoot, SourceGroup,
    SourceGroupHooks, UnreadSources,
};
use serde_json::json;

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_owned(),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

fn event(dir: &Path, ordinal: u32, id: &str) {
    let events = dir.join("events");
    fs::create_dir_all(&events).unwrap();
    fs::write(
        events.join(format!("event-{ordinal:05}-{id}.json")),
        json!({"kind":"MessageEvent", "id":id, "source":"user",
               "llm_message":{"role":"user", "content":id}})
        .to_string(),
    )
    .unwrap();
}

fn resume(
    ctx: &ScanContext,
    previous: Option<&SourceGroup>,
) -> Option<(SourceGroup, NormalizedConversation)> {
    let mut offered = None;
    let mut delivered = None;
    let mut completed = None;
    OpenHandsConnector::new()
        .scan_with_source_groups(
            ctx,
            &mut SourceGroupHooks {
                should_scan_group: Some(&mut |group| {
                    assert!(offered.replace(group.clone()).is_none());
                    previous != Some(group)
                }),
                on_group_complete: Some(&mut |group, count| {
                    assert_eq!(count, 1);
                    assert!(completed.replace(group.clone()).is_none());
                    Ok(())
                }),
            },
            &mut |conversation| {
                assert!(delivered.replace(conversation).is_none());
                Ok(())
            },
        )
        .unwrap();
    assert!(offered.is_some());
    assert_eq!(delivered.is_some(), completed.is_some());
    if completed.is_some() {
        assert_eq!(completed, offered);
    }
    completed.zip(delivered)
}

#[test]
fn receipt_covers_every_event_and_the_saved_head_even_when_the_first_event_is_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".openhands/conversations/example");
    let ctx = context(&dir);
    let connector = OpenHandsConnector::new();
    assert!(connector.supports_source_groups());
    assert!(!connector.supports_source_boundaries());

    event(&dir, 2, "first");
    let (initial, chat) = resume(&ctx, None).unwrap();
    assert_eq!(chat.messages.len(), 1);
    assert!(resume(&ctx, Some(&initial)).is_none());

    event(&dir, 10, "second");
    let (appended, chat) = resume(&ctx, Some(&initial)).unwrap();
    assert_eq!(appended.files[0], initial.files[0]);
    assert_eq!(chat.messages[1].content, "second");

    let state = dir.join("base_state.json");
    fs::write(&state, r#"{"leaf_event_id":"first"}"#).unwrap();
    let (branched, chat) = resume(&ctx, Some(&appended)).unwrap();
    assert_eq!(chat.messages.len(), 1);
    assert_eq!(branched.files.len(), 3);
    assert_eq!(branched.files[2].source_path, state);
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), branched.files.len());
    assert!(discovered.iter().all(|file| branched.files.contains(file)));

    fs::remove_file(state).unwrap();
    let (restored, chat) = resume(&ctx, Some(&branched)).unwrap();
    assert_eq!(chat.messages.len(), 2);
    fs::remove_file(dir.join("events/event-00010-second.json")).unwrap();
    let (_, chat) = resume(&ctx, Some(&restored)).unwrap();
    assert_eq!(chat.messages.len(), 1);
}

#[test]
fn membership_changes_during_skip_or_delivery_require_retry_without_completion() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    event(dir, 0, "first");
    for skip in [true, false] {
        let mut delivered = false;
        let error = OpenHandsConnector::new()
            .scan_with_source_groups(
                &context(dir),
                &mut SourceGroupHooks {
                    should_scan_group: Some(&mut |_| {
                        if skip {
                            event(dir, 1, "later");
                        }
                        !skip
                    }),
                    on_group_complete: Some(&mut |_, _| panic!("unstable group")),
                },
                &mut |_| {
                    delivered = true;
                    fs::write(dir.join("base_state.json"), "{}")?;
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, !skip);
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    }
}

#[test]
fn failed_reconstruction_has_no_receipt_and_a_completion_error_stops_later_groups() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    event(&root.join("a"), 0, "duplicate");
    event(&root.join("a"), 1, "duplicate");
    event(&root.join("b"), 0, "good");
    event(&root.join("c"), 0, "later");
    let mut delivered = Vec::new();
    let error = OpenHandsConnector::new()
        .scan_with_source_groups(
            &context(root),
            &mut SourceGroupHooks {
                should_scan_group: None,
                on_group_complete: Some(&mut |group, _| {
                    assert!(group.files[0].source_path.starts_with(root.join("b")));
                    anyhow::bail!("ledger unavailable")
                }),
            },
            &mut |chat| {
                delivered.push(chat.messages[0].content.clone());
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, ["good"]);
    assert!(format!("{error:#}").contains("ledger unavailable"));

    let error = OpenHandsConnector::new()
        .scan_with_source_groups(
            &context(&root.join("b")),
            &mut SourceGroupHooks {
                should_scan_group: None,
                on_group_complete: Some(&mut |_, _| panic!("consumer rejected conversation")),
            },
            &mut |_| anyhow::bail!("cancelled"),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("cancelled"));
}

#[test]
fn legacy_session_resumes_when_metadata_first_supplies_a_title() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".openhands/sessions/session");
    fs::create_dir_all(dir.join("events")).unwrap();
    fs::write(
        dir.join("events/0.json"),
        json!({"id":0,"action":"message","source":"user","args":{"content":"hello"}}).to_string(),
    )
    .unwrap();
    let ctx = context(&dir);
    let (receipt, chat) = resume(&ctx, None).unwrap();
    assert_eq!(chat.title.as_deref(), Some("hello"));
    fs::write(dir.join("metadata.json"), r#"{"title":"Saved title"}"#).unwrap();
    let (updated, chat) = resume(&ctx, Some(&receipt)).unwrap();
    assert_eq!(chat.title.as_deref(), Some("Saved title"));
    assert!(resume(&ctx, Some(&updated)).is_none());
}

#[test]
fn only_verified_trajectories_complete_and_matching_receipts_skip_parsing() {
    let tmp = tempfile::tempdir().unwrap();
    let export = tmp.path().join("session.json");
    fs::write(
        &export,
        json!([
            {"id":0,"action":"system","source":"agent","args":{"openhands_version":"0.59.0"}},
            {"id":1,"action":"message","source":"user","args":{"content":"hello"}}
        ])
        .to_string(),
    )
    .unwrap();
    let (receipt, chat) = resume(&context(&export), None).unwrap();
    assert_eq!(chat.messages[0].content, "hello");
    assert_eq!(receipt.files.len(), 1);
    assert_eq!(receipt.files[0].source_path, export);
    let skipped = context(&export).with_progress_tick(Arc::new(|| panic!("opened a skipped file")));
    assert!(resume(&skipped, Some(&receipt)).is_none());
    fs::write(&export, "[{}]").unwrap();
    assert!(resume(&context(&export), Some(&receipt)).is_none());
}
