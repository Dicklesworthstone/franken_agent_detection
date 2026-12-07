//! Crush histories are independent across stores and stream from one snapshot.
#![cfg(feature = "crush")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, CrushConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::json;

fn database(base: &Path, sessions: &[(&str, &str)]) -> (PathBuf, Connection) {
    fs::create_dir_all(base).unwrap();
    let path = base.join("crush.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, title TEXT, prompt_tokens INTEGER,
                completion_tokens INTEGER, cost REAL
            );
            CREATE TABLE messages (
                session_id TEXT, role TEXT, parts TEXT, created_at INTEGER,
                model TEXT, provider TEXT
            );",
        )
        .unwrap();
    for &(id, text) in sessions {
        writer
            .execute_compat(
                "INSERT INTO sessions VALUES (?1, ?2, 10, 5, 0.01)",
                params![id, format!("{text} title")],
            )
            .unwrap();
        writer
            .execute_compat(
                "INSERT INTO messages VALUES (
                    ?1, 'assistant', ?2, 1733000000, 'crush-model', 'anthropic'
                )",
                params![
                    id,
                    json!([{"type":"text", "data":{"text":text}}]).to_string()
                ],
            )
            .unwrap();
    }
    (path, writer)
}

fn context(roots: Vec<ScanRoot>) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), roots, None)
}

#[test]
fn identical_native_ids_remain_independent_across_databases_with_selected_origins() {
    let temp = tempfile::tempdir().unwrap();
    let (first, _first_writer) =
        database(&temp.path().join("local"), &[("shared", "local history")]);
    let (second, _second_writer) = database(
        &temp.path().join("remote-one"),
        &[("shared", "first remote history")],
    );
    let (third, _third_writer) = database(
        &temp.path().join("remote-two"),
        &[("shared", "second remote history")],
    );
    let remote = Origin::remote_with_host("mirror", "build-host");
    let ctx = context(vec![
        ScanRoot::local(first.clone()),
        ScanRoot::remote(second.clone(), remote.clone(), None),
        ScanRoot::remote(third.clone(), remote.clone(), None),
    ]);
    let connector = CrushConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    let databases: Vec<_> = sources
        .iter()
        .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
        .collect();
    assert_eq!(databases.len(), 3);
    let before: Vec<_> = sources
        .iter()
        .filter(|source| source.required_for_reconstruction)
        .map(|source| {
            (
                source.source_path.clone(),
                fs::read(&source.source_path).unwrap(),
            )
        })
        .collect();

    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        streamed.len(),
        3,
        "native IDs are not global across databases"
    );
    for ((conversation, source), expected_text) in streamed.iter().zip(databases).zip([
        "local history",
        "first remote history",
        "second remote history",
    ]) {
        assert_eq!(conversation.external_id.as_deref(), Some("shared"));
        assert_eq!(conversation.source_path, source.source_path);
        assert_eq!(
            conversation.metadata["origin"],
            serde_json::to_value(&source.origin).unwrap()
        );
        assert_eq!(conversation.messages[0].content, expected_text);
    }
    assert_eq!(streamed[0].metadata["origin"]["source_id"], "local");
    assert_eq!(streamed[1].metadata["origin"]["host"], "build-host");
    assert_eq!(streamed[2].metadata["origin"]["source_id"], "mirror");
    assert_eq!(
        serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
        serde_json::to_value(streamed).unwrap()
    );
    for (path, bytes) in before {
        assert_eq!(fs::read(path).unwrap(), bytes, "scanning must be read-only");
    }
}

