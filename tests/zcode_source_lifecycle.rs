//! Live ZCode histories use complete database commits as their freshness clock.
#![cfg(feature = "zcode")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot, SourceScanHooks, ZCodeConnector,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::json;

#[path = "support/settled_sqlite.rs"]
mod settled_sqlite;

const OLD: i64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: i64 = 1_700_000_010_000;

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn modified(path: &Path, millis: i64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap()))
        .unwrap();
}

fn database(base: &Path) -> (PathBuf, Connection) {
    fs::create_dir_all(base).unwrap();
    let path = base.join("db.sqlite");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer
        .execute_batch(include_str!("../fixtures/zcode/schema.sql"))
        .unwrap();
    for id in ["first", "second"] {
        writer
            .execute_compat(
                "INSERT INTO session (id, project_id, slug, directory, title, version,
                    time_created, time_updated) VALUES (?, 'project', ?, '/project/work', ?,
                    '0.17.1', ?, ?)",
                params![id, id, format!("{id} title"), OLD, OLD],
            )
            .unwrap();
        for (role, label) in [("user", "question"), ("assistant", "answer")] {
            let message = format!("{id}-{role}");
            writer
                .execute_compat(
                    "INSERT INTO message VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        message.clone(),
                        id,
                        OLD,
                        OLD,
                        json!({"role":role}).to_string(),
                        i64::from(role == "assistant")
                    ],
                )
                .unwrap();
            writer
                .execute_compat(
                    "INSERT INTO part VALUES (?, ?, ?, ?, ?, ?, 0)",
                    params![
                        format!("{id}-{label}"),
                        message,
                        id,
                        OLD,
                        OLD,
                        json!({"type":"text", "text":format!("original {label}")}).to_string()
                    ],
                )
                .unwrap();
        }
        writer
            .execute_compat(
                "INSERT INTO turn_usage (session_id, turn_id, user_message_id, status,
                    started_at, completed_at, input_tokens, output_tokens, computed_total_tokens)
                    VALUES (?, 'turn', ?, 'completed', ?, ?, 10, 5, 15)",
                params![id, format!("{id}-user"), OLD, OLD],
            )
            .unwrap();
    }
    (path, writer)
}

fn enable_wal(writer: &Connection) {
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL", params![], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute("INSERT INTO local_setting VALUES ('wal-fixture', 'private runtime sentinel')")
        .unwrap();
}

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since,
    )
}

#[test]
fn wal_only_corrections_replay_complete_histories_without_new_provider_timestamps() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    enable_wal(&writer);
    let wal = sidecar(&database, "-wal");
    assert!(wal.is_file());
    modified(&database, OLD);
    modified(&wal, OLD);
    let connector = ZCodeConnector::new();
    let ctx = context(&database, Some(SINCE));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    writer
        .execute("UPDATE session SET title='corrected title' WHERE id='second'")
        .unwrap();
    writer
        .execute_compat(
            "UPDATE part SET data=? WHERE id='second-answer'",
            params![json!({"type":"text", "text":"corrected old answer"}).to_string()],
        )
        .unwrap();
    writer
        .execute("UPDATE turn_usage SET input_tokens=20 WHERE session_id='second'")
        .unwrap();
    modified(&database, OLD);
    modified(&wal, NEW);
    let before = (fs::read(&database).unwrap(), fs::read(&wal).unwrap());

    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| {
        source.source_path == database && source.role == DiscoveredSourceRole::SqliteDatabase
    }));
    assert!(sources.iter().any(|source| {
        source.source_path == wal
            && source.role == DiscoveredSourceRole::MetadataSidecar
            && source.required_for_reconstruction
    }));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    let corrected = conversations
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some("second"))
        .unwrap();
    assert_eq!(corrected.title.as_deref(), Some("corrected title"));
    assert_eq!(corrected.messages.len(), 2);
    assert_eq!(corrected.messages[0].content, "original question");
    assert_eq!(corrected.messages[1].content, "corrected old answer");
    assert_eq!(corrected.metadata["turn_usage"][0]["input_tokens"], 20);
    assert_eq!(corrected.started_at, Some(OLD));
    assert_eq!(corrected.ended_at, Some(OLD));
    assert!(
        conversations
            .iter()
            .flat_map(|conversation| &conversation.messages)
            .all(|message| message.created_at < Some(SINCE))
    );

    assert!(!connector.supports_source_boundaries());
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("a database-only receipt cannot certify a later WAL")
                }),
                on_source_complete: Some(&mut |_| panic!("no incomplete receipt")),
            },
            &mut |_| {
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 2);
    assert_eq!(fs::read(&database).unwrap(), before.0);
    assert_eq!(fs::read(&wal).unwrap(), before.1);
    assert_eq!(
        fs::metadata(&database).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_millis(u64::try_from(OLD).unwrap())
    );
    assert_eq!(
        fs::metadata(&wal).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_millis(u64::try_from(NEW).unwrap())
    );
}

