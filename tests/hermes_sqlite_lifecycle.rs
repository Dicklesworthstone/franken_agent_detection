//! Active and historical Hermes sessions follow database commit freshness.
#![cfg(feature = "hermes")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, HermesConnector, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_HERMES_SQLITE_EXCLUSION_DB";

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
    database_at(&base.join(".hermes"))
}

fn database_at(home: &Path) -> (PathBuf, Connection) {
    let path = home.join("state.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL;", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
                parent_session_id TEXT, started_at REAL, ended_at REAL,
                end_reason TEXT, message_count INTEGER, tool_call_count INTEGER,
                input_tokens INTEGER, output_tokens INTEGER
            );
            CREATE TABLE messages (
                session_id TEXT, role TEXT, content TEXT, tool_calls TEXT,
                tool_name TEXT, tool_call_id TEXT, reasoning TEXT, timestamp REAL
            );",
        )
        .unwrap();
    for (session, ended) in [("active", None), ("archived", Some(1_700_000_001.0_f64))] {
        writer
            .execute_compat(
                "INSERT INTO sessions (id, source, model, title, started_at, ended_at, message_count, tool_call_count, input_tokens, output_tokens)
                 VALUES (?1, 'cli', 'hermes-model', ?2, 1700000000.0, ?3, 2, 1, 10, 5)",
                params![session, format!("{session} title"), ended],
            )
            .unwrap();
        writer
            .execute_compat(
                "INSERT INTO messages (session_id, role, content, timestamp)
                 VALUES (?1, 'user', 'original question', 1700000000.0)",
                params![session],
            )
            .unwrap();
        writer
            .execute_compat(
                "INSERT INTO messages (session_id, role, content, tool_calls, timestamp)
                 VALUES (?1, 'assistant', 'original answer', ?2, 1700000001.0)",
                params![session, r#"[{"name":"terminal","arguments":{"command":"pwd","workdir":"/remote/work"}}]"#],
            )
            .unwrap();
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
        root.to_path_buf(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

#[test]
fn profile_stores_have_distinct_ids_and_exact_wal_selections_stay_scoped() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".hermes");
    let (default, _default_writer) = database_at(&home);
    let (dev, _dev_writer) = database_at(&home.join("profiles/dev ops"));
    let (ops, _ops_writer) = database_at(&home.join("profiles/ops"));
    let connector = HermesConnector::new();

    let ctx = ScanContext::with_roots(
        temp.path().join("unrelated"),
        vec![
            ScanRoot::local(temp.path().to_owned()),
            ScanRoot::local(dev.clone()),
        ],
        None,
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    let databases: Vec<_> = sources
        .iter()
        .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
        .map(|source| &source.source_path)
        .collect();
    assert_eq!(databases, [&default, &dev, &ops]);
    let mut ids = Vec::new();
    for conversation in connector.scan(&ctx).unwrap() {
        let id = conversation.metadata["session_id"].as_str().unwrap();
        let profile = conversation.metadata["profile"].as_str();
        let database = match profile {
            None => &default,
            Some("dev ops") => &dev,
            Some("ops") => &ops,
            unexpected => panic!("unexpected Hermes profile {unexpected:?}"),
        };
        assert_eq!(conversation.source_path, database.join(id));
        ids.push(conversation.external_id.unwrap());
    }
    ids.sort();
    assert_eq!(
        ids,
        [
            "active",
            "archived",
            "profile/dev%20ops/active",
            "profile/dev%20ops/archived",
            "profile/ops/active",
            "profile/ops/archived",
        ]
    );

    let wal = sidecar(&dev, "-wal");
    age_database(&dev);
    modified(&wal, NEW);
    let conversations = connector.scan(&context(&wal, Some(SINCE))).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.metadata["profile"] == "dev ops"
                && conversation.source_path.starts_with(&dev))
    );
}

