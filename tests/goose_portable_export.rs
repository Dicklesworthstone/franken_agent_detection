//! Public source selection and normalization for native Goose JSON exports.
#![cfg(feature = "goose")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::token_extraction::extract_tokens_for_agent;
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, GooseConnector, Origin, ScanContext, ScanRoot, TokenDataSource,
};
use serde_json::{Value, json};

fn export() -> Value {
    json!({
        "id": "20251114_12",
        "name": "Review a restored working tree",
        "working_dir": "/remote/work",
        "created_at": "2025-11-14T00:00:00Z",
        "updated_at": "2025-11-14T00:00:12Z",
        "extension_data": {},
        "message_count": 3,
        "session_type": "user",
        "provider_name": "session-provider",
        "model_config": {"model": "session-model"},
        "conversation": [
            {
                "id": "question", "role": "user", "created": 1763078409,
                "content": [{"type":"text","text":"Which file changed?"}],
                "metadata": {"userVisible":true,"agentVisible":true}
            },
            {
                "id": "request", "role": "assistant", "created": 1763078404,
                "content": [
                    {"type":"text","text":"I will check."},
                    {"type":"toolRequest","id":"lookup","toolCall":{"status":"success",
                        "value":{"name":"lookup_file","arguments":{"path":"main.rs"}}}}
                ],
                "metadata": {
                    "userVisible":true,"agentVisible":true,
                    "inference": {"provider":"recorded-provider","requestedModel":"alias",
                        "resolvedModel":"recorded-model"},
                    "usage":{"inputTokens":11,"outputTokens":3,"totalTokens":14}
                }
            },
            {
                "id":"result","role":"user","created":1763078410,
                "content":[{"type":"toolResponse","id":"lookup","toolResult":{"status":"success",
                    "value":{"content":[{"type":"text","text":"src/main.rs"}]}}}],
                "metadata":{"userVisible":true,"agentVisible":true}
            }
        ]
    })
}

fn write(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
}

fn set_mtime(path: &Path, millis: i64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap()))
        .unwrap();
}

fn explicit(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since,
    )
}

#[test]
fn exact_export_keeps_native_identity_order_usage_invocations_and_remote_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("renamed archive.json");
    write(&path, &export());
    let origin = Origin::remote("archive-host");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::remote(path.clone(), origin.clone(), None)
                .with_rewrite("/remote", "/restored"),
        ],
        None,
    );
    let connector = GooseConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, path);
    assert_eq!(sources[0].role, DiscoveredSourceRole::PrimarySessionLog);
    assert!(sources[0].required_for_reconstruction);
    assert_eq!(sources[0].origin, origin);

    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let session = &conversations[0];
    assert_eq!(session.source_path, path);
    assert_eq!(session.external_id.as_deref(), Some("20251114_12"));
    assert_eq!(
        session.title.as_deref(),
        Some("Review a restored working tree")
    );
    assert_eq!(
        session.workspace.as_deref(),
        Some(Path::new("/restored/work"))
    );
    assert_eq!(session.metadata["source"], "json_export");
    assert_eq!(session.metadata["origin"]["source_id"], "archive-host");
    assert_eq!(session.started_at, Some(1_763_078_400_000));
    assert_eq!(session.ended_at, Some(1_763_078_412_000));

    let [question, request, result] = session.messages.as_slice() else {
        panic!("expected the three exported turns in producer order");
    };
    assert_eq!(question.extra["message_id"], "question");
    assert_eq!(question.content, "Which file changed?");
    assert_eq!(request.extra["message_id"], "request");
    assert_eq!(request.created_at, Some(1_763_078_404_000));
    assert_eq!(request.content, "I will check.");
    assert_eq!(request.author.as_deref(), Some("recorded-model"));
    assert_eq!(request.invocations.len(), 1);
    let invocation = &request.invocations[0];
    assert_eq!(invocation.call_id.as_deref(), Some("lookup"));
    assert_eq!(invocation.name, "lookup_file");
    assert_eq!(invocation.arguments, Some(json!({"path":"main.rs"})));
    let usage = extract_tokens_for_agent("goose", &request.extra, &request.content, &request.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.provider.as_deref(), Some("recorded-provider"));
    assert_eq!(usage.input_tokens, Some(11));
    assert_eq!(usage.output_tokens, Some(3));
    assert_eq!(usage.tool_call_count, 1);
    assert_eq!(result.extra["message_id"], "result");
    assert_eq!(result.role, "tool");
    assert_eq!(result.content, "[Tool Result]\nsrc/main.rs");
    assert_eq!(
        result.extra["cass"]["tool_results"][0]["tool_call_id"],
        "lookup"
    );
    assert!(result.invocations.is_empty());
}

