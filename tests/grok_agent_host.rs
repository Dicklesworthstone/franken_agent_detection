//! Unified Grok Build stores keep the searchable transcript in root field 1.
#![cfg(feature = "grok-sqlite")]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, GrokConnector, NormalizedConversation, Origin, ScanContext,
    ScanRoot, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const FIRST: &str = "00000000-1111-4222-8333-444444444444";
const SECOND: &str = "00000000-1111-4222-8333-555555555555";
const THIRD: &str = "00000000-1111-4222-8333-666666666666";
const PROMPT_MS: i64 = 1_736_763_300_000;
const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

struct Session {
    dir: PathBuf,
    root_id: String,
    message_ids: Vec<String>,
}

impl Session {
    fn database(&self) -> PathBuf {
        self.dir.join("session.sqlite")
    }

    fn metadata(&self) -> PathBuf {
        self.dir.join("meta.json")
    }

    fn writer(&self) -> Connection {
        Connection::open(self.database().to_str().unwrap()).unwrap()
    }
}

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 128 {
        bytes.push(u8::try_from(value & 127).unwrap() | 128);
        value >>= 7;
    }
    bytes.push(u8::try_from(value).unwrap());
    bytes
}

fn field(tag: u64, value: &[u8]) -> Vec<u8> {
    [
        varint(tag * 8 + 2),
        varint(u64::try_from(value.len()).unwrap()),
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

fn blob(db: &Connection, bytes: &[u8]) -> [u8; 32] {
    let id: [u8; 32] = Sha256::digest(bytes).into();
    db.execute_compat(
        "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
        params![format!("agentKv:blob:{}", hex(&id)), bytes],
    )
    .unwrap();
    id
}

fn item(db: &Connection, key: &str, raw: &str) {
    db.execute_compat(
        "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
        params![key, raw],
    )
    .unwrap();
}

fn write_root(db: &Connection, id: &str, messages: &[Vec<u8>]) -> (String, Vec<String>) {
    let mut root = Vec::new();
    let mut message_ids = Vec::new();
    for message in messages {
        let hash = blob(db, message);
        root.extend(field(1, &hash));
        message_ids.push(hex(&hash));
    }
    // Field 8 deliberately supplies no assistant steps: using the Cursor
    // turn projection would lose every answer in this native store.
    if !messages.is_empty() {
        root.extend(field(8, &[]));
        root.extend(field(9, b"file:///not-the-workspace"));
    }
    let root_id = hex(&blob(db, &root));
    item(
        db,
        "agentHost:sessionManifest",
        &json!({"sessionId": id, "latestRootBlobIdHex": root_id}).to_string(),
    );
    (root_id, message_ids)
}

fn raw_session(home: &Path, id: &str, messages: &[Vec<u8>]) -> Session {
    let dir = home.join("agent-host/sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let db = Connection::open(dir.join("session.sqlite").to_str().unwrap()).unwrap();
    for table in ["ItemTable", "cursorDiskKV"] {
        db.execute(&format!(
            "CREATE TABLE {table} (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)"
        ))
        .unwrap();
    }
    let (root_id, message_ids) = write_root(&db, id, messages);
    item(
        &db,
        "agentHost:turnModel",
        &json!({"modelId": "grok-4.7", "parameters": []}).to_string(),
    );
    db.execute_compat(
        "INSERT INTO cursorDiskKV VALUES ('backgroundReplay:event:private', ?1)",
        params!["UNRELATED_BACKGROUND_SENTINEL"],
    )
    .unwrap();
    drop(db);
    fs::write(
        dir.join("meta.json"),
        json!({
            "schemaVersion": 1,
            "sessionId": id,
            "origin": "host-native",
            "title": "Build diagnosis",
            "createdAtMs": PROMPT_MS - 60_000,
            "updatedAtMs": PROMPT_MS + 120_000,
            "workspacePaths": ["/work/demo"],
            "latestRootBlobIdHex": root_id,
        })
        .to_string(),
    )
    .unwrap();
    Session {
        dir,
        root_id,
        message_ids,
    }
}

fn session(home: &Path, id: &str, messages: &[Value]) -> Session {
    raw_session(
        home,
        id,
        &messages
            .iter()
            .map(|v| v.to_string().into_bytes())
            .collect::<Vec<_>>(),
    )
}

fn minimal_messages() -> Vec<Value> {
    vec![
        json!({"role": "user", "content": "Explain the build"}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "It recompiles all files"}]}),
    ]
}

fn legacy_session(home: &Path) -> PathBuf {
    let directory = home.join("sessions/%2Flegacy/legacy-id");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("updates.jsonl"), format!("{}\n", json!({"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Legacy question"}}}}))).unwrap();
    directory
}

fn unlistable_native_store(home: &Path) -> PathBuf {
    let store = home.join("agent-host/sessions");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    // A damaged store produces a real enumeration error even when tests run
    // as root, where chmod-based permission fixtures remain readable.
    fs::write(&store, b"not a session directory").unwrap();
    assert!(fs::read_dir(&store).is_err());
    store
}

