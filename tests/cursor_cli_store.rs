//! The CLI resumes this content-addressed store without any Agent transcript.
//! Native text DAG from xhluca/cursor-session-interoperability/docs/format.md.
#![cfg(feature = "cursor")]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, CursorConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
};
use frankensqlite::params;
use serde_json::json;
use sha2::{Digest, Sha256};

const SESSION: &str = "00000000-1111-4222-8333-444444444444";
const BUCKET: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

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
fn stamp(tag: u64, ms: u64) -> Vec<u8> {
    [varint(tag * 8), varint(ms)].concat()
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
        "INSERT INTO blobs (id,data) VALUES (?1,?2)",
        params![hex(&id), bytes],
    )
    .unwrap();
    id
}
fn fixture(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)")
        .unwrap();
    db.execute("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB)")
        .unwrap();
    let user = insert(
        &db,
        &[
            field(1, b"Recover this question"),
            stamp(25, 1_700_000_000_000),
        ]
        .concat(),
    );
    let reasoning = insert(
        &db,
        &field(
            3,
            &[
                field(1, b"Inspect the history"),
                stamp(4, 1_700_000_001_000),
            ]
            .concat(),
        ),
    );
    let answer = insert(&db, &answer());
    let agent = [field(1, &user), field(2, &reasoning), field(2, &answer)].concat();
    let turn = insert(&db, &agent);
    let index = insert(&db, &field(1, &turn));
    let context = insert(&db, br#"{"role":"user","content":"PRIVATE_CONTEXT"}"#);
    let root = insert(
        &db,
        &[
            field(1, &context),
            field(8, &index),
            field(9, b"file:///original/work%20tree"),
        ]
        .concat(),
    );
    let meta=json!({"agentId":SESSION,"name":"Resume this work","latestRootBlobId":hex(&root),"blobEncryptionKey":"NEVER_INDEX_KEYS"}).to_string();
    db.execute_compat(
        "INSERT INTO meta VALUES ('0',?1)",
        params![hex(meta.as_bytes())],
    )
    .unwrap();
    insert(
        &db,
        br#"{"role":"assistant","content":"UNREFERENCED_BLOB"}"#,
    );
    db
}
fn answer() -> Vec<u8> {
    field(
        1,
        &[
            field(1, b"The original answer"),
            stamp(2, 1_700_000_002_000),
        ]
        .concat(),
    )
}
fn path(root: &Path) -> PathBuf {
    root.join(".cursor/chats")
        .join(BUCKET)
        .join(SESSION)
        .join("store.db")
}
fn ctx(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.join("unused"),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

#[test]
fn store_only_sessions_follow_the_active_root_and_preserve_original_order_and_times() {
    let temp = tempfile::tempdir().unwrap();
    let db = path(temp.path());
    drop(fixture(&db));
    for selected in [
        temp.path().to_owned(),
        db.clone(),
        db.with_file_name("store.db-wal"),
        db.parent().unwrap().to_owned(),
    ] {
        let ctx = ctx(&selected);
        let files = CursorConnector::new().discover_source_files(&ctx).unwrap();
        assert!(
            files
                .iter()
                .any(|f| f.role == DiscoveredSourceRole::SqliteDatabase && f.source_path == db)
        );
        let conv = CursorConnector::new().scan(&ctx).unwrap().pop().unwrap();
        assert_eq!(conv.external_id.as_deref(), Some(SESSION));
        assert_eq!(conv.title.as_deref(), Some("Resume this work"));
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/original/work tree"))
        );
        assert_eq!(
            conv.messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            [
                "Recover this question",
                "Inspect the history",
                "The original answer"
            ]
        );
        assert_eq!(conv.messages[1].author.as_deref(), Some("reasoning"));
        assert_eq!(conv.started_at, Some(1_700_000_000_000));
        assert_eq!(conv.ended_at, Some(1_700_000_002_000));
        assert!(
            !serde_json::to_string(&conv)
                .unwrap()
                .contains("NEVER_INDEX_KEYS")
        );
    }
}

