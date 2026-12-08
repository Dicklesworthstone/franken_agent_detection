//! Synthetic MiniMax Code 0.8.3 runtime tables and manifest-backed histories
//! from the schema reported in coding_agent_session_search#591.
#![cfg(feature = "mcode")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, McodeConnector, ScanContext, ScanRoot, is_mcode_container,
};
use frankensqlite::params;
use serde_json::{Value, json};

const MAIN: &str = "mvs_00000000000000000000000000000001";
const HIDDEN: &str = "mvs_00000000000000000000000000000002";
const CHILD: &str = "mvs_00000000000000000000000000000003";
const PRIVATE: &str = "raw provider state must remain private";

const SCHEMA: &str = "CREATE TABLE local_runtime_sessions (
    session_id TEXT PRIMARY KEY, history_relative_dir TEXT, agent_name TEXT, parent_session_id TEXT,
    title TEXT, workspace_dir TEXT, project_workspace_dir TEXT, session_kind TEXT, archived INTEGER,
    visibility TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, record_json TEXT, columnar_version INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE local_runtime_message_rows (data_json TEXT);
    CREATE TABLE local_runtime_v2_schema_migrations (version INTEGER);
    CREATE TABLE local_runtime_token_usage (session_id TEXT, turn_id TEXT, model TEXT,
    input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER, cache_write_tokens INTEGER,
    reasoning_tokens INTEGER, cost_usd REAL, raw TEXT);";

fn database(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(SCHEMA).unwrap();
    db.execute_compat(
        "INSERT INTO local_runtime_message_rows VALUES (?)",
        params![PRIVATE],
    )
    .unwrap();
    db
}

fn session(
    root: &Path,
    db: &Connection,
    id: &str,
    parent: Option<&str>,
    visibility: &str,
    messages: &[Value],
) {
    let relative = format!(
        "2026/12/04/08-52-31-674-session_{}",
        URL_SAFE_NO_PAD.encode(id)
    );
    let dir = root.join("v2/sessions").join(&relative);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), json!({
        "source":"local-runtime", "layout":"v2-final-dated-session", "schemaVersion":1, "sessionId":id,
        "createdAtMs":1_767_225_600_000_i64, "updatedAtMs":1_767_225_605_000_i64
    }).to_string()).unwrap();
    let rows: Vec<_> = messages
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            json!({
                "turn_id": row["turn"], "message_id":format!("msg_{idx}"), "message":row["msg"]
            })
            .to_string()
        })
        .collect();
    fs::write(dir.join("messages.jsonl"), rows.join("\n") + "\n").unwrap();
    db.execute_compat("INSERT INTO local_runtime_sessions VALUES (
        ?, ?, 'worker', ?, 'native title', '', '/fallback-project', 'task', 1, ?, 1767225599000, 1767225615000, ?, 3)",
        params![id,relative,parent,visibility,PRIVATE]).unwrap();
}

fn usage(db: &Connection, turn: &str) {
    db.execute_compat(
        "INSERT INTO local_runtime_token_usage VALUES
        (?, ?, 'M2', 100, 21, 8, 3, 2, 0.05, ?)",
        params![MAIN, turn, PRIVATE],
    )
    .unwrap();
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(root.into(), vec![ScanRoot::local(root.into())], None)
}

fn database_files(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().unwrap().is_file())
        .map(|entry| (entry.path(), fs::read(entry.path()).unwrap()))
        .collect()
}

#[test]
fn runtime_metadata_and_one_to_one_usage_are_joined_without_reading_raw_projections() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("v2/sqlite/runtime-state.sqlite");
    let db = database(&path);
    let reply = |turn: &str, content: &str| json!({"turn":turn,"msg":{"role":"assistant","content":[{"type":"text","text":content}]}});
    session(
        root,
        &db,
        MAIN,
        None,
        "visible",
        &[
            json!({"turn":"t1","msg":{"role":"user","content":"question"}}),
            reply("t1", "one"),
            json!({"turn":"t2","msg":{"role":"assistant","content":[{"type":"text","text":"two"}],"usage":{"input":7,"output":2}}}),
            reply("t3", "three"),
            reply("t3", "four"),
            reply("t4", "five"),
            reply("t5", "six"),
        ],
    );
    session(root, &db, HIDDEN, None, "hidden", &[reply("t1", PRIVATE)]);
    let legacy = "mvs_00000000000000000000000000000004";
    session(root, &db, legacy, None, "visible", &[reply("t1", PRIVATE)]);
    db.execute_compat(
        "UPDATE local_runtime_sessions SET columnar_version = 0 WHERE session_id = ?",
        params![legacy],
    )
    .unwrap();
    for turn in ["t1", "t2", "t3", "t4", "t4", "t5"] {
        usage(&db, turn);
    }
    db.execute("UPDATE local_runtime_token_usage SET cache_read_tokens = -7 WHERE turn_id = 't5'")
        .unwrap();
    drop(db);
    let before = database_files(&path);
    let convs = McodeConnector::new().scan(&context(root)).unwrap();
    assert_eq!(convs.len(), 1);
    let conv = &convs[0];
    assert_eq!(conv.title.as_deref(), Some("native title"));
    assert_eq!(
        conv.workspace.as_deref(),
        Some(Path::new("/fallback-project"))
    );
    assert_eq!(conv.metadata["archived"], true);
    assert_eq!(conv.metadata["session_kind"], "task");
    assert_eq!(conv.metadata["agent_name"], "worker");
    assert_eq!(conv.started_at, Some(1_767_225_599_000));
    assert_eq!(conv.ended_at, Some(1_767_225_615_000));
    let rows = &conv.messages;
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[1].extra["message"]["usage"]["cacheRead"], 8);
    assert_eq!(rows[1].extra["message"]["model"], "M2");
    assert_eq!(rows[2].extra["message"]["usage"]["input"], 7);
    for row in &rows[3..] {
        assert!(row.extra["message"]["usage"].is_null());
    }
    assert!(!serde_json::to_string(&convs).unwrap().contains(PRIVATE));
    assert_eq!(before, database_files(&path));
}