#[test]
fn historical_descriptions_survive_and_source_mtime_controls_incremental_replay() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("prior-version.json");
    let mut older = export();
    let object = older.as_object_mut().unwrap();
    object.remove("name");
    object.remove("session_type");
    object.remove("provider_name");
    object.remove("model_config");
    object.insert("description".into(), json!("Historical title"));
    write(&path, &older);

    let modified = 1_800_000_000_000_i64;
    set_mtime(&path, modified);
    let connector = GooseConnector::new();
    let stale = explicit(&path, Some(modified + 2_000));
    assert!(connector.discover_source_files(&stale).unwrap().is_empty());
    assert!(connector.scan(&stale).unwrap().is_empty());
    let fresh = explicit(&path, Some(modified - 1));
    assert_eq!(connector.discover_source_files(&fresh).unwrap().len(), 1);
    let sessions = connector.scan(&fresh).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title.as_deref(), Some("Historical title"));
    assert_eq!(sessions[0].messages.len(), 3);
}

#[test]
fn directory_scans_and_foreign_json_do_not_advertise_portable_histories() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("portable.json");
    write(&path, &export());
    let foreign = temp.path().join("workspace.json");
    write(
        &foreign,
        &json!({"id":"settings","name":"Not a session","conversation":[]}),
    );
    let connector = GooseConnector::new();
    for selection in [temp.path(), foreign.as_path()] {
        let ctx = explicit(selection, None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
}

#[test]
fn renamed_exports_coalesce_only_within_their_own_origin_and_store() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original.json");
    let copy = temp.path().join("renamed.json");
    let other_dir = temp.path().join("other-profile");
    fs::create_dir(&other_dir).unwrap();
    let other = other_dir.join("independent.json");
    for file in [&path, &copy, &other] {
        write(file, &export());
    }
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::remote(path.clone(), Origin::remote("first"), None),
            ScanRoot::remote(copy.clone(), Origin::remote("first"), None),
            ScanRoot::remote(other.clone(), Origin::remote("first"), None),
            ScanRoot::remote(path.clone(), Origin::remote("second"), None),
        ],
        None,
    );

    let sessions = GooseConnector::new().scan(&ctx).unwrap();
    assert_eq!(sessions.len(), 3);
    assert!(
        sessions
            .iter()
            .all(|session| session.external_id.as_deref() == Some("20251114_12"))
    );
    assert_eq!(
        sessions
            .iter()
            .filter(|s| {
                s.metadata["origin"]["source_id"] == "first"
                    && (s.source_path == path || s.source_path == copy)
            })
            .count(),
        1
    );
    assert!(
        sessions
            .iter()
            .any(|s| s.metadata["origin"]["source_id"] == "first" && s.source_path == other)
    );
    assert!(
        sessions
            .iter()
            .any(|s| s.metadata["origin"]["source_id"] == "second" && s.source_path == path)
    );
}

#[test]
fn a_selected_native_store_owns_its_export_after_the_export_is_copied() {
    use franken_agent_detection::connectors::sqlite_sync::Connection;

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("backed-up.json");
    write(&path, &export());
    let db_path = temp.path().join("sessions.db");
    let db = Connection::open(db_path.to_str().unwrap()).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, description TEXT, working_dir TEXT,
            created_at INTEGER, updated_at INTEGER);
         CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT,
            content_json TEXT, created_timestamp INTEGER, tokens INTEGER);
         INSERT INTO sessions VALUES('20251114_12','Native title','/work',1700000000,1700000001);
         INSERT INTO messages VALUES(1,'20251114_12','user',
            '[{\"type\":\"text\",\"text\":\"Native conversation\"}]',1700000000,NULL);",
    )
    .unwrap();
    drop(db);
    let roots = vec![
        ScanRoot::local(path.clone()),
        ScanRoot::local(db_path.clone()),
    ];
    let connector = GooseConnector::new();
    let full = ScanContext::with_roots(PathBuf::new(), roots.clone(), None);
    let sessions = connector.scan(&full).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].messages[0].content, "Native conversation");

    set_mtime(&db_path, 1_700_000_000_000);
    let wal = temp.path().join("sessions.db-wal");
    if wal.is_file() {
        set_mtime(&wal, 1_700_000_000_000);
    }
    set_mtime(&path, 1_800_000_000_000);
    let fresh_copy = ScanContext::with_roots(PathBuf::new(), roots, Some(1_750_000_000_000));
    assert!(connector.scan(&fresh_copy).unwrap().is_empty());
}