#[test]
fn native_transcripts_own_matching_sessions_and_broken_selected_blobs_require_retry() {
    let temp = tempfile::tempdir().unwrap();
    let db = path(temp.path());
    let writer = fixture(&db);
    let transcripts = temp
        .path()
        .join(".cursor/projects/project/agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let file = transcripts.join(format!("{SESSION}.jsonl"));
    fs::write(&file, r#"{"role":"user","content":"Readable export"}"#).unwrap();
    let connector = CursorConnector::new();
    let conversations = connector.scan(&ctx(temp.path())).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, file);
    writer
        .execute_compat(
            "DELETE FROM blobs WHERE id=?1",
            params![hex(&Sha256::digest(answer()))],
        )
        .unwrap();
    let mut count = 0;
    let error = connector
        .scan_with_callback(&ctx(&db), &mut |_| {
            count += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(count, 0);
    assert!(format!("{error:#}").contains("selected Cursor history blob"));
}

#[test]
fn copied_cli_sessions_retain_origin_and_do_not_import_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let transport = temp.path().join("copy");
    let db = transport.join("store.db");
    drop(fixture(&db));
    let root = ScanRoot::remote(transport.clone(), Origin::remote("laptop"), None)
        .with_mirrored_source_path(format!(
            "/Users/me/.cursor/chats/{BUCKET}/{SESSION}/store.db"
        ));
    let ctx = ScanContext::with_roots(temp.path().to_owned(), vec![root], None);
    let conversations = CursorConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["origin"]["source_id"], "laptop");
    assert_eq!(conversations[0].source_path, db);
}

#[test]
fn damaged_digests_and_foreign_stores_do_not_produce_conversations() {
    let tmp = tempfile::tempdir().unwrap();
    let path = path(tmp.path());
    let writer = fixture(&path);
    writer
        .execute_compat(
            "UPDATE blobs SET data=?1 WHERE id=?2",
            params![
                field(1, &field(1, b"incorrect replacement")),
                hex(&Sha256::digest(answer()))
            ],
        )
        .unwrap();
    let error = CursorConnector::new().scan(&ctx(&path)).unwrap_err();
    assert!(format!("{error:#}").contains("digest mismatch"));
    let foreign = tmp.path().join("store.db");
    let db = Connection::open(foreign.to_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TABLE meta(name TEXT, description TEXT);
         CREATE TABLE blobs(key TEXT, contents BLOB);",
    )
    .unwrap();
    assert!(
        CursorConnector::new()
            .scan(&ctx(&foreign))
            .unwrap()
            .is_empty()
    );
    assert!(
        CursorConnector::new()
            .scan(&ctx(&foreign))
            .unwrap()
            .is_empty()
    );
    assert!(
        CursorConnector::new()
            .discover_source_files(&ctx(&foreign))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn empty_and_malformed_twin_transcripts_fall_back_to_the_native_db_even_when_old() {
    let tmp = tempfile::tempdir().unwrap();
    let db = path(tmp.path());
    drop(fixture(&db));
    let dir = tmp
        .path()
        .join(".cursor/projects/project/agent-transcripts");
    fs::create_dir_all(&dir).unwrap();
    let twin = dir.join(format!("{SESSION}.jsonl"));
    for contents in ["", "torn metadata\n", "{\"type\":\"turn_ended\"}\n"] {
        fs::write(&twin, contents).unwrap();
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_650_000_000);
        fs::File::open(&twin).unwrap().set_modified(old).unwrap();
        for since in [None, Some(1_650_000_100_000)] {
            let mut context = ctx(tmp.path());
            context.since_ts = since;
            let connector = CursorConnector::new();
            let conversations = connector.scan(&context).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, db);
            assert!(
                connector
                    .discover_source_files(&context)
                    .unwrap()
                    .iter()
                    .any(|s| s.source_path == db)
            );
        }
    }
    fs::write(&twin, r#"{"role":"user","content":"Real export"}"#).unwrap();
    fs::write(&db, b"corrupt secondary database").unwrap();
    let connector = CursorConnector::new();
    let all = ctx(tmp.path());
    assert_eq!(connector.scan(&all).unwrap()[0].source_path, twin);
    assert!(
        !connector
            .discover_source_files(&all)
            .unwrap()
            .iter()
            .any(|s| s.source_path == db)
    );
}

#[test]
fn thirty_two_byte_inline_user_messages_are_not_mistaken_for_missing_digests() {
    let tmp = tempfile::tempdir().unwrap();
    let db = path(tmp.path());
    let writer = fixture(&db);
    let text = "A thirty byte inline question!";
    let user = field(1, text.as_bytes());
    assert_eq!(user.len(), 32);
    let turn = field(1, &user);
    let root = insert(&writer, &field(8, &field(1, &turn)));
    let meta = json!({"agentId":SESSION,"latestRootBlobId":hex(&root)}).to_string();
    writer
        .execute_compat(
            "UPDATE meta SET value=?1 WHERE key='0'",
            params![hex(meta.as_bytes())],
        )
        .unwrap();
    let result = CursorConnector::new().scan(&ctx(&db)).unwrap();
    assert_eq!(result[0].messages[0].content, text);
}

fn select_turns(db: &Connection, turns: &[Vec<u8>]) {
    let root = insert(db, &turns.concat());
    let meta = json!({"agentId":SESSION, "latestRootBlobId":hex(&root)}).to_string();
    db.execute_compat(
        "UPDATE meta SET value=?1 WHERE key='0'",
        params![hex(meta.as_bytes())],
    )
    .unwrap();
}

#[test]
fn shell_mode_only_sessions_keep_commands_both_output_streams_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = path(tmp.path());
    let db = fixture(&path);
    let command = insert(&db, &field(1, b"cargo check"));
    let output = insert(
        &db,
        &[
            field(1, b"checking crate"),
            field(2, b"compile error"),
            stamp(3, 101),
        ]
        .concat(),
    );
    let turn = insert(
        &db,
        &field(2, &[field(1, &command), field(2, &output)].concat()),
    );
    let cmd2 = insert(&db, &field(1, b"true"));
    let silent = insert(&db, &[]);
    let turn2 = insert(
        &db,
        &field(2, &[field(1, &cmd2), field(2, &silent)].concat()),
    );
    let cmd3 = insert(&db, &field(1, b"build in progress"));
    let pending = insert(&db, &field(2, &field(1, &cmd3)));
    select_turns(
        &db,
        &[field(8, &turn), field(8, &turn2), field(8, &pending)],
    );

    let conversation = CursorConnector::new()
        .scan(&ctx(&path))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(conversation.title.as_deref(), Some("cargo check"));
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect::<Vec<_>>(),
        [
            ("user", "cargo check"),
            ("tool", "checking crate\ncompile error"),
            ("user", "true"),
            ("tool", "Shell exited with code 0"),
            ("user", "build in progress")
        ]
    );
    assert_eq!(conversation.messages[1].extra["exit_code"], 101);
    assert_eq!(conversation.messages[3].extra["exit_code"], 0);
    assert!(
        conversation
            .messages
            .iter()
            .all(|m| m.invocations.is_empty())
    );

    db.execute_compat("DELETE FROM blobs WHERE id=?1", params![hex(&output)])
        .unwrap();
    let error = CursorConnector::new().scan(&ctx(&path)).unwrap_err();
    assert!(format!("{error:#}").contains("missing selected Cursor history blob"));
}

