//! Native OpenCode snapshots remain authoritative across incremental scans and migration.
#![cfg(feature = "opencode")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, NormalizedConversation, OpenCodeConnector, Origin,
    ScanContext, ScanRoot, SourceScanHooks,
};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::{Value, json};

#[path = "support/settled_sqlite.rs"]
mod settled_sqlite;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const HISTORY: i64 = 1_600_000_000_000;
const EXCLUSION_CHILD: &str = "FAD_OPENCODE_SQLITE_EXCLUSION_DB";

#[derive(Clone, Copy, Debug)]
enum Schema {
    V1,
    V2,
}

impl Schema {
    fn session_table(self) -> &'static str {
        match self {
            Self::V1 => "session",
            Self::V2 => "session_v2",
        }
    }

    fn message_table(self) -> &'static str {
        match self {
            Self::V1 => "message",
            Self::V2 => "session_message",
        }
    }
}

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn age_database(path: &Path) {
    modified(path, OLD);
    if sidecar(path, "-wal").is_file() {
        modified(&sidecar(path, "-wal"), OLD);
    }
}

fn create_database(path: &Path, schema: Schema, wal: bool) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    if wal {
        let mode: String = writer
            .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }
    writer
        .execute_batch(&format!(
            "CREATE TABLE {} (
                id TEXT PRIMARY KEY, title TEXT, directory TEXT, project_id TEXT,
                time_created INTEGER, time_updated INTEGER
            );",
            schema.session_table()
        ))
        .unwrap();
    writer
        .execute_batch(match schema {
            Schema::V1 => {
                "CREATE TABLE message (
                    id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, data TEXT
                );"
            }
            Schema::V2 => {
                "CREATE TABLE session_message (
                    id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
                    data TEXT, time_created INTEGER
                );"
            }
        })
        .unwrap();
    writer
}

fn insert_session(writer: &Connection, schema: Schema, id: &str) {
    writer
        .execute_compat(
            &format!(
                "INSERT INTO {} (id,title,directory,project_id,time_created,time_updated)
                 VALUES (?1,?2,'/remote/work','project',?3,?4)",
                schema.session_table()
            ),
            params![id, format!("native {id}"), HISTORY, HISTORY + 2_000],
        )
        .unwrap();
}

fn v2_content(role: &str, text: &str, timestamp: i64) -> Value {
    if role == "assistant" {
        json!({"content":[{"type":"text","text":text}],"time":{"created":timestamp}})
    } else {
        json!({"text":text,"time":{"created":timestamp}})
    }
}

fn insert_message(
    writer: &Connection,
    schema: Schema,
    session: &str,
    seq: i64,
    role: &str,
    text: &str,
) {
    let id = format!("{session}-{seq}");
    let timestamp = HISTORY + seq * 1_000;
    match schema {
        Schema::V1 => {
            writer
                .execute_compat(
                    "INSERT INTO message (id,session_id,data,time_created) VALUES (?1,?2,?3,?4)",
                    params![
                        id.as_str(),
                        session,
                        json!({"role":role,"time":{"created":timestamp}}).to_string(),
                        timestamp
                    ],
                )
                .unwrap();
            writer
                .execute_compat(
                    "INSERT INTO part (id,message_id,session_id,data) VALUES (?1,?2,?3,?4)",
                    params![
                        format!("part-{id}"),
                        id.as_str(),
                        session,
                        json!({"type":"text","text":text}).to_string()
                    ],
                )
                .unwrap();
        }
        Schema::V2 => {
            writer
                .execute_compat(
                    "INSERT INTO session_message (id,session_id,type,seq,data,time_created)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        id.as_str(),
                        session,
                        role,
                        seq,
                        v2_content(role, text, timestamp).to_string(),
                        timestamp
                    ],
                )
                .unwrap();
        }
    }
}

fn populate_session(writer: &Connection, schema: Schema, id: &str) {
    insert_session(writer, schema, id);
    insert_message(writer, schema, id, 1, "user", "original question");
    insert_message(writer, schema, id, 2, "assistant", "original answer");
}

