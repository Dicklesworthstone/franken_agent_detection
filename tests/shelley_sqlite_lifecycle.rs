//! Shelley source freshness, source isolation and snapshot streaming.
#![cfg(feature = "shelley")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, ScanContext, ScanRoot, ShelleyConnector, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::json;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_SHELLEY_EXCLUDED_DB";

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

fn text(content: &str) -> String {
    json!({"Role": 0, "Content": [{"Type": 2, "Text": content}]}).to_string()
}

fn database(base: &Path) -> (PathBuf, Connection) {
    fs::create_dir_all(base).unwrap();
    let path = base.canonicalize().unwrap().join("shelley.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL;", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE migrations (migration_name TEXT);
             INSERT INTO migrations VALUES ('001-conversations.sql');
             INSERT INTO migrations VALUES ('002-messages.sql');
             INSERT INTO migrations VALUES ('003-add-message-sequence.sql');
             CREATE TABLE conversations (
                 conversation_id TEXT PRIMARY KEY, slug TEXT, user_initiated INTEGER,
                 created_at TEXT, updated_at TEXT, cwd TEXT
             );
             CREATE TABLE messages (
                 message_id TEXT PRIMARY KEY, conversation_id TEXT, sequence_id INTEGER,
                 type TEXT, llm_data TEXT, user_data TEXT, usage_data TEXT, created_at TEXT
             );",
        )
        .unwrap();
    for id in ["a", "b"] {
        writer
            .execute_compat(
                "INSERT INTO conversations VALUES (?1, ?2, 1, '2023-11-14 22:13:20',
                 '2023-11-14 22:13:20', '/source/work')",
                params![id, format!("{id} title")],
            )
            .unwrap();
        writer
            .execute_compat(
                "INSERT INTO messages VALUES (?1, ?2, 1, 'user', ?3, NULL, NULL,
                 '2023-11-14 22:13:20')",
                params![format!("{id}-1"), id, text(&format!("{id} original"))],
            )
            .unwrap();
    }
    assert!(sidecar(&path, "-wal").is_file());
    (path, writer)
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        root.to_path_buf(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

#[test]
fn wal_only_corrections_replay_complete_histories_without_changing_source_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let wal = sidecar(&database, "-wal");
    modified(&database, OLD);
    modified(&wal, OLD);
    let ctx = context(&database, Some(SINCE));
    let connector = ShelleyConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    // The commit changes no provider activity timestamp, and does not touch
    // the main database. Timestamp-only reconstruction misses this correction.
    writer
        .execute_compat(
            "UPDATE messages SET llm_data=?1 WHERE message_id='b-1'",
            params![text("corrected historical text")],
        )
        .unwrap();
    writer
        .execute("UPDATE conversations SET slug='revised title' WHERE conversation_id='b'")
        .unwrap();
    modified(&database, OLD);
    modified(&wal, NEW);
    let db_before = fs::read(&database).unwrap();
    let wal_before = fs::read(&wal).unwrap();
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
    assert_eq!(conversations[0].messages[0].content, "a original");
    assert_eq!(conversations[1].title.as_deref(), Some("revised title"));
    assert_eq!(
        conversations[1].messages[0].content,
        "corrected historical text"
    );
    assert!(conversations.iter().all(|conv| !conv.messages.is_empty()));

    let mut emitted = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| panic!("stale receipts must not skip a WAL")),
                on_source_complete: Some(&mut |_| panic!("no unsafe resume receipts")),
            },
            &mut |_| {
                emitted += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(emitted, 2);
    assert!(!connector.supports_source_boundaries());
    assert_eq!(fs::read(&database).unwrap(), db_before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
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
fn exact_wal_and_database_events_keep_the_narrowest_scope_and_rewrites() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(&temp.path().join("selected"));
    let (other, _other_writer) = database(&temp.path().join("unselected"));
    let connector = ShelleyConnector::new();
    for selected_path in [selected.clone(), sidecar(&selected, "-wal")] {
        let selected_root =
            ScanRoot::local(selected_path.clone()).with_rewrite("/source", "/local");
        let roots = vec![
            ScanRoot::local(selected.parent().unwrap().to_path_buf())
                .with_rewrite("/source", "/wrong"),
            selected_root,
        ];
        let ctx = ScanContext::with_roots(other.clone(), roots, None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(
            sources
                .iter()
                .all(|source| source.scan_root == selected_path)
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().all(|conv| {
            conv.source_path == selected
                && conv.workspace.as_deref() == Some(Path::new("/local/work"))
        }));
    }
}

#[test]
fn directories_with_database_like_names_still_select_their_store() {
    let temp = tempfile::tempdir().unwrap();
    for name in [
        "archive.db",
        "archive.sqlite",
        "archive.sqlite3",
        "archive.db-wal",
    ] {
        let directory = temp.path().join(name);
        let (path, _writer) = database(&directory);
        for ctx in [
            context(&directory, None),
            ScanContext::local_default(directory.clone(), None),
        ] {
            let conversations = ShelleyConnector::new().scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 2, "{}", directory.display());
            assert!(conversations.iter().all(|conv| conv.source_path == path));
        }
    }
}

#[cfg(unix)]
#[test]
fn directory_aliases_report_canonical_database_and_sidecar_identities() {
    let temp = tempfile::tempdir().unwrap();
    let (path, _writer) = database(&temp.path().join("store"));
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(path.parent().unwrap(), &alias).unwrap();
    let alias_database = alias.join("shelley.db");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(alias_database),
            ScanRoot::local(path.clone()),
        ],
        None,
    );
    let connector = ShelleyConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| source.source_path == path));
    assert!(
        sources
            .iter()
            .any(|source| source.source_path == sidecar(&path, "-wal"))
    );
    assert!(
        sources
            .iter()
            .all(|source| source.source_path == source.source_path.canonicalize().unwrap())
    );
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn missing_selected_database_does_not_read_the_context_data_directory() {
    let temp = tempfile::tempdir().unwrap();
    let (other, _writer) = database(temp.path());
    let missing = temp.path().join("missing.db");
    let ctx = ScanContext::with_roots(other, vec![ScanRoot::local(missing)], None);
    let connector = ShelleyConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    let mut emitted = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            emitted += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, 0);
    assert!(format!("{error:#}").contains("does not exist"));
}

