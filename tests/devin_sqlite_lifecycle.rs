//! Devin histories follow SQLite commits, including WAL-only changes.
#![cfg(feature = "devin")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DevinConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::json;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_DEVIN_SQLITE_EXCLUSION_DB";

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
    database_at(base.join(".local/share/devin/cli/sessions.db"))
}

fn database_at(path: PathBuf) -> (PathBuf, Connection) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL;", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, title TEXT, working_directory TEXT, model TEXT,
                agent_mode TEXT, created_at INTEGER, last_activity_at INTEGER,
                main_chain_id INTEGER, hidden INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE message_nodes (
                node_id INTEGER PRIMARY KEY, session_id TEXT, parent_node_id INTEGER,
                chat_message TEXT, created_at INTEGER
            );",
        )
        .unwrap();
    for (session, first) in [("a-active", 1_i64), ("b-archived", 10_i64)] {
        writer
            .execute_compat(
                "INSERT INTO sessions VALUES (?1, ?2, '/remote/work', 'devin-model', 'normal',
                 1700000000, 1700000001, ?3, 0)",
                params![session, format!("{session} title"), first + 1],
            )
            .unwrap();
        for (node, parent, role, content) in [
            (first, None, "user", "original question"),
            (first + 1, Some(first), "assistant", "original answer"),
        ] {
            writer
                .execute_compat(
                    "INSERT INTO message_nodes VALUES (?1, ?2, ?3, ?4, 1700000001)",
                    params![
                        node,
                        session,
                        parent,
                        json!({"role": role, "content": content}).to_string()
                    ],
                )
                .unwrap();
        }
    }
    assert!(sidecar(&path, "-wal").is_file());
    (path, writer)
}

fn age_database(path: &Path) {
    modified(path, OLD);
    modified(&sidecar(path, "-wal"), OLD);
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

#[test]
fn wal_only_changes_refresh_full_histories_without_relying_on_session_timestamps() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let wal = sidecar(&database, "-wal");
    age_database(&database);
    let ctx = context(&database, Some(SINCE));
    let connector = DevinConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    // Neither session's activity timestamp changes. Commits still select the
    // complete active chain and corrections to historical messages/metadata.
    writer
        .execute_compat(
            "INSERT INTO message_nodes VALUES (3, 'a-active', 2, ?1, 1700000010)",
            params![json!({"role": "user", "content": "new question"}).to_string()],
        )
        .unwrap();
    writer
        .execute("UPDATE sessions SET main_chain_id=3 WHERE id='a-active'")
        .unwrap();
    writer
        .execute("UPDATE sessions SET title='revised archived title' WHERE id='b-archived'")
        .unwrap();
    writer
        .execute_compat(
            "UPDATE message_nodes SET chat_message=?1 WHERE node_id=11",
            params![json!({"role": "assistant", "content": "corrected old answer"}).to_string()],
        )
        .unwrap();
    modified(&database, OLD);
    modified(&wal, NEW);
    let before_database = fs::read(&database).unwrap();
    let before_wal = fs::read(&wal).unwrap();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| {
        source.source_path == database && source.role == DiscoveredSourceRole::SqliteDatabase
    }));
    assert!(
        sources
            .iter()
            .any(|source| { source.source_path == wal && source.required_for_reconstruction })
    );

    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[0].external_id.as_deref(), Some("a-active"));
    assert_eq!(conversations[0].messages.len(), 3);
    assert_eq!(conversations[0].messages[0].content, "original question");
    assert_eq!(conversations[0].messages[2].content, "new question");
    assert_eq!(
        conversations[1].title.as_deref(),
        Some("revised archived title")
    );
    assert_eq!(conversations[1].messages[1].content, "corrected old answer");

    assert!(!connector.supports_source_boundaries());
    let mut emitted = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("a future WAL cannot be certified by a DB-only receipt")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("streaming fallback must not certify sources")
                }),
            },
            &mut |_| {
                emitted += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(emitted, 2);
    assert_eq!(fs::read(&database).unwrap(), before_database);
    assert_eq!(fs::read(&wal).unwrap(), before_wal);
    assert_eq!(
        fs::metadata(database).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_millis(OLD)
    );
    assert_eq!(
        fs::metadata(wal).unwrap().modified().unwrap(),
        UNIX_EPOCH + Duration::from_millis(NEW)
    );
}

