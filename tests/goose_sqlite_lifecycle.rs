//! Goose histories follow committed database changes and exact source events.
#![cfg(feature = "goose")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, GooseConnector, Origin, ScanContext, ScanRoot, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_GOOSE_SQLITE_EXCLUSION_DB";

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
    fs::create_dir_all(base).unwrap();
    let path = base.join("sessions.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL;", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, description TEXT, working_dir TEXT,
                created_at INTEGER, updated_at INTEGER, provider_name TEXT,
                model_config_json TEXT, session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT, role TEXT, content_json TEXT,
                created_timestamp INTEGER, tokens INTEGER, metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();
    for session in ["active", "archived"] {
        writer
            .execute_compat(
                "INSERT INTO sessions (id, description, working_dir, created_at, updated_at, provider_name, model_config_json, session_type)
                 VALUES (?1, ?2, '/remote/work', 1700000000, 1700000001, 'openai', ?3, 'user')",
                params![
                    session,
                    format!("{session} title"),
                    r#"{"model":"goose-model"}"#
                ],
            )
            .unwrap();
        for (role, text, timestamp) in [
            ("user", "original question", 1_700_000_000_i64),
            ("assistant", "original answer", 1_700_000_001_i64),
        ] {
            writer
                .execute_compat(
                    "INSERT INTO messages (session_id, role, content_json, created_timestamp, message_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![
                        session,
                        role,
                        serde_json::json!([{"type": "text", "text": text}]).to_string(),
                        timestamp,
                        format!("{session}-{role}")
                    ],
                )
                .unwrap();
        }
    }
    assert!(sidecar(&path, "-wal").is_file());
    (path, writer)
}

fn legacy(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        serde_json::json!({
            "role": "user",
            "content": text,
            "created_at": 1_700_000_000,
        })
        .to_string(),
    )
    .unwrap();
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
fn wal_only_changes_replay_complete_sessions_without_mutating_the_source() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let wal = sidecar(&database, "-wal");
    age_database(&database);
    let ctx = context(&database, Some(SINCE));
    let connector = GooseConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    // Neither session's saved activity time changes, but both commits belong
    // in the next index update, including the old part of the active history.
    writer
        .execute(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, message_id)
             VALUES ('active', 'user', '[{\"type\":\"text\",\"text\":\"new question\"}]',
                     1700000010, 'active-new')",
        )
        .unwrap();
    writer
        .execute("UPDATE sessions SET description='corrected archived title' WHERE id='archived'")
        .unwrap();
    modified(&database, OLD);
    modified(&wal, NEW);
    let before_database = fs::read(&database).unwrap();
    let before_wal = fs::read(&wal).unwrap();

    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| {
        source.source_path == database
            && source.role == DiscoveredSourceRole::SqliteDatabase
            && source.required_for_reconstruction
    }));
    assert!(sources.iter().any(|source| {
        source.source_path == wal
            && source.role == DiscoveredSourceRole::MetadataSidecar
            && source.required_for_reconstruction
    }));

    let mut conversations = connector.scan(&ctx).unwrap();
    conversations.sort_by(|a, b| a.external_id.cmp(&b.external_id));
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[0].external_id.as_deref(), Some("active"));
    assert_eq!(conversations[0].messages.len(), 3);
    assert_eq!(conversations[0].messages[0].content, "original question");
    assert_eq!(conversations[0].messages[2].content, "new question");
    assert_eq!(conversations[0].source_path, database.join("active"));
    assert_eq!(conversations[0].ended_at, Some(i64::try_from(NEW).unwrap()));
    assert_eq!(
        conversations[1].title.as_deref(),
        Some("corrected archived title")
    );
    assert_eq!(conversations[1].messages.len(), 2);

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
                    panic!("migration ownership cannot be certified per file")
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
fn native_session_metadata_and_messages_share_one_snapshot_during_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path());
    let connector = GooseConnector::new();
    let ctx = context(&database, None);
    let mut conversations = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            if conversations.is_empty() {
                // This runs between deliveries. The next session is read from
                // the same snapshot despite commits by an active Goose writer.
                writer.execute("UPDATE sessions SET description='changed after delivery began'")?;
                writer.execute(
                    "UPDATE messages
                     SET content_json='[{\"type\":\"text\",\"text\":\"changed after delivery began\"}]'
                     WHERE role='assistant'",
                )?;
            }
            conversations.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(conversations.iter().all(|conversation| {
        conversation
            .title
            .as_deref()
            .is_some_and(|title| title.ends_with(" title"))
            && conversation.messages.len() == 2
            && conversation.messages[1].content == "original answer"
    }));

    let refreshed = connector.scan(&ctx).unwrap();
    assert_eq!(refreshed.len(), 2);
    assert!(refreshed.iter().all(|conversation| {
        conversation.title.as_deref() == Some("changed after delivery began")
            && conversation.messages[1].content == "changed after delivery began"
    }));
}