#[test]
fn file_data_dir_never_falls_back_to_live_goose_histories_and_respects_exclusions() {
    let temp = tempfile::tempdir().unwrap();
    let live = temp.path().join("profile");
    let sessions = live.join("data/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join("unrelated.jsonl"),
        r#"{"role":"user","content":"live history"}"#,
    )
    .unwrap();
    let archive = temp.path().join("exact.json");
    write(&archive, &export());
    for excluded in [false, true] {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("goose_portable_scope_child")
            .env("GOOSE_PATH_ROOT", &live)
            .env("GOOSE_SQLITE_DB", sessions.join("missing.db"))
            .env("FAD_GOOSE_ARCHIVE_FIXTURE", &archive)
            .env(
                "CASS_EXCLUDE_PATHS",
                if excluded {
                    archive.as_os_str()
                } else {
                    std::ffi::OsStr::new("")
                },
            )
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

#[test]
fn goose_portable_scope_child() {
    let Some(path) = std::env::var_os("FAD_GOOSE_ARCHIVE_FIXTURE").map(PathBuf::from) else {
        return;
    };
    let excluded = std::env::var_os("CASS_EXCLUDE_PATHS").is_some_and(|v| !v.is_empty());
    let connector = GooseConnector::new();
    let exact = ScanContext::local_default(path.clone(), None);
    let sources = connector.discover_source_files(&exact).unwrap();
    let sessions = connector.scan(&exact).unwrap();
    if excluded {
        assert!(sources.is_empty());
        assert!(sessions.is_empty());
    } else {
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, path);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].external_id.as_deref(), Some("20251114_12"));
    }

    let removed = ScanContext::local_default(path.with_file_name("removed.json"), None);
    assert!(
        connector
            .discover_source_files(&removed)
            .unwrap()
            .is_empty()
    );
    assert!(connector.scan(&removed).unwrap().is_empty());
}

#[test]
fn foreign_json_does_not_reopen_an_unchanged_native_store() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("sessions.db");
    fs::write(&db, b"unrelated unreadable native store").unwrap();
    set_mtime(&db, 1_700_000_000_000);
    let settings = temp.path().join("settings.json");
    write(
        &settings,
        &json!({"agent": "another tool", "conversation": []}),
    );
    set_mtime(&settings, 1_800_000_000_000);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(db), ScanRoot::local(settings)],
        Some(1_750_000_000_000),
    );
    let connector = GooseConnector::new();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn named_local_archives_pick_up_histories_copied_with_preserved_mtimes() {
    let temp = tempfile::tempdir().unwrap();
    let portable = temp.path().join("backup.json");
    let legacy = temp.path().join("legacy.jsonl");
    write(&portable, &export());
    fs::write(&legacy, r#"{"role":"user","content":"Archived question"}"#).unwrap();
    let since = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let mut roots = vec![ScanRoot::local(portable), ScanRoot::local(legacy)];
    for root in &mut roots {
        set_mtime(&root.path, 1_600_000_000_000);
        root.origin.source_id = "restored-backup".to_string();
    }
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(since));
    let connector = GooseConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(
        sources
            .iter()
            .all(|source| source.modified_at_ms == Some(1_600_000_000_000))
    );
    let sessions = connector.scan(&ctx).unwrap();
    let mut ids: Vec<_> = sessions
        .iter()
        .map(|session| session.external_id.as_deref().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["20251114_12", "legacy"]);
}