#[test]
fn callbacks_precede_later_session_reads_and_source_errors_follow_healthy_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let corrupt = temp.path().join("corrupt.db");
    fs::write(&corrupt, [0x5a_u8; 4096]).unwrap();
    let (partial, writer) = database(
        &temp.path().join("partial"),
        &[
            ("a-first", "first healthy history"),
            ("z-later", "later history"),
        ],
    );
    writer
        .execute("UPDATE messages SET created_at='invalid timestamp' WHERE session_id='z-later'")
        .unwrap();
    let (healthy, _healthy_writer) = database(
        &temp.path().join("healthy"),
        &[("a-first", "independent healthy history")],
    );
    let ctx = context(
        [&corrupt, &partial, &healthy]
            .into_iter()
            .map(|path| ScanRoot::local(path.clone()))
            .collect(),
    );
    let connector = CrushConnector::new();
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            callbacks += 1;
            assert_eq!(conversation.source_path, partial);
            assert_eq!(conversation.external_id.as_deref(), Some("a-first"));
            anyhow::bail!("consumer cancelled before the malformed session")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(
        error.to_string(),
        "consumer cancelled before the malformed session"
    );

    // Allow delivery to continue: the later row really is unreadable, but it
    // must not erase the earlier session or hide the next database's history.
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0].source_path, partial);
    assert_eq!(delivered[0].messages[0].content, "first healthy history");
    assert_eq!(delivered[1].source_path, healthy);
    assert_eq!(
        delivered[1].messages[0].content,
        "independent healthy history"
    );
    assert!(
        error.to_string().contains("2 selected SQLite store"),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(corrupt.to_str().unwrap()));
    assert!(connector.scan(&ctx).is_err());
}

#[test]
fn a_single_read_transaction_keeps_later_histories_consistent_when_a_callback_writes() {
    let temp = tempfile::tempdir().unwrap();
    let (path, writer) = database(
        temp.path(),
        &[("a-first", "first history"), ("z-later", "original answer")],
    );
    let ctx = context(vec![ScanRoot::local(path)]);
    let connector = CrushConnector::new();
    let mut delivered = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            if delivered.is_empty() {
                writer.execute_compat(
                    "UPDATE messages SET parts=?1 WHERE session_id='z-later'",
                    params![json!([{"type":"text","data":{"text":"new answer"}}]).to_string()],
                )?;
                writer.execute(
                    "UPDATE sessions SET title='new title', prompt_tokens=20 WHERE id='z-later'",
                )?;
            }
            delivered.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[1].messages[0].content, "original answer");
    assert_eq!(delivered[1].title.as_deref(), Some("original answer title"));
    assert_eq!(delivered[1].metadata["prompt_tokens"], 10);
    let fresh = connector.scan(&ctx).unwrap();
    assert_eq!(fresh[1].messages[0].content, "new answer");
    assert_eq!(fresh[1].title.as_deref(), Some("new title"));
    assert_eq!(fresh[1].metadata["prompt_tokens"], 20);
}

#[cfg(unix)]
#[test]
fn directory_aliases_and_removed_wal_events_keep_one_exact_source_owner() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let (path, _writer) = database(
        &temp.path().join("real/store"),
        &[("shared", "one history")],
    );
    let directory_alias = temp.path().join("deep/long/alias");
    fs::create_dir_all(directory_alias.parent().unwrap()).unwrap();
    symlink(path.parent().unwrap(), &directory_alias).unwrap();
    let file_alias = temp.path().join("selected.db");
    symlink(&path, &file_alias).unwrap();
    let wal_event = temp.path().join("selected.db-wal");
    assert!(!wal_event.exists());

    for selected in [file_alias.clone(), wal_event] {
        for reverse in [false, true] {
            let owner = ScanRoot::remote(selected.clone(), Origin::remote("selected-owner"), None);
            let mut roots = vec![
                ScanRoot::remote(directory_alias.clone(), Origin::remote("broad-owner"), None),
                owner.clone(),
            ];
            if reverse {
                roots.reverse();
            }
            let ctx = context(roots);
            let connector = CrushConnector::new();
            let sources = connector.discover_source_files(&ctx).unwrap();
            let databases: Vec<_> = sources
                .iter()
                .filter(|source| source.role == DiscoveredSourceRole::SqliteDatabase)
                .collect();
            assert_eq!(databases.len(), 1);
            assert_eq!(databases[0].source_path, file_alias);
            assert!(sources.iter().all(|source| source.origin == owner.origin));
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, file_alias);
            assert_eq!(
                conversations[0].metadata["origin"],
                serde_json::to_value(&owner.origin).unwrap()
            );
        }
    }
}