fn native_messages() -> Vec<Value> {
    vec![
        json!({"role": "system", "content": "SYSTEM_PROMPT_SENTINEL"}),
        json!({"role": "user", "content": "<user_info>ENVIRONMENT_SENTINEL</user_info>"}),
        json!({"role": "user", "content": [
            {"type": "text", "text": "<system_reminder>HARNESS_SENTINEL</system_reminder>"},
            {"type": "text", "text": "<timestamp>Monday, Jan 13, 2025, 10:15 AM (UTC+0)</timestamp>\n<user_query>Why is the build slow?</user_query>"}
        ]}),
        json!({"role": "assistant", "id": "reply-1", "content": [
            {"type": "reasoning", "text": "Inspect the build log"},
            {"type": "tool-call", "toolCallId": "call-1", "toolName": "Shell", "args": {"command": "make -n"}}
        ]}),
        json!({"role": "tool", "content": [
            {"type": "tool-result", "toolCallId": "call-1", "toolName": "Shell", "result": "cc -O2 main.c"}
        ]}),
        json!({"role": "assistant", "content": [{"type": "text", "text": "The build recompiles every file"}]}),
    ]
}

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since,
    )
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    GrokConnector::new().scan(&context(path, None)).unwrap()
}

fn metadata_update(session: &Session, mutate: impl FnOnce(&mut Value)) {
    let mut value: Value = serde_json::from_slice(&fs::read(session.metadata()).unwrap()).unwrap();
    mutate(&mut value);
    fs::write(session.metadata(), value.to_string()).unwrap();
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

fn make_old(session: &Session) {
    for entry in fs::read_dir(&session.dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            modified(&path, OLD);
        }
    }
}

#[test]
fn field_one_keeps_replies_reasoning_calls_results_and_native_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("custom-grok-home");
    let fixture = session(&home, FIRST, &native_messages());
    let conv = scan(&home).remove(0);
    assert_eq!(conv.external_id.as_deref(), Some(FIRST));
    assert_eq!(conv.agent_slug, "grok");
    assert_eq!(conv.source_path, fixture.database());
    assert_eq!(conv.title.as_deref(), Some("Build diagnosis"));
    assert_eq!(conv.workspace.as_deref(), Some(Path::new("/work/demo")));
    assert_eq!(conv.started_at, Some(PROMPT_MS - 60_000));
    assert_eq!(conv.ended_at, Some(PROMPT_MS + 120_000));
    assert_eq!(conv.metadata["model"], "grok-4.7");
    assert_eq!(conv.metadata["grok_format"], "agent_host");
    assert_eq!(conv.metadata["grok_session_origin"], "host-native");
    assert_eq!(conv.metadata["history_kind"], "model_context");
    assert_eq!(conv.metadata["history_complete"], false);
    assert_eq!(conv.messages[0].content, "Why is the build slow?");
    assert_eq!(conv.messages[0].created_at, Some(PROMPT_MS));
    assert_eq!(conv.messages[1].content, "Inspect the build log");
    assert_eq!(conv.messages[1].author.as_deref(), Some("reasoning"));
    let call = conv
        .messages
        .iter()
        .find(|m| !m.invocations.is_empty())
        .unwrap();
    assert_eq!(call.invocations[0].name, "Shell");
    assert_eq!(call.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        call.invocations[0].arguments,
        Some(json!({"command": "make -n"}))
    );
    let result = conv.messages.iter().find(|m| m.role == "tool").unwrap();
    assert_eq!(result.content, "cc -O2 main.c");
    assert_eq!(result.extra["tool_call_id"], "call-1");
    assert_eq!(
        conv.messages.last().unwrap().content,
        "The build recompiles every file"
    );
    assert!(
        conv.messages
            .iter()
            .enumerate()
            .all(|(i, m)| m.idx == i64::try_from(i).unwrap())
    );
    let serialized = serde_json::to_string(&conv).unwrap();
    for forbidden in [
        "SYSTEM_PROMPT_SENTINEL",
        "ENVIRONMENT_SENTINEL",
        "HARNESS_SENTINEL",
        "UNRELATED_BACKGROUND_SENTINEL",
    ] {
        assert!(!serialized.contains(forbidden));
    }
}

