//! Incremental native OpenClaw history must follow committed WAL changes.
#![cfg(feature = "openclaw-sqlite")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, OpenClawConnector, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use frankensqlite::params;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_OPENCLAW_SQLITE_EXCLUSION_DB";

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

fn database(base: &Path, agent: &str) -> (PathBuf, Connection) {
    let path = base
        .join(".openclaw/agents")
        .join(agent)
        .join("agent/openclaw-agent.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL;", &[], |row| {
            use frankensqlite::compat::RowExt;
            row.get_typed(0)
        })
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute(
            "CREATE TABLE transcript_events (
                session_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                event_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (session_id, seq)
            )",
        )
        .unwrap();
    append(
        &writer,
        1,
        r#"{"type":"session","id":"shared","cwd":"/remote/work"}"#,
    );
    append(
        &writer,
        2,
        r#"{"type":"message","message":{"role":"user","content":"native question"}}"#,
    );
    append(
        &writer,
        3,
        r#"{"type":"message","message":{"role":"assistant","content":"native answer"}}"#,
    );
    assert!(sidecar(&path, "-wal").is_file());
    (path, writer)
}

fn append(writer: &Connection, sequence: i64, event: &str) {
    writer
        .execute_compat(
            "INSERT INTO transcript_events (session_id, seq, event_json, created_at) VALUES (?, ?, ?, ?)",
            params!["shared", sequence, event, i64::try_from(OLD).unwrap()],
        )
        .unwrap();
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        root.to_path_buf(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    )
}

fn age_database(path: &Path) {
    modified(path, OLD);
    modified(&sidecar(path, "-wal"), OLD);
}

#[test]
fn wal_only_append_refreshes_complete_history_and_discovers_required_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let (database, writer) = database(temp.path(), "alice");
    let wal = sidecar(&database, "-wal");
    age_database(&database);
    let connector = OpenClawConnector::new();
    let ctx = context(temp.path(), Some(SINCE));
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());

    append(
        &writer,
        4,
        r#"{"type":"message","message":{"role":"user","content":"newly committed historical turn"}}"#,
    );
    modified(&database, OLD);
    modified(&wal, NEW);
    let before_database = fs::read(&database).unwrap();
    let before_wal = fs::read(&wal).unwrap();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    let primary = discovered
        .iter()
        .find(|source| source.source_path == database)
        .unwrap();
    assert_eq!(primary.role, DiscoveredSourceRole::SqliteDatabase);
    let journal = discovered
        .iter()
        .find(|source| source.source_path == wal)
        .unwrap();
    assert_eq!(journal.role, DiscoveredSourceRole::MetadataSidecar);
    assert!(journal.required_for_reconstruction);
    assert_eq!(journal.modified_at_ms, Some(i64::try_from(NEW).unwrap()));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, database);
    assert_eq!(conversations[0].messages.len(), 3);
    assert_eq!(conversations[0].messages[0].content, "native question");
    assert_eq!(
        conversations[0].messages[2].content,
        "newly committed historical turn"
    );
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
fn exact_wal_events_remain_scoped_and_keep_the_selected_origin_and_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _writer) = database(temp.path(), "alice");
    let (_other, _other_writer) = database(temp.path(), "bob");
    age_database(&selected);
    let wal = sidecar(&selected, "-wal");
    modified(&wal, NEW);
    let root = ScanRoot::remote(wal, Origin::remote("native-host"), None)
        .with_rewrite("/remote", "/local");
    let expected_origin = root.origin.clone();
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], Some(SINCE));
    let connector = OpenClawConnector::new();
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
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].agent_slug, "openclaw/alice");
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/local/work"))
    );
}

#[test]
fn a_fresh_legacy_copy_cannot_replace_an_unchanged_native_session() {
    let temp = tempfile::tempdir().unwrap();
    let (native, _writer) = database(temp.path(), "alice");
    age_database(&native);
    let sessions = temp.path().join(".openclaw/agents/alice/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let legacy = sessions.join("shared.jsonl");
    fs::write(
        &legacy,
        concat!(
            "{\"type\":\"session\",\"id\":\"shared\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"stale legacy copy\"}}\n"
        ),
    )
    .unwrap();
    modified(&legacy, NEW);
    let connector = OpenClawConnector::new();
    let ctx = context(temp.path(), Some(SINCE));
    // The native source is consulted to establish ownership, even though
    // only the stale migration copy is newer than the incremental watermark.
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| source.source_path == native));
    assert!(sources.iter().any(|source| source.source_path == legacy));
    assert!(connector.scan(&ctx).unwrap().is_empty());

    assert!(!connector.supports_source_boundaries());
    let mut full = ctx;
    full.since_ts = None;
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(
            &full,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("cross-source ownership cannot use a file receipt")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("a future WAL is not covered by a file receipt")
                }),
            },
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, native);
    assert_eq!(conversations[0].messages[0].content, "native question");
}

