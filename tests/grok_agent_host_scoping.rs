//! Native watcher paths keep their source owner and incomplete stores require retry.
#![cfg(feature = "grok-sqlite")]

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, GrokConnector, ScanContext, ScanRoot,
};
use frankensqlite::params;
use serde_json::json;
use sha2::{Digest, Sha256};

#[path = "support/settled_sqlite.rs"]
mod settled_sqlite;

const SELECTED: &str = "00000000-1111-4222-8333-444444444444";
const SIBLING: &str = "00000000-1111-4222-8333-555555555555";
const OTHER: &str = "00000000-1111-4222-8333-666666666666";
const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

fn blob(db: &Connection, bytes: &[u8]) -> [u8; 32] {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    db.execute_compat(
        "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
        params![format!("agentKv:blob:{}", hex(&digest)), bytes],
    )
    .unwrap();
    digest
}

fn session(home: &Path, id: &str) -> PathBuf {
    let dir = home.join("agent-host/sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let db = Connection::open(dir.join("session.sqlite").to_str().unwrap()).unwrap();
    for table in ["ItemTable", "cursorDiskKV"] {
        db.execute(&format!(
            "CREATE TABLE {table} (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)"
        ))
        .unwrap();
    }
    let message = json!({"role": "user", "content": format!("History for {id}")});
    let message_id = blob(&db, message.to_string().as_bytes());
    // Field 1, wire type 2, followed by the 32-byte message digest.
    let root = [vec![10, 32], message_id.to_vec()].concat();
    let root_id = hex(&blob(&db, &root));
    db.execute_compat(
        "INSERT INTO ItemTable VALUES ('agentHost:sessionManifest', ?1)",
        params![json!({"sessionId": id, "latestRootBlobIdHex": root_id}).to_string()],
    )
    .unwrap();
    settled_sqlite::settle(db, &dir.join("session.sqlite"));
    fs::write(
        dir.join("meta.json"),
        json!({
            "schemaVersion": 1,
            "sessionId": id,
            "origin": "host-native",
            "title": id,
            "workspacePaths": ["/work/demo"],
            "latestRootBlobIdHex": root_id,
        })
        .to_string(),
    )
    .unwrap();
    dir
}

fn context(path: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since_ts,
    )
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

#[cfg(unix)]
#[test]
fn bare_deleted_sidecar_events_preserve_scope_and_alias_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let home = fs::canonicalize(temp.path()).unwrap();
    let selected = session(&home, SELECTED);
    session(&home, SIBLING);
    let configured = home.join("other-home");
    session(&configured, OTHER);
    let alias = home.join("selected-alias");
    std::os::unix::fs::symlink(&selected, &alias).unwrap();
    assert!(!selected.join("session.sqlite-journal").exists());
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "relative_event_child", "--nocapture"])
        .current_dir(&alias)
        .env("FAD_GROK_RELATIVE_HOME", &home)
        .env("FAD_GROK_RELATIVE_ALIAS", &alias)
        .env("GROK_HOME", configured)
        .env_remove("CASS_EXCLUDE_PATHS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[cfg(unix)]
#[test]
fn relative_event_child() {
    let Some(home) = std::env::var_os("FAD_GROK_RELATIVE_HOME") else {
        return;
    };
    let alias = PathBuf::from(std::env::var_os("FAD_GROK_RELATIVE_ALIAS").unwrap());
    let broad = ScanRoot::local(PathBuf::from(home)).with_rewrite("/work", "/broad");
    let selected = ScanRoot::local(alias).with_rewrite("/work", "/alias");
    let connector = GrokConnector::new();
    for name in [
        "session.sqlite",
        "meta.json",
        "session.sqlite-wal",
        "session.sqlite-shm",
        "session.sqlite-journal",
    ] {
        let event = PathBuf::from(name);
        let exact = ScanRoot::local(event.clone()).with_rewrite("/work", "/event");
        for roots in [
            vec![broad.clone(), selected.clone(), exact.clone()],
            vec![exact, selected.clone(), broad.clone()],
        ] {
            let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(i64::MAX));
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert!(!sources.is_empty(), "{name}");
            assert!(
                sources.iter().all(|source| source.scan_root == event),
                "{name}"
            );
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1, "{name}");
            assert_eq!(conversations[0].external_id.as_deref(), Some(SELECTED));
            assert_eq!(
                conversations[0].workspace.as_deref(),
                Some(Path::new("/event/demo"))
            );
            assert_eq!(
                conversations[0].metadata["cass"]["workspace_original"],
                "/work/demo"
            );
        }
        // A native watcher context remains terminal even with GROK_HOME set
        // to another installation, including after the watched sidecar vanished.
        let ctx = ScanContext::local_default(event, Some(i64::MAX));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "default {name}");
        assert_eq!(conversations[0].external_id.as_deref(), Some(SELECTED));
    }
}