fn tool_step(db: &Connection, tag: u64, args: &[u8], result: Option<Vec<u8>>, id: &str) -> Vec<u8> {
    let mut call = field(1, args);
    if let Some(result) = result {
        call.extend(field(2, &result));
    }
    let envelope = [
        field(tag, &call),
        field(57, id.as_bytes()),
        stamp(59, 1_700_000_001_000),
        stamp(60, 1_700_000_002_000),
        field(54, b"HIDDEN_HOOK"),
    ]
    .concat();
    field(2, &insert(db, &field(2, &envelope)))
}

#[test]
fn agent_tool_steps_keep_arguments_linked_results_and_pending_calls() {
    let tmp = tempfile::tempdir().unwrap();
    let path = path(tmp.path());
    let db = fixture(&path);
    let read_content = insert(&db, b"referenced read result");
    let read = tool_step(
        &db,
        8,
        &[field(1, b"src/lib.rs"), stamp(2, 2), stamp(3, 4)].concat(),
        Some(field(1, &field(10, &read_content))),
        "read-id",
    );
    let shell = tool_step(
        &db,
        1,
        &[field(1, b"cargo test"), field(2, b"/work")].concat(),
        Some(field(
            2,
            &[
                stamp(3, 9),
                field(5, b"old output"),
                field(9, b"combined failure"),
            ]
            .concat(),
        )),
        "shell-id",
    );
    let edit = tool_step(
        &db,
        12,
        &field(1, b"src/lib.rs"),
        Some(field(
            1,
            &[
                field(5, b"visible diff"),
                field(6, b"HIDDEN_BEFORE"),
                field(7, b"HIDDEN_AFTER"),
            ]
            .concat(),
        )),
        "edit-id",
    );
    let pending = tool_step(&db, 1, &field(1, b"cargo build"), None, "pending-id");
    let unknown = tool_step(&db, 99, &field(1, b"HIDDEN_UNKNOWN"), None, "unknown-id");
    let turn = insert(
        &db,
        &field(1, &[read, shell, edit, pending, unknown].concat()),
    );
    select_turns(&db, &[field(8, &turn)]);

    let conv = CursorConnector::new()
        .scan(&ctx(&path))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(conv.messages.len(), 7);
    for (call_index, name, id, text) in [
        (0, "Read", "read-id", "referenced read result"),
        (2, "Shell", "shell-id", "combined failure"),
        (4, "Edit", "edit-id", "visible diff"),
    ] {
        let call = &conv.messages[call_index];
        let result = &conv.messages[call_index + 1];
        assert_eq!(call.role, "assistant");
        assert_eq!(call.invocations[0].name, name);
        assert_eq!(call.invocations[0].call_id.as_deref(), Some(id));
        assert_eq!(call.created_at, Some(1_700_000_001_000));
        assert_eq!(result.role, "tool");
        assert_eq!(result.author.as_deref(), Some(name));
        assert_eq!(result.extra["tool_call_id"], id);
        assert_eq!(result.content, text);
        assert_eq!(result.created_at, Some(1_700_000_002_000));
    }
    assert_eq!(
        conv.messages[0].invocations[0].arguments.as_ref().unwrap()["limit"],
        4
    );
    assert_eq!(
        conv.messages[2].invocations[0].arguments.as_ref().unwrap()["command"],
        "cargo test"
    );
    assert_eq!(conv.messages[3].extra["exit_code"], 9);
    assert_eq!(conv.messages[3].extra["status"], "failure");
    assert_eq!(
        conv.messages[6].invocations[0].call_id.as_deref(),
        Some("pending-id")
    );
    assert!(!serde_json::to_string(&conv).unwrap().contains("HIDDEN_"));

    db.execute_compat("DELETE FROM blobs WHERE id=?1", params![hex(&read_content)])
        .unwrap();
    let error = CursorConnector::new().scan(&ctx(&path)).unwrap_err();
    assert!(format!("{error:#}").contains("missing selected Cursor history blob"));
}

