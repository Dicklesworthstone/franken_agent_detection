//! Native Hermes `SQLite` encoding and message order.
//! Producer: NousResearch/hermes-agent@353b86cc2c9e45fda13f61134f2ad31352186f2f,
//! `persistence/sqlite/conversation/_store/messages.py` and `messages_sql.py`.
#![cfg(feature = "hermes")]

use std::fs;
use std::path::Path;

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, HermesConnector, ScanContext, ScanRoot,
    extract_tokens_for_agent,
};
use frankensqlite::params;
use serde_json::{Value, json};

fn database(path: &Path, native: bool) -> Connection {
    let conn = Connection::open(path.to_str().unwrap()).unwrap();
    let optional = if native {
        "id INTEGER PRIMARY KEY, reasoning_content TEXT,"
    } else {
        ""
    };
    conn.execute_batch(&format!(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
            parent_session_id TEXT, started_at REAL, ended_at REAL,
            end_reason TEXT, message_count INTEGER, tool_call_count INTEGER,
            input_tokens INTEGER, output_tokens INTEGER);
         CREATE TABLE messages (
            {optional} session_id TEXT, role TEXT, content TEXT, tool_calls TEXT,
            tool_name TEXT, tool_call_id TEXT, reasoning TEXT, timestamp REAL);
         INSERT INTO sessions (id, source, model) VALUES ('session', 'cli', 'hermes-model');"
    ))
    .unwrap();
    conn
}

fn append(conn: &Connection, role: &str, content: &str, calls: Option<&str>, timestamp: f64) {
    conn.execute_compat(
        "INSERT INTO messages (session_id,role,content,tool_calls,timestamp)
         VALUES ('session',?1,?2,?3,?4)",
        params![role, content, calls, timestamp],
    )
    .unwrap();
}

fn encoded(value: &Value) -> String {
    format!("\0json:{value}")
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_path_buf(),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_tool_calls_multimodal_messages_and_reasoning_keep_journal_order() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, true);
    let prompt = encoded(&json!([
        {"type":"text","text":"Inspect the build"},
        {"type":"image_url","image_url":{"url":"data:image/png;base64,opaque-image"}}
    ]));
    append(&writer, "user", &prompt, None, 1_700_000_020.0);
    let calls = json!([
        {"id":"call-1","type":"function","function":{
            "name":"terminal","arguments":"{\"command\":\"cargo check\",\"workdir\":\"/work/project\"}"
        }},
        {"id":"call-2","type":"function","function":{
            "name":"read_file","arguments":{"path":"/work/project/Cargo.toml"}
        }}
    ]).to_string();
    append(&writer, "assistant", "", Some(&calls), 1_700_000_010.0);
    let result = encoded(&json!([
        {"type":"text","text":"Build passed"},
        {"type":"input_audio","input_audio":{"data":"opaque-audio"},"text":"opaque caption"}
    ]));
    append(&writer, "tool", &result, None, 1_700_000_030.0);
    writer
        .execute("UPDATE messages SET tool_call_id='call-1',tool_name='terminal' WHERE id=3")
        .unwrap();
    append(&writer, "assistant", "Finished", None, 1_700_000_040.0);
    writer.execute("UPDATE messages SET reasoning='Checked the build',reasoning_content='Checked the build' WHERE id=4").unwrap();
    append(&writer, "assistant", "", None, 1_700_000_050.0);
    writer
        .execute("UPDATE messages SET reasoning_content='Native-only reasoning' WHERE id=5")
        .unwrap();
    drop(writer);
    let before = fs::read(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let connector = HermesConnector::new();
    let ctx = context(&path);
    let mut sources = connector.discover_source_files(&ctx).unwrap();
    // The engine may leave its WAL files beside a closed database.
    sources.retain(|source| source.role == DiscoveredSourceRole::SqliteDatabase);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, path);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/work/project"))
    );
    assert_eq!(conversation.messages.len(), 5);
    let messages = &conversation.messages;
    assert_eq!(messages[0].content, "Inspect the build");
    assert!(messages[0].created_at > messages[1].created_at);
    assert!(messages[1].content.contains("cargo check"));
    assert_eq!(messages[1].invocations.len(), 2);
    assert_eq!(
        messages[1].invocations[0].call_id.as_deref(),
        Some("call-1")
    );
    assert_eq!(
        messages[1].invocations[0].arguments.as_ref().unwrap()["workdir"],
        "/work/project"
    );
    let usage = extract_tokens_for_agent(
        "hermes",
        &messages[1].extra,
        &messages[1].content,
        &messages[1].role,
    );
    assert_eq!(usage.tool_call_count, 2);
    assert_eq!(messages[2].content, "Build passed");
    assert_eq!(messages[2].extra["tool_call_id"], "call-1");
    assert_eq!(
        messages[3].content,
        "Finished\n\n[reasoning]\nChecked the build"
    );
    assert_eq!(messages[4].content, "Native-only reasoning");
    assert_eq!(messages[4].extra["has_reasoning"], true);
    assert!(
        messages
            .iter()
            .enumerate()
            .all(|(i, msg)| msg.idx == i64::try_from(i).unwrap())
    );
    assert!(
        !serde_json::to_string(conversation)
            .unwrap()
            .contains("opaque")
    );
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(conversations).unwrap()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
}

