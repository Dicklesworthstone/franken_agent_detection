//! Native Goose delegation and migration ownership.
#![cfg(feature = "goose")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{Connector, GooseConnector, ScanContext, ScanRoot};
use frankensqlite::params;

const MODE: &str = "FAD_GOOSE_TEST_LINEAGE_MODE";

fn database(directory: &Path) -> Connection {
    let path = directory.join("sessions.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY, description TEXT, working_dir TEXT,
                 created_at INTEGER, updated_at INTEGER
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content_json TEXT,
                 created_timestamp INTEGER, tokens INTEGER
             );",
        )
        .unwrap();
    writer
}

fn add_session(writer: &Connection, id: &str) {
    writer
        .execute_compat(
            "INSERT INTO sessions (id, description) VALUES (?1, ?1)",
            params![id],
        )
        .unwrap();
    writer
        .execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp)
             VALUES (?1, 'user', ?2, 1700000000)",
            params![
                id,
                serde_json::json!([{"type":"text", "text":id}]).to_string()
            ],
        )
        .unwrap();
}

fn scan(root: &Path, since: Option<i64>) -> BTreeMap<String, serde_json::Value> {
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since,
    );
    let mut by_id = BTreeMap::new();
    GooseConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            let id = conversation.external_id.unwrap();
            assert!(by_id.insert(id, conversation.metadata).is_none());
            Ok(())
        })
        .unwrap();
    by_id
}

#[test]
fn native_delegation_and_migrated_copies_follow_the_subagent_setting() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let writer = database(dir);
    writer
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN session_type TEXT;
             ALTER TABLE sessions ADD COLUMN parent_session_id TEXT;",
        )
        .unwrap();
    for (id, kind, parent) in [
        ("root", "user", None),
        ("child", "sub_agent", Some("root")),
        ("orphan", "sub_agent", None),
        ("scheduled", "scheduled", Some("external-parent")),
        ("hidden", "hidden", None),
        ("unknown", "future_type", None),
    ] {
        add_session(&writer, id);
        writer
            .execute_compat(
                "UPDATE sessions SET session_type=?1, parent_session_id=?2 WHERE id=?3",
                params![kind, parent, id],
            )
            .unwrap();
    }
    drop(writer);
    for id in ["child", "legacy-only"] {
        fs::write(
            dir.join(format!("{id}.jsonl")),
            r#"{"role":"user","content":"unmigrated text","created_at":1700000000}"#,
        )
        .unwrap();
    }
    // A new JSONL copy can arrive long after its native child stopped changing.
    for suffix in ["", "-wal"] {
        let path = dir.join(format!("sessions.db{suffix}"));
        if path.exists() {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))
                .unwrap();
        }
    }
    for (mode, setting) in [
        ("all", None),
        ("all", Some("false")),
        ("skip", Some(" YeS ")),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "check_goose_delegation"])
            .current_dir(dir)
            .env(MODE, mode)
            .env("CASS_EXCLUDE_PATHS", "")
            .env_remove("CASS_SKIP_SUBAGENTS");
        if let Some(setting) = setting {
            command.env("CASS_SKIP_SUBAGENTS", setting);
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn check_goose_delegation() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let root = std::env::current_dir().unwrap();
    let rows = scan(&root, None);
    assert_eq!(rows["root"]["session_type"], "user");
    assert!(rows["root"].get("is_sidechain").is_none());
    assert!(rows["root"].get("parent_session_id").is_none());
    assert_eq!(rows["scheduled"]["parent_session_id"], "external-parent");
    assert!(rows["scheduled"].get("is_sidechain").is_none());
    assert!(rows.contains_key("hidden") && rows.contains_key("unknown"));
    assert!(rows.contains_key("legacy-only"));
    if mode == "skip" {
        assert_eq!(rows.len(), 5);
        assert!(!rows.contains_key("child"));
        assert!(!rows.contains_key("orphan"));
    } else {
        assert_eq!(rows.len(), 7);
        assert_eq!(rows["child"]["source"], "sqlite");
        assert_eq!(rows["child"]["session_type"], "sub_agent");
        assert_eq!(rows["child"]["is_sidechain"], true);
        assert_eq!(rows["child"]["parent_session_id"], "root");
        assert_eq!(rows["orphan"]["is_sidechain"], true);
        assert!(rows["orphan"].get("parent_session_id").is_none());
    }
    let incremental = scan(&root, Some(1_600_000_100_000));
    assert_eq!(incremental.into_keys().collect::<Vec<_>>(), ["legacy-only"]);
}

#[test]
fn pre_lineage_schemas_keep_their_native_histories() {
    let temp = tempfile::tempdir().unwrap();
    let writer = database(temp.path());
    add_session(&writer, "old");
    let older = scan(temp.path(), None);
    assert!(older["old"]["session_type"].is_null());
    assert!(older["old"].get("parent_session_id").is_none());
    writer
        .execute("ALTER TABLE sessions ADD COLUMN session_type TEXT NOT NULL DEFAULT 'user'")
        .unwrap();
    let typed = scan(temp.path(), None);
    assert_eq!(typed["old"]["session_type"], "user");
    assert!(typed["old"].get("is_sidechain").is_none());
}