fn populate(writer: &Connection, schema: Schema) {
    for id in ["a-active", "b-archived"] {
        populate_session(writer, schema, id);
    }
}

fn database(path: &Path, schema: Schema) -> Connection {
    let writer = create_database(path, schema, true);
    populate(&writer, schema);
    assert!(sidecar(path, "-wal").is_file());
    writer
}

fn update_answer(writer: &Connection, schema: Schema, session: &str, text: &str) {
    let id = format!("{session}-2");
    let (table, key, value) = match schema {
        Schema::V1 => ("part", "message_id", json!({"type":"text","text":text})),
        Schema::V2 => (
            "session_message",
            "id",
            v2_content("assistant", text, HISTORY + 2_000),
        ),
    };
    writer
        .execute_compat(
            &format!("UPDATE {table} SET data=?1 WHERE {key}=?2"),
            params![value.to_string(), id.as_str()],
        )
        .unwrap();
}

fn poison_answer(writer: &Connection, schema: Schema, session: &str) {
    writer
        .execute_compat(
            &format!(
                "UPDATE {} SET data=X'FF' WHERE id=?1",
                schema.message_table()
            ),
            params![format!("{session}-2")],
        )
        .unwrap();
}

fn write_json(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    modified(path, NEW);
}

fn legacy_session(storage: &Path, id: &str, text: &str) -> PathBuf {
    let session = storage.join("session/project").join(format!("{id}.json"));
    let message_id = format!("{id}-legacy");
    write_json(
        &session,
        &json!({
            "id":id,"title":format!("legacy {id}"),"projectID":"project",
            "directory":"/remote/work","time":{"created":HISTORY,"updated":HISTORY}
        }),
    );
    write_json(
        &storage
            .join("message")
            .join(id)
            .join(format!("{message_id}.json")),
        &json!({"id":message_id,"sessionID":id,"role":"user","time":{"created":HISTORY}}),
    );
    write_json(
        &storage.join("part").join(&message_id).join("part.json"),
        &json!({"type":"text","text":text}),
    );
    session
}

fn remote_root(path: &Path, source_id: &str) -> ScanRoot {
    ScanRoot::remote(path.to_path_buf(), Origin::remote(source_id), None)
}

fn context(root: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![remote_root(root, "fixture")], since)
}

fn session<'a>(
    conversations: &'a [NormalizedConversation],
    id: &str,
) -> &'a NormalizedConversation {
    conversations
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some(id))
        .unwrap()
}

#[test]
fn database_and_wal_changes_replay_complete_v1_and_v2_histories() {
    for schema in [Schema::V1, Schema::V2] {
        for changed in ["database", "wal"] {
            let temp = tempfile::tempdir().unwrap();
            let db = temp.path().join("opencode.db");
            let writer = database(&db, schema);
            let wal = sidecar(&db, "-wal");
            let connector = OpenCodeConnector::new();
            let ctx = context(&db, Some(SINCE));
            age_database(&db);
            assert!(connector.scan(&ctx).unwrap().is_empty(), "{schema:?}");

            // Provider activity times stay old while committed history changes.
            update_answer(&writer, schema, "b-archived", "corrected historical answer");
            writer
                .execute(&format!(
                    "UPDATE {} SET title='corrected historical title' WHERE id='b-archived'",
                    schema.session_table()
                ))
                .unwrap();
            age_database(&db);
            modified(if changed == "wal" { &wal } else { &db }, NEW);
            let before = [
                (
                    db.clone(),
                    fs::read(&db).unwrap(),
                    fs::metadata(&db).unwrap().modified().unwrap(),
                ),
                (
                    wal.clone(),
                    fs::read(&wal).unwrap(),
                    fs::metadata(&wal).unwrap().modified().unwrap(),
                ),
            ];
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert!(sources.iter().any(|source| {
                source.source_path == db
                    && source.role == DiscoveredSourceRole::SqliteDatabase
                    && source.required_for_reconstruction
            }));
            assert!(sources.iter().any(|source| {
                source.source_path == wal
                    && source.role == DiscoveredSourceRole::MetadataSidecar
                    && source.required_for_reconstruction
            }));
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 2, "{schema:?} {changed}");
            let archived = session(&conversations, "b-archived");
            assert_eq!(
                archived.title.as_deref(),
                Some("corrected historical title")
            );
            assert_eq!(archived.messages.len(), 2);
            assert_eq!(archived.messages[0].content, "original question");
            assert_eq!(archived.messages[1].content, "corrected historical answer");
            assert_eq!(session(&conversations, "a-active").messages.len(), 2);
            assert!(conversations.iter().all(|conversation| {
                conversation
                    .messages
                    .iter()
                    .all(|message| message.created_at.unwrap() < SINCE)
            }));
            for (path, bytes, time) in before {
                assert_eq!(fs::read(&path).unwrap(), bytes);
                assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), time);
            }
        }
    }
}