#[test]
fn wal_only_append_refreshes_active_and_historical_sessions_as_complete_snapshots() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let wal = sidecar(&database, "-wal");
    age_database(&database);
    let ctx = context(&database, Some(SINCE));
    let connector = HermesConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    // Neither the active session's original start nor the archived session's
    // end is updated. Both changes are nevertheless new database commits.
    writer
        .execute(
            "INSERT INTO messages (session_id, role, content, timestamp)
             VALUES ('active', 'user', 'new active-session question', 1700000010.0)",
        )
        .unwrap();
    writer
        .execute("UPDATE sessions SET title='revised archived title' WHERE id='archived'")
        .unwrap();
    modified(&database, OLD);
    modified(&wal, NEW);
    let before_database = fs::read(&database).unwrap();
    let before_wal = fs::read(&wal).unwrap();
    let sources = connector.discover_source_files(&ctx).unwrap();
    let primary = sources
        .iter()
        .find(|source| source.source_path == database)
        .unwrap();
    assert_eq!(primary.role, DiscoveredSourceRole::SqliteDatabase);
    let journal = sources
        .iter()
        .find(|source| source.source_path == wal)
        .unwrap();
    assert!(journal.required_for_reconstruction);
    assert_eq!(journal.role, DiscoveredSourceRole::MetadataSidecar);

    let mut conversations = connector.scan(&ctx).unwrap();
    conversations.sort_by(|a, b| a.external_id.cmp(&b.external_id));
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[0].external_id.as_deref(), Some("active"));
    assert_eq!(conversations[0].messages.len(), 3);
    assert_eq!(conversations[0].messages[0].content, "original question");
    assert_eq!(
        conversations[0].messages[2].content,
        "new active-session question"
    );
    assert_eq!(
        conversations[1].title.as_deref(),
        Some("revised archived title")
    );
    assert_eq!(conversations[1].messages.len(), 2);
    assert_eq!(conversations[0].source_path, database.join("active"));
    assert_eq!(conversations[0].ended_at, Some(i64::try_from(NEW).unwrap()));

    assert!(!connector.supports_source_boundaries());
    let mut emitted = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("a future WAL cannot be covered by a DB-only receipt")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("the streaming fallback cannot certify a source")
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
fn exact_wal_scope_preserves_origin_and_ignores_an_unrelated_data_directory() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(&temp.path().join("selected"));
    let (other, _other_writer) = database(&temp.path().join("unselected"));
    age_database(&selected);
    let wal = sidecar(&selected, "-wal");
    modified(&wal, NEW);
    let root = ScanRoot::remote(wal, Origin::remote("hermes-host"), None)
        .with_rewrite("/remote", "/local");
    let expected_origin = root.origin.clone();
    let ctx = ScanContext::with_roots(other, vec![root], Some(SINCE));
    let connector = HermesConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(
        sources
            .iter()
            .all(|source| source.origin == expected_origin)
    );
    assert!(
        sources
            .iter()
            .all(|source| source.source_path.parent() == selected.parent())
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.source_path.starts_with(&selected))
    );
    assert!(conversations.iter().all(|conversation| conversation.workspace.as_deref() == Some(Path::new("/local/work"))));

    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("host delivery stopped")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert!(error.to_string().contains("host delivery stopped"));
}

#[test]
fn database_and_sidecar_exclusions_skip_the_whole_native_source() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    for excluded in [
        database.clone(),
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("hermes_exclusion_child")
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
fn hermes_exclusion_child() {
    let Some(database) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = HermesConnector::new();
    let ctx = context(&database, None);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn missing_native_files_do_not_fall_back_to_an_unrelated_live_home() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let (_database, _writer) = database(&home);
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("hermes_scope_child")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("HERMES_HOME")
        .env_remove("HERMES_SQLITE_DB")
        .env("CASS_EXCLUDE_PATHS", "")
        .env(
            "FAD_HERMES_MISSING_DB",
            temp.path().join("removed/state.db"),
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
fn hermes_scope_child() {
    let Some(database) = std::env::var_os("FAD_HERMES_MISSING_DB").map(PathBuf::from) else {
        return;
    };
    let connector = HermesConnector::new();
    let live = ScanContext::local_default(dirs::home_dir().unwrap().join("cass-state"), None);
    assert!(!connector.discover_source_files(&live).unwrap().is_empty());
    for selected in [&database, &sidecar(&database, "-wal")] {
        let ctx = ScanContext::local_default(selected.to_path_buf(), None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
}

#[test]
fn corrupt_stores_report_failure_after_healthy_histories_stream() {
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
    let ctx = ScanContext::with_roots(temp.path().to_path_buf(), roots, None);
    let connector = HermesConnector::new();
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
            .all(|conversation| conversation.source_path.starts_with(&healthy))
    );
    assert!(
        error.to_string().contains("2 selected SQLite store"),
        "{error:#}"
    );
    assert!(
        format!("{error:#}").contains(&broken[0].display().to_string()),
        "{error:#}"
    );
    assert!(
        error.chain().count() > 1,
        "the database error must be retained"
    );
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
fn readable_unsupported_schemas_remain_intentional_skips() {
    let temp = tempfile::tempdir().unwrap();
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
            HermesConnector::new()
                .scan(&context(&path, None))
                .unwrap()
                .is_empty(),
            "{name}"
        );
    }
}

#[test]
fn a_selected_store_removed_before_open_is_reported_without_recreating_it() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("state.db");
    fs::write(&selected, b"selected before the progress callback").unwrap();
    let removed = selected.clone();
    let ticked = Arc::new(AtomicBool::new(false));
    let ticked_by_scan = Arc::clone(&ticked);
    let ctx = context(&selected, None).with_progress_tick(Arc::new(move || {
        if !ticked_by_scan.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let error = HermesConnector::new().scan(&ctx).unwrap_err();
    assert!(ticked.load(Ordering::SeqCst));
    assert!(format!("{error:#}").contains(&selected.display().to_string()));
    assert!(error.to_string().contains("1 selected SQLite store"));
    assert!(
        !selected.exists(),
        "read-only scans must not recreate a removed store"
    );
    assert!(
        HermesConnector::new()
            .scan(&context(&selected, None))
            .unwrap()
            .is_empty()
    );
}