#[test]
fn exact_wal_scope_keeps_provenance_and_ignores_an_unrelated_data_directory() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(&temp.path().join("selected"));
    let (other, _other_writer) = database(&temp.path().join("other"));
    age_database(&selected);
    let wal = sidecar(&selected, "-wal");
    modified(&wal, NEW);
    let root = ScanRoot::remote(wal.clone(), Origin::remote("devin-host"), None)
        .with_rewrite("/remote", "/local");
    let expected_origin = root.origin.clone();
    let ctx = ScanContext::with_roots(other, vec![root], Some(SINCE));
    let connector = DevinConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(!sources.is_empty());
    assert!(sources.iter().all(|source| {
        source.scan_root == wal
            && source.origin == expected_origin
            && source.source_path.parent() == selected.parent()
    }));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    for conversation in conversations {
        assert!(conversation.source_path.starts_with(&selected));
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/local/work"))
        );
        assert_eq!(
            conversation.metadata["cass"]["workspace_original"],
            "/remote/work"
        );
        assert_eq!(
            conversation.metadata["origin"],
            serde_json::to_value(&expected_origin).unwrap()
        );
    }
}

#[test]
fn overlapping_roots_use_the_exact_files_provenance_and_read_the_database_once() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    let root = ScanRoot::remote(database.clone(), Origin::remote("exact-host"), None);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(database.parent().unwrap().parent().unwrap().to_path_buf()),
            root,
            ScanRoot::local(database.parent().unwrap().to_path_buf()),
        ],
        None,
    );
    let connector = DevinConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert!(
        sources
            .iter()
            .all(|source| { source.origin == Origin::remote("exact-host") })
    );
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn directories_with_database_or_wal_suffixes_remain_store_directories() {
    let temp = tempfile::tempdir().unwrap();
    let connector = DevinConnector::new();
    for name in ["selected.db", "selected.sqlite", "selected.db-wal"] {
        let directory = temp.path().join(name);
        let (database, _writer) = database_at(directory.join("sessions.db"));
        assert_eq!(
            DevinConnector::database_path_from_root(&directory),
            database
        );
        for ctx in [
            context(&directory, None),
            ScanContext::local_default(directory.clone(), None),
        ] {
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert!(sources.iter().any(|source| source.source_path == database));
            assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
        }
    }
}

