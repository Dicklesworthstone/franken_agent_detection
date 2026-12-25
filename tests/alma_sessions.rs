//! Public Alma connector contracts using the native table and UIMessage shapes.
#![cfg(feature = "alma")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::alma::is_alma_container;
use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, AlmaConnector, Connector, NormalizedConversation,
    Origin, ScanContext, ScanRoot, default_probe_paths_tilde, detect_installed_agents,
    get_connector_factories,
};
use tempfile::tempdir;

const FIXTURE: &str = include_str!("../fixtures/alma/session.sql");
const CHILD_DB: &str = "FAD_ALMA_CRON_FIXTURE";

fn database(dir: &Path, sql: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let db = dir.join("chat_threads.db");
    Connection::open(db.to_str().unwrap())
        .unwrap()
        .execute_batch(sql)
        .unwrap();
    db
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_owned())],
        since,
    )
}

fn scan(root: &Path) -> Vec<NormalizedConversation> {
    let (_, factory) = get_connector_factories()
        .into_iter()
        .find(|(slug, _)| *slug == "alma")
        .expect("registered Alma connector");
    factory().scan(&context(root, None)).unwrap()
}

fn detect(root: &Path) -> bool {
    detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["alma".into()]),
        include_undetected: true,
        root_overrides: vec![AgentDetectRootOverride {
            slug: "alma".into(),
            root: root.to_owned(),
        }],
    })
    .unwrap()
    .installed_agents[0]
        .detected
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut path = db.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

#[test]
fn native_schema_projects_the_visible_branch_and_keeps_provider_identifiers() {
    let temp = tempdir().unwrap();
    let dir = temp.path().join("alma");
    let db = database(&dir, FIXTURE);
    let before = fs::read(&db).unwrap();

    assert!(detect(&db));
    assert!(detect(&dir));
    assert!(
        get_connector_factories()
            .iter()
            .any(|(slug, _)| *slug == "alma")
    );
    let from_dir = scan(&dir);
    let from_db = scan(&db);
    assert_eq!(
        serde_json::to_value(&from_dir).unwrap(),
        serde_json::to_value(&from_db).unwrap()
    );
    assert_eq!(from_dir.len(), 1);
    let conv = &from_dir[0];
    assert_eq!(conv.agent_slug, "alma");
    assert_eq!(conv.external_id.as_deref(), Some("visible"));
    assert_eq!(conv.title.as_deref(), Some("Which build failed?"));
    assert_eq!(conv.workspace.as_deref(), Some(Path::new("/work/alma")));
    assert_eq!(conv.metadata["channel"], "telegram");
    assert_eq!(conv.started_at, Some(1_767_225_600_000));
    assert_eq!(conv.messages.len(), 2);
    let prompt = &conv.messages[0];
    assert_eq!(prompt.role, "user");
    assert_eq!(prompt.extra["message_id"], "u");
    assert!(prompt.content.contains("Read the attached build log."));
    assert!(prompt.content.contains("build.log"));
    let answer = &conv.messages[1];
    assert_eq!(answer.role, "assistant");
    assert_eq!(answer.created_at, Some(1_767_225_660_000));
    assert_eq!(answer.extra["message_id"], "a");
    for text in [
        "Check the compiler.",
        "error E0425",
        "The compiler rejected a name.",
    ] {
        assert!(answer.content.contains(text), "{text}: {}", answer.content);
    }
    assert_eq!(answer.invocations.len(), 1);
    let call = &answer.invocations[0];
    assert_eq!(call.name, "read_file");
    assert_eq!(call.call_id.as_deref(), Some("call-1"));
    assert_eq!(call.arguments.as_ref().unwrap()["path"], "build.log");
    assert_eq!(answer.extra["usage"]["inputTokens"], 11);
    let exported = serde_json::to_string(&from_dir).unwrap();
    for forbidden in ["OMIT_", "T01JVF9BVFRBQ0hNRU5U", "data:text/plain"] {
        assert!(!exported.contains(forbidden), "{forbidden}");
    }
    assert_eq!(fs::read(&db).unwrap(), before);
}