#[test]
fn excluding_a_wal_excludes_its_database_before_discovery_or_parsing() {
    let temp = tempfile::tempdir().unwrap();
    let (database, _writer) = database(temp.path(), "alice");
    for excluded in [
        database.clone(),
        sidecar(&database, "-wal"),
        sidecar(&database, "-shm"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("sqlite_exclusion_child")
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
fn sqlite_exclusion_child() {
    let Some(database) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let connector = OpenClawConnector::new();
    let ctx = context(&database, None);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn missing_native_contexts_do_not_fall_back_to_live_home() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let (_database, _writer) = database(&home, "unrelated");
    let missing = temp.path().join("removed/agent/openclaw-agent.sqlite");
    let output = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("native_scope_child")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CASS_EXCLUDE_PATHS", "")
        .env("FAD_OPENCLAW_MISSING_NATIVE_DB", missing)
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
fn native_scope_child() {
    let Some(database) = std::env::var_os("FAD_OPENCLAW_MISSING_NATIVE_DB").map(PathBuf::from)
    else {
        return;
    };
    let connector = OpenClawConnector::new();
    let live = ScanContext::local_default(dirs::home_dir().unwrap().join("cass-state"), None);
    assert!(
        !connector.discover_source_files(&live).unwrap().is_empty(),
        "the isolated live home must contain an unrelated native store"
    );
    for selected in [&database, &sidecar(&database, "-wal")] {
        let ctx = ScanContext::local_default(selected.to_path_buf(), None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
}

#[test]
fn corrupt_stores_report_failure_after_healthy_native_and_legacy_histories_stream() {
    let temp = tempfile::tempdir().unwrap();
    let (healthy, _writer) = database(temp.path(), "z-healthy");
    let mut broken = Vec::new();
    for agent in ["a-corrupt", "b-corrupt"] {
        let path = temp
            .path()
            .join(".openclaw/agents")
            .join(agent)
            .join("agent/openclaw-agent.sqlite");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, [0x5a_u8; 4096]).unwrap();
        broken.push(path);
    }
    let legacy = temp
        .path()
        .join(".openclaw/agents/z-legacy/sessions/legacy.jsonl");
    fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    fs::write(
        &legacy,
        concat!(
            r#"{"type":"session","id":"legacy"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"user","content":"healthy legacy history"}}"#,
            "\n"
        ),
    )
    .unwrap();
    let ctx = context(temp.path(), None);
    let connector = OpenClawConnector::new();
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
            .any(|conversation| conversation.source_path == healthy)
    );
    assert!(
        emitted
            .iter()
            .any(|conversation| conversation.source_path == legacy)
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

    // A host cancellation must not be hidden by a previously deferred source
    // error, and it must stop before the following healthy legacy source.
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
fn a_selected_store_removed_before_open_is_reported_without_recreating_it() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp
        .path()
        .join(".openclaw/agents/alice/agent/openclaw-agent.sqlite");
    fs::create_dir_all(selected.parent().unwrap()).unwrap();
    fs::write(&selected, b"selected before the progress callback").unwrap();
    let removed = selected.clone();
    let ticked = Arc::new(AtomicBool::new(false));
    let ticked_by_scan = Arc::clone(&ticked);
    let ctx = context(&selected, None).with_progress_tick(Arc::new(move || {
        if !ticked_by_scan.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let error = OpenClawConnector::new().scan(&ctx).unwrap_err();
    assert!(ticked.load(Ordering::SeqCst));
    assert!(format!("{error:#}").contains(&selected.display().to_string()));
    assert!(error.to_string().contains("1 selected SQLite store"));
    assert!(
        !selected.exists(),
        "read-only scans must not recreate a removed store"
    );

    // A file already absent during discovery is outside this scan, unlike a
    // selected source that failed between discovery and its read.
    assert!(
        OpenClawConnector::new()
            .scan(&context(&selected, None))
            .unwrap()
            .is_empty()
    );
}