#[test]
fn experimental_tool_text_and_skill_wrappers_survive_normalization() {
    let temp = tempfile::tempdir().unwrap();
    session(
        temp.path(),
        FIRST,
        &[
            json!({"role": "user", "content": "Use the debugging skill"}),
            json!({"role": "assistant", "content": [
                {"type": "tool-call", "toolCallId": "skill-1", "toolName": "Skill", "args": {"skill": "debugging"}},
                {"type": "tool-call", "toolCallId": "run-1", "toolName": "Shell", "args": {"command": "true"}}
            ]}),
            json!({"role": "tool", "content": [
                {"type": "tool-result", "toolCallId": "skill-1", "toolName": "Skill", "result": null, "experimental_content": [{"type": "text", "text": "Expanded tool output"}]},
                {"type": "tool-result", "toolCallId": "run-1", "toolName": "Shell", "result": false}
            ]}),
        ],
    );
    let conv = scan(temp.path()).remove(0);
    let calls: Vec<_> = conv.messages.iter().flat_map(|m| &m.invocations).collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].name, "debugging");
    assert_eq!(calls[0].kind, "skill");
    assert_eq!(calls[0].raw_name.as_deref(), Some("Skill"));
    assert_eq!(calls[0].call_id.as_deref(), Some("skill-1"));
    let outputs: Vec<_> = conv.messages.iter().filter(|m| m.role == "tool").collect();
    assert!(outputs.iter().any(
        |m| m.content.contains("Expanded tool output") && m.extra["tool_call_id"] == "skill-1"
    ));
    assert!(
        outputs
            .iter()
            .any(|m| m.content == "false" && m.extra["tool_call_id"] == "run-1")
    );
    let count: u64 = conv
        .messages
        .iter()
        .filter_map(|m| m.extra["cass"]["tool_call_count"].as_u64())
        .sum();
    assert_eq!(count, 2, "tool results must not count calls again");
}

#[test]
fn structured_tool_results_with_their_own_type_field_remain_searchable() {
    let temp = tempfile::tempdir().unwrap();
    let output = json!({"type":"success","output":"Structured result sentinel","exitCode":0});
    session(
        temp.path(),
        FIRST,
        &[
            json!({"role":"assistant","content":[{"type":"tool-call","toolCallId":"structured-1","toolName":"Shell","args":{"command":"true"}}]}),
            json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"structured-1","toolName":"Shell","result":output}]}),
        ],
    );
    let conv = scan(temp.path()).remove(0);
    let result = conv
        .messages
        .iter()
        .find(|message| message.role == "tool")
        .unwrap();
    assert_eq!(result.extra["tool_call_id"], "structured-1");
    assert!(result.content.contains("Structured result sentinel"));
    let round_trip: Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(round_trip, output);
}

#[test]
fn generated_context_is_distinct_from_an_unwrapped_authored_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(
        temp.path(),
        FIRST,
        &[
            json!({"role": "user", "content": "<system-reminder>Background task completed</system-reminder>"}),
            json!({"role": "user", "content": "My plain unwrapped question"}),
            json!({"role": "assistant", "content": "A plain assistant reply"}),
        ],
    );
    metadata_update(&fixture, |meta| {
        meta.as_object_mut().unwrap().remove("title");
    });
    let conv = scan(temp.path()).remove(0);
    assert_eq!(conv.title.as_deref(), Some("My plain unwrapped question"));
    assert_eq!(conv.messages[0].role, "system");
    assert!(
        conv.messages[0]
            .content
            .contains("Background task completed")
    );
    assert_eq!(conv.messages[1].role, "user");
    assert_eq!(conv.messages[1].content, "My plain unwrapped question");
    assert_ne!(conv.messages[1].extra["is_simulated_msg"], true);
    assert_eq!(conv.messages[2].content, "A plain assistant reply");
}

#[test]
fn archived_migrated_sessions_keep_identity_and_explicit_partial_history() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(
        temp.path(),
        FIRST,
        &[
            json!({"role":"user","content":"Your conversation was summarized due to context constraints. Earlier work concerned the build."}),
            json!({"role":"user","content":"Continue investigating the build"}),
        ],
    );
    metadata_update(&fixture, |meta| {
        meta["origin"] = json!("migrated-from-renderer-cas");
        meta["isArchived"] = json!(true);
        meta.as_object_mut().unwrap().remove("title");
    });
    let conv = scan(temp.path()).remove(0);
    assert_eq!(conv.external_id.as_deref(), Some(FIRST));
    assert_eq!(
        conv.title.as_deref(),
        Some("Continue investigating the build")
    );
    assert_eq!(
        conv.metadata["grok_session_origin"],
        "migrated-from-renderer-cas"
    );
    assert_eq!(conv.metadata["is_archived"], true);
    assert_eq!(conv.metadata["history_complete"], false);
    assert_eq!(conv.messages[0].role, "system");
    assert_eq!(conv.messages[1].role, "user");
}

#[test]
fn a_wrapped_authored_prompt_can_quote_harness_tags_verbatim() {
    let temp = tempfile::tempdir().unwrap();
    let quoted = "<system-reminder>This is authored example text</system-reminder>";
    let fixture = session(
        temp.path(),
        FIRST,
        &[json!({"role":"user","content":[
            {"type":"text","text":"<system_reminder>Generated surrounding context</system_reminder>"},
            {"type":"text","text":format!("<user_query>{quoted}</user_query>")}
        ]})],
    );
    metadata_update(&fixture, |meta| {
        meta.as_object_mut().unwrap().remove("title");
    });
    let conv = scan(temp.path()).remove(0);
    assert_eq!(conv.messages.len(), 1);
    assert_eq!(conv.messages[0].role, "user");
    assert_eq!(conv.messages[0].content, quoted);
    assert_ne!(conv.messages[0].extra["is_simulated_msg"], true);
    assert_eq!(conv.title.as_deref(), Some(quoted));
}

