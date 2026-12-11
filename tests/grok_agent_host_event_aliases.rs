//! Exact native source aliases retain the owning session's selection scope.
#![cfg(all(feature = "grok-sqlite", unix))]

#[path = "support/grok_agent_host_fixture.rs"]
mod fixture;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use franken_agent_detection::{Connector, GrokConnector, ScanContext, ScanRoot};

const NESTED: &str = "00000000-1111-4222-8333-666666666666";

fn context(paths: Vec<PathBuf>, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        paths.into_iter().map(ScanRoot::local).collect(),
        since_ts,
    )
}

#[test]
fn external_metadata_file_aliases_refresh_the_original_session() {
    for standalone in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let mut selected = fixture::create(&home, fixture::SESSION, "Selected history");
        fixture::create(&home, fixture::OTHER, "Unselected sibling history");
        if standalone {
            let copied = temp.path().join("standalone").join(fixture::SESSION);
            fs::create_dir_all(copied.parent().unwrap()).unwrap();
            fs::rename(&selected, &copied).unwrap();
            selected = copied;
        }
        let selected = fs::canonicalize(selected).unwrap();
        let event = selected.join("meta.json");
        let external = temp.path().join("external/meta.json");
        fs::create_dir_all(external.parent().unwrap()).unwrap();
        fs::rename(&event, &external).unwrap();
        symlink(&external, &event).unwrap();

        let connector = GrokConnector::new();
        for ctx in [
            context(vec![event.clone()], Some(i64::MAX)),
            ScanContext::local_default(event.clone(), Some(i64::MAX)),
        ] {
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert!(sources.iter().any(|source| source.source_path == event));
            assert!(sources.iter().all(|source| {
                source.source_path.parent() == Some(selected.as_path()) && source.scan_root == event
            }));
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(
                conversations[0].external_id.as_deref(),
                Some(fixture::SESSION)
            );
            assert_eq!(
                conversations[0].source_path,
                selected.join("session.sqlite")
            );
            assert_eq!(conversations[0].messages[0].content, "Selected history");
        }
    }
}

#[test]
fn external_metadata_directory_aliases_never_import_neighbor_histories() {
    let temp = tempfile::tempdir().unwrap();
    let selected = fixture::create(temp.path(), fixture::SESSION, "Selected history");
    let selected = fs::canonicalize(selected).unwrap();
    let event = selected.join("meta.json");
    fs::remove_file(&event).unwrap();
    let external = temp.path().join("external/meta.json");
    fs::create_dir_all(&external).unwrap();
    fs::write(
        external.join("chat_history.jsonl"),
        "{\"type\":\"user\",\"prompt_index\":0,\"content\":\"Unrelated legacy history\"}\n",
    )
    .unwrap();
    fixture::create(&external.join(".grok"), NESTED, "Unrelated native history");
    symlink(&external, &event).unwrap();

    let healthy = temp.path().join("healthy");
    fixture::create(&healthy, fixture::OTHER, "Healthy history");
    let connector = GrokConnector::new();
    let ctx = context(vec![event.clone(), healthy], None);
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [fixture::OTHER]);
    assert!(format!("{error:#}").contains(event.to_str().unwrap()));
    assert!(connector.scan(&ctx).is_err());

    for ctx in [
        context(vec![event.clone()], Some(i64::MAX)),
        ScanContext::local_default(event.clone(), Some(i64::MAX)),
    ] {
        // Discovery can retain a malformed metadata sidecar for a later read,
        // but cannot substitute any of the directory target's other sessions.
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| {
            source.source_path.parent() == Some(selected.as_path()) && source.scan_root == event
        }));
        assert!(connector.scan(&ctx).is_err());
    }
}

#[test]
fn metadata_aliases_between_native_sessions_keep_the_canonical_owner() {
    let temp = tempfile::tempdir().unwrap();
    let original = fixture::create(temp.path(), fixture::SESSION, "Original history");
    let target = fixture::create(temp.path(), fixture::OTHER, "Target history");
    let target = fs::canonicalize(target).unwrap();
    let event = original.join("meta.json");
    fs::remove_file(&event).unwrap();
    symlink(target.join("meta.json"), &event).unwrap();
    let connector = GrokConnector::new();
    for ctx in [
        context(vec![event.clone()], Some(i64::MAX)),
        ScanContext::local_default(event.clone(), Some(i64::MAX)),
    ] {
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| {
            source.source_path.parent() == Some(target.as_path()) && source.scan_root == event
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].external_id.as_deref(),
            Some(fixture::OTHER)
        );
        assert_eq!(conversations[0].source_path, target.join("session.sqlite"));
        assert_eq!(conversations[0].messages[0].content, "Target history");
    }
}
