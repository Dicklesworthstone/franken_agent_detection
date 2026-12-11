//! Invalid native roots and watcher events must not hide or broaden history.
#![cfg(feature = "grok-sqlite")]

#[path = "support/grok_agent_host_fixture.rs"]
mod fixture;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use franken_agent_detection::{Connector, GrokConnector, Origin, Platform, ScanContext, ScanRoot};
use serde_json::json;

const NESTED: &str = "00000000-1111-4222-8333-666666666666";

fn context(paths: Vec<PathBuf>, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        paths.into_iter().map(ScanRoot::local).collect(),
        since_ts,
    )
}

fn legacy_transcript(directory: &Path, updates: bool) -> PathBuf {
    fs::create_dir_all(directory).unwrap();
    let (name, record) = if updates {
        (
            "updates.jsonl",
            json!({"params":{"update":{
                "sessionUpdate":"user_message_chunk",
                "content":{"type":"text", "text":"Legacy history"}
            }}}),
        )
    } else {
        (
            "chat_history.jsonl",
            json!({"type":"user", "prompt_index":0, "content":"Legacy history"}),
        )
    };
    let path = directory.join(name);
    fs::write(&path, format!("{record}\n")).unwrap();
    path
}

#[test]
fn explicit_native_store_and_session_roots_reject_regular_files() {
    for relative in [
        PathBuf::from("agent-host"),
        PathBuf::from("agent-host/sessions"),
        PathBuf::from("agent-host/sessions").join(fixture::SESSION),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let failed = temp.path().join("failed").join(relative);
        fs::create_dir_all(failed.parent().unwrap()).unwrap();
        fs::write(&failed, b"not a native source directory").unwrap();
        let healthy = temp.path().join("healthy");
        fixture::create(&healthy, fixture::OTHER, "Healthy history");
        let connector = GrokConnector::new();
        for roots in [
            vec![failed.clone(), healthy.clone()],
            vec![healthy, failed.clone()],
        ] {
            let ctx = context(roots, None);
            let mut delivered = Vec::new();
            let error = connector
                .scan_with_callback(&ctx, &mut |conversation| {
                    delivered.push(conversation.external_id.unwrap());
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(delivered, [fixture::OTHER]);
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::InvalidData,
            );
            assert!(error.to_string().contains("1 selected session"));
            assert!(format!("{error:#}").contains(failed.to_str().unwrap()));
            assert!(connector.scan(&ctx).is_err());
            assert!(connector.discover_source_files(&ctx).is_err());
        }
        assert!(
            connector
                .scan(&ScanContext::local_default(failed, None))
                .is_err()
        );
    }
}

#[cfg(unix)]
#[test]
fn native_store_metadata_errors_preserve_healthy_delivery_and_require_retry() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("failed/agent-host");
    fs::create_dir_all(parent.parent().unwrap()).unwrap();
    fs::write(&parent, b"not a parent directory").unwrap();
    let selected = parent.join("sessions");
    assert_eq!(
        fs::metadata(&selected).unwrap_err().kind(),
        io::ErrorKind::NotADirectory,
    );
    let healthy = temp.path().join("healthy");
    fixture::create(&healthy, fixture::OTHER, "Healthy history");
    let ctx = context(vec![selected.clone(), healthy], None);
    let connector = GrokConnector::new();
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [fixture::OTHER]);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotADirectory,
    );
    assert!(format!("{error:#}").contains(selected.to_str().unwrap()));
    assert!(connector.scan(&ctx).is_err());
    assert!(connector.discover_source_files(&ctx).is_err());
}

fn source_replaced_by_directory(home: &Path, name: &str) -> (PathBuf, PathBuf) {
    let selected = fixture::create(home, fixture::SESSION, "Selected history");
    let event = selected.join(name);
    if event.is_file() {
        fs::remove_file(&event).unwrap();
    }
    fs::create_dir(&event).unwrap();
    // This unrelated store used to be selected when the watcher path was
    // mistaken for a home directory instead of its owning session's source.
    fixture::create(&event.join(".grok"), NESTED, "Unrelated nested history");
    (selected, event)
}

#[test]
fn required_source_events_that_become_directories_retry_without_broadening() {
    for name in [
        "session.sqlite",
        "meta.json",
        "session.sqlite-wal",
        "session.sqlite-journal",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (selected, event) = source_replaced_by_directory(temp.path(), name);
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
        assert_eq!(delivered, [fixture::OTHER], "{name}");
        assert!(format!("{error:#}").contains(name), "{error:#}");
        assert!(connector.scan(&ctx).is_err(), "{name}");

        // Discovery can list a malformed metadata sidecar for a later read,
        // but it must never substitute files from the nested conversation.
        let discovery = connector.discover_source_files(&context(vec![event], Some(i64::MAX)));
        if name == "session.sqlite" {
            assert!(discovery.is_err());
        } else {
            let sources = discovery.unwrap();
            assert!(!sources.is_empty(), "{name}");
            assert!(
                sources
                    .iter()
                    .all(|source| source.source_path.parent() == Some(selected.as_path())),
                "{name}"
            );
        }
    }
}

