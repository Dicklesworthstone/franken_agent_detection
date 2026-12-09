//! Grok Build agent-host sessions: `$GROK_HOME/agent-host/sessions/<id>/`
//! with `meta.json` and a `session.sqlite` of content-addressed blobs whose
//! root lists the model-context messages (root field 1).
#![cfg(feature = "grok-sqlite")]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, GrokConnector, NormalizedConversation, ScanContext, ScanRoot,
};
use frankensqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SESSION: &str = "00000000-1111-4222-8333-444444444444";
const OTHER: &str = "00000000-1111-4222-8333-555555555555";
const STAMPED_MS: i64 = 1_736_763_300_000; // Monday, Jan 13, 2025, 10:15 AM UTC

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 128 {
        bytes.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}
fn field(tag: u64, value: &[u8]) -> Vec<u8> {
    [
        varint(tag * 8 + 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}
fn hex(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}
fn insert(db: &Connection, bytes: &[u8]) -> [u8; 32] {
    let id: [u8; 32] = Sha256::digest(bytes).into();
    db.execute_compat(
        "INSERT INTO cursorDiskKV (key,value) VALUES (?1,?2)",
        params![format!("agentKv:blob:{}", hex(&id)), bytes],
    )
    .unwrap();
    id
}
fn item(db: &Connection, key: &str, value: &Value) {
    db.execute_compat(
        "INSERT INTO ItemTable (key,value) VALUES (?1,?2)",
        params![key, value.to_string()],
    )
    .unwrap();
}

fn grok_home(tmp: &Path) -> PathBuf {
    tmp.join(".grok")
}
fn session_dir(tmp: &Path, id: &str) -> PathBuf {
    grok_home(tmp).join("agent-host").join("sessions").join(id)
}

/// Write a session whose root lists `messages` in order; returns its directory.
fn write_session(tmp: &Path, id: &str, title: Option<&str>, messages: &[Value]) -> PathBuf {
    let dir = session_dir(tmp, id);
    fs::create_dir_all(&dir).unwrap();
    let db = Connection::open(dir.join("session.sqlite").to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
        .unwrap();
    db.execute("CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
        .unwrap();
    let mut root = Vec::new();
    for message in messages {
        let id = insert(&db, message.to_string().as_bytes());
        root.extend(field(1, &id));
    }
    // Unrelated root fields (the turn projection and workspace URI) are ignored.
    root.extend(field(9, b"file:///ignored"));
    let root_id = hex(&insert(&db, &root));
    item(
        &db,
        "agentHost:sessionManifest",
        &json!({"sessionId": id, "origin": "host-native", "latestRootBlobIdHex": root_id}),
    );
    item(
        &db,
        "agentHost:turnModel",
        &json!({"modelId": "grok-4.7", "parameters": [{"id": "reasoning_effort", "value": "high"}]}),
    );
    drop(db);
    let mut meta = json!({
        "schemaVersion": 1,
        "sessionId": id,
        "origin": "host-native",
        "createdAtMs": STAMPED_MS - 60_000,
        "updatedAtMs": STAMPED_MS + 120_000,
        "workspacePaths": ["/work/demo"],
        "latestRootBlobIdHex": root_id,
    });
    if let Some(title) = title {
        meta["title"] = json!(title);
    }
    fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    dir
}

fn transcript() -> Vec<Value> {
    vec![
        json!({"role": "system", "content": "You are an AI coding assistant."}),
        json!({"role": "user", "content": "<user_info>\nOS Version: linux\nWorkspace Path: /work/demo\n</user_info>"}),
        json!({"role": "user", "content": [
            {"type": "text", "text": "<system_reminder>\nAsk mode is active.\n</system_reminder>"},
            {"type": "text", "text": "<timestamp>Monday, Jan 13, 2025, 10:15 AM (UTC+0)</timestamp>\n<user_query>\nWhy is the build slow?\n</user_query>"}
        ]}),
        json!({"role": "assistant", "id": "a1", "content": [
            {"type": "reasoning", "text": "Look at the build log first."},
            {"type": "tool-call", "toolCallId": "call-1", "toolName": "Shell", "args": {"command": "make -n"}}
        ]}),
        json!({"role": "tool", "id": "t1", "content": [
            {"type": "tool-result", "toolCallId": "call-1", "toolName": "Shell", "result": "exit: 0\ncc -O2 main.c"}
        ]}),
        json!({"role": "assistant", "id": "a2", "content": [
            {"type": "text", "text": "The build recompiles every file."}
        ]}),
        json!({"role": "user", "content": "<system-reminder>\nBackground task \"42\" completed (exit code: 0).\n</system-reminder>"}),
    ]
}

fn ctx(tmp: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        tmp.join("cass-data"),
        vec![ScanRoot::local(grok_home(tmp))],
        since_ts,
    )
}

fn scan(tmp: &Path) -> Vec<NormalizedConversation> {
    GrokConnector::new().scan(&ctx(tmp, None)).unwrap()
}

#[test]
fn native_sessions_read_model_context_messages_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = write_session(tmp.path(), SESSION, Some("Slow build"), &transcript());

    let convs = scan(tmp.path());
    assert_eq!(convs.len(), 1);
    let conv = &convs[0];
    assert_eq!(conv.agent_slug, "grok");
    assert_eq!(conv.external_id.as_deref(), Some(SESSION));
    assert_eq!(conv.title.as_deref(), Some("Slow build"));
    assert_eq!(conv.workspace.as_deref(), Some(Path::new("/work/demo")));
    assert_eq!(conv.source_path, dir.join("session.sqlite"));
    assert_eq!(conv.started_at, Some(STAMPED_MS - 60_000));
    assert_eq!(conv.ended_at, Some(STAMPED_MS + 120_000));
    assert_eq!(conv.metadata["model"], "grok-4.7");
    assert_eq!(conv.metadata["grok_format"], "agent_host");
    assert_eq!(conv.metadata["grok_session_origin"], "host-native");

    let shape: Vec<(&str, Option<&str>, &str)> = conv
        .messages
        .iter()
        .map(|m| (m.role.as_str(), m.author.as_deref(), m.content.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            ("user", None, "Why is the build slow?"),
            (
                "assistant",
                Some("reasoning"),
                "Look at the build log first."
            ),
            ("assistant", None, "[Tool: Shell]"),
            ("tool", Some("Shell"), "exit: 0\ncc -O2 main.c"),
            ("assistant", None, "The build recompiles every file."),
            (
                "user",
                None,
                "<system-reminder>\nBackground task \"42\" completed (exit code: 0).\n</system-reminder>"
            ),
        ]
    );
    let idx: Vec<i64> = conv.messages.iter().map(|m| m.idx).collect();
    assert_eq!(idx, [0, 1, 2, 3, 4, 5]);
    assert_eq!(conv.messages[0].created_at, Some(STAMPED_MS));
    let call = &conv.messages[2].invocations[0];
    assert_eq!(call.name, "Shell");
    assert_eq!(call.kind, "tool");
    assert_eq!(call.call_id.as_deref(), Some("call-1"));
    assert_eq!(call.arguments, Some(json!({"command": "make -n"})));
    assert_eq!(conv.messages[3].extra["tool_call_id"], "call-1");
    assert_eq!(conv.messages[5].extra["is_simulated_msg"], true);
}

#[test]
fn untitled_sessions_take_the_first_real_query_as_title() {
    let tmp = tempfile::tempdir().unwrap();
    let mut messages = vec![
        json!({"role": "user", "content": "\n\nYour conversation was summarized due to context constraints."}),
    ];
    messages.extend(transcript());
    write_session(tmp.path(), SESSION, None, &messages);

    let conv = scan(tmp.path()).remove(0);
    assert_eq!(conv.title.as_deref(), Some("Why is the build slow?"));
    assert_eq!(conv.messages[0].extra["is_simulated_msg"], true);
}

#[test]
fn sessions_without_messages_are_skipped_but_still_discovered() {
    let tmp = tempfile::tempdir().unwrap();
    write_session(tmp.path(), SESSION, None, &[]);
    write_session(
        tmp.path(),
        OTHER,
        None,
        &[json!({"role": "system", "content": "system prompt only"})],
    );
    assert!(scan(tmp.path()).is_empty());

    let sources = GrokConnector::new()
        .discover_source_files(&ctx(tmp.path(), None))
        .unwrap();
    let mut roles: Vec<(String, DiscoveredSourceRole)> = sources
        .iter()
        .map(|s| {
            let rel = s.source_path.strip_prefix(tmp.path()).unwrap();
            (rel.display().to_string(), s.role)
        })
        .collect();
    roles.sort_by(|a, b| a.0.cmp(&b.0));
    let base = format!(".grok/agent-host/sessions/{SESSION}");
    let other = format!(".grok/agent-host/sessions/{OTHER}");
    assert_eq!(
        roles,
        [
            (
                format!("{base}/meta.json"),
                DiscoveredSourceRole::MetadataSidecar
            ),
            (
                format!("{base}/session.sqlite"),
                DiscoveredSourceRole::SqliteDatabase
            ),
            (
                format!("{other}/meta.json"),
                DiscoveredSourceRole::MetadataSidecar
            ),
            (
                format!("{other}/session.sqlite"),
                DiscoveredSourceRole::SqliteDatabase
            ),
        ]
    );
}

#[test]
fn discovery_covers_every_scanned_source() {
    let tmp = tempfile::tempdir().unwrap();
    write_session(tmp.path(), SESSION, None, &transcript());
    let ctx = ctx(tmp.path(), None);
    let discovered: Vec<PathBuf> = GrokConnector::new()
        .discover_source_files(&ctx)
        .unwrap()
        .into_iter()
        .map(|s| s.source_path)
        .collect();
    for conv in GrokConnector::new().scan(&ctx).unwrap() {
        assert!(discovered.contains(&conv.source_path));
    }
}

#[test]
fn a_damaged_session_fails_the_scan_after_healthy_sessions_are_delivered() {
    let tmp = tempfile::tempdir().unwrap();
    write_session(tmp.path(), SESSION, None, &transcript());
    let bad = write_session(tmp.path(), OTHER, None, &transcript());
    let db = Connection::open(bad.join("session.sqlite").to_str().unwrap()).unwrap();
    db.execute(
        "UPDATE cursorDiskKV SET value = CAST('{\"role\":\"user\",\"content\":\"tampered\"}' AS BLOB) \
         WHERE key = (SELECT key FROM cursorDiskKV ORDER BY key LIMIT 1)",
    )
    .unwrap();
    drop(db);

    let mut delivered = Vec::new();
    let result = GrokConnector::new().scan_with_callback(&ctx(tmp.path(), None), &mut |conv| {
        delivered.push(conv.external_id.unwrap());
        Ok(())
    });
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("digest mismatch"), "{error}");
    assert_eq!(delivered, [SESSION]);
}

#[test]
fn a_session_id_that_does_not_match_its_directory_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = write_session(tmp.path(), SESSION, None, &transcript());
    let meta = dir.join("meta.json");
    let text = fs::read_to_string(&meta).unwrap().replace(SESSION, OTHER);
    fs::write(&meta, text).unwrap();

    let error = format!(
        "{:#}",
        GrokConnector::new()
            .scan(&ctx(tmp.path(), None))
            .unwrap_err()
    );
    assert!(error.contains("does not match its directory"), "{error}");
}

#[test]
fn unchanged_sessions_are_skipped_by_incremental_scans() {
    let tmp = tempfile::tempdir().unwrap();
    write_session(tmp.path(), SESSION, None, &transcript());
    let future = chrono::Utc::now().timestamp_millis() + 3_600_000;
    let convs = GrokConnector::new()
        .scan(&ctx(tmp.path(), Some(future)))
        .unwrap();
    assert!(convs.is_empty());
    let past = chrono::Utc::now().timestamp_millis() - 3_600_000;
    let convs = GrokConnector::new()
        .scan(&ctx(tmp.path(), Some(past)))
        .unwrap();
    assert_eq!(convs.len(), 1);
}

#[test]
fn an_exact_session_directory_root_reads_only_that_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = write_session(tmp.path(), SESSION, None, &transcript());
    write_session(tmp.path(), OTHER, None, &transcript());
    let ctx = ScanContext::with_roots(
        tmp.path().join("cass-data"),
        vec![ScanRoot::local(dir.join("session.sqlite"))],
        None,
    );
    let ids: Vec<String> = GrokConnector::new()
        .scan(&ctx)
        .unwrap()
        .into_iter()
        .filter_map(|c| c.external_id)
        .collect();
    assert_eq!(ids, [SESSION]);
}