#[test]
fn unchanged_native_inventory_blocks_fresh_legacy_without_decoding_payloads() {
    for schema in [Schema::V1, Schema::V2] {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("opencode");
        let db = store.join("opencode.db");
        let writer = database(&db, schema);
        insert_session(&writer, schema, "c-empty");
        poison_answer(&writer, schema, "b-archived");
        age_database(&db);
        for id in ["a-active", "b-archived", "c-empty"] {
            legacy_session(&store.join("storage"), id, "stale migration copy");
        }
        let independent =
            legacy_session(&store.join("storage"), "legacy-only", "independent legacy");
        let conversations = OpenCodeConnector::new()
            .scan(&context(&store, Some(SINCE)))
            .unwrap();
        assert_eq!(conversations.len(), 1, "{schema:?}");
        assert_eq!(conversations[0].source_path, independent);
        assert_eq!(conversations[0].messages[0].content, "independent legacy");
    }
}

#[test]
fn changed_empty_native_sessions_remain_authoritative_over_legacy_json() {
    for schema in [Schema::V1, Schema::V2] {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("opencode");
        let db = store.join("opencode.db");
        let writer = create_database(&db, schema, true);
        insert_session(&writer, schema, "empty-native");
        age_database(&db);
        modified(&sidecar(&db, "-wal"), NEW);
        legacy_session(&store.join("storage"), "empty-native", "must stay deleted");
        assert!(
            OpenCodeConnector::new()
                .scan(&context(&store, Some(SINCE)))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn first_native_owner_blocks_fresh_lower_priority_native_copies_before_payload_reads() {
    for schema in [Schema::V1, Schema::V2] {
        for empty in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let authoritative = temp.path().join("authoritative/opencode.db");
            let writer = create_database(&authoritative, schema, true);
            if empty {
                insert_session(&writer, schema, "shared");
            } else {
                populate_session(&writer, schema, "shared");
            }
            age_database(&authoritative);
            if empty {
                modified(&sidecar(&authoritative, "-wal"), NEW);
            }
            let stale = temp.path().join("stale-copy/opencode.db");
            let stale_writer = create_database(&stale, schema, true);
            populate_session(&stale_writer, schema, "shared");
            poison_answer(&stale_writer, schema, "shared");
            modified(&sidecar(&stale, "-wal"), NEW);
            let connector = OpenCodeConnector::new();
            // The lower-priority payload really is unreadable if selected alone.
            assert!(connector.scan(&context(&stale, Some(SINCE))).is_err());
            let ctx = ScanContext::with_roots(
                PathBuf::new(),
                vec![
                    remote_root(&authoritative, "same-host"),
                    remote_root(&stale, "same-host"),
                ],
                Some(SINCE),
            );
            assert!(
                connector.scan(&ctx).unwrap().is_empty(),
                "{schema:?} empty={empty}"
            );
        }
    }
}

#[test]
fn exact_root_owns_native_inventory_origin_and_workspace_in_both_orders() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("opencode");
    let db = store.join("opencode.db");
    let _writer = database(&db, Schema::V2);
    let legacy = temp.path().join("archive/storage");
    for id in ["a-active", "b-archived"] {
        legacy_session(&legacy, id, "stale copy from selected host");
    }
    let broad = remote_root(&store, "broad-host").with_rewrite("/remote", "/wrong");
    let exact = remote_root(&db, "selected-host").with_rewrite("/remote", "/correct");
    let connector = OpenCodeConnector::new();
    for mut roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad.clone()],
    ] {
        roots.push(remote_root(&legacy, "selected-host"));
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
        age_database(&db);
        assert!(
            connector.scan(&ctx).unwrap().is_empty(),
            "wrong native owner resurrected JSON"
        );
        modified(&sidecar(&db, "-wal"), NEW);
        let sources = connector.discover_source_files(&ctx).unwrap();
        let databases: Vec<_> = sources
            .iter()
            .filter(|source| source.source_path == db)
            .collect();
        assert_eq!(databases.len(), 1);
        assert_eq!(databases[0].origin, exact.origin);
        assert_eq!(databases[0].scan_root, db);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().all(|conversation| {
            conversation.source_path.starts_with(&db)
                && conversation.metadata["origin"] == json!(exact.origin)
                && conversation.workspace.as_deref() == Some(Path::new("/correct/work"))
        }));
    }
}