#[test]
fn live_catalog_reads_preserve_database_wal_shm_and_journal_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("v2/sqlite/runtime-state.sqlite");
    let db = database(&path);
    db.execute("PRAGMA journal_mode=WAL").unwrap();
    session(
        temp.path(),
        &db,
        MAIN,
        None,
        "visible",
        &[json!({"turn":"t1","msg":{"role":"user","content":"Read the live history"}})],
    );
    let before = database_files(&path);
    assert!(before.contains_key(&sidecar(&path, "-wal")));
    assert!(before.contains_key(&sidecar(&path, "-shm")));
    let conversations = McodeConnector::new().scan(&context(temp.path())).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(before, database_files(&path));
    drop(db);

    let journal = sidecar(&path, "-journal");
    fs::write(&journal, b"pending rollback journal").unwrap();
    let before = database_files(&path);
    assert!(McodeConnector::new().scan(&context(temp.path())).is_err());
    assert_eq!(before, database_files(&path));
}

#[test]
fn branch_sessions_keep_their_parent_and_honor_skip_subagents() {
    let temp = tempfile::tempdir().unwrap();
    let db = database(&temp.path().join("v2/sqlite/runtime-state.sqlite"));
    let turn = [json!({"turn":"a","msg":{"role":"user","content":"A question"}})];
    session(temp.path(), &db, MAIN, None, "visible", &turn);
    session(temp.path(), &db, CHILD, Some(MAIN), "visible", &turn);
    drop(db);
    for skip in [false, true] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "branch_fixture_child", "--nocapture"])
            .env("FAD_MCODE_BRANCH_ROOT", temp.path())
            .env("CASS_SKIP_SUBAGENTS", if skip { "1" } else { "0" })
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn branch_fixture_child() {
    let Some(path) = std::env::var_os("FAD_MCODE_BRANCH_ROOT") else {
        return;
    };
    let convs = McodeConnector::new()
        .scan(&context(Path::new(&path)))
        .unwrap();
    let skip = std::env::var("CASS_SKIP_SUBAGENTS").unwrap() == "1";
    assert_eq!(convs.len(), if skip { 1 } else { 2 });
    assert!(convs.iter().any(|c| c.external_id.as_deref() == Some(MAIN)));
    if !skip {
        assert_eq!(
            convs
                .iter()
                .find(|c| c.external_id.as_deref() == Some(CHILD))
                .unwrap()
                .metadata["parent_session_id"],
            MAIN
        );
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

#[test]
fn mixed_database_guard_covers_missing_sidecars_renamed_containers_and_partial_schemas() {
    let temp = tempfile::tempdir().unwrap();
    let native = temp.path().join("v2/sqlite/runtime-state.sqlite");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(is_mcode_container(&sidecar(&native, suffix)).unwrap());
    }
    let renamed = temp.path().join("renamed #%25.db");
    drop(database(&renamed));
    let before = fs::read(&renamed).unwrap();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(is_mcode_container(&sidecar(&renamed, suffix)).unwrap());
    }
    assert_eq!(fs::read(&renamed).unwrap(), before);
    let other = temp.path().join("foreign.db");
    let db = Connection::open(other.to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE notes(x)").unwrap();
    drop(db);
    assert!(!is_mcode_container(&other).unwrap());
    let db = Connection::open(other.to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE local_runtime_sessions(future BLOB)")
        .unwrap();
    drop(db);
    assert!(is_mcode_container(&other).is_err());
}