#[test]
fn database_only_changes_replay_old_histories_and_shm_is_not_a_commit_clock() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    settled_sqlite::settle(writer, &database);
    modified(&database, OLD);
    let shm = sidecar(&database, "-shm");
    fs::write(&shm, []).unwrap();
    modified(&shm, NEW);
    let connector = ZCodeConnector::new();
    let ctx = context(&database, Some(SINCE));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    fs::remove_file(&shm).unwrap();
    modified(&database, NEW);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.ended_at == Some(OLD))
    );
}

#[test]
fn exact_database_and_sidecar_events_keep_scope_origin_and_workspace_mappings() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, writer) = database(&temp.path().join("selected"));
    enable_wal(&writer);
    let (unrelated, _other_writer) = database(&temp.path().join("unrelated"));
    let connector = ZCodeConnector::new();

    for path in [
        selected.clone(),
        sidecar(&selected, "-wal"),
        sidecar(&selected, "-shm"),
        sidecar(&selected, "-journal"),
    ] {
        let root = ScanRoot::remote(path, Origin::remote("selected-host"), None)
            .with_rewrite("/project", "/mapped");
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| source.origin == root.origin));
        assert!(sources.iter().all(|source| source.scan_root == root.path));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        for conversation in conversations {
            assert!(conversation.source_path.starts_with(&selected));
            assert_eq!(
                conversation.workspace.as_deref(),
                Some(Path::new("/mapped/work"))
            );
            assert_eq!(
                conversation.metadata["cass"]["workspace_original"],
                "/project/work"
            );
            assert_eq!(
                conversation.metadata["origin"]["source_id"],
                "selected-host"
            );
        }
    }
}

#[test]
fn removed_wal_events_refresh_only_the_owning_store_in_both_context_forms() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, writer) = database(&temp.path().join("selected"));
    let (unrelated, _other_writer) = database(&temp.path().join("unrelated"));
    settled_sqlite::settle(writer, &selected);
    modified(&selected, OLD);
    let wal = sidecar(&selected, "-wal");
    assert!(!wal.exists());
    let connector = ZCodeConnector::new();
    assert!(
        connector
            .scan(&context(&selected, Some(SINCE)))
            .unwrap()
            .is_empty()
    );

    for ctx in [
        ScanContext::with_roots(unrelated, vec![ScanRoot::local(wal.clone())], Some(SINCE)),
        ScanContext::local_default(wal, Some(SINCE)),
    ] {
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, selected);
        assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
    }
}

#[test]
fn sidecar_exclusions_reject_the_entire_database_before_schema_admission() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    drop(writer);
    // A corrupt candidate would report a retry without its exclusion. This
    // also verifies exclusions precede schema/header reads, including absent
    // sidecars a future SQLite connection could create.
    fs::write(&database, [0x5a_u8; 4096]).unwrap();
    assert!(
        ZCodeConnector::new()
            .scan(&context(&database, None))
            .is_err()
    );
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "zcode_lifecycle_exclusion_child"])
            .env("FAD_ZCODE_LIFECYCLE_DATABASE", &database)
            .env("CASS_EXCLUDE_PATHS", sidecar(&database, suffix))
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

#[test]
fn zcode_lifecycle_exclusion_child() {
    let Some(database) = std::env::var_os("FAD_ZCODE_LIFECYCLE_DATABASE").map(PathBuf::from) else {
        return;
    };
    let ctx = context(&database, None);
    let connector = ZCodeConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn source_failures_follow_healthy_delivery_and_consumer_errors_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let (healthy, _writer) = database(&temp.path().join("healthy"));
    let first = temp.path().join("first-corrupt.sqlite");
    let second = temp.path().join("second-corrupt.sqlite");
    for path in [&first, &second] {
        fs::write(path, [0x5a_u8; 4096]).unwrap();
    }
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        [first.clone(), second, healthy.clone()]
            .into_iter()
            .map(ScanRoot::local)
            .collect(),
        None,
    );
    let connector = ZCodeConnector::new();
    let mut conversations = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.source_path.starts_with(&healthy))
    );
    assert!(error.to_string().contains("2 source(s)"), "{error:#}");
    assert!(format!("{error:#}").contains(&first.display().to_string()));
    assert!(error.chain().count() > 1);
    assert!(connector.scan(&ctx).is_err());
    assert!(connector.discover_source_files(&ctx).is_err());

    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("host cancelled")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(error.to_string(), "host cancelled");
}

