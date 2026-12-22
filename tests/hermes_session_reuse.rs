//! `HermesConnector::read_store` delivers only the sessions a host does not
//! already hold, and treats every change a scan would show as a change.
#![cfg(feature = "hermes")]

use std::collections::HashSet;
use std::path::Path;

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{
    Connector, HermesConnector, HermesSessionDigest, HermesStoreRead, ScanContext,
};

/// A store with the columns and trigger of current Hermes: `a` holds two
/// messages, `b` one, and `empty` none.
fn store(path: &Path) -> Connection {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (
             id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
             parent_session_id TEXT, started_at REAL, ended_at REAL,
             end_reason TEXT, message_count INTEGER, tool_call_count INTEGER,
             input_tokens INTEGER, output_tokens INTEGER, cwd TEXT,
             transcript_revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE messages (
             id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
             role TEXT, content TEXT, tool_calls TEXT, tool_name TEXT,
             tool_call_id TEXT, reasoning TEXT, reasoning_content TEXT,
             timestamp REAL, active INTEGER NOT NULL DEFAULT 1,
             compacted INTEGER NOT NULL DEFAULT 0, display_kind TEXT);
         CREATE TRIGGER messages_transcript_revision_update
         AFTER UPDATE OF role, content, tool_calls, tool_call_id, tool_name,
             reasoning, reasoning_content ON messages
         BEGIN
             UPDATE sessions SET transcript_revision = transcript_revision + 1
             WHERE id = new.session_id;
         END;
         INSERT INTO sessions (id, title, started_at) VALUES
             ('a', 'First', 1700000000.0),
             ('b', 'Second', 1700000100.0),
             ('empty', NULL, 1700000200.0);
         INSERT INTO messages (session_id, role, content, timestamp) VALUES
             ('a', 'user', 'alpha one', 1700000001.0),
             ('a', 'assistant', 'alpha two', 1700000002.0),
             ('b', 'user', 'beta one', 1700000101.0);",
    )
    .unwrap();
    db
}

fn read(path: &Path, known: &HashSet<HermesSessionDigest>) -> (Vec<String>, HermesStoreRead) {
    let mut delivered = Vec::new();
    let read = HermesConnector::read_store(path, known, &mut |conversation| {
        delivered.push(conversation.external_id.unwrap());
        Ok(())
    })
    .unwrap();
    (delivered, read)
}

fn digests(read: HermesStoreRead) -> HashSet<HermesSessionDigest> {
    assert!(read.failure.is_none(), "{:?}", read.failure);
    let digests = read.digests.expect("this schema supports reuse");
    digests.into_iter().collect()
}

#[test]
fn only_changed_sessions_are_delivered() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let db = store(&path);

    let (delivered, first) = read(&path, &HashSet::new());
    assert_eq!(delivered, ["a", "b"]);
    assert_eq!(first.reused, 0);
    let mut known = digests(first);
    assert_eq!(known.len(), 3);

    let (delivered, unchanged) = read(&path, &known);
    assert!(delivered.is_empty(), "{delivered:?}");
    assert_eq!(unchanged.reused, 3);
    assert_eq!(digests(unchanged), known);

    for change in [
        "INSERT INTO messages (session_id, role, content, timestamp)
         VALUES ('a', 'user', 'alpha three', 1700000003.0)",
        "DELETE FROM messages WHERE content = 'alpha two'",
        "UPDATE messages SET content = 'redacted' WHERE content = 'alpha one'",
        "UPDATE messages SET reasoning_content = 'because' WHERE content = 'redacted'",
        "UPDATE messages SET timestamp = 1700000002.5 WHERE content = 'redacted'",
        // Visibility moves without the revision, and decides what is archived.
        "UPDATE messages SET active = 0 WHERE content = 'alpha three'",
        "UPDATE messages SET compacted = 1 WHERE content = 'alpha three'",
        "UPDATE messages SET display_kind = 'hidden' WHERE content = 'alpha three'",
        "UPDATE sessions SET title = 'Renamed' WHERE id = 'a'",
        "UPDATE sessions SET cwd = '/work/project' WHERE id = 'a'",
    ] {
        db.execute(change).unwrap();
        let (delivered, changed) = read(&path, &known);
        assert_eq!(delivered, ["a"], "{change}");
        assert_eq!(changed.reused, 2, "{change}");
        known = digests(changed);
    }

    db.execute_batch(
        "DELETE FROM messages WHERE session_id = 'b'; DELETE FROM sessions WHERE id = 'b';",
    )
    .unwrap();
    let (delivered, after_delete) = read(&path, &known);
    assert!(delivered.is_empty(), "{delivered:?}");
    let remaining = digests(after_delete);
    assert_eq!(remaining.len(), 2);
    assert!(remaining.is_subset(&known));
}