#[test]
fn exact_database_wal_and_jsonl_events_keep_scope_and_first_root_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(&temp.path().join("selected"));
    let (unrelated, _other_writer) = database(&temp.path().join("unrelated"));
    let jsonl = selected.parent().unwrap().join("legacy.jsonl");
    legacy(&jsonl, "selected legacy history");
    let connector = GooseConnector::new();

    for selected_path in [selected.clone(), sidecar(&selected, "-wal")] {
        let first = ScanRoot::remote(selected_path.clone(), Origin::remote("goose-host"), None)
            .with_rewrite("/remote", "/local");
        let expected_origin = first.origin.clone();
        let ctx = ScanContext::with_roots(
            unrelated.clone(),
            vec![
                first,
                ScanRoot::remote(selected_path, Origin::remote("goose-host"), None)
                    .with_rewrite("/remote", "/wrong"),
            ],
            None,
        );
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| {
            source.source_path.parent() == selected.parent()
                && source.origin == expected_origin
                && source.role != DiscoveredSourceRole::PrimarySessionLog
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().all(|conversation| {
            conversation.source_path.starts_with(&selected)
                && conversation.workspace.as_deref() == Some(Path::new("/local/work"))
                && conversation.metadata["origin"]["source_id"] == "goose-host"
        }));
    }

    let first = ScanRoot::remote(jsonl.clone(), Origin::remote("legacy-host"), None);
    let expected_origin = first.origin.clone();
    let ctx = ScanContext::with_roots(unrelated, vec![first], None);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, jsonl);
    assert_eq!(sources[0].origin, expected_origin);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("legacy"));
    assert_eq!(
        conversations[0].messages[0].content,
        "selected legacy history"
    );
    assert_eq!(
        conversations[0].metadata["origin"]["source_id"],
        "legacy-host"
    );
}