#[cfg(unix)]
#[test]
fn ancestor_symlinks_share_database_identity_with_the_real_store() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    let directory = database.parent().unwrap().parent().unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(directory, &alias).unwrap();
    let selected = alias.join("cli/sessions.db");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(directory.to_path_buf()),
            ScanRoot::remote(selected, Origin::remote("alias-host"), None),
        ],
        None,
    );
    let connector = DevinConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert!(
        sources
            .iter()
            .all(|source| source.origin == Origin::remote("alias-host"))
    );
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn relative_exact_selection_outranks_an_absolute_parent_of_the_same_store() {
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let temp = tempfile::tempdir_in(&cwd).unwrap();
    let (database, _writer) = database(temp.path());
    let relative = database.strip_prefix(&cwd).unwrap().to_path_buf();
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(database.parent().unwrap().to_path_buf()),
            ScanRoot::remote(relative, Origin::remote("relative-host"), None),
        ],
        None,
    );
    let connector = DevinConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
            .count(),
        1
    );
    assert!(
        sources
            .iter()
            .all(|source| source.origin == Origin::remote("relative-host"))
    );
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn excluded_database_or_sidecar_blocks_the_whole_store_before_opening() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    for excluded in [
        database.clone(),
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("devin_exclusion_child")
            .env(EXCLUSION_CHILD, &database)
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
fn devin_exclusion_child() {
    let Some(database) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = DevinConnector::new();
    let ctx = context(&database, None)
        .with_progress_tick(Arc::new(|| panic!("excluded stores must not be opened")));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn missing_database_and_wal_selections_do_not_fall_back_to_live_history() {
    let temp = tempfile::tempdir().unwrap();
    let (live, _writer) = database(temp.path());
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("devin_missing_scope_child")
        .env("CASS_DEVIN_DATA_ROOT", &live)
        .env("CASS_EXCLUDE_PATHS", "")
        .env(
            "FAD_DEVIN_MISSING_DB",
            temp.path().join("removed/sessions.db"),
        )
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
fn devin_missing_scope_child() {
    let Some(database) = std::env::var_os("FAD_DEVIN_MISSING_DB").map(PathBuf::from) else {
        return;
    };
    let connector = DevinConnector::new();
    assert!(
        !connector
            .scan(&ScanContext::local_default(PathBuf::new(), None))
            .unwrap()
            .is_empty()
    );
    for selected in [&database, &sidecar(&database, "-wal")] {
        let ctx = ScanContext::local_default(selected.to_path_buf(), None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
}

#[test]
fn corrupt_stores_report_errors_after_healthy_delivery_and_callback_errors_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let (healthy, _writer) = database(temp.path());
    let mut roots = Vec::new();
    for name in ["a-broken.db", "b-broken.db"] {
        let path = temp.path().join(name);
        fs::write(&path, [0x5a_u8; 4096]).unwrap();
        roots.push(ScanRoot::local(path));
    }
    roots.push(ScanRoot::local(healthy.clone()));
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let connector = DevinConnector::new();
    let mut emitted = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |conv| {
            assert!(conv.source_path.starts_with(&healthy));
            emitted += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, 2);
    assert!(
        error.to_string().contains("2 selected SQLite store"),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains("a-broken.db"));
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
fn callbacks_run_before_later_sessions_are_reconstructed() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    writer
        .execute("UPDATE message_nodes SET created_at='invalid timestamp' WHERE node_id=11")
        .unwrap();
    let ctx = context(&database, None);
    let connector = DevinConnector::new();
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            assert_eq!(conversation.external_id.as_deref(), Some("a-active"));
            callbacks += 1;
            anyhow::bail!("cancel before the invalid second session")
        })
        .unwrap_err();
    assert_eq!(
        callbacks, 1,
        "the connector must not materialize the normalized database corpus"
    );
    assert_eq!(
        error.to_string(),
        "cancel before the invalid second session"
    );

    // Confirm that reading the later session really fails, after the first
    // complete session has been delivered.
    let mut delivered = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert!(error.to_string().contains("1 selected SQLite store"));
}

#[test]
fn one_read_transaction_keeps_later_sessions_consistent_when_a_callback_writes() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let connector = DevinConnector::new();
    let ctx = context(&database, None);
    let mut emitted = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            if emitted.is_empty() {
                writer.execute_compat(
                    "UPDATE message_nodes SET chat_message=?1 WHERE node_id=11",
                    params![
                        json!({"role": "assistant", "content": "new snapshot answer"}).to_string()
                    ],
                )?;
            }
            emitted.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(emitted.len(), 2);
    assert_eq!(emitted[1].messages[1].content, "original answer");
    assert_eq!(
        connector.scan(&ctx).unwrap()[1].messages[1].content,
        "new snapshot answer"
    );
}

#[test]
fn readable_foreign_or_unsupported_schemas_remain_skippable() {
    let temp = tempfile::tempdir().unwrap();
    for (name, schema) in [
        ("foreign.db", "CREATE TABLE unrelated (id TEXT)"),
        (
            "old.db",
            "CREATE TABLE sessions (id TEXT); CREATE TABLE message_nodes (session_id TEXT)",
        ),
        (
            "views.db",
            "CREATE VIEW sessions AS SELECT 1 AS id; CREATE VIEW message_nodes AS SELECT 1 AS session_id",
        ),
    ] {
        let path = temp.path().join(name);
        let writer = Connection::open(path.to_str().unwrap()).unwrap();
        writer.execute_batch(schema).unwrap();
        drop(writer);
        assert!(
            DevinConnector::new()
                .scan(&context(&path, None))
                .unwrap()
                .is_empty(),
            "{name}"
        );
    }
}

#[test]
fn removed_selected_store_reports_error_without_recreating_it() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("sessions.db");
    fs::write(&path, b"selected before progress callback").unwrap();
    let removed = path.clone();
    let ticked = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&ticked);
    let ctx = context(&path, None).with_progress_tick(Arc::new(move || {
        if !flag.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let error = DevinConnector::new().scan(&ctx).unwrap_err();
    assert!(ticked.load(Ordering::SeqCst));
    assert!(error.to_string().contains("1 selected SQLite store"));
    assert!(!path.exists());
}