#[test]
fn large_native_prompts_follow_only_their_plain_text_and_keep_sender_provenance() {
    let tmp = tempfile::tempdir().unwrap();
    let path = path(tmp.path());
    let db = fixture(&path);
    let simulated = insert(
        &db,
        &[
            field(1, b"Background task completed"),
            stamp(5, 1),
            stamp(9, 10),
        ]
        .concat(),
    );
    let first = insert(&db, &field(1, &field(1, &simulated)));
    let long = format!(
        "Review the full change\n{}",
        "native prompt data ".repeat(1200)
    );
    let plain = insert(&db, long.as_bytes());
    let unrelated = [0xa5; 32];
    let user = insert(
        &db,
        &[
            field(18, &plain),
            field(19, &unrelated),
            field(10, &unrelated),
            field(3, b"PRIVATE_ATTACHMENT"),
            stamp(25, 1_700_000_010_000),
        ]
        .concat(),
    );
    let second = insert(&db, &field(1, &field(1, &user)));
    select_turns(&db, &[field(8, &first), field(8, &second)]);

    let conv = CursorConnector::new()
        .scan(&ctx(&path))
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(conv.messages.len(), 2);
    assert_eq!(conv.messages[0].extra["is_simulated_msg"], true);
    assert_eq!(conv.messages[0].extra["simulated_msg_reason"], 10);
    assert_eq!(conv.messages[1].content, long);
    assert_eq!(conv.messages[1].created_at, Some(1_700_000_010_000));
    assert_eq!(conv.title.as_deref(), Some("Review the full change"));
    assert!(
        !serde_json::to_string(&conv)
            .unwrap()
            .contains("PRIVATE_ATTACHMENT")
    );

    db.execute_compat("DELETE FROM blobs WHERE id=?1", params![hex(&plain)])
        .unwrap();
    let error = CursorConnector::new().scan(&ctx(&path)).unwrap_err();
    assert!(format!("{error:#}").contains("missing selected Cursor history blob"));
}