#[test]
fn a_missing_active_path_keeps_older_threads_searchable() {
    let temp = tempdir().unwrap();
    let db = database(temp.path(), FIXTURE);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    conn.execute("UPDATE chat_threads SET metadata='{}' WHERE id='visible'")
        .unwrap();
    drop(conn);
    let conversations = scan(&db);
    assert_eq!(conversations.len(), 1);
    let messages = &conversations[0].messages;
    let ids: Vec<_> = messages
        .iter()
        .map(|m| m.extra["message_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["u", "a", "discarded"]);
}

#[test]
fn schema_admission_and_remote_selection_keep_unrelated_data_out() {
    let temp = tempdir().unwrap();
    let partial = database(
        &temp.path().join("partial"),
        "CREATE TABLE chat_threads(id TEXT); CREATE TABLE chat_messages(id TEXT);",
    );
    assert!(!detect(&partial));
    assert!(scan(&partial).is_empty());
    assert!(
        AlmaConnector::new()
            .discover_source_files(&context(&partial, None))
            .unwrap()
            .is_empty()
    );

    let db = database(&temp.path().join("alma"), FIXTURE);
    for path in [&db, &sidecar(&db, "-wal"), &sidecar(&db, "-shm")] {
        assert!(is_alma_container(path).unwrap());
    }
    // This release line's SQLite engine leaves a WAL database's pages in the
    // `-wal` file after the writer closes, so a copy of that main file alone
    // has no tables. Rollback journal mode keeps the whole database in the
    // main file, as a store that its writer has checkpointed and closed.
    let whole = database(
        &temp.path().join("whole"),
        &format!("PRAGMA journal_mode=DELETE; {FIXTURE}"),
    );
    let renamed = temp.path().join("unlabelled.sqlite");
    fs::copy(&whole, &renamed).unwrap();
    assert!(is_alma_container(&renamed).unwrap());
    let (_, probes) = default_probe_paths_tilde()
        .into_iter()
        .find(|(slug, _)| *slug == "alma")
        .unwrap();
    assert!(probes.is_empty());
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::remote(db, Origin::remote("server"), None)],
        None,
    );
    let connector = AlmaConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn incomplete_wal_bundle_is_deferred_without_creating_missing_sidecars() {
    let temp = tempdir().unwrap();
    let db = database(temp.path(), FIXTURE);
    let wal = sidecar(&db, "-wal");
    let shm = sidecar(&db, "-shm");
    if shm.exists() {
        fs::remove_file(&shm).unwrap();
    }
    fs::write(&wal, b"incomplete copied WAL").unwrap();
    let original = fs::read(&db).unwrap();
    let ctx = context(&db, None);
    assert!(!detect(&db));
    let connector = AlmaConnector::new();
    assert!(connector.discover_source_files(&ctx).is_err());
    assert!(connector.scan(&ctx).is_err());
    assert!(!shm.exists());
    assert_eq!(fs::read(&db).unwrap(), original);
    assert_eq!(fs::read(&wal).unwrap(), b"incomplete copied WAL");
}

#[test]
fn wal_only_edits_refresh_the_thread_without_changing_the_database_or_wal() {
    let temp = tempdir().unwrap();
    let db = database(temp.path(), FIXTURE);
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer
        .execute("UPDATE chat_threads SET title='WAL rename' WHERE id='visible'")
        .unwrap();
    let wal = sidecar(&db, "-wal");
    assert!(wal.metadata().unwrap().len() > 0);
    fs::OpenOptions::new()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let before = fs::read(&db).unwrap();
    let wal_before = fs::read(&wal).unwrap();
    for root in [&db, &wal] {
        let result = AlmaConnector::new()
            .scan(&context(root, Some(1_000_000)))
            .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].title.as_deref(), Some("WAL rename"));
        assert_eq!(result[0].messages.len(), 2);
    }
    assert_eq!(fs::read(&db).unwrap(), before);
    assert_eq!(fs::read(&wal).unwrap(), wal_before);
}