#[test]
fn unchanged_native_sessions_block_newly_copied_stale_jsonl_histories() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    age_database(&database);
    let migrated = temp.path().join("active.jsonl");
    let legacy_only = temp.path().join("legacy-only.jsonl");
    legacy(&migrated, "obsolete pre-migration history");
    legacy(&legacy_only, "unmigrated history");
    modified(&migrated, NEW);
    modified(&legacy_only, NEW);
    let connector = GooseConnector::new();

    let ctx = context(temp.path(), Some(SINCE));
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| source.source_path == database));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("legacy-only"));
    assert_eq!(conversations[0].messages[0].content, "unmigrated history");

    let full = connector.scan(&context(temp.path(), None)).unwrap();
    assert_eq!(full.len(), 3);
    let active = full
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some("active"))
        .unwrap();
    assert_eq!(active.source_path, database.join("active"));
    assert_eq!(active.messages[0].content, "original question");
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
            .arg("goose_exclusion_child")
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
fn goose_exclusion_child() {
    let Some(database) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = GooseConnector::new();
    let ctx = context(&database, None);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn missing_exact_histories_never_fall_back_to_live_native_or_legacy_stores() {
    let temp = tempfile::tempdir().unwrap();
    let live_root = temp.path().join("live");
    let (database, _writer) = database(&live_root.join("data/sessions"));
    legacy(
        &database.parent().unwrap().join("live.jsonl"),
        "live history",
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("goose_scope_child")
        .env("GOOSE_PATH_ROOT", &live_root)
        .env("GOOSE_SQLITE_DB", &database)
        .env("CASS_EXCLUDE_PATHS", "")
        .env("FAD_GOOSE_MISSING_ROOT", temp.path().join("removed"))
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
fn goose_scope_child() {
    let Some(missing) = std::env::var_os("FAD_GOOSE_MISSING_ROOT").map(PathBuf::from) else {
        return;
    };
    let live_database = PathBuf::from(std::env::var_os("GOOSE_SQLITE_DB").unwrap());
    let connector = GooseConnector::new();
    for name in ["sessions.db", "sessions.db-wal", "session.jsonl"] {
        let selected = missing.join(name);
        for ctx in [
            ScanContext::local_default(selected.clone(), None),
            ScanContext::with_roots(
                live_database.clone(),
                vec![ScanRoot::local(selected.clone())],
                None,
            ),
        ] {
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
    }
}

#[test]
fn native_read_errors_follow_healthy_delivery_but_callback_errors_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let corrupt_first = temp.path().join("corrupt-first.db");
    let corrupt_second = temp.path().join("corrupt-second.db");
    fs::write(&corrupt_first, b"not a SQLite database").unwrap();
    fs::write(&corrupt_second, b"not a SQLite database either").unwrap();
    let (healthy, _writer) = database(&temp.path().join("healthy"));
    let foreign = temp.path().join("foreign.db");
    let foreign_writer = Connection::open(foreign.to_str().unwrap()).unwrap();
    foreign_writer
        .execute("CREATE TABLE unrelated (value TEXT)")
        .unwrap();
    drop(foreign_writer);
    let jsonl = temp.path().join("healthy-legacy.jsonl");
    legacy(&jsonl, "healthy legacy history");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(corrupt_first.clone()),
            ScanRoot::local(healthy.clone()),
            ScanRoot::local(corrupt_second),
            ScanRoot::local(foreign.clone()),
            ScanRoot::local(jsonl.clone()),
        ],
        None,
    );
    let connector = GooseConnector::new();
    let mut conversations = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(conversations.len(), 3);
    assert!(
        conversations
            .iter()
            .any(|conversation| conversation.source_path == jsonl)
    );
    let error_text = format!("{error:#}");
    assert!(error_text.contains("failed to read 2 selected source(s)"));
    assert!(error_text.contains(corrupt_first.to_str().unwrap()));
    assert!(error.chain().count() > 1);
    assert!(connector.scan(&context(&foreign, None)).unwrap().is_empty());

    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("consumer cancelled delivery")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(error.to_string(), "consumer cancelled delivery");
    // Cancellation rolls the snapshot back; the store remains usable.
    assert_eq!(connector.scan(&context(&healthy, None)).unwrap().len(), 2);
}

#[test]
fn a_store_disappearing_after_selection_is_reported_after_healthy_history() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    let backup = temp.path().join("saved.db");
    let selected = database.clone();
    let disappeared = Arc::new(AtomicBool::new(false));
    let mark_disappeared = Arc::clone(&disappeared);
    let jsonl = temp.path().join("legacy.jsonl");
    legacy(&jsonl, "history after a disappearing database");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(database.clone()),
            ScanRoot::local(jsonl.clone()),
        ],
        None,
    )
    .with_progress_tick(Arc::new(move || {
        if !mark_disappeared.swap(true, Ordering::SeqCst) {
            fs::rename(&selected, &backup).unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = GooseConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert!(disappeared.load(Ordering::SeqCst));
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].source_path, jsonl);
    assert!(format!("{error:#}").contains(database.to_str().unwrap()));
}

#[test]
fn native_ownership_does_not_cross_profiles_or_host_origins() {
    let temp = tempfile::tempdir().unwrap();
    let profile_a = temp.path().join("profile-a");
    let profile_b = temp.path().join("profile-b");
    let (native, _writer) = database(&profile_a);
    age_database(&native);
    let separate_profile = profile_b.join("active.jsonl");
    let unrelated_corrupt = temp.path().join("unrelated-corrupt.db");
    fs::write(
        &unrelated_corrupt,
        b"unchanged unrelated database is not read",
    )
    .unwrap();
    modified(&unrelated_corrupt, OLD);
    legacy(&separate_profile, "independent profile history");
    modified(&separate_profile, NEW);
    let connector = GooseConnector::new();

    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(profile_a.clone()),
            ScanRoot::local(unrelated_corrupt),
            ScanRoot::local(profile_b),
        ],
        Some(SINCE),
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources.len(),
        1,
        "unrelated old databases are not ownership sources"
    );
    assert_eq!(sources[0].source_path, separate_profile);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, separate_profile);
    assert_eq!(
        conversations[0].messages[0].content,
        "independent profile history"
    );
    assert_eq!(conversations[0].metadata["origin"]["source_id"], "local");

    // A shared physical parent is still not migration evidence across origins.
    let same_directory = profile_a.join("active.jsonl");
    legacy(&same_directory, "independent host history");
    modified(&same_directory, NEW);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::remote(native, Origin::remote("native-host"), None),
            ScanRoot::remote(same_directory.clone(), Origin::remote("legacy-host"), None),
        ],
        Some(SINCE),
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        sources.len(),
        1,
        "another host does not establish migration ownership"
    );
    assert_eq!(sources[0].source_path, same_directory);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, same_directory);
    assert_eq!(
        conversations[0].messages[0].content,
        "independent host history"
    );
    assert_eq!(
        conversations[0].metadata["origin"]["source_id"],
        "legacy-host"
    );
}