#[test]
fn excluded_sidecars_block_the_whole_database_before_schema_admission() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    #[allow(unused_mut)] // The symlink-alias case is only available on Unix.
    let mut cases = vec![
        database.clone(),
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
    ];
    #[cfg(unix)]
    {
        let alias = temp.path().join("alias.db");
        std::os::unix::fs::symlink(&database, &alias).unwrap();
        cases.push(sidecar(&alias, "-wal"));
    }
    for excluded in cases {
        // The alias exclusion is exercised with the alias database selection.
        let selected = if excluded.file_name().unwrap() == "alias.db-wal" {
            temp.path().join("alias.db")
        } else {
            database.clone()
        };
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("shelley_exclusion_child")
            .env(EXCLUSION_CHILD, selected)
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
    // An excluded future sidecar must block even an unreadable primary file.
    let corrupt = temp.path().join("corrupt.db");
    fs::write(&corrupt, [0x5a_u8; 4096]).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("shelley_exclusion_child")
        .env(EXCLUSION_CHILD, &corrupt)
        .env("CASS_EXCLUDE_PATHS", sidecar(&corrupt, "-wal"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn shelley_exclusion_child() {
    let Some(database) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = ShelleyConnector::new();
    let ctx = context(&database, None);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn source_errors_are_reported_after_healthy_delivery_and_callbacks_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let (healthy, _writer) = database(&temp.path().join("healthy"));
    let corrupt = temp.path().join("a-corrupt.db");
    fs::write(&corrupt, [0x5a_u8; 4096]).unwrap();
    let ctx = ScanContext::with_roots(
        temp.path().to_path_buf(),
        vec![ScanRoot::local(corrupt), ScanRoot::local(healthy)],
        None,
    );
    let connector = ShelleyConnector::new();
    let mut emitted = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            emitted += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, 2);
    assert!(format!("{error:#}").contains("a-corrupt.db"));
    assert!(format!("{error:#}").contains("1 selected SQLite store"));
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("consumer stopped")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(error.to_string(), "consumer stopped");
}

#[test]
fn callbacks_read_one_consistent_snapshot_while_a_writer_commits() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let connector = ShelleyConnector::new();
    let ctx = context(&database, None);
    let mut snapshots = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conv| {
            if snapshots.is_empty() {
                writer.execute_compat(
                    "UPDATE messages SET llm_data=?1 WHERE message_id='b-1'",
                    params![text("new snapshot")],
                )?;
            }
            snapshots.push(conv);
            Ok(())
        })
        .unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[1].messages[0].content, "b original");
    assert_eq!(
        connector.scan(&ctx).unwrap()[1].messages[0].content,
        "new snapshot"
    );
}

#[test]
fn selected_database_removed_at_progress_tick_is_a_read_failure() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    drop(writer);
    let path = database.clone();
    let removed = Arc::new(AtomicBool::new(false));
    let once = Arc::clone(&removed);
    let ctx = context(&database, None).with_progress_tick(Arc::new(move || {
        if !once.swap(true, Ordering::SeqCst) {
            fs::remove_file(&path).unwrap();
        }
    }));
    let mut emitted = 0;
    let error = ShelleyConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            emitted += 1;
            Ok(())
        })
        .unwrap_err();
    assert!(removed.load(Ordering::SeqCst));
    assert_eq!(emitted, 0);
    assert!(format!("{error:#}").contains("shelley.db"));
}