#[test]
fn tagged_content_keeps_literal_json_and_escaped_sentinels_with_legacy_schema() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, false);
    let literal = r#"[{"type":"text","text":"literal JSON"}]"#;
    let escaped = "\0json:[an intentional literal]";
    for (timestamp, text) in [
        (1_700_000_001.0, literal.to_owned()),
        (1_700_000_002.0, encoded(&json!(escaped))),
        (1_700_000_003.0, "\0json:{malformed literal".into()),
        (
            1_700_000_004.0,
            encoded(&json!({"type":"text","text":"single block"})),
        ),
        (
            1_700_000_005.0,
            encoded(&json!([{"type":"image","source":{"data":"opaque"}}])),
        ),
    ] {
        append(&writer, "user", &text, None, timestamp);
    }
    let calls = json!([
        {"name":"read_file","id":"legacy","arguments":{"path":"/legacy/config.toml"}},
        {"id":"partial","function":{"name":"terminal","arguments":"{partial-json"}},
        {"function":{"arguments":"{}"}}
    ])
    .to_string();
    append(&writer, "assistant", "", Some(&calls), 1_700_000_006.0);
    drop(writer);
    let conversations = HermesConnector::new().scan(&context(&path)).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[0].content, literal);
    assert_eq!(messages[1].content, escaped);
    assert_eq!(messages[2].content, "\0json:{malformed literal");
    assert_eq!(messages[3].content, "single block");
    assert_eq!(messages[4].invocations.len(), 2);
    assert_eq!(
        messages[4].invocations[1].arguments,
        Some(json!("{partial-json"))
    );
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/legacy"))
    );
}

/// NousResearch/hermes-agent@678ac6ee32, conversation/_store/search.py:
/// default search includes compaction archives and suppresses rewinds and hidden rows.
#[test]
fn native_visibility_excludes_rewound_turns_and_hidden_scaffolding() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, true);
    writer
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN active INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE messages ADD COLUMN compacted INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN display_kind TEXT;
         INSERT INTO sessions (id, source) VALUES ('removed', 'cli');
         INSERT INTO messages (session_id, role, content, active, compacted, display_kind) VALUES
            ('session','user','rewound prompt',0,0,NULL),
            ('session','user','hidden context',1,0,'hidden'),
            ('session','user','original visible prompt',0,1,NULL),
            ('session','assistant','current reply',1,0,'text'),
            ('session','assistant','hidden archive',0,1,'hidden'),
            ('removed','user','abandoned session',0,0,NULL);",
        )
        .unwrap();
    let calls = json!([{"name":"terminal","arguments":{"workdir":"/discarded"}}]);
    append(
        &writer,
        "assistant",
        "",
        Some(&calls.to_string()),
        1_700_000_000.0,
    );
    writer
        .execute("UPDATE messages SET active=0 WHERE tool_calls IS NOT NULL")
        .unwrap();
    drop(writer);

    let conversations = HermesConnector::new().scan(&context(&path)).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(
        conversation.title.as_deref(),
        Some("original visible prompt")
    );
    assert!(conversation.workspace.is_none());
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|m| (m.idx, m.content.as_str()))
            .collect::<Vec<_>>(),
        [(0, "original visible prompt"), (1, "current reply")]
    );
}

#[test]
fn active_only_schema_skips_undone_turns_without_requiring_compaction_columns() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, false);
    writer
        .execute_batch(
            "ALTER TABLE messages ADD COLUMN active INTEGER NOT NULL DEFAULT 1;
         INSERT INTO messages (session_id, role, content, active) VALUES
            ('session', 'user', 'retained', 1), ('session', 'user', 'undone', 0);",
        )
        .unwrap();
    drop(writer);
    let conversations = HermesConnector::new().scan(&context(&path)).unwrap();
    assert_eq!(conversations.len(), 1);
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "retained");
}

/// NousResearch/hermes-agent@678ac6ee32, conversation/_store/sessions.py:
/// update_session_cwd and backfill_acp_session_cwd.
#[test]
fn session_workspace_uses_native_paths_before_visible_tool_calls() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, true);
    writer
        .execute_batch(
            r#"ALTER TABLE sessions ADD COLUMN cwd TEXT;
           ALTER TABLE sessions ADD COLUMN model_config TEXT;
           ALTER TABLE sessions ADD COLUMN git_repo_root TEXT;
           UPDATE sessions SET source='acp', cwd='/repo/subdir',
               model_config='{"cwd":"/stale"}', git_repo_root='/repo' WHERE id='session';
           INSERT INTO sessions (id, source, cwd, model_config, git_repo_root) VALUES
              ('older-acp', 'acp', NULL, '{"cwd":"/archive/old-acp"}', '/archive'),
              ('repo-only', 'cli', ' ', '{"cwd":"/ignore"}', '/repository'),
              ('malformed', 'acp', NULL, 'not JSON', NULL),
              ('chat', 'cli', '/chat-only', NULL, NULL);
           INSERT INTO messages (session_id, role, content)
              SELECT id, 'user', 'Question' FROM sessions;
           INSERT INTO messages (session_id, role, tool_calls)
              SELECT id, 'assistant', '[{"name":"terminal","arguments":{"workdir":"/other/tool"}}]'
              FROM sessions WHERE id <> 'chat';"#,
        )
        .unwrap();
    drop(writer);
    let sessions = HermesConnector::new().scan(&context(&path)).unwrap();
    let workspaces: std::collections::BTreeMap<_, _> = sessions
        .iter()
        .map(|conv| {
            (
                conv.external_id.as_deref().unwrap(),
                conv.workspace.as_deref().unwrap(),
            )
        })
        .collect();
    assert_eq!(workspaces.len(), 5);
    assert_eq!(workspaces["session"], Path::new("/repo/subdir"));
    assert_eq!(workspaces["older-acp"], Path::new("/archive/old-acp"));
    assert_eq!(workspaces["repo-only"], Path::new("/repository"));
    assert_eq!(workspaces["malformed"], Path::new("/other/tool"));
    assert_eq!(workspaces["chat"], Path::new("/chat-only"));
}
