//! Cursor histories follow database commits, including live WAL-only edits.
#![cfg(feature = "cursor")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, CursorConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::json;

include!("support/cursor_workspace_fixture.rs");

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_CURSOR_SQLITE_EXCLUSION_DB";

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn put(writer: &Connection, key: &str, value: serde_json::Value) {
    writer
        .execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            params![key, value.to_string()],
        )
        .unwrap();
}

fn database(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
        .unwrap();
    for id in ["a-active", "b-archived"] {
        put(
            &writer,
            &format!("composerData:{id}"),
            json!({
                "name": format!("{id} title"),
                "createdAt": 1_600_000_000_000_i64,
                "lastUpdatedAt": 1_600_000_001_000_i64,
                "fullConversationHeadersOnly": [{"bubbleId":"question"},{"bubbleId":"answer"}]
            }),
        );
        for (bubble, kind, text) in [
            ("question", 1, "original question"),
            ("answer", 2, "original answer"),
        ] {
            put(
                &writer,
                &format!("bubbleId:{id}:{bubble}"),
                json!({
                    "type":kind, "text":text, "workspaceProjectDir":"/remote/work",
                    "createdAt":1_600_000_000_000_i64
                }),
            );
        }
    }
    assert!(sidecar(path, "-wal").is_file());
    writer
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

fn age(database: &Path) {
    modified(database, OLD);
    modified(&sidecar(database, "-wal"), OLD);
}

#[test]
fn database_or_wal_changes_replay_complete_old_histories() {
    for changed in ["database", "wal"] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("globalStorage/state.vscdb");
        let writer = database(&db);
        let wal = sidecar(&db, "-wal");
        let connector = CursorConnector::new();
        let ctx = context(temp.path(), Some(SINCE));
        age(&db);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());

        writer
            .execute_compat(
                "UPDATE cursorDiskKV SET value=?1 WHERE key='bubbleId:b-archived:answer'",
                params![json!({"type":2,"text":"corrected historical answer"}).to_string()],
            )
            .unwrap();
        writer
            .execute_compat(
                "UPDATE cursorDiskKV SET value=?1 WHERE key='composerData:b-archived'",
                params![json!({
                    "name":"corrected archived title", "lastUpdatedAt":1_600_000_001_000_i64,
                    "fullConversationHeadersOnly":[{"bubbleId":"question"},{"bubbleId":"answer"}]
                }).to_string()],
            )
            .unwrap();
        age(&db);
        modified(if changed == "wal" { &wal } else { &db }, NEW);
        let before = (fs::read(&db).unwrap(), fs::read(&wal).unwrap());
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(sources.iter().any(|source| {
            source.source_path == db
                && source.role == DiscoveredSourceRole::SqliteDatabase
                && source.required_for_reconstruction
        }));
        assert!(sources.iter().any(|source| {
            source.source_path == wal
                && source.role == DiscoveredSourceRole::MetadataSidecar
                && source.required_for_reconstruction
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2, "{changed}");
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.messages.len() == 2)
        );
        assert_eq!(
            conversations[1].title.as_deref(),
            Some("corrected archived title")
        );
        assert_eq!(conversations[1].messages[0].content, "original question");
        assert_eq!(
            conversations[1].messages[1].content,
            "corrected historical answer"
        );
        assert_eq!((fs::read(&db).unwrap(), fs::read(&wal).unwrap()), before);
    }
}

#[test]
fn shm_is_discoverable_but_never_a_commit_clock() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    let _writer = database(&db);
    let shm = sidecar(&db, "-shm");
    if !shm.exists() {
        fs::write(&shm, []).unwrap();
    }
    age(&db);
    modified(&shm, NEW);
    let connector = CursorConnector::new();
    let ctx = context(&db, Some(SINCE));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
    let sources = connector
        .discover_source_files(&context(&db, None))
        .unwrap();
    assert!(
        sources
            .iter()
            .any(|source| { source.source_path == shm && !source.required_for_reconstruction })
    );
}

