//! Archived Goose databases must be readable on either side of a native migration.
//! <https://github.com/aaif-goose/goose/blob/v1.10.0/crates/goose/src/session/session_manager.rs>
//! <https://github.com/aaif-goose/goose/blob/5ab0e6df34e69444f6f2016de40717a9f54bf816/crates/goose/src/session/session_manager.rs>
#![cfg(feature = "goose")]

use std::path::Path;

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{
    Connector, GooseConnector, NormalizedConversation, ScanContext, ScanRoot,
};

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    let ctx = ScanContext::with_roots(Default::default(), vec![ScanRoot::local(path.into())], None);
    GooseConnector::new().scan(&ctx).unwrap()
}

#[test]
fn an_archive_keeps_its_turns_and_message_ids_across_goose_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, description TEXT NOT NULL DEFAULT '',
            working_dir TEXT NOT NULL, created_at TIMESTAMP, updated_at TIMESTAMP);
         CREATE TABLE messages (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content_json TEXT NOT NULL, created_timestamp INTEGER NOT NULL,
            timestamp TIMESTAMP DEFAULT CURRENT_TIMESTAMP, tokens INTEGER);
         INSERT INTO sessions VALUES ('old', 'Original title', '/work', '2025-01-01', '2025-01-02');
         INSERT INTO messages (id, session_id, role, content_json, created_timestamp) VALUES
            (9, 'old', 'user', '[{\"type\":\"text\",\"text\":\"Find the bug\"}]', 1700000000),
            (10, 'old', 'assistant', '[{\"type\":\"text\",\"text\":\"Here is the fix\"}]', 1700000000);",
    ).unwrap();

    let before = scan(&path);
    assert_eq!(before.len(), 1);
    let before = &before[0];
    assert_eq!(before.external_id.as_deref(), Some("old"));
    assert_eq!(before.title.as_deref(), Some("Original title"));
    assert_eq!(before.workspace.as_deref(), Some(Path::new("/work")));
    assert_eq!(
        before
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["Find the bug", "Here is the fix"]
    );
    assert_eq!(before.messages[0].extra["message_id"], "msg_old_9");
    assert_eq!(before.messages[1].extra["message_id"], "msg_old_10");
    assert!(before.messages[1].extra.get("model").is_none());

    // Name and session type arrived before per-message IDs. These intermediate
    // databases also exist, so a version-number cutoff would lose histories.
    db.execute_batch(
        "ALTER TABLE messages ADD COLUMN metadata_json TEXT;
         ALTER TABLE sessions ADD COLUMN name TEXT DEFAULT '';
         ALTER TABLE sessions ADD COLUMN session_type TEXT NOT NULL DEFAULT 'user';
         UPDATE sessions SET name = 'Renamed investigation';",
    )
    .unwrap();
    let middle = scan(&path);
    assert_eq!(middle[0].title.as_deref(), Some("Renamed investigation"));
    assert_eq!(middle[0].metadata["session_type"], "user");
    assert_eq!(middle[0].messages[1].extra["message_id"], "msg_old_10");

    db.execute_batch(
        "ALTER TABLE sessions ADD COLUMN provider_name TEXT;
         ALTER TABLE sessions ADD COLUMN model_config_json TEXT;
         ALTER TABLE messages ADD COLUMN message_id TEXT;
         UPDATE messages SET message_id = 'msg_' || session_id || '_' || id;
         UPDATE sessions SET name = '', provider_name = 'provider', model_config_json = '{\"model\":\"model\"}';
         INSERT INTO messages (id, session_id, message_id, role, content_json, created_timestamp)
            VALUES (11, 'old', 'producer-id', 'assistant', '[{\"type\":\"text\",\"text\":\"Verified\"}]', 1700000001),
                   (12, 'old', NULL, 'user', '[{\"type\":\"text\",\"text\":\"Thanks\"}]', 1700000002);",
    ).unwrap();
    let after = scan(&path);
    assert_eq!(after[0].title, before.title);
    assert_eq!(after[0].messages.len(), 4);
    assert_eq!(
        after[0].messages[0].extra["message_id"],
        before.messages[0].extra["message_id"]
    );
    assert_eq!(
        after[0].messages[1].extra["message_id"],
        before.messages[1].extra["message_id"]
    );
    assert_eq!(after[0].messages[2].extra["message_id"], "producer-id");
    assert_eq!(after[0].messages[2].extra["model"], "model");
    assert_eq!(after[0].messages[3].extra["message_id"], "msg_old_12");
}

#[test]
fn an_unidentified_messages_table_cannot_claim_a_legacy_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.db");
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions (id TEXT PRIMARY KEY, description TEXT, working_dir TEXT, created_at INTEGER, updated_at INTEGER);
         CREATE TABLE messages (session_id TEXT, role TEXT, content_json TEXT, created_timestamp INTEGER, tokens INTEGER);
         INSERT INTO sessions VALUES ('old', 'Foreign store', '/', 1, 1);",
    ).unwrap();
    std::fs::write(
        dir.path().join("old.jsonl"),
        r#"{"role":"user","content":"The original history"}"#,
    )
    .unwrap();
    let found = scan(dir.path());
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].messages[0].content, "The original history");
}