#[test]
fn malformed_known_message_parts_cannot_certify_a_partial_conversation() {
    for malformed in [
        json!({"role":"user","content":[{"type":"text","text":17}]}),
        json!({"role":"assistant","content":[{"type":"text"}]}),
        json!({"role":"assistant","content":[{"type":"reasoning","text":null}]}),
        json!({"role":"assistant","content":[{"type":"tool-call","toolCallId":"missing-name","args":{}}]}),
        json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"malformed-text","toolName":"Shell","experimental_content":[{"type":"text","text":17}]}]}),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut messages = minimal_messages();
        messages.push(malformed.clone());
        session(temp.path(), FIRST, &messages);
        let mut delivered = 0;
        let result =
            GrokConnector::new().scan_with_callback(&context(temp.path(), None), &mut |_| {
                delivered += 1;
                Ok(())
            });
        assert!(result.is_err(), "{malformed}");
        assert_eq!(delivered, 0, "{malformed}");
    }
}

#[test]
fn corrupted_unreferenced_blobs_and_background_state_are_not_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let db = fixture.writer();
    db.execute_compat(
        "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
        params![
            format!("agentKv:blob:{}", "a".repeat(64)),
            b"CORRUPT_UNREFERENCED_SENTINEL".as_slice()
        ],
    )
    .unwrap();
    item(&db, "agentHost:checkpoints:unrelated", "not even JSON");
    drop(db);
    let convs = scan(temp.path());
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].messages.len(), 2);
    assert!(!serde_json::to_string(&convs).unwrap().contains("SENTINEL"));
}

#[test]
fn manifest_snapshot_wins_over_stale_metadata_and_missing_manifest_uses_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let db = fixture.writer();
    write_root(
        &db,
        FIRST,
        &[
            json!({"role": "assistant", "content": "New committed answer"})
                .to_string()
                .into_bytes(),
        ],
    );
    drop(db);
    let conv = scan(temp.path()).remove(0);
    assert_eq!(conv.messages.len(), 1);
    assert_eq!(conv.messages[0].content, "New committed answer");
    let db = fixture.writer();
    db.execute("DELETE FROM ItemTable WHERE key='agentHost:sessionManifest'")
        .unwrap();
    drop(db);
    let conv = scan(temp.path()).remove(0);
    assert_eq!(conv.messages[0].content, "Explain the build");
    assert_eq!(conv.messages[1].content, "It recompiles all files");
}

#[test]
fn invalid_present_manifests_never_fall_back_to_a_stale_root() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    for raw in [
        "{",
        "null",
        "{}",
        r#"{"latestRootBlobIdHex":17}"#,
        r#"{"latestRootBlobIdHex":"broken"}"#,
    ] {
        let db = fixture.writer();
        item(&db, "agentHost:sessionManifest", raw);
        drop(db);
        let mut emitted = 0;
        assert!(
            GrokConnector::new()
                .scan_with_callback(&context(temp.path(), None), &mut |_| {
                    emitted += 1;
                    Ok(())
                })
                .is_err(),
            "{raw}"
        );
        assert_eq!(emitted, 0, "{raw}");
    }
}

#[test]
fn item_budget_counts_utf8_bytes_even_when_sqlite_stores_text() {
    const LIMIT: usize = 1024 * 1024;
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let raw = json!({
        "sessionId": FIRST,
        "latestRootBlobIdHex": fixture.root_id,
        "padding": "λ".repeat(600_000),
    })
    .to_string();
    assert!(raw.chars().count() < LIMIT);
    assert!(raw.len() > LIMIT);
    let db = fixture.writer();
    item(&db, "agentHost:sessionManifest", &raw);
    let (characters, bytes): (i64, i64) = db.query_row_map(
        "SELECT length(value), length(CAST(value AS BLOB)) FROM ItemTable WHERE key='agentHost:sessionManifest'",
        params![],
        |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
    ).unwrap();
    assert!(usize::try_from(characters).unwrap() < LIMIT);
    assert!(usize::try_from(bytes).unwrap() > LIMIT);
    drop(db);
    let mut delivered = 0;
    let error = GrokConnector::new()
        .scan_with_callback(&context(temp.path(), None), &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 0);
    assert!(format!("{error:#}").contains("oversized"));
}