#[test]
fn exact_database_and_wal_events_keep_scope_and_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("selected/globalStorage/state.vscdb");
    let _writer = database(&db);
    let other = temp.path().join("other/globalStorage/state.vscdb");
    let _other_writer = database(&other);
    let origin = Origin::remote("selected-host");
    let connector = CursorConnector::new();
    for event in [&db, &sidecar(&db, "-wal")] {
        let root = ScanRoot::remote(event.to_path_buf(), origin.clone(), None)
            .with_rewrite("/remote", "/local");
        let ctx = ScanContext::with_roots(other.clone(), vec![root], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(sources.iter().all(|source| {
            source.scan_root == *event
                && source.origin == origin
                && source.source_path.parent() == db.parent()
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().all(|conversation| {
            conversation.source_path.starts_with(&db)
                && conversation.metadata["origin"] == json!(origin)
                && conversation.workspace.as_deref() == Some(Path::new("/local/work"))
        }));
    }
}

#[test]
fn physical_file_events_override_stale_mirror_directory_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("globalStorage/state.vscdb");
    let _writer = database(&db);
    let origin = Origin::remote("file-event");
    let connector = CursorConnector::new();
    for event in [&db, &sidecar(&db, "-wal")] {
        let root = ScanRoot::remote(event.to_path_buf(), origin.clone(), None)
            .with_mirrored_source_path("~/.config/Cursor/User/globalStorage");
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(sources.iter().any(|source| source.source_path == db));
        assert!(
            sources
                .iter()
                .all(|source| { source.scan_root == *event && source.origin == origin })
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.source_path.starts_with(&db))
        );
    }
}

#[test]
fn removed_physical_wal_events_keep_stale_mirror_metadata_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    fs::write(&db, cursor_fixture()).unwrap();
    modified(&db, OLD);
    let wal = sidecar(&db, "-wal");
    let root = ScanRoot::remote(wal.clone(), Origin::remote("removed-event"), None)
        .with_mirrored_source_path("~/.config/Cursor/User/globalStorage");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], Some(SINCE));
    let connector = CursorConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, db);
    assert_eq!(sources[0].scan_root, wal);
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
}

#[test]
fn copied_removed_wal_markers_refresh_only_their_adjacent_database() {
    for source in [
        "~/.config/Cursor/User/globalStorage/state.vscdb-wal",
        "~/Library/Application Support/Cursor/User/workspaceStorage/selected/state.vscdb-wal",
        r"C:\Users\alice\AppData\Roaming\Cursor\User\globalStorage\state.vscdb-wal",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("opaque_transport_hash");
        fs::create_dir_all(&wrapper).unwrap();
        let db = wrapper.join("state.vscdb");
        fs::write(&db, cursor_fixture()).unwrap();
        modified(&db, OLD);
        let decoy = wrapper.join("globalStorage/state.vscdb");
        fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        fs::write(&decoy, b"must not widen to this unrelated store").unwrap();
        let removed = ScanRoot::remote(wrapper.clone(), Origin::remote("copied-event"), None)
            .with_mirrored_source_path(source);
        let exact = ScanRoot::local(db.clone());
        let remapped = ScanRoot::remote(db.clone(), Origin::remote("copied-event"), None)
            .with_mirrored_source_path(source);
        let connector = CursorConnector::new();
        assert!(
            connector
                .scan(&context(&db, Some(SINCE)))
                .unwrap()
                .is_empty()
        );
        for roots in [
            vec![removed.clone()],
            vec![remapped],
            vec![removed.clone(), exact.clone()],
            vec![exact.clone(), removed.clone()],
        ] {
            let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources.len(), 1, "{source}");
            assert_eq!(sources[0].source_path, db);
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1, "{source}");
            assert!(conversations[0].source_path.starts_with(&db));
        }
        fs::remove_file(&db).unwrap();
        let missing = ScanContext::with_roots(PathBuf::new(), vec![removed], None);
        assert!(
            connector
                .discover_source_files(&missing)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&missing).unwrap().is_empty());
    }
}