#[test]
fn native_child_stores_use_parent_scoped_identity_and_respect_opt_out() {
    const FLAG: &str = "FAD_CURSOR_CHILD_STORE_PROBE";
    if let Some(path) = std::env::var_os(FLAG) {
        let context = ctx(Path::new(&path));
        let connector = CursorConnector::new();
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&context).unwrap().is_empty());
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let db_path = path(tmp.path());
    let db = fixture(&db_path);
    let parent = "55555555-5555-4555-8555-555555555555";
    let agent_turn = insert(&db, &field(1, &field(1, &field(1, b"delegated prompt"))));
    let root = insert(&db, &field(8, &agent_turn));
    let meta = json!({
        "agentId":SESSION,
        "latestRootBlobId":hex(&root),
        "subagentInfo":{"parentAgentId":parent, "rootParentAgentId":parent, "toolCallId":"dispatch-1", "ignored":"PRIVATE_META"}
    }).to_string();
    db.execute_compat(
        "UPDATE meta SET value=?1 WHERE key='0'",
        params![hex(meta.as_bytes())],
    )
    .unwrap();
    let transcript_dir = tmp.path().join(".cursor/projects/proj/agent-transcripts");
    fs::create_dir_all(&transcript_dir).unwrap();
    fs::write(
        transcript_dir.join(format!("{SESSION}.jsonl")),
        r#"{"role":"user","content":"unrelated top-level copy"}"#,
    )
    .unwrap();
    let context = ctx(tmp.path());
    let connector = CursorConnector::new();
    let scoped_id = format!("{parent}/subagents/{SESSION}");
    let all = connector.scan(&context).unwrap();
    assert_eq!(all.len(), 2);
    let child = all
        .iter()
        .find(|c| c.external_id.as_deref() == Some(scoped_id.as_str()))
        .unwrap();
    assert_eq!(child.source_path, db_path);
    assert_eq!(child.messages[0].content, "delegated prompt");
    assert_eq!(child.metadata["is_sidechain"], true);
    assert_eq!(child.metadata["parent_session_id"], parent);
    assert_eq!(child.metadata["root_parent_session_id"], parent);
    assert_eq!(child.metadata["parent_tool_call_id"], "dispatch-1");
    assert!(
        !serde_json::to_string(child)
            .unwrap()
            .contains("PRIVATE_META")
    );

    let transcript = transcript_dir
        .join(parent)
        .join("subagents")
        .join(format!("{SESSION}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(
        &transcript,
        r#"{"role":"user","content":"delegated export"}"#,
    )
    .unwrap();
    db.execute_compat("DELETE FROM blobs WHERE id=?1", params![hex(&root)])
        .unwrap();
    let with_twin = connector.scan(&context).unwrap();
    assert_eq!(with_twin.len(), 2);
    assert!(with_twin.iter().any(
        |c| c.source_path == transcript && c.external_id.as_deref() == Some(scoped_id.as_str())
    ));
    assert!(
        !connector
            .discover_source_files(&context)
            .unwrap()
            .iter()
            .any(|s| s.source_path == db_path)
    );

    let run = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "native_child_stores_use_parent_scoped_identity_and_respect_opt_out",
        ])
        .env(FLAG, &db_path)
        .env("CASS_SKIP_SUBAGENTS", " TrUe ")
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}
