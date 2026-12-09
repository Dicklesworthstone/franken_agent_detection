//! Redacted Kiro CLI 1.x paired history and real schema from
//! github.com/kirodotdev/Kiro/issues/6440 and BlakeASmith/kiro-sessionizer.
#![cfg(feature = "kiro-sqlite")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{Connector, KiroConnector, ScanContext, ScanRoot};
use frankensqlite::params;
use serde_json::json;

fn history(id: &str, prompt: &str) -> String {
    json!({
        "conversation_id":id, "history":[{"user":{"content":{"Prompt":{"prompt":prompt}}},"assistant":{"Response":{"message_id":"reply","content":"native reply"}}}],
        "context_manager":{"current_profile":"kiro_default","hooks":{"secret":"SECRET"}}
    }).to_string()
}

fn fixture(path: &Path) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch("CREATE TABLE conversations(key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE conversations_v2(key TEXT NOT NULL, conversation_id TEXT NOT NULL, value TEXT NOT NULL, created_at INTEGER, updated_at INTEGER, PRIMARY KEY(key,conversation_id));
        CREATE TABLE auth_kv(key TEXT PRIMARY KEY,value TEXT);
        INSERT INTO auth_kv VALUES ('refresh_token','SECRET');").unwrap();
    db.execute_compat(
        "INSERT INTO conversations_v2 VALUES(?1,?2,?3,?4,?5)",
        params![
            "/project",
            "one",
            history("one", "newest"),
            1_700_000_000_000_i64,
            1_700_000_100_000_i64
        ],
    )
    .unwrap();
    for (key, id) in [("/project", "one"), ("/legacy", "two")] {
        db.execute_compat(
            "INSERT INTO conversations VALUES(?1,?2)",
            params![key, history(id, "classic")],
        )
        .unwrap();
    }
    db
}

fn ctx(p: &Path) -> ScanContext {
    ScanContext::with_roots(
        p.join("unused"),
        vec![ScanRoot::local(p.to_path_buf())],
        None,
    )
}

#[test]
fn both_generations_replay_directory_sessions_without_duplicate_migrations() {
    let temp = tempfile::tempdir().unwrap();
    let dbpath = temp
        .path()
        .join("Library/Application Support/kiro-cli/data.sqlite3");
    drop(fixture(&dbpath));
    for target in [
        temp.path().to_owned(),
        dbpath.parent().unwrap().to_owned(),
        dbpath.clone(),
        dbpath.with_file_name("data.sqlite3-wal"),
    ] {
        let connector = KiroConnector::new();
        let context = ctx(&target);
        let rows = connector.scan(&context).unwrap();
        assert_eq!(rows.len(), 2);
        let one = rows
            .iter()
            .find(|c| c.external_id.as_deref() == Some("one"))
            .unwrap();
        assert_eq!(one.messages[0].content, "newest");
        assert_eq!(one.workspace, Some(PathBuf::from("/project")));
        assert_eq!(one.started_at, Some(1_700_000_000_000));
        assert_eq!(one.ended_at, Some(1_700_000_100_000));
        assert_eq!(one.source_path, dbpath);
        assert!(!serde_json::to_string(&rows).unwrap().contains("SECRET"));
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
    }
    let amazon = temp.path().join(".local/share/amazon-q/data.sqlite3");
    drop(fixture(&amazon));
    assert!(KiroConnector::new().scan(&ctx(&amazon)).unwrap().is_empty());
}

#[test]
fn torn_rows_report_errors_after_healthy_sessions_and_callback_errors_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let dbpath = temp.path().join(".local/share/kiro-cli/data.sqlite3");
    let db = fixture(&dbpath);
    db.execute_compat(
        "INSERT INTO conversations_v2 VALUES(?1,?2,?3,NULL,NULL)",
        params!["/broken", "wrong", history("mismatch", "inconsistent")],
    )
    .unwrap();
    drop(db);
    let connector = KiroConnector::new();
    let mut ids = Vec::new();
    let error = connector
        .scan_with_callback(&ctx(&dbpath), &mut |c| {
            ids.push(c.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("conversation IDs differ"));
    assert_eq!(ids, ["one", "two"]);
    let mut count = 0;
    let err = connector
        .scan_with_callback(&ctx(&dbpath), &mut |_| {
            count += 1;
            anyhow::bail!("consumer stopped")
        })
        .unwrap_err();
    assert_eq!(count, 1);
    assert_eq!(err.to_string(), "consumer stopped");
}

#[test]
fn readable_file_sessions_own_their_migrations_even_when_only_the_database_is_fresh() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join(".local/share/kiro-cli/data.sqlite3");
    drop(fixture(&db_path));
    let v2 = tmp.path().join(".kiro/sessions/cli/one.jsonl");
    let v3 = tmp
        .path()
        .join(".kiro/sessions/bucket/sess_two/messages.jsonl");
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_670_000_000);
    for (file, line) in [
        (
            &v2,
            json!({"kind":"Prompt","data":{"content":"fuller V2 file"}}),
        ),
        (
            &v3,
            json!({"id":"1","timestamp":"2026-04-20T12:00:00Z","payload":{"type":"user","content":"fuller V3 file"}}),
        ),
    ] {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, line.to_string()).unwrap();
        fs::File::open(file).unwrap().set_modified(old).unwrap();
    }
    let connector = KiroConnector::new();
    let all = connector.scan(&ctx(tmp.path())).unwrap();
    assert_eq!(all.len(), 2);
    assert!(
        all.iter()
            .any(|c| c.source_path == v2 && c.messages[0].content == "fuller V2 file")
    );
    assert!(
        all.iter()
            .any(|c| c.source_path == v3 && c.messages[0].content == "fuller V3 file")
    );
    let mut incremental = ctx(tmp.path());
    incremental.since_ts = Some(1_675_000_000_000);
    assert!(connector.scan(&incremental).unwrap().is_empty());
    fs::write(&v2, "torn transcript").unwrap();
    let fallback = connector.scan(&incremental).unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].messages[0].content, "newest");
    assert_eq!(connector.scan(&ctx(&db_path)).unwrap().len(), 2);
}

#[test]
fn a_precopied_database_preserves_origin_and_does_not_import_neighboring_databases() {
    use franken_agent_detection::Origin;
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("transport/data.sqlite3");
    drop(fixture(&db_path));
    drop(fixture(&tmp.path().join("transport/kiro-cli/data.sqlite3")));
    for (logical, expected) in [
        ("/home/work/.local/share/kiro-cli/data.sqlite3", 2),
        ("/home/work/.local/share/amazon-q/data.sqlite3", 0),
    ] {
        let root = ScanRoot::remote(
            db_path.parent().unwrap().to_owned(),
            Origin::remote("laptop"),
            None,
        )
        .with_mirrored_source_path(logical);
        let context = ScanContext::with_roots(tmp.path().to_owned(), vec![root], None);
        let result = KiroConnector::new().scan(&context).unwrap();
        assert_eq!(result.len(), expected);
        assert!(
            result
                .iter()
                .all(|c| c.metadata["origin"]["source_id"] == "laptop" && c.source_path == db_path)
        );
    }
}