#[test]
fn removed_wal_event_replays_its_database_without_widening_scope() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    fs::write(&db, cursor_fixture()).unwrap();
    let wal = sidecar(&db, "-wal");
    assert!(!wal.exists());
    modified(&db, OLD);
    let connector = CursorConnector::new();
    assert!(
        connector
            .scan(&context(&db, Some(SINCE)))
            .unwrap()
            .is_empty()
    );
    let selected = context(&wal, Some(SINCE));
    assert_eq!(connector.scan(&selected).unwrap().len(), 1);
    let sources = connector.discover_source_files(&selected).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert!(sources.iter().all(|source| source.scan_root == wal));
}

#[test]
fn overlapping_roots_retain_exact_root_metadata_in_both_orders() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("globalStorage/state.vscdb");
    let _writer = database(&db);
    let broad = ScanRoot::local(temp.path().to_path_buf()).with_rewrite("/remote", "/wrong");
    let exact = ScanRoot::remote(db.clone(), Origin::remote("exact"), None)
        .with_rewrite("/remote", "/correct");
    let connector = CursorConnector::new();
    for roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(
            sources
                .iter()
                .all(|source| source.scan_root == db && source.origin == exact.origin)
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.workspace.as_deref()
                    == Some(Path::new("/correct/work")))
        );
    }
}

#[test]
fn matching_composer_ids_are_deduplicated_within_each_origin() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first/state.vscdb");
    let second = temp.path().join("second/state.vscdb");
    let _first_writer = database(&first);
    let _second_writer = database(&second);
    let connector = CursorConnector::new();
    for (other_origin, expected) in [("first-host", 2), ("second-host", 4)] {
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::remote(first.clone(), Origin::remote("first-host"), None),
                ScanRoot::remote(second.clone(), Origin::remote(other_origin), None),
            ],
            None,
        );
        assert_eq!(
            connector.scan(&ctx).unwrap().len(),
            expected,
            "{other_origin}"
        );
    }
}

#[cfg(unix)]
#[test]
fn directory_aliases_do_not_scan_a_physical_database_twice() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let actual = temp.path().join("actual");
    let db = actual.join("globalStorage/state.vscdb");
    let _writer = database(&db);
    let alias = temp.path().join("alias");
    symlink(&actual, &alias).unwrap();
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(actual), ScanRoot::local(alias)],
        None,
    );
    let connector = CursorConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn exact_copied_database_files_keep_their_transport_scope() {
    for source in [
        "~/.config/Cursor/User/globalStorage/state.vscdb",
        "~/Library/Application Support/Cursor/User/workspaceStorage/selected/state.vscdb",
        r"C:\Users\alice\AppData\Roaming\Cursor\User\globalStorage\state.vscdb",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("opaque_transport_hash");
        fs::create_dir_all(&wrapper).unwrap();
        let selected = wrapper.join("state.vscdb");
        fs::write(&selected, cursor_fixture()).unwrap();
        let decoy = wrapper.join("globalStorage/state.vscdb");
        fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        fs::write(&decoy, b"unrelated invalid database").unwrap();
        let agent_decoy =
            wrapper.join(".cursor/projects/decoy/agent-transcripts/decoy/decoy.jsonl");
        fs::create_dir_all(agent_decoy.parent().unwrap()).unwrap();
        fs::write(
            &agent_decoy,
            r#"{"role":"user","message":{"content":"out of scope agent history"}}"#,
        )
        .unwrap();
        let origin = Origin::remote("copied-host");
        let root = ScanRoot::remote(wrapper.clone(), origin.clone(), None)
            .with_mirrored_source_path(source);
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let connector = CursorConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1, "{source}");
        assert_eq!(discovered[0].source_path, selected);
        assert_eq!(discovered[0].scan_root, wrapper);
        assert_eq!(discovered[0].origin, origin);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{source}");
        assert!(conversations[0].source_path.starts_with(&selected));
    }
}