#[test]
fn corrupt_or_missing_referenced_blobs_fail_after_healthy_siblings_stream() {
    for missing in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let broken = session(temp.path(), FIRST, &minimal_messages());
        session(temp.path(), SECOND, &minimal_messages());
        let db = broken.writer();
        let key = format!("agentKv:blob:{}", broken.message_ids[1]);
        if missing {
            db.execute_compat("DELETE FROM cursorDiskKV WHERE key=?1", params![key])
                .unwrap();
        } else {
            db.execute_compat(
                "UPDATE cursorDiskKV SET value=?1 WHERE key=?2",
                params![b"tampered".as_slice(), key],
            )
            .unwrap();
        }
        drop(db);
        let ctx = context(temp.path(), None);
        let mut delivered = Vec::new();
        let error = GrokConnector::new()
            .scan_with_callback(&ctx, &mut |conv| {
                delivered.push(conv.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, [SECOND]);
        let error = format!("{error:#}");
        assert!(
            error.contains(if missing {
                "missing"
            } else {
                "digest mismatch"
            }),
            "{error}"
        );
        assert!(GrokConnector::new().scan(&ctx).is_err());
    }
}

#[test]
fn native_store_listing_failure_streams_healthy_stores_without_partial_success() {
    let temp = tempfile::tempdir().unwrap();
    let failed_home = temp.path().join("failed");
    let healthy_home = temp.path().join("healthy");
    let failed_store = unlistable_native_store(&failed_home);
    session(&healthy_home, SECOND, &minimal_messages());
    let connector = GrokConnector::new();
    for roots in [[&failed_home, &healthy_home], [&healthy_home, &failed_home]] {
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            roots
                .into_iter()
                .map(|path| ScanRoot::local(path.to_path_buf()))
                .collect(),
            None,
        );
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, [SECOND]);
        assert!(error.to_string().contains("1 selected session"));
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(format!("{error:#}").contains(failed_store.to_str().unwrap()));
        assert!(connector.scan(&ctx).is_err());
        assert!(connector.discover_source_files(&ctx).is_err());
    }
}

#[test]
fn native_selection_failures_preserve_an_earlier_legacy_source_error() {
    let temp = tempfile::tempdir().unwrap();
    let failed_home = temp.path().join("failed");
    let healthy_home = temp.path().join("healthy");
    unlistable_native_store(&failed_home);
    let legacy = legacy_session(&failed_home).join("updates.jsonl");
    session(&healthy_home, SECOND, &minimal_messages());
    let removed = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&removed);
    let to_remove = legacy.clone();
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(failed_home), ScanRoot::local(healthy_home)],
        None,
    )
    .with_progress_tick(Arc::new(move || {
        // The selected legacy file disappears before it can be opened.
        if !observed.swap(true, Ordering::SeqCst) {
            fs::remove_file(&to_remove).unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = GrokConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(removed.load(Ordering::SeqCst));
    assert_eq!(delivered, [SECOND]);
    assert!(error.to_string().contains("2 selected session"));
    assert!(format!("{error:#}").contains(legacy.to_str().unwrap()));
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn callback_cancellation_remains_immediate_with_pending_selection_failures() {
    let temp = tempfile::tempdir().unwrap();
    let failed_home = temp.path().join("failed");
    let healthy_home = temp.path().join("healthy");
    unlistable_native_store(&failed_home);
    for id in [SECOND, THIRD] {
        session(&healthy_home, id, &minimal_messages());
    }
    let parsed = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&parsed);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(failed_home), ScanRoot::local(healthy_home)],
        None,
    )
    .with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let mut delivered = 0;
    let error = GrokConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            anyhow::bail!("host cancelled the scan")
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert_eq!(parsed.load(Ordering::SeqCst), 1);
    assert!(format!("{error:#}").contains("host cancelled the scan"));
    assert!(!error.to_string().contains("could not be read"));
}

#[test]
fn malformed_message_json_is_retryable_but_json_whitespace_is_accepted() {
    let temp = tempfile::tempdir().unwrap();
    raw_session(
        temp.path(),
        FIRST,
        &[br#"{"role":"assistant","content": "#.to_vec()],
    );
    raw_session(
        temp.path(),
        SECOND,
        &[b" \n {\"role\":\"assistant\",\"content\":\"Whitespace is valid\"}\n".to_vec()],
    );
    let mut delivered = Vec::new();
    let result =
        GrokConnector::new().scan_with_callback(&context(temp.path(), None), &mut |conv| {
            delivered.push(conv);
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].external_id.as_deref(), Some(SECOND));
    assert_eq!(delivered[0].messages[0].content, "Whitespace is valid");
}

#[test]
fn empty_roots_are_valid_and_still_discoverable() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &[]);
    assert_eq!(fixture.root_id, hex(&Sha256::digest([])));
    assert!(scan(temp.path()).is_empty());
    let discovered = GrokConnector::new()
        .discover_source_files(&context(temp.path(), None))
        .unwrap();
    assert!(
        discovered
            .iter()
            .any(|s| s.source_path == fixture.database()
                && s.role == DiscoveredSourceRole::SqliteDatabase)
    );
    assert!(
        discovered
            .iter()
            .any(|s| s.source_path == fixture.metadata() && s.required_for_reconstruction)
    );
}

#[test]
fn unsupported_metadata_mismatched_identity_and_missing_metadata_require_retry() {
    for failure in ["version", "identity", "manifest", "missing"] {
        let temp = tempfile::tempdir().unwrap();
        let fixture = session(temp.path(), FIRST, &minimal_messages());
        match failure {
            "version" => metadata_update(&fixture, |meta| meta["schemaVersion"] = json!(99)),
            "identity" => metadata_update(&fixture, |meta| meta["sessionId"] = json!(SECOND)),
            "manifest" => {
                let db = fixture.writer();
                item(
                    &db,
                    "agentHost:sessionManifest",
                    &json!({
                        "sessionId": SECOND,
                        "latestRootBlobIdHex": fixture.root_id,
                    })
                    .to_string(),
                );
            }
            _ => fs::remove_file(fixture.metadata()).unwrap(),
        }
        assert!(
            GrokConnector::new()
                .scan(&context(&fixture.database(), None))
                .is_err(),
            "{failure}"
        );
    }
}