/// Without a trigger that counts rewrites of every column read, an unchanged
/// digest would prove nothing.
#[test]
fn a_store_that_does_not_count_rewrites_is_read_in_full() {
    for trigger in [
        "",
        "CREATE TRIGGER messages_transcript_revision_update
         AFTER UPDATE OF role, content, tool_calls, tool_call_id, tool_name, reasoning
         ON messages
         BEGIN
             UPDATE sessions SET transcript_revision = transcript_revision + 1
             WHERE id = new.session_id AND 'reasoning_content' <> '';
         END;",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let db = store(&path);
        let known = digests(read(&path, &HashSet::new()).1);
        db.execute_batch(&format!(
            "DROP TRIGGER messages_transcript_revision_update; {trigger}"
        ))
        .unwrap();

        let (delivered, full) = read(&path, &known);
        assert_eq!(delivered, ["a", "b"], "{trigger}");
        assert_eq!(full.reused, 0);
        assert!(full.digests.is_none());
    }
}

#[test]
fn a_damaged_session_is_reported_and_tried_again() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let db = store(&path);
    db.execute("UPDATE messages SET content = X'00' WHERE session_id = 'a'")
        .unwrap();

    let (delivered, damaged) = read(&path, &HashSet::new());
    assert_eq!(delivered, ["b"]);
    assert!(damaged.failure.is_some());
    let known: HashSet<_> = damaged.digests.unwrap().into_iter().collect();
    assert_eq!(known.len(), 2);

    let (delivered, retried) = read(&path, &known);
    assert!(delivered.is_empty(), "{delivered:?}");
    assert_eq!(retried.reused, 2);
    assert!(retried.failure.is_some());

    db.execute("UPDATE messages SET content = 'repaired' WHERE session_id = 'a'")
        .unwrap();
    let (delivered, repaired) = read(&path, &known);
    assert_eq!(delivered, ["a"]);
    assert_eq!(digests(repaired).len(), 3);
}

/// The same bytes under another profile are another conversation.
#[test]
fn sessions_are_delivered_as_a_scan_delivers_them() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("profiles/work/state.db");
    drop(store(&path));

    let mut delivered = Vec::new();
    let first = HermesConnector::read_store(&path, &HashSet::new(), &mut |conversation| {
        delivered.push(serde_json::to_value(conversation)?);
        Ok(())
    })
    .unwrap();
    let scanned: Vec<_> = HermesConnector
        .scan(&ScanContext::local_default(path, None))
        .unwrap()
        .into_iter()
        .map(|conversation| serde_json::to_value(conversation).unwrap())
        .collect();
    assert_eq!(delivered, scanned);
    assert_eq!(delivered[0]["external_id"], "profile/work/a");

    let default = temp.path().join("state.db");
    drop(store(&default));
    let (delivered, _) = read(&default, &digests(first));
    assert_eq!(delivered, ["a", "b"]);
}

#[test]
fn an_unreadable_store_is_an_error_and_not_an_empty_store() {
    let temp = tempfile::tempdir().unwrap();
    let damaged = temp.path().join("damaged.db");
    std::fs::write(&damaged, b"not a real sqlite db").unwrap();
    let foreign = temp.path().join("foreign.db");
    drop({
        let db = Connection::open(foreign.to_str().unwrap()).unwrap();
        db.execute("CREATE TABLE notes (body TEXT)").unwrap();
        db
    });
    for path in [&damaged, &foreign] {
        HermesConnector::read_store(path, &HashSet::new(), &mut |_| Ok(())).unwrap_err();
    }

    let path = temp.path().join("state.db");
    drop(store(&path));
    let stopped = HermesConnector::read_store(&path, &HashSet::new(), &mut |_| {
        anyhow::bail!("host stopped")
    })
    .unwrap_err();
    assert!(
        format!("{stopped:#}").contains("host stopped"),
        "{stopped:#}"
    );
}