#[test]
fn native_ids_are_deduplicated_within_each_origin_instead_of_across_hosts() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("first/opencode.db");
    let second = temp.path().join("second/opencode.db");
    let _first_writer = database(&first, Schema::V1);
    let _second_writer = database(&second, Schema::V2);
    for (other_origin, expected) in [("first-host", 2), ("second-host", 4)] {
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                remote_root(&first, "first-host"),
                remote_root(&second, other_origin),
            ],
            None,
        );
        let conversations = OpenCodeConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), expected, "{other_origin}");
        assert_eq!(
            conversations
                .iter()
                .filter(|conversation| conversation.source_path.starts_with(&first))
                .count(),
            2
        );
        assert_eq!(
            conversations
                .iter()
                .filter(|conversation| conversation.source_path.starts_with(&second))
                .count(),
            expected - 2
        );
    }
}

#[test]
fn native_ownership_does_not_hide_another_origins_legacy_history() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("native/opencode.db");
    let _writer = database(&db, Schema::V1);
    let legacy = temp.path().join("other/storage");
    let legacy_file = legacy_session(&legacy, "a-active", "history from another host");
    for (other_origin, expected) in [("native-host", 2), ("legacy-host", 3)] {
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                remote_root(&db, "native-host"),
                remote_root(&legacy, other_origin),
            ],
            None,
        );
        let conversations = OpenCodeConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), expected, "{other_origin}");
        assert_eq!(
            conversations
                .iter()
                .filter(|conversation| conversation.source_path == legacy_file)
                .count(),
            expected - 2
        );
    }
}

#[test]
fn cancellation_stops_before_a_later_payload_and_errors_do_not_revive_owned_ids() {
    for schema in [Schema::V1, Schema::V2] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("native/opencode.db");
        let writer = database(&db, schema);
        insert_session(&writer, schema, "c-empty");
        poison_answer(&writer, schema, "b-archived");
        let legacy = temp.path().join("separate-archive/storage");
        for id in ["b-archived", "c-empty"] {
            legacy_session(&legacy, id, "must not replace native history");
        }
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![remote_root(&db, "fixture"), remote_root(&legacy, "fixture")],
            None,
        );
        let connector = OpenCodeConnector::new();
        let mut calls = 0;
        let error = connector
            .scan_with_callback(&ctx, &mut |conversation| {
                assert_eq!(conversation.external_id.as_deref(), Some("a-active"));
                calls += 1;
                anyhow::bail!("consumer stopped before later payload")
            })
            .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(error.to_string(), "consumer stopped before later payload");

        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered.len(), 1, "{schema:?}");
        assert_eq!(delivered[0].external_id.as_deref(), Some("a-active"));
        assert!(format!("{error:#}").contains(&db.display().to_string()));
    }
}