#[test]
fn callback_failure_stops_delivery_without_becoming_a_source_error() {
    let temp = tempfile::tempdir().unwrap();
    for id in [FIRST, SECOND, THIRD] {
        session(temp.path(), id, &minimal_messages());
    }
    let mut delivered = 0;
    let error = GrokConnector::new()
        .scan_with_callback(&context(temp.path(), None), &mut |_| {
            delivered += 1;
            anyhow::bail!("host cancelled the scan")
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert!(format!("{error:#}").contains("host cancelled the scan"));
    assert!(!error.to_string().contains("could not be read"));
}

#[test]
fn exact_native_events_keep_scope_even_with_stale_timestamps() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("renamed-home");
    let selected = session(&home, FIRST, &minimal_messages());
    session(&home, SECOND, &minimal_messages());
    make_old(&selected);
    for path in [
        selected.database(),
        selected.metadata(),
        sidecar(&selected.database(), "-wal"),
        sidecar(&selected.database(), "-shm"),
        sidecar(&selected.database(), "-journal"),
    ] {
        let root = ScanRoot::local(path.clone()).with_rewrite("/work", "/mapped");
        let ctx = ScanContext::with_roots(home.clone(), vec![root], Some(i64::MAX));
        let discovered = GrokConnector::new().discover_source_files(&ctx).unwrap();
        assert!(discovered.iter().all(|s| s.scan_root == path));
        let convs = GrokConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1, "{}", path.display());
        assert_eq!(convs[0].external_id.as_deref(), Some(FIRST));
        assert_eq!(
            convs[0].workspace.as_deref(),
            Some(Path::new("/mapped/demo"))
        );
        assert_eq!(
            convs[0].metadata["cass"]["workspace_original"],
            "/work/demo"
        );
        assert!(
            discovered
                .iter()
                .any(|s| s.source_path == convs[0].source_path)
        );
    }
}