#[test]
fn a_selected_store_that_disappears_is_reported_without_losing_healthy_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, writer) = database(&temp.path().join("selected"));
    let (healthy, _other_writer) = database(&temp.path().join("healthy"));
    drop(writer);
    let removed = selected.clone();
    let ticked = Arc::new(AtomicBool::new(false));
    let ticked_by_scan = Arc::clone(&ticked);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(selected.clone()), ScanRoot::local(healthy)],
        None,
    )
    .with_progress_tick(Arc::new(move || {
        if !ticked_by_scan.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let mut delivered = 0;
    let error = ZCodeConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 2);
    assert!(!selected.exists());
    assert!(error.to_string().contains("1 source(s)"), "{error:#}");
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn unsupported_schemas_remain_skips_and_missing_events_never_import_another_store() {
    let temp = tempfile::tempdir().unwrap();
    let (unrelated, _writer) = database(&temp.path().join("unrelated"));
    let connector = ZCodeConnector::new();
    for (filename, sql) in [
        ("foreign.sqlite", "CREATE TABLE unrelated (id TEXT)"),
        (
            "future.sqlite",
            "CREATE TABLE zcode_database_identity (id TEXT); CREATE TABLE session (future TEXT)",
        ),
    ] {
        let path = temp.path().join(filename);
        let writer = Connection::open(path.to_str().unwrap()).unwrap();
        writer.execute_batch(sql).unwrap();
        drop(writer);
        assert!(connector.scan(&context(&path, None)).unwrap().is_empty());
        assert!(
            connector
                .discover_source_files(&context(&path, None))
                .unwrap()
                .is_empty()
        );
    }

    let missing = temp.path().join("missing/db.sqlite");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = sidecar(&missing, suffix);
        let ctx =
            ScanContext::with_roots(unrelated.clone(), vec![ScanRoot::local(path.clone())], None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(
            connector
                .scan(&ScanContext::local_default(path, None))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn foreign_file_events_are_skips_and_renamed_sqlite_stores_remain_readable() {
    let temp = tempfile::tempdir().unwrap();
    let connector = ZCodeConnector::new();
    for (name, contents) in [
        (
            "events.json",
            "{\"message\":\"another connector's history\"}",
        ),
        ("short.log", "short"),
        ("empty.history", ""),
    ] {
        let path = temp.path().join(name);
        fs::write(&path, contents).unwrap();
        let ctx = context(&path, None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }

    let (original, writer) = database(&temp.path().join("selected"));
    drop(writer);
    let renamed = temp.path().join("renamed.history");
    fs::rename(original, &renamed).unwrap();
    let ctx = context(&renamed, None);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, renamed);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.source_path.starts_with(&renamed))
    );
}

#[test]
fn a_view_cannot_impersonate_a_supported_transcript_table() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    writer
        .execute_batch(
            "ALTER TABLE session RENAME TO original_session;
             CREATE VIEW session AS SELECT * FROM original_session;",
        )
        .unwrap();
    drop(writer);
    let connector = ZCodeConnector::new();
    assert!(!franken_agent_detection::connectors::zcode::is_zcode_database(&database));
    assert!(
        connector
            .scan(&context(&database, None))
            .unwrap()
            .is_empty()
    );
    assert!(
        connector
            .discover_source_files(&context(&database, None))
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn overlapping_directory_aliases_keep_the_exact_events_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("store");
    let (database, writer) = database(&directory);
    settled_sqlite::settle(writer, &database);
    modified(&database, OLD);
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&directory, &alias).unwrap();
    let broad = ScanRoot::remote(directory, Origin::remote("broad"), None)
        .with_rewrite("/project", "/broad");
    let exact = ScanRoot::remote(alias.join("db.sqlite-wal"), Origin::remote("exact"), None)
        .with_rewrite("/project", "/exact");
    let connector = ZCodeConnector::new();
    for roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].origin, exact.origin);
        assert_eq!(files[0].scan_root, exact.path);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        for conversation in conversations {
            assert_eq!(conversation.metadata["origin"]["source_id"], "exact");
            assert_eq!(
                conversation.workspace.as_deref(),
                Some(Path::new("/exact/work"))
            );
            assert_eq!(
                conversation.metadata["cass"]["workspace_original"],
                "/project/work"
            );
        }
    }
}