#[test]
fn retained_metadata_with_a_missing_or_invalid_database_requires_retry() {
    for invalid_directory in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let failed = session(temp.path(), SELECTED);
        session(temp.path(), SIBLING);
        let database = failed.join("session.sqlite");
        fs::remove_file(&database).unwrap();
        if invalid_directory {
            fs::create_dir(&database).unwrap();
        }
        let ctx = context(temp.path(), None);
        let connector = GrokConnector::new();
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, [SIBLING]);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            if invalid_directory {
                io::ErrorKind::InvalidData
            } else {
                io::ErrorKind::NotFound
            },
        );
        assert!(error.to_string().contains("1 selected session"));
        assert!(connector.scan(&ctx).is_err());
        assert!(connector.discover_source_files(&ctx).is_err());
        assert!(connector.scan(&context(&failed, None)).is_err());
    }
}

#[test]
fn wholly_removed_session_sources_stay_terminal_without_importing_nested_history() {
    let temp = tempfile::tempdir().unwrap();
    let selected = session(temp.path(), SELECTED);
    session(temp.path(), SIBLING);
    session(&selected, OTHER);
    fs::remove_file(selected.join("session.sqlite")).unwrap();
    fs::remove_file(selected.join("meta.json")).unwrap();
    let selections = [
        selected.clone(),
        selected.join("session.sqlite"),
        selected.join("meta.json"),
        selected.join("session.sqlite-wal"),
    ];
    #[cfg(unix)]
    let selections = {
        let alias = temp.path().join("removed-session-alias");
        std::os::unix::fs::symlink(&selected, &alias).unwrap();
        selections.into_iter().chain(std::iter::once(alias))
    };
    for path in selections {
        let ctx = ScanContext::with_roots(
            temp.path().to_path_buf(),
            vec![ScanRoot::local(path.clone())],
            None,
        );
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
fn rollback_journal_is_a_required_source_and_refreshes_old_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let selected = session(temp.path(), SELECTED);
    for file in ["session.sqlite", "meta.json"] {
        modified(&selected.join(file), OLD);
    }
    let ctx = context(temp.path(), Some(SINCE));
    let connector = GrokConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    let journal = selected.join("session.sqlite-journal");
    // A cold journal is sufficient to verify discovery and the freshness clock;
    // no database mutation or journal recovery is needed for this assertion.
    fs::write(&journal, [0_u8; 512]).unwrap();
    modified(&journal, NEW);
    let sources = connector.discover_source_files(&ctx).unwrap();
    let found = sources
        .iter()
        .find(|source| source.source_path == journal)
        .unwrap();
    assert_eq!(found.role, DiscoveredSourceRole::MetadataSidecar);
    assert!(found.required_for_reconstruction);
    assert!(
        sources
            .iter()
            .any(|source| source.source_path == selected.join("session.sqlite"))
    );
    modified(&journal, OLD);
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}