#[test]
fn directory_scopes_and_missing_selections_do_not_import_other_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("custom-grok-home");
    let selected = session(&home, FIRST, &minimal_messages());
    session(&home, SECOND, &minimal_messages());
    for path in [
        &home,
        &home.join("agent-host"),
        &home.join("agent-host/sessions"),
    ] {
        assert_eq!(scan(path).len(), 2, "{}", path.display());
    }
    assert_eq!(scan(&selected.dir).len(), 1);
    for path in [
        selected.dir.join("unrelated.json"),
        home.join("agent-host/sessions")
            .join(THIRD)
            .join("session.sqlite"),
        temp.path().join("missing-home"),
    ] {
        let ctx = ScanContext::with_roots(home.clone(), vec![ScanRoot::local(path)], None);
        assert!(GrokConnector::new().scan(&ctx).unwrap().is_empty());
        assert!(
            GrokConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn a_foreign_uuid_sqlite_store_is_not_claimed_without_grok_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let foreign = temp.path().join("pi-sessions").join(FIRST);
    fs::create_dir_all(&foreign).unwrap();
    let database = foreign.join("session.sqlite");
    let db = Connection::open(database.to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE session (id TEXT PRIMARY KEY)")
        .unwrap();
    drop(db);
    for path in [&foreign, &database] {
        let ctx = context(path, None);
        assert!(GrokConnector::new().scan(&ctx).unwrap().is_empty());
        assert!(
            GrokConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn native_only_data_directories_are_selected_without_legacy_history() {
    const CHILD: &str = "FAD_GROK_AGENT_HOST_DEFAULT_ROOT";
    if let Some(home) = std::env::var_os(CHILD).map(PathBuf::from) {
        let ctx = ScanContext::local_default(home, None);
        let connector = GrokConnector::new();
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some(FIRST));
        assert!(
            connector
                .discover_source_files(&ctx)
                .unwrap()
                .iter()
                .any(|source| source.source_path == convs[0].source_path)
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("native-only-home");
    session(&home, FIRST, &minimal_messages());
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_only_data_directories_are_selected_without_legacy_history",
        ])
        .env(CHILD, &home)
        .env_remove("GROK_HOME")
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
fn default_legacy_scopes_never_import_unrelated_native_home_sessions() {
    const CHILD: &str = "FAD_GROK_AGENT_HOST_LEGACY_SCOPE";
    if let Some(legacy_home) = std::env::var_os(CHILD).map(PathBuf::from) {
        let directory = legacy_home.join("sessions/%2Flegacy/legacy-id");
        for scope in [
            directory.join("updates.jsonl"),
            directory,
            legacy_home.join("sessions"),
        ] {
            let ctx = ScanContext::local_default(scope.clone(), None);
            let connector = GrokConnector::new();
            let convs = connector.scan(&ctx).unwrap();
            assert_eq!(convs.len(), 1, "{}", scope.display());
            assert_eq!(convs[0].external_id.as_deref(), Some("legacy-id"));
            assert!(
                connector
                    .discover_source_files(&ctx)
                    .unwrap()
                    .iter()
                    .all(|source| source.source_path.starts_with(&legacy_home))
            );
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let default_home = temp.path().join("default-home");
    session(&default_home.join(".grok"), FIRST, &minimal_messages());
    let legacy_home = temp.path().join("selected-legacy/.grok");
    legacy_session(&legacy_home);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "default_legacy_scopes_never_import_unrelated_native_home_sessions",
        ])
        .env(CHILD, &legacy_home)
        .env("HOME", &default_home)
        .env("USERPROFILE", &default_home)
        .env_remove("GROK_HOME")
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
fn native_scoping_preserves_the_legacy_grok_home_override_precedence() {
    const CHILD: &str = "FAD_GROK_AGENT_HOST_OVERRIDE_SCOPE";
    if let Some(selected) = std::env::var_os(CHILD).map(PathBuf::from) {
        let connector = GrokConnector::new();
        let ctx = ScanContext::local_default(selected.clone(), None);
        // A generic legacy-only .grok context follows the explicit override.
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some(FIRST));
        // Native contexts are scoped even when an environment default exists.
        session(&selected, SECOND, &minimal_messages());
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 2);
        assert!(
            convs
                .iter()
                .all(|conv| conv.external_id.as_deref() != Some(FIRST))
        );
        assert!(
            convs
                .iter()
                .any(|conv| conv.external_id.as_deref() == Some(SECOND))
        );
        assert!(
            convs
                .iter()
                .any(|conv| conv.external_id.as_deref() == Some("legacy-id"))
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let configured = temp.path().join("configured");
    session(&configured, FIRST, &minimal_messages());
    let selected = temp.path().join("other/.grok");
    legacy_session(&selected);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_scoping_preserves_the_legacy_grok_home_override_precedence",
        ])
        .env(CHILD, &selected)
        .env("GROK_HOME", &configured)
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
fn direct_remote_and_transport_mapped_sqlite_sources_remain_unread() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    for root in [
        ScanRoot::remote(temp.path().to_path_buf(), Origin::remote("host"), None),
        ScanRoot::remote(fixture.database(), Origin::remote("host"), None),
        ScanRoot::remote(temp.path().to_path_buf(), Origin::remote("host"), None)
            .with_mirrored_source_path("~/.grok"),
        ScanRoot::local(temp.path().to_path_buf()).with_mirrored_source_path("~/.grok"),
    ] {
        let ctx = ScanContext::with_roots(fixture.dir.clone(), vec![root], None);
        assert!(GrokConnector::new().scan(&ctx).unwrap().is_empty());
        assert!(
            GrokConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn native_and_legacy_layouts_coexist_without_duplicate_conversations() {
    let temp = tempfile::tempdir().unwrap();
    session(temp.path(), FIRST, &minimal_messages());
    legacy_session(temp.path());
    let convs = scan(temp.path());
    assert_eq!(convs.len(), 2);
    assert!(
        convs
            .iter()
            .any(|c| c.external_id.as_deref() == Some(FIRST))
    );
    assert!(
        convs
            .iter()
            .any(|c| c.external_id.as_deref() == Some("legacy-id")
                && c.messages[0].content == "Legacy question")
    );
}

#[test]
fn overlapping_scopes_choose_the_specific_owner_before_freshness_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let selected = session(temp.path(), FIRST, &minimal_messages());
    let sibling = session(temp.path(), SECOND, &minimal_messages());
    make_old(&selected);
    make_old(&sibling);
    let broad = ScanRoot::local(temp.path().to_path_buf()).with_rewrite("/work", "/broad");
    let event = ScanRoot::local(selected.metadata()).with_rewrite("/work", "/exact");
    for roots in [
        vec![broad.clone(), event.clone()],
        vec![event.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(i64::MAX));
        let sources = GrokConnector::new().discover_source_files(&ctx).unwrap();
        assert!(sources.iter().all(|s| s.scan_root == event.path));
        let convs = GrokConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].workspace.as_deref(),
            Some(Path::new("/exact/demo"))
        );
    }
}

#[cfg(unix)]
#[test]
fn directory_aliases_share_identity_and_exact_source_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let fixture = session(&home, FIRST, &minimal_messages());
    let alias = temp.path().join("session-alias");
    std::os::unix::fs::symlink(&fixture.dir, &alias).unwrap();
    let event = alias.join("meta.json");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(home),
            ScanRoot::local(event.clone()).with_rewrite("/work", "/alias"),
        ],
        None,
    );
    let sources = GrokConnector::new().discover_source_files(&ctx).unwrap();
    assert!(sources.iter().all(|s| s.scan_root == event));
    let convs = GrokConnector::new().scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].external_id.as_deref(), Some(FIRST));
    assert_eq!(
        convs[0].workspace.as_deref(),
        Some(Path::new("/alias/demo"))
    );
}