#[test]
fn malformed_native_events_cannot_stream_or_discover_legacy_lookalikes() {
    for nested in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (selected, event) = source_replaced_by_directory(temp.path(), "meta.json");
        let legacy = if nested {
            event.join("legacy-group/legacy-id")
        } else {
            event.clone()
        };
        legacy_transcript(&legacy, nested);
        let healthy = temp.path().join("healthy");
        fixture::create(&healthy, fixture::OTHER, "Healthy history");
        let connector = GrokConnector::new();
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(
                &context(vec![event.clone(), healthy], None),
                &mut |conversation| {
                    delivered.push(conversation.external_id.unwrap());
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, [fixture::OTHER]);
        assert!(format!("{error:#}").contains("meta.json"));
        let sources = connector
            .discover_source_files(&context(vec![event], None))
            .unwrap();
        assert!(!sources.is_empty());
        assert!(
            sources
                .iter()
                .all(|source| { source.source_path.parent() == Some(selected.as_path()) })
        );
    }
}

#[test]
fn native_scopes_exclude_legacy_lookalikes_while_broad_homes_keep_both_formats() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let native = fixture::create(home, fixture::SESSION, "Native history");
    legacy_transcript(&native, false);
    let legacy = legacy_transcript(&home.join("sessions/%2Fwork/legacy-id"), true);
    let connector = GrokConnector::new();
    for path in [
        home.join("agent-host"),
        home.join("agent-host/sessions"),
        native.clone(),
    ] {
        let ctx = context(vec![path], None);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, native.join("session.sqlite"));
        assert!(
            connector
                .discover_source_files(&ctx)
                .unwrap()
                .iter()
                .all(|source| { source.source_path.parent() == Some(native.as_path()) })
        );
    }
    for ctx in [
        context(vec![home.to_path_buf()], None),
        ScanContext::local_default(home.to_path_buf(), None),
    ] {
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().any(|conversation| {
            conversation.source_path == legacy
                && conversation.messages[0].content == "Legacy history"
        }));
        assert!(
            conversations
                .iter()
                .any(|conversation| { conversation.source_path == native.join("session.sqlite") })
        );
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(sources.iter().any(|source| source.source_path == legacy));
        assert!(
            sources
                .iter()
                .any(|source| source.source_path == native.join("session.sqlite"))
        );
    }
}

#[test]
fn legacy_provider_homes_named_agent_host_remain_readable() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("agent-host");
    let legacy = legacy_transcript(&home.join("sessions/%2Fwork/legacy-id"), true);
    let connector = GrokConnector::new();
    for ctx in [
        context(vec![home.clone()], None),
        ScanContext::local_default(home, None),
    ] {
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, legacy);
    }
}

#[test]
fn qualified_legacy_mirrors_keep_their_format_inside_native_named_transport() {
    let temp = tempfile::tempdir().unwrap();
    let transport = temp
        .path()
        .join("agent-host/sessions")
        .join(fixture::SESSION);
    let legacy = legacy_transcript(&transport.join("%2Fwork/legacy-id"), true);
    let root = ScanRoot::remote(
        transport,
        Origin::remote("mirror-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path("~/.grok/sessions/");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = GrokConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, legacy);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "Legacy history");
}

#[test]
fn optional_shm_directory_events_still_select_only_the_owning_session() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, event) = source_replaced_by_directory(temp.path(), "session.sqlite-shm");
    let sources = GrokConnector::new()
        .discover_source_files(&context(vec![event], Some(i64::MAX)))
        .unwrap();
    assert!(!sources.is_empty());
    assert!(
        sources
            .iter()
            .all(|source| source.source_path.parent() == Some(selected.as_path()))
    );
    assert!(sources.iter().all(|source| {
        source
            .source_path
            .file_name()
            .is_none_or(|name| name != "session.sqlite-shm")
            || !source.required_for_reconstruction
    }));
}

#[test]
fn missing_native_roots_and_unrelated_files_remain_empty_selections() {
    let temp = tempfile::tempdir().unwrap();
    fixture::create(temp.path(), fixture::SESSION, "Unselected history");
    let unrelated = temp.path().join("unrelated.bin");
    let foreign_uuid = temp.path().join(fixture::OTHER);
    let foreign_metadata = temp.path().join("meta.json");
    for path in [&unrelated, &foreign_uuid, &foreign_metadata] {
        fs::write(path, b"unrelated data").unwrap();
    }
    for path in [
        temp.path().join("missing/agent-host"),
        temp.path().join("missing/agent-host/sessions"),
        temp.path()
            .join("missing/agent-host/sessions")
            .join(fixture::SESSION),
        unrelated,
        foreign_uuid,
        foreign_metadata,
    ] {
        let ctx = context(vec![path.clone()], None);
        let connector = GrokConnector::new();
        assert!(
            connector.scan(&ctx).unwrap().is_empty(),
            "{}",
            path.display()
        );
        assert!(
            connector.discover_source_files(&ctx).unwrap().is_empty(),
            "{}",
            path.display()
        );
    }
}

#[test]
fn provider_homes_named_like_sources_remain_readable_outside_session_directories() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["session.sqlite", "meta.json"] {
        let home = temp.path().join(name);
        fixture::create(&home, fixture::SESSION, "Native provider home");
        let conversations = GrokConnector::new()
            .scan(&context(vec![home], None))
            .unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].external_id.as_deref(),
            Some(fixture::SESSION)
        );
    }
}