#[test]
fn one_read_transaction_keeps_later_messages_and_parts_consistent() {
    for schema in [Schema::V1, Schema::V2] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("opencode.db");
        let writer = database(&db, schema);
        let connector = OpenCodeConnector::new();
        let ctx = context(&db, None);
        let mut delivered = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conversation| {
                if delivered.is_empty() {
                    assert_eq!(conversation.external_id.as_deref(), Some("a-active"));
                    update_answer(&writer, schema, "b-archived", "next committed answer");
                }
                delivered.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(delivered.len(), 2, "{schema:?}");
        assert_eq!(
            session(&delivered, "b-archived").messages[1].content,
            "original answer"
        );
        assert_eq!(
            session(&connector.scan(&ctx).unwrap(), "b-archived").messages[1].content,
            "next committed answer"
        );
    }
}

#[test]
fn failed_native_store_defers_error_and_blocks_only_its_own_legacy_directory() {
    let temp = tempfile::tempdir().unwrap();
    let broken_store = temp.path().join("broken/opencode");
    fs::create_dir_all(&broken_store).unwrap();
    let broken = broken_store.join("opencode.db");
    fs::write(&broken, [0x5a_u8; 4096]).unwrap();
    legacy_session(
        &broken_store.join("storage"),
        "unowned-stale",
        "stale failed-store history",
    );
    let healthy_store = temp.path().join("healthy/opencode");
    let healthy = healthy_store.join("opencode.db");
    let _writer = database(&healthy, Schema::V2);
    let healthy_legacy = legacy_session(
        &healthy_store.join("storage"),
        "healthy-legacy",
        "healthy old store",
    );
    let independent_store = temp.path().join("independent/storage");
    let independent = legacy_session(&independent_store, "independent", "independent history");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            remote_root(&broken_store, "fixture"),
            remote_root(&healthy_store, "fixture"),
            remote_root(&independent_store, "fixture"),
        ],
        None,
    );
    let connector = OpenCodeConnector::new();
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 4);
    assert!(
        delivered
            .iter()
            .any(|conversation| conversation.source_path == healthy_legacy)
    );
    assert!(
        delivered
            .iter()
            .any(|conversation| conversation.source_path == independent)
    );
    assert!(
        delivered
            .iter()
            .all(|conversation| !conversation.source_path.starts_with(&broken_store))
    );
    assert!(format!("{error:#}").contains(&broken.display().to_string()));
    let mut calls = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            calls += 1;
            anyhow::bail!("consumer cancellation overrides deferred source error")
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(
        error.to_string(),
        "consumer cancellation overrides deferred source error"
    );
}

#[test]
fn exact_database_and_wal_events_keep_origin_workspace_and_selected_scope() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("selected/opencode.db");
    let _writer = database(&db, Schema::V1);
    let unrelated = temp.path().join("unrelated/opencode.db");
    let _unrelated_writer = database(&unrelated, Schema::V2);
    legacy_session(
        &temp.path().join("selected/storage"),
        "legacy-decoy",
        "not part of this file event",
    );
    let connector = OpenCodeConnector::new();
    for event in [&db, &sidecar(&db, "-wal")] {
        let root = remote_root(event, "selected-host").with_rewrite("/remote", "/local");
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert!(!sources.is_empty());
        assert!(sources.iter().all(|source| {
            source.origin == root.origin && source.source_path.parent() == db.parent()
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 2);
        assert!(conversations.iter().all(|conversation| {
            conversation.source_path.starts_with(&db)
                && conversation.metadata["origin"] == json!(root.origin)
                && conversation.workspace.as_deref() == Some(Path::new("/local/work"))
        }));
    }
}

#[test]
fn removed_native_and_copied_wal_events_refresh_only_the_selected_database() {
    for source in [
        "~/.local/share/opencode/opencode.db-wal",
        "~/Library/Application Support/opencode/opencode.db-wal",
        r"C:\Users\alice\AppData\Roaming\opencode\opencode.db-wal",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("opaque_transport_hash");
        let db = wrapper.join("opencode.db");
        let writer = create_database(&db, Schema::V2, false);
        populate(&writer, Schema::V2);
        settled_sqlite::settle(writer, &db);
        let wal = sidecar(&db, "-wal");
        assert!(!wal.exists());
        age_database(&db);
        let connector = OpenCodeConnector::new();
        assert!(
            connector
                .scan(&context(&db, Some(SINCE)))
                .unwrap()
                .is_empty()
        );
        let decoy_store = wrapper.join("opencode");
        fs::create_dir_all(&decoy_store).unwrap();
        fs::write(
            decoy_store.join("opencode.db"),
            b"out of scope corrupt database",
        )
        .unwrap();
        legacy_session(
            &wrapper.join("storage"),
            "legacy-decoy",
            "out of scope migration copy",
        );
        let copied = remote_root(&wrapper, "copied-host").with_mirrored_source_path(source);
        let exact = remote_root(&db, "copied-host");
        for roots in [
            vec![remote_root(&wal, "copied-host")],
            vec![copied.clone()],
            vec![copied.clone(), exact.clone()],
            vec![exact, copied.clone()],
        ] {
            let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources.len(), 1, "{source}");
            assert_eq!(sources[0].source_path, db);
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 2, "{source}");
            assert!(
                conversations
                    .iter()
                    .all(|conversation| conversation.source_path.starts_with(&db))
            );
        }
        fs::remove_file(&db).unwrap();
        for root in [remote_root(&wal, "copied-host"), copied] {
            let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
    }
}