#[test]
fn wal_only_commits_refresh_the_complete_transcript_without_writing_sources() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let db = fixture.writer();
    let mode: String = db
        .query_row_map("PRAGMA journal_mode=WAL", params![], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    item(&db, "agentHost:listingProjection", "{}");
    let wal = sidecar(&fixture.database(), "-wal");
    assert!(wal.is_file());
    make_old(&fixture);
    let ctx = context(temp.path(), Some(SINCE));
    assert!(GrokConnector::new().scan(&ctx).unwrap().is_empty());
    write_root(
        &db,
        FIRST,
        &[
            json!({"role":"user","content":"Explain the build"})
                .to_string()
                .into_bytes(),
            json!({"role":"assistant","content":"Corrected answer from the WAL"})
                .to_string()
                .into_bytes(),
        ],
    );
    modified(&fixture.database(), OLD);
    modified(&wal, NEW);
    let before = (
        fs::read(fixture.database()).unwrap(),
        fs::read(&wal).unwrap(),
        fs::read(fixture.metadata()).unwrap(),
    );
    let sources = GrokConnector::new().discover_source_files(&ctx).unwrap();
    assert!(
        sources
            .iter()
            .any(|s| s.source_path == wal && s.required_for_reconstruction)
    );
    let convs = GrokConnector::new().scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].messages.len(), 2);
    assert_eq!(
        convs[0].messages[1].content,
        "Corrected answer from the WAL"
    );
    assert_eq!(fs::read(fixture.database()).unwrap(), before.0);
    assert_eq!(fs::read(&wal).unwrap(), before.1);
    assert_eq!(fs::read(fixture.metadata()).unwrap(), before.2);
}

#[test]
fn metadata_changes_refresh_old_databases_but_shm_changes_do_not() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    make_old(&fixture);
    let shm = sidecar(&fixture.database(), "-shm");
    fs::write(&shm, []).unwrap();
    modified(&shm, NEW);
    let ctx = context(temp.path(), Some(SINCE));
    assert!(GrokConnector::new().scan(&ctx).unwrap().is_empty());
    fs::remove_file(&shm).unwrap();
    metadata_update(&fixture, |meta| meta["title"] = json!("Renamed session"));
    modified(&fixture.metadata(), NEW);
    let convs = GrokConnector::new().scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);
    assert_eq!(convs[0].title.as_deref(), Some("Renamed session"));
}

#[test]
fn metadata_changes_after_selection_request_retry_before_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let metadata = fixture.metadata();
    let changed = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&changed);
    let ctx = context(temp.path(), None).with_progress_tick(Arc::new(move || {
        if !observed.swap(true, Ordering::SeqCst) {
            let mut meta: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
            meta["title"] = json!("changed during scan");
            fs::write(&metadata, meta.to_string()).unwrap();
        }
    }));
    let mut delivered = 0;
    let error = GrokConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert!(changed.load(Ordering::SeqCst));
    assert_eq!(delivered, 0);
    assert!(format!("{error:#}").contains("changed"));
}

#[test]
fn metadata_changes_during_delivery_request_retry_without_completion_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    let connector = GrokConnector::new();
    assert!(!connector.supports_source_boundaries());
    let mut delivered = 0;
    let error = connector
        .scan_with_source_boundaries(
            &context(temp.path(), None),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("native DB sources cannot use incomplete receipts")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("a WAL can appear after a database-only receipt")
                }),
            },
            &mut |_| {
                delivered += 1;
                metadata_update(&fixture, |meta| {
                    meta["title"] = json!("changed during delivery")
                });
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert!(format!("{error:#}").contains("changed"));
}

#[test]
fn exclusions_reject_database_metadata_and_all_sidecars_before_parsing() {
    let temp = tempfile::tempdir().unwrap();
    let fixture = session(temp.path(), FIRST, &minimal_messages());
    fs::write(fixture.database(), [0x5a_u8; 4096]).unwrap();
    assert!(
        GrokConnector::new()
            .scan(&context(&fixture.database(), None))
            .is_err()
    );
    let mut blocked = vec![fixture.dir.clone(), fixture.metadata()];
    blocked.extend(
        ["", "-wal", "-shm", "-journal"].map(|suffix| sidecar(&fixture.database(), suffix)),
    );
    #[cfg(unix)]
    {
        let alias = temp.path().join("session-alias");
        std::os::unix::fs::symlink(&fixture.dir, &alias).unwrap();
        blocked.extend(
            ["", "-wal", "-shm", "-journal"]
                .map(|suffix| sidecar(&alias.join("session.sqlite"), suffix)),
        );
    }
    for path in blocked {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "native_exclusion_child"])
            .env("FAD_GROK_AGENT_HOST_EXCLUSION", fixture.database())
            .env("CASS_EXCLUDE_PATHS", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn native_exclusion_child() {
    let Some(path) = std::env::var_os("FAD_GROK_AGENT_HOST_EXCLUSION").map(PathBuf::from) else {
        return;
    };
    let connector = GrokConnector::new();
    let ctx = context(&path, None);
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}