#[test]
fn cron_threads_are_opt_in_including_message_only_evidence() {
    let temp = tempdir().unwrap();
    let db = database(temp.path(), FIXTURE);
    let conn = Connection::open(db.to_str().unwrap()).unwrap();
    conn.execute_batch(
        "INSERT INTO chat_threads(id,title,metadata,created_at,updated_at) VALUES
        ('cron-metadata','Run','{\"isCron\":true}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
        ('cron-title','⏰ Cron: Check','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
        ('cron-run','Routine','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
        INSERT INTO chat_messages(id,thread_id,depth,message,timestamp,metadata,created_at,updated_at)
        SELECT id,id,0,'{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"text\":\"Run scheduled job\"}]}',
          created_at,CASE WHEN id='cron-run' THEN '{\"cronRunId\":\"one\"}' ELSE '{}' END,created_at,updated_at
        FROM chat_threads WHERE id LIKE 'cron-%';",
    ).unwrap();
    // A bridge can receive scheduled notifications amid normal conversation.
    // An abandoned branch can independently contain a scheduled delivery.
    conn.execute_batch(
        r#"INSERT INTO chat_threads(id,title,metadata,created_at,updated_at)
           VALUES ('bridge','Telegram: build','{}','2026-01-01T00:00:00Z','2026-01-01T00:02:00Z');
           INSERT INTO chat_messages(id,thread_id,parent_id,depth,message,timestamp,metadata,created_at,updated_at)
           VALUES
             ('question','bridge',NULL,0,'{"role":"user","parts":[{"type":"text","text":"What broke?"}]}','t0','{}','t0','t0'),
             ('delivery','bridge','question',1,'{"role":"assistant","parts":[{"type":"text","text":"Daily report"}]}','t1','{"cronAttemptId":"run"}','t1','t1'),
             ('follow-up','bridge','delivery',2,'{"role":"user","parts":[{"type":"text","text":"Thanks"}]}','t2','{}','t2','t2');
           UPDATE chat_messages SET metadata='{"cronRunId":"inactive"}' WHERE id='discarded';"#,
    ).unwrap();
    drop(conn);
    for enabled in [false, true] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "alma_cron_child", "--nocapture"])
            .env(CHILD_DB, &db)
            .env_remove("CASS_ALMA_INCLUDE_CRON");
        if enabled {
            cmd.env("CASS_ALMA_INCLUDE_CRON", "1");
        }
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn alma_cron_child() {
    let Some(path) = std::env::var_os(CHILD_DB) else {
        return;
    };
    let conversations = scan(Path::new(&path));
    let mut ids: Vec<_> = conversations
        .iter()
        .map(|conv| conv.external_id.as_deref().unwrap())
        .collect();
    ids.sort_unstable();
    let include_cron = std::env::var_os("CASS_ALMA_INCLUDE_CRON").is_some();
    if include_cron {
        assert_eq!(
            ids,
            [
                "bridge",
                "cron-metadata",
                "cron-run",
                "cron-title",
                "visible"
            ]
        );
    } else {
        assert_eq!(ids, ["bridge", "visible"]);
    }
    for conv in &conversations {
        let id = conv.external_id.as_deref().unwrap();
        assert_eq!(conv.metadata["is_cron"], id.starts_with("cron-"));
        let message_ids: Vec<_> = conv
            .messages
            .iter()
            .map(|message| message.extra["message_id"].as_str().unwrap())
            .collect();
        match id {
            "bridge" if include_cron => {
                assert_eq!(message_ids, ["question", "delivery", "follow-up"])
            }
            "bridge" => assert_eq!(message_ids, ["question", "follow-up"]),
            "visible" => assert_eq!(message_ids, ["u", "a"]),
            _ => {}
        }
        for (idx, message) in conv.messages.iter().enumerate() {
            assert_eq!(message.idx, i64::try_from(idx).unwrap());
            assert_eq!(
                message.extra["is_cron"] == true,
                id.starts_with("cron-") || message.extra["message_id"] == "delivery"
            );
        }
    }
}

#[test]
fn malformed_threads_report_incomplete_after_healthy_callbacks() {
    let temp = tempdir().unwrap();
    let db = database(temp.path(), FIXTURE);
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer.execute_batch(
        r#"INSERT INTO chat_threads(id,title,metadata,created_at,updated_at) VALUES
           ('a-bad-meta','bad','{','2026-01-01T00:00:00Z','2026-01-01T00:01:00Z'),
           ('b-bad-body','bad','{}','2026-01-01T00:00:00Z','2026-01-01T00:01:00Z'),
           ('c-bad-node','bad','{}','2026-01-01T00:00:00Z','2026-01-01T00:01:00Z'),
           ('d-healthy','healthy','{}','2026-01-01T00:00:00Z','2026-01-01T00:01:00Z');
           INSERT INTO chat_messages(id,thread_id,depth,message,timestamp,metadata,created_at,updated_at) VALUES
           ('bad-body','b-bad-body',0,'{"role":"user","parts":"PRIVATE_BAD_SHAPE"}','t','{}','t','t'),
           ('bad-meta','c-bad-node',0,'{"role":"user","parts":[]}','t','{','t','t'),
           ('healthy','d-healthy',0,'{"role":"assistant","parts":[{"type":"data-future","text":{"opaque":"PRIVATE_EXTENSION"}},{"type":"text","text":"Readable answer"}]}','t','{}','t','t');"#
    ).unwrap();
    drop(writer);

    let connector = AlmaConnector::new();
    let ctx = context(&db, None);
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conv| {
            delivered.push(conv);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(
        delivered
            .iter()
            .filter_map(|c| c.external_id.as_deref())
            .collect::<Vec<_>>(),
        ["d-healthy", "visible"]
    );
    assert_eq!(delivered[0].messages[0].content, "Readable answer");
    assert!(
        !serde_json::to_string(&delivered)
            .unwrap()
            .contains("PRIVATE_")
    );
    let reason = format!("{error:#}");
    assert!(
        reason.contains("3 malformed Alma conversation(s)"),
        "{reason}"
    );
    assert!(!reason.contains("PRIVATE_"));
    assert!(connector.scan(&ctx).is_err());

    let mut calls = 0;
    let cancelled = connector
        .scan_with_callback(&ctx, &mut |_| {
            calls += 1;
            anyhow::bail!("stop import now")
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(cancelled.to_string(), "stop import now");
}