#[test]
fn whole_home_mirrors_scope_sqlite_and_agent_transcripts_to_the_copied_home() {
    for (source, leaf, store) in [
        ("/home/alice", "alice", ".config/Cursor/User"),
        (
            "/Users/alice/",
            "alice",
            "Library/Application Support/Cursor/User",
        ),
        (r"C:\Users\alice", "alice", "AppData/Roaming/Cursor/User"),
    ] {
        for retained in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let wrapper = temp.path().join("opaque_home_hash");
            let home = if retained {
                wrapper.join(leaf)
            } else {
                wrapper.clone()
            };
            let db = home.join(store).join("globalStorage/state.vscdb");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            fs::write(&db, cursor_fixture()).unwrap();
            let transcript =
                home.join(".cursor/projects/project/agent-transcripts/selected/selected.jsonl");
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(
                &transcript,
                r#"{"role":"user","message":{"content":"copied agent history"}}"#,
            )
            .unwrap();
            if retained {
                let outside =
                    wrapper.join(".cursor/projects/decoy/agent-transcripts/outside/outside.jsonl");
                fs::create_dir_all(outside.parent().unwrap()).unwrap();
                fs::write(
                    &outside,
                    r#"{"role":"user","message":{"content":"outside copied home"}}"#,
                )
                .unwrap();
            }
            let root = ScanRoot::remote(wrapper, Origin::remote("home"), None)
                .with_mirrored_source_path(source);
            let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
            let connector = CursorConnector::new();
            let sources = connector.discover_source_files(&ctx).unwrap();
            // Copying without a trailing slash always keeps the home's name.
            // Its contents directly in the wrapper are then another copy's.
            let expected = if retained || source.ends_with('/') {
                2
            } else {
                0
            };
            assert_eq!(sources.len(), expected, "{source}, retained={retained}");
            assert!(
                sources
                    .iter()
                    .all(|source| source.source_path.starts_with(&home))
            );
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(
                conversations.len(),
                expected,
                "{source}, retained={retained}"
            );
            assert!(
                conversations
                    .iter()
                    .all(|conversation| conversation.source_path.starts_with(&home))
            );
        }
    }
}

#[test]
fn missing_database_events_never_fall_back_to_agent_transcript_overrides() {
    let temp = tempfile::tempdir().unwrap();
    let projects = temp.path().join("projects");
    let transcript = projects.join("project/agent-transcripts/unrelated/unrelated.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(
        &transcript,
        r#"{"role":"user","message":{"content":"unrelated history"}}"#,
    )
    .unwrap();
    let missing = temp.path().join("missing/state.vscdb");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "cursor_missing_scope_child"])
        .env("FAD_CURSOR_SQLITE_MISSING_DB", &missing)
        .env("CASS_CURSOR_PROJECTS_ROOT", projects)
        .env("CASS_EXCLUDE_PATHS", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn cursor_missing_scope_child() {
    let Some(database) = std::env::var_os("FAD_CURSOR_SQLITE_MISSING_DB").map(PathBuf::from) else {
        return;
    };
    let connector = CursorConnector::new();
    for event in [&database, &sidecar(&database, "-wal")] {
        for ctx in [
            context(event, None),
            ScanContext::local_default(event.to_path_buf(), None),
        ] {
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
    }
}

#[test]
fn cancellation_stops_before_loading_a_later_invalid_payload() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    let writer = database(&db);
    writer
        .execute("UPDATE cursorDiskKV SET value=X'FF' WHERE key='composerData:b-archived'")
        .unwrap();
    let connector = CursorConnector::new();
    let ctx = context(&db, None);
    let mut calls = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            assert_eq!(conversation.external_id.as_deref(), Some("a-active"));
            calls += 1;
            anyhow::bail!("consumer stopped before invalid payload")
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.to_string(), "consumer stopped before invalid payload");
    calls = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            calls += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert!(format!("{error:#}").contains("b-archived"));
}

#[test]
fn snapshot_reads_keep_later_bubbles_consistent_during_callback_writes() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    let writer = database(&db);
    let connector = CursorConnector::new();
    let ctx = context(&db, None);
    let mut conversations = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            if conversations.is_empty() {
                writer.execute_compat(
                    "UPDATE cursorDiskKV SET value=?1 WHERE key='bubbleId:b-archived:answer'",
                    params![json!({"type":2,"text":"next snapshot answer"}).to_string()],
                )?;
            }
            conversations.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[1].messages[1].content, "original answer");
    assert_eq!(
        connector.scan(&ctx).unwrap()[1].messages[1].content,
        "next snapshot answer"
    );
}

