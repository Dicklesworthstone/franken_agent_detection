#![cfg(feature = "maka")]

use std::fs;
use std::path::Path;

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, Connector, MakaConnector, ScanContext, ScanRoot,
    detect_installed_agents, extract_tokens_for_agent,
};

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(root.into(), vec![ScanRoot::local(root.into())], None)
}

fn fixture(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch(include_str!("../fixtures/maka/workspace.sql"))
        .unwrap();
}

fn add_healthy_siblings(db: &Connection) {
    use franken_agent_detection::connectors::sqlite_sync::ConnectionExt;
    use frankensqlite::params;

    for id in ["a-healthy", "z-healthy"] {
        db.execute_compat(
            "INSERT INTO session_metadata SELECT ?1,name,payload_json,model,backend,
             created_at,last_message_at,is_archived,parent_session_id,
             external_adapter_id,external_source_session_id
             FROM session_metadata WHERE session_id='s'",
            params![id],
        )
        .unwrap();
        db.execute_compat(
            "INSERT INTO session_messages VALUES (?1,0,'healthy','user',100,
             '{\"id\":\"healthy\",\"type\":\"user\",\"text\":\"Healthy sibling\"}')",
            params![id],
        )
        .unwrap();
    }
}

#[test]
fn malformed_sessions_do_not_hide_healthy_siblings_in_the_same_database() {
    for damage in [
        "UPDATE session_metadata SET payload_json='{' WHERE session_id='s'",
        "UPDATE session_metadata SET created_at='invalid timestamp' WHERE session_id='s'",
        "UPDATE session_messages SET record_json='{' WHERE session_id='s' AND sequence=0",
        "UPDATE session_messages SET message_id='wrong' WHERE session_id='s' AND sequence=0",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("runtime.sqlite");
        fixture(&path);
        let writer = Connection::open(path.to_str().unwrap()).unwrap();
        add_healthy_siblings(&writer);
        writer.execute(damage).unwrap();
        drop(writer);

        let mut delivered = Vec::new();
        let error = MakaConnector::new()
            .scan_with_callback(&context(&path), &mut |conversation| {
                assert_eq!(conversation.messages[0].content, "Healthy sibling");
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, ["a-healthy", "z-healthy"], "{damage}");
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("Maka session"), "{diagnostic}");
        assert!(diagnostic.contains("1 source(s)"), "{diagnostic}");
        assert!(MakaConnector::new().scan(&context(&path)).is_err());
    }
}

#[test]
fn consumer_cancellation_takes_precedence_over_an_earlier_session_failure() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("runtime.sqlite");
    fixture(&path);
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    add_healthy_siblings(&writer);
    writer
        .execute("UPDATE session_metadata SET payload_json='{' WHERE session_id='a-healthy'")
        .unwrap();
    drop(writer);

    let mut delivered = Vec::new();
    let error = MakaConnector::new()
        .scan_with_callback(&context(&path), &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "consumer stopped").into())
        })
        .unwrap_err();
    assert_eq!(delivered, ["s"]);
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "consumer stopped");
}

#[test]
fn projects_only_the_ordered_session_transcript_and_attributes_usage_once() {
    let temp = tempfile::tempdir().unwrap();
    let workspaces = temp.path().join("Maka/workspaces");
    let db = workspaces.join("red/runtime.sqlite");
    fixture(&db);
    let other = workspaces.join("unrelated/runtime.sqlite");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    Connection::open(other.to_str().unwrap())
        .unwrap()
        .execute("CREATE TABLE unrelated(x)")
        .unwrap();

    let connector = MakaConnector::new();
    let detected = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["maka".into()]),
        include_undetected: true,
        root_overrides: vec![AgentDetectRootOverride {
            slug: "maka".into(),
            root: workspaces.clone(),
        }],
    })
    .unwrap();
    assert_eq!(
        detected.installed_agents[0].root_paths,
        [db.to_string_lossy().as_ref()]
    );
    let old_files = fs::read_dir(db.parent().unwrap()).unwrap().count();
    let ctx = context(&workspaces);
    assert_eq!(
        connector.discover_source_files(&ctx).unwrap()[0].source_path,
        db
    );
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 1);
    let c = &convs[0];
    assert_eq!(c.external_id.as_deref(), Some("s"));
    assert_eq!(c.workspace.as_deref(), Some(Path::new("/work/project")));
    assert_eq!(c.metadata["is_archived"], true);
    assert_eq!(c.metadata["external_source_session_id"], "adapter-1");
    assert_eq!(c.messages.len(), 5);
    assert_eq!(c.messages[0].content, "Question");
    assert_eq!(c.messages[1].content, "Reasoning\n\nAnswer");
    assert_eq!(
        c.messages[2].invocations[0].call_id.as_deref(),
        Some("call")
    );
    assert_eq!(c.messages[3].extra["tool_call_id"], "call");
    assert_eq!(c.messages[3].content, "Tool output");
    let usage: Vec<_> = c
        .messages
        .iter()
        .map(|msg| extract_tokens_for_agent("maka", &msg.extra, &msg.content, &msg.role))
        .collect();
    assert_eq!(
        usage
            .iter()
            .filter(|u| u.data_source
                == franken_agent_detection::connectors::token_extraction::TokenDataSource::Api)
            .count(),
        1
    );
    assert_eq!(usage[4].input_tokens, Some(16));
    assert_eq!(usage[4].total_tokens(), Some(30));
    assert_eq!(usage[4].thinking_tokens, Some(3));
    assert_eq!(usage[2].tool_call_count, 1);
    assert!(!serde_json::to_string(c).unwrap().contains("secret"));
    assert_eq!(
        fs::read_dir(db.parent().unwrap()).unwrap().count(),
        old_files
    );
    let missing = db.with_file_name("runtime.sqlite-wal");
    assert_eq!(connector.scan(&context(&missing)).unwrap().len(), 1);
}