#[test]
fn legacy_native_ids_are_independent_across_profiles_and_explicit_origins() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first/active.jsonl");
    let second = temp.path().join("second/active.jsonl");
    legacy(&first, "first profile history");
    legacy(&second, "second profile history");
    let connector = GooseConnector::new();
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(first.clone()),
            ScanRoot::local(second.clone()),
        ],
        None,
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[0].source_path, first);
    assert_eq!(conversations[1].source_path, second);
    assert!(conversations.iter().all(|conversation| {
        conversation.external_id.as_deref() == Some("active")
            && conversation.metadata["origin"]["source_id"] == "local"
    }));

    // Canonical file dedup must not erase an explicitly different origin.
    let root_a = ScanRoot::remote(first.clone(), Origin::remote("host-a"), None);
    let root_b = ScanRoot::remote(first, Origin::remote("host-b"), None);
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root_a.clone(), root_b, root_a], None);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].origin.source_id, "host-a");
    assert_eq!(sources[1].origin.source_id, "host-b");
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert_eq!(conversations[0].metadata["origin"]["source_id"], "host-a");
    assert_eq!(conversations[1].metadata["origin"]["source_id"], "host-b");
}

#[test]
fn native_origin_dedupe_preserves_each_hosts_workspace_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    let host_a = ScanRoot::remote(database.clone(), Origin::remote("host-a"), None)
        .with_rewrite("/remote", "/host-a");
    let host_b = ScanRoot::remote(database, Origin::remote("host-b"), None)
        .with_rewrite("/remote", "/host-b");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![host_a.clone(), host_b, host_a], None);
    let conversations = GooseConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 4);
    for (origin, workspace) in [("host-a", "/host-a/work"), ("host-b", "/host-b/work")] {
        let matching: Vec<_> = conversations
            .iter()
            .filter(|conversation| conversation.metadata["origin"]["source_id"] == origin)
            .collect();
        assert_eq!(matching.len(), 2);
        assert!(matching.iter().all(|conversation| {
            conversation.workspace.as_deref() == Some(Path::new(workspace))
                && conversation.metadata["cass"]["workspace_original"] == "/remote/work"
        }));
    }
}

#[cfg(unix)]
#[test]
fn database_aliases_keep_same_store_migration_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path());
    age_database(&database);
    let alias = temp.path().join("alias.db");
    std::os::unix::fs::symlink(&database, &alias).unwrap();
    let migrated = temp.path().join("active.jsonl");
    legacy(&migrated, "obsolete history from the same physical store");
    modified(&migrated, NEW);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(alias), ScanRoot::local(migrated)],
        Some(SINCE),
    );
    assert!(GooseConnector::new().scan(&ctx).unwrap().is_empty());
}