#[test]
fn corrupted_bubble_queries_report_errors_instead_of_partial_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    let writer = database(&db);
    writer
        .execute("UPDATE cursorDiskKV SET value=X'FF' WHERE key='bubbleId:b-archived:answer'")
        .unwrap();
    let mut delivered = Vec::new();
    let error = CursorConnector::new()
        .scan_with_callback(&context(&db, None), &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].external_id.as_deref(), Some("a-active"));
    assert!(format!("{error:#}").contains("Cursor bubbles for b-archived"));
}

#[test]
fn broken_stores_report_failure_after_healthy_siblings_stream() {
    let temp = tempfile::tempdir().unwrap();
    let healthy = temp.path().join("healthy/state.vscdb");
    let _writer = database(&healthy);
    let mut roots = Vec::new();
    for name in ["broken-a", "broken-b"] {
        let db = temp.path().join(name).join("state.vscdb");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, [0x5a_u8; 4096]).unwrap();
        roots.push(ScanRoot::local(db));
    }
    roots.push(ScanRoot::local(healthy.clone()));
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let connector = CursorConnector::new();
    assert_eq!(
        connector
            .discover_source_files(&ctx)
            .unwrap()
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        3
    );
    let mut delivered = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            assert!(conversation.source_path.starts_with(&healthy));
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 2);
    assert!(error.to_string().contains("2 selected SQLite store"));
    assert!(format!("{error:#}").contains("broken-a"));
    let error = connector
        .scan_with_callback(&ctx, &mut |_| anyhow::bail!("host cancellation"))
        .unwrap_err();
    assert_eq!(error.to_string(), "host cancellation");
    assert!(connector.scan(&ctx).is_err());
}

#[test]
fn legacy_only_and_foreign_databases_remain_readable() {
    let temp = tempfile::tempdir().unwrap();
    let connector = CursorConnector::new();
    for legacy in [false, true] {
        let db = temp
            .path()
            .join(if legacy { "legacy" } else { "foreign" })
            .join("state.vscdb");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let writer = Connection::open(db.to_str().unwrap()).unwrap();
        if legacy {
            writer
                .execute("CREATE TABLE ItemTable (key TEXT PRIMARY KEY,value TEXT)")
                .unwrap();
            writer.execute_compat(
                "INSERT INTO ItemTable VALUES ('workbench.panel.aichat.view.aichat.chatdata',?1)",
                params![json!({"tabs":[{"bubbles":[{"type":1,"text":"legacy question"},{"type":2,"text":"legacy answer"}]}]}).to_string()],
            ).unwrap();
        } else {
            writer
                .execute("CREATE TABLE foreign_data (value TEXT)")
                .unwrap();
        }
        let conversations = connector.scan(&context(&db, None)).unwrap();
        assert_eq!(conversations.len(), usize::from(legacy));
        if legacy {
            assert_eq!(conversations[0].messages.len(), 2);
        }
    }
}

#[test]
fn exclusions_cover_current_and_future_sidecars_before_any_read() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    fs::write(&db, b"must never be opened").unwrap();
    for existing in [false, true] {
        if existing {
            fs::write(sidecar(&db, "-wal"), b"must never be read").unwrap();
            fs::write(sidecar(&db, "-shm"), b"must never be read").unwrap();
        }
        for excluded in [db.clone(), sidecar(&db, "-wal"), sidecar(&db, "-shm")] {
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "cursor_exclusion_child"])
                .env(EXCLUSION_CHILD, &db)
                .env("CASS_EXCLUDE_PATHS", excluded)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn cursor_exclusion_child() {
    let Some(db) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = CursorConnector::new();
    let ctx = context(&db, None)
        .with_progress_tick(Arc::new(|| panic!("excluded source must not be opened")));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn boundary_api_uses_streaming_without_certifying_a_database_only_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("state.vscdb");
    let _writer = database(&db);
    let connector = CursorConnector::new();
    assert!(connector.supports_streaming_scan());
    assert!(!connector.supports_source_boundaries());
    let mut hooks = SourceScanHooks {
        should_scan_source: Some(&mut |_| panic!("no incomplete source fingerprints")),
        on_source_complete: Some(&mut |_| panic!("no incomplete completion receipts")),
    };
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(&context(&db, None), &mut hooks, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(delivered, 2);
}