#[test]
fn chunked_user_record_requires_all_verified_chunks() {
    use franken_agent_detection::connectors::sqlite_sync::ConnectionExt;
    use frankensqlite::params;
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("runtime.sqlite");
    fixture(&db);
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer.execute_batch("CREATE TABLE session_message_payloads(session_id TEXT,sequence INTEGER,record_bytes INTEGER,sha256 TEXT); CREATE TABLE session_message_chunks(session_id TEXT,sequence INTEGER,chunk_index INTEGER,data BLOB,sha256 TEXT);").unwrap();
    let text = "chunked message".repeat(6000);
    let body =
        serde_json::to_vec(&serde_json::json!({"id":"u","type":"user","text":text})).unwrap();
    writer.execute(r#"UPDATE session_messages SET record_json='{"$maka":"session-message-chunks-v1"}' WHERE session_id='s' AND sequence=0"#).unwrap();
    writer
        .execute_compat(
            "INSERT INTO session_message_payloads VALUES ('s',0,?1,?2)",
            params![i64::try_from(body.len()).unwrap(), sha256_hex(&body)],
        )
        .unwrap();
    for (i, chunk) in body.chunks(64 * 1024).enumerate() {
        writer
            .execute_compat(
                "INSERT INTO session_message_chunks VALUES ('s',0,?1,?2,?3)",
                params![i64::try_from(i).unwrap(), chunk.to_vec(), sha256_hex(chunk)],
            )
            .unwrap();
    }
    drop(writer);
    let ctx = context(&db);
    assert_eq!(
        MakaConnector::new().scan(&ctx).unwrap()[0].messages[0].content,
        text
    );
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer
        .execute("UPDATE session_message_chunks SET sha256='bad' WHERE chunk_index=1")
        .unwrap();
    add_healthy_siblings(&writer);
    drop(writer);
    let mut delivered = Vec::new();
    let error = MakaConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, ["a-healthy", "z-healthy"]);
    assert!(format!("{error:#}").contains("checksum mismatch"));
    assert!(
        format!("{:#}", MakaConnector::new().scan(&ctx).unwrap_err()).contains("checksum mismatch")
    );
}

#[test]
fn a_final_tool_call_does_not_take_usage_from_the_authored_reply() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("runtime.sqlite");
    fixture(&db);
    Connection::open(db.to_str().unwrap())
        .unwrap()
        .execute("DELETE FROM session_messages WHERE message_id='end'")
        .unwrap();
    let conversations = MakaConnector::new().scan(&context(&db)).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages[1].extra["model"], "turn-model");
    assert_eq!(messages[1].extra["usage"]["input"], 20);
    assert!(messages[2].extra.get("usage").is_none());
}

#[test]
fn nested_subagent_lineage_is_filtered_without_denormalized_columns() {
    const KEY: &str = "FAD_MAKA_LINEAGE_ROOT";
    if let Some(path) = std::env::var_os(KEY) {
        let conversations = MakaConnector::new()
            .scan(&context(Path::new(&path)))
            .unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("s"));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("runtime.sqlite");
    fixture(&db);
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer.execute_batch(
        r#"INSERT INTO session_metadata VALUES
        ('child','Child','{"subagentParent":{"parentSessionId":"s"}}','model','native',100,110,0,NULL,NULL,NULL);
        INSERT INTO session_messages VALUES
        ('child',0,'child-u','user',100,'{"type":"user","id":"child-u","text":"child prompt"}');"#,
    ).unwrap();
    drop(writer);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "nested_subagent_lineage_is_filtered_without_denormalized_columns",
        ])
        .env(KEY, &db)
        .env("CASS_SKIP_SUBAGENTS", "1")
        .env_remove("CASS_EXCLUDE_PATHS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