#[test]
fn exclusions_reject_the_bundle_before_opening_current_or_future_sidecars() {
    for wal in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let db = temp.path().join("opencode.db");
        let writer = create_database(&db, Schema::V1, wal);
        populate(&writer, Schema::V1);
        for excluded in [db.clone(), sidecar(&db, "-wal"), sidecar(&db, "-shm")] {
            let output = Command::new(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("opencode_exclusion_child")
                .env(EXCLUSION_CHILD, &db)
                .env("CASS_EXCLUDE_PATHS", excluded)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[test]
fn opencode_exclusion_child() {
    let Some(db) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let ctx = context(&db, None).with_progress_tick(Arc::new(|| {
        panic!("excluded stores must not reach parsing")
    }));
    let connector = OpenCodeConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[test]
fn boundary_fallback_streams_without_certifying_a_database_only_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("opencode.db");
    let _writer = database(&db, Schema::V2);
    let connector = OpenCodeConnector::new();
    let ctx = context(&db, None);
    assert!(connector.supports_streaming_scan());
    assert!(!connector.supports_source_boundaries());
    let direct = connector.scan(&ctx).unwrap();
    let mut delivered = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("cross-source scanner cannot certify this source")
                }),
                on_source_complete: Some(&mut |_| panic!("database-only completion is unsafe")),
            },
            &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(direct.len(), 2);
    assert_eq!(
        serde_json::to_value(direct).unwrap(),
        serde_json::to_value(delivered).unwrap()
    );
}

#[test]
fn v1_sqlite_replays_column_only_part_ids_in_native_order() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("opencode.db");
    let writer = create_database(&db, Schema::V1, false);
    insert_session(&writer, Schema::V1, "ses_one");
    writer
        .execute_batch(
            r#"INSERT INTO message (id,session_id,data,time_created)
        VALUES ('msg_one','ses_one','{"role":"assistant"}',100)"#,
        )
        .unwrap();
    // Real 1.x message parts have neither an ID nor an index inside data.
    // Insertion order and lexical text order both disagree with their IDs.
    for (id, data) in [
        ("prt_03", json!({"type":"text","text":"A last answer"})),
        ("prt_01", json!({"type":"text","text":"Z first preamble"})),
        (
            "prt_02",
            json!({"type":"tool","tool":"read","state":{"output":"middle result"}}),
        ),
    ] {
        writer.execute_compat(
            "INSERT INTO part (id,message_id,session_id,data) VALUES (?1,'msg_one','ses_one',?2)",
            params![id, data.to_string()],
        ).unwrap();
    }
    drop(writer);
    let conversations = OpenCodeConnector::new().scan(&context(&db, None)).unwrap();
    let msg = &conversations[0].messages[0];
    assert_eq!(
        msg.content,
        "Z first preamble\n\n[Tool Output]\nmiddle result\n\nA last answer"
    );
    assert_eq!(msg.invocations[0].call_id.as_deref(), Some("prt_02"));
}
