//! Live Crush histories follow database commits, including edits to old turns.
#![cfg(feature = "crush")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, CrushConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn database(base: &Path) -> (PathBuf, Connection) {
    let path = base.join("crush.db");
    fs::create_dir_all(base).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, title TEXT, prompt_tokens INTEGER,
                completion_tokens INTEGER, cost REAL
            );
            CREATE TABLE messages (
                session_id TEXT, role TEXT, parts TEXT, created_at INTEGER,
                model TEXT, provider TEXT
            );",
        )
        .unwrap();
    for session in ["active", "archived"] {
        writer
            .execute_compat(
                "INSERT INTO sessions VALUES (?1, ?2, 10, 5, 0.01)",
                params![session, format!("{session} title")],
            )
            .unwrap();
        for (role, text, timestamp) in [
            ("user", "original question", 1_700_000_000_000_i64),
            ("assistant", "original answer", 1_700_000_001_000_i64),
        ] {
            writer
                .execute_compat(
                    "INSERT INTO messages VALUES (?1, ?2, ?3, ?4, 'crush-model', 'anthropic')",
                    params![
                        session,
                        role,
                        serde_json::json!([{"type":"text", "text":text}]).to_string(),
                        timestamp
                    ],
                )
                .unwrap();
        }
    }
    assert!(sidecar(&path, "-wal").is_file());
    (path, writer)
}

fn age_database(database: &Path) {
    modified(database, OLD);
    modified(&sidecar(database, "-wal"), OLD);
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

#[test]
fn wal_only_edits_refresh_complete_histories_without_new_message_timestamps() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    age_database(&database);
    let ctx = context(&database, Some(SINCE));
    let connector = CrushConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    writer
        .execute(
            "UPDATE sessions SET title='corrected title', prompt_tokens=20 WHERE id='archived'",
        )
        .unwrap();
    writer
        .execute_compat(
            "UPDATE messages SET parts=?1 WHERE session_id='archived' AND role='assistant'",
            params![r#"[{"type":"text","text":"corrected old answer"}]"#],
        )
        .unwrap();
    modified(&database, OLD);
    let wal = sidecar(&database, "-wal");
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
    let archived = conversations
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some("archived"))
        .unwrap();
    assert_eq!(archived.title.as_deref(), Some("corrected title"));
    assert_eq!(archived.metadata["prompt_tokens"], 20);
    assert_eq!(archived.messages.len(), 2);
    assert_eq!(archived.messages[0].content, "original question");
    assert_eq!(archived.messages[1].content, "corrected old answer");
    assert!(
        archived
            .messages
            .iter()
            .all(|message| message.created_at < Some(SINCE))
    );

    assert!(!connector.supports_source_boundaries());
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("a DB-only receipt cannot certify a later WAL")
                }),
                on_source_complete: Some(&mut |_| panic!("no incomplete receipt may be emitted")),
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
        UNIX_EPOCH + Duration::from_millis(OLD)
    );
    assert_eq!(
        fs::metadata(&wal).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_millis(NEW)
    );
}

#[test]
fn exact_database_and_wal_events_ignore_an_unrelated_context_database() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(&temp.path().join("selected"));
    let (unrelated, _other_writer) = database(&temp.path().join("unrelated"));
    let connector = CrushConnector::new();
    for path in [selected.clone(), sidecar(&selected, "-wal")] {
        let root = ScanRoot::remote(path, Origin::remote("selected-host"), None);
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| source.origin == root.origin));
        assert!(sources.iter().all(|source| source.scan_root == root.path));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.source_path == selected)
        );
    }
}

#[test]
fn overlapping_roots_select_the_narrowest_source_owner_once() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    let narrow = ScanRoot::remote(database.clone(), Origin::remote("narrow"), None);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(temp.path().to_path_buf()), narrow.clone()],
        None,
    );
    let connector = CrushConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert!(sources.iter().all(|source| source.origin == narrow.origin));
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn database_and_sidecar_exclusions_reject_the_entire_source() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    for excluded in [
        database.clone(),
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("crush_exclusion_child")
            .env("FAD_CRUSH_SQLITE_EXCLUSION_DB", &database)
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

#[test]
fn crush_exclusion_child() {
    let Some(database) = std::env::var_os("FAD_CRUSH_SQLITE_EXCLUSION_DB").map(PathBuf::from)
    else {
        return;
    };
    let connector = CrushConnector::new();
    let ctx = context(&database, None);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn corrupt_stores_report_errors_after_healthy_histories_and_callbacks_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let (healthy, _writer) = database(temp.path());
    let mut roots = Vec::new();
    let mut broken = Vec::new();
    for name in ["a-corrupt.db", "b-corrupt.db"] {
        let path = temp.path().join(name);
        fs::write(&path, [0x5a_u8; 4096]).unwrap();
        roots.push(ScanRoot::local(path.clone()));
        broken.push(path);
    }
    roots.push(ScanRoot::local(healthy.clone()));
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let connector = CrushConnector::new();
    let mut emitted = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            emitted.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted.len(), 2);
    assert!(
        emitted
            .iter()
            .all(|conversation| conversation.source_path == healthy)
    );
    assert!(
        error.to_string().contains("2 selected SQLite store"),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains(&broken[0].display().to_string()),
        "{error:#}"
    );
    assert!(error.chain().count() > 1);
    assert!(connector.scan(&ctx).is_err());
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("host cancelled")
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "host cancelled");
    assert_eq!(callbacks, 1);
}

#[test]
fn unsupported_schemas_are_skips_and_missing_selected_files_stay_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let (unrelated, _writer) = database(&temp.path().join("unrelated"));
    let connector = CrushConnector::new();
    for (name, schema) in [
        ("foreign.db", "CREATE TABLE unrelated (id TEXT)"),
        (
            "older.db",
            "CREATE TABLE sessions (id TEXT); CREATE TABLE messages (session_id TEXT)",
        ),
        (
            "views.db",
            "CREATE VIEW sessions AS SELECT 1 AS id; CREATE VIEW messages AS SELECT 1 AS session_id",
        ),
    ] {
        let path = temp.path().join(name);
        let writer = Connection::open(path.to_str().unwrap()).unwrap();
        writer.execute_batch(schema).unwrap();
        drop(writer);
        assert!(
            connector.scan(&context(&path, None)).unwrap().is_empty(),
            "{name}"
        );
    }
    let missing = temp.path().join("missing/crush.db");
    for selected in [missing.clone(), sidecar(&missing, "-wal")] {
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![ScanRoot::local(selected)], None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
}

#[test]
fn a_selected_store_removed_before_open_is_reported_without_recreating_it() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("crush.db");
    fs::write(&selected, b"selected before the progress callback").unwrap();
    let removed = selected.clone();
    let ticked = Arc::new(AtomicBool::new(false));
    let ticked_by_scan = Arc::clone(&ticked);
    let ctx = context(&selected, None).with_progress_tick(Arc::new(move || {
        if !ticked_by_scan.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let error = CrushConnector::new().scan(&ctx).unwrap_err();
    assert!(ticked.load(Ordering::SeqCst));
    assert!(format!("{error:#}").contains(&selected.display().to_string()));
    assert!(error.to_string().contains("1 selected SQLite store"));
    assert!(!selected.exists());
}
