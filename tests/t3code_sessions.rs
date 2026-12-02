//! T3's projection schemas (upstream migrations 005 and 055) can coexist
//! during a transcript migration. Exercise the public reader on real stores.
#![cfg(feature = "t3code")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, Connector, NormalizedConversation, Origin,
    ScanContext, ScanRoot, T3CodeConnector, detect_installed_agents, get_connector_factories,
};
use tempfile::tempdir;

const V1: &str = include_str!("../fixtures/t3code/v1.sql");
const V2: &str = include_str!("../fixtures/t3code/v2.sql");

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_owned())],
        since,
    )
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    T3CodeConnector::new().scan(&context(path, None)).unwrap()
}

fn store(path: &Path, sql: &str) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer.execute_batch(sql).unwrap();
    writer
}

fn contents(conv: &NormalizedConversation) -> Vec<&str> {
    conv.messages.iter().map(|m| m.content.as_str()).collect()
}

fn wal(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-wal");
    name.into()
}

fn detect(path: &Path) -> bool {
    detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["t3code".into()]),
        include_undetected: true,
        root_overrides: vec![AgentDetectRootOverride {
            slug: "t3code".into(),
            root: path.to_owned(),
        }],
    })
    .unwrap()
    .installed_agents[0]
        .detected
}

#[test]
fn v1_is_schema_admitted_and_preserves_thread_identity_workspace_and_message_time() {
    let tmp = tempdir().unwrap();
    let file = tmp.path().join(".t3/userdata/state.sqlite");
    drop(store(&file, V1));
    assert!(detect(&file));
    assert!(
        get_connector_factories()
            .iter()
            .any(|(slug, _)| *slug == "t3code")
    );
    let convs = scan(&file);
    assert_eq!(convs.len(), 1);
    let conv = &convs[0];
    assert_eq!(conv.agent_slug, "t3code");
    assert_eq!(conv.external_id.as_deref(), Some("legacy"));
    assert_eq!(conv.source_path, file);
    assert_eq!(conv.workspace.as_deref(), Some(Path::new("/repo/t3-work")));
    assert_eq!(contents(conv), ["Legacy question", "Legacy answer 世界"]);
    assert_eq!(conv.messages[0].extra["message_id"], "first");
    assert_eq!(conv.messages[0].created_at, Some(1_767_323_045_001));
    assert_eq!(
        serde_json::to_value(&convs).unwrap(),
        serde_json::to_value(scan(&file)).unwrap()
    );

    let impostor = tmp.path().join("other/state.sqlite");
    drop(store(&impostor, "CREATE TABLE notes (thread_id TEXT);"));
    assert!(!detect(&impostor));
    assert!(scan(&impostor).is_empty());
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::remote(
            file.clone(),
            Origin::remote_with_host("other", "other.example"),
            None,
        )],
        None,
    );
    assert!(
        T3CodeConnector::new()
            .discover_source_files(&ctx)
            .unwrap()
            .is_empty()
    );
    assert!(T3CodeConnector::new().scan(&ctx).unwrap().is_empty());
}

const MIXED: &str = r#"
INSERT INTO projection_projects SELECT 'gone-project',title,workspace_root,default_model,scripts_json,created_at,updated_at,updated_at FROM projection_projects WHERE project_id='prj';
INSERT INTO projection_threads SELECT 'deleted',project_id,title,model,branch,worktree_path,latest_turn_id,created_at,updated_at,NULL FROM projection_threads WHERE thread_id='legacy';
INSERT INTO projection_threads SELECT 'legacy-only',project_id,title,model,branch,worktree_path,latest_turn_id,created_at,updated_at,NULL FROM projection_threads WHERE thread_id='legacy';
INSERT INTO projection_threads SELECT 'gone-project-thread','gone-project',title,model,branch,worktree_path,latest_turn_id,created_at,updated_at,NULL FROM projection_threads WHERE thread_id='legacy';
INSERT INTO projection_thread_messages SELECT 'deleted-old','deleted',turn_id,role,'PRIVATE_DELETED',0,created_at,updated_at FROM projection_thread_messages WHERE message_id='first';
INSERT INTO projection_thread_messages SELECT 'legacy-only-user','legacy-only',turn_id,role,'Legacy only',0,created_at,updated_at FROM projection_thread_messages WHERE message_id='first';
INSERT INTO projection_thread_messages SELECT 'gone-project-user','gone-project-thread',turn_id,role,'PRIVATE_PROJECT',0,created_at,updated_at FROM projection_thread_messages WHERE message_id='first';
INSERT INTO orchestration_v2_projection_threads VALUES
('legacy','prj','Migrated title','claude-agent','full-access','default',NULL,'2026-01-02T03:04:05Z','2026-01-02T03:04:09Z',NULL,NULL,'{"resume":"PRIVATE_RESUME"}'),
('deleted','prj','Hidden','codex','full-access','default',NULL,'2026-01-02T03:04:05Z','2026-01-02T03:04:05Z',NULL,'2026-01-02T03:04:06Z','{}');
INSERT INTO orchestration_v2_projection_messages VALUES
('first','legacy',NULL,NULL,'user',0,'2026-01-02T03:04:05.001Z','2026-01-02T03:04:05.001Z','{"text":"V2 question","attachments":[{"url":"PRIVATE_ATTACHMENT"}]}'),
('third','legacy',NULL,NULL,'assistant',0,'2026-01-02T03:04:08Z','2026-01-02T03:04:08Z','{"text":"V2 reply"}'),
('hidden','legacy',NULL,NULL,'system',0,'2026-01-02T03:04:09Z','2026-01-02T03:04:09Z','{"text":"PRIVATE_SYSTEM"}');
CREATE TABLE orchestration_v2_legacy_imports (
  thread_id TEXT PRIMARY KEY, source_updated_at TEXT NOT NULL, shell_imported_at TEXT NOT NULL,
  transcript_imported_at TEXT, imported_message_count INTEGER NOT NULL DEFAULT 0, last_error TEXT
);
INSERT INTO orchestration_v2_legacy_imports VALUES ('legacy','2026-01-02T03:04:07Z','2026-01-02T03:04:07Z',NULL,0,NULL);
"#;

#[test]
fn mixed_store_reads_pending_history_once_and_respects_completion_and_tombstones() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join(".t3/userdata");
    let old = dir.join("state.sqlite");
    drop(store(&old, V1));
    let file = dir.join("statev2.sqlite");
    let writer = store(&file, V1);
    writer.execute_batch(V2).unwrap();
    writer.execute_batch(MIXED).unwrap();
    let pending = scan(&dir);
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|c| c.source_path == file));
    assert!(
        pending
            .iter()
            .any(|c| c.external_id.as_deref() == Some("legacy-only"))
    );
    let migrated = pending
        .iter()
        .find(|c| c.external_id.as_deref() == Some("legacy"))
        .unwrap();
    assert_eq!(migrated.title.as_deref(), Some("Migrated title"));
    assert_eq!(
        contents(migrated),
        ["V2 question", "Legacy answer 世界", "V2 reply"]
    );
    assert!(
        !serde_json::to_string(&pending)
            .unwrap()
            .contains("PRIVATE_")
    );

    writer.execute("UPDATE orchestration_v2_legacy_imports SET transcript_imported_at = '2026-01-02T04:00:00Z' WHERE thread_id='legacy'").unwrap();
    let finished = scan(&dir);
    let migrated = finished
        .iter()
        .find(|c| c.external_id.as_deref() == Some("legacy"))
        .unwrap();
    assert_eq!(contents(migrated), ["V2 question", "V2 reply"]);
    assert_eq!(
        contents(&scan(&old)[0]),
        ["Legacy question", "Legacy answer 世界"]
    );
    assert!(scan(&dir.join("missing/state.sqlite")).is_empty());
}

#[test]
fn wal_only_updates_are_visible_and_a_checkpoint_event_selects_the_same_database() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("userdata/state.sqlite");
    let writer = store(&db, V1);
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer.execute("UPDATE projection_thread_messages SET text='Committed in WAL' WHERE message_id='second'").unwrap();
    let sidecar = wal(&db);
    assert!(sidecar.is_file());
    fs::OpenOptions::new()
        .write(true)
        .open(&db)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
    let bytes = fs::read(&db).unwrap();
    let wal_bytes = fs::read(&sidecar).unwrap();
    let incremental = T3CodeConnector::new()
        .scan(&context(&db, Some(1_700_000_000_000)))
        .unwrap();
    assert_eq!(
        contents(&incremental[0]),
        ["Legacy question", "Committed in WAL"]
    );
    assert_eq!(fs::read(&db).unwrap(), bytes);
    assert_eq!(fs::read(&sidecar).unwrap(), wal_bytes);
    writer.execute("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    drop(writer);
    assert_eq!(
        contents(&scan(&sidecar)[0]),
        ["Legacy question", "Committed in WAL"]
    );
}

#[test]
fn excluded_database_or_wal_skips_the_store() {
    let tmp = tempdir().unwrap();
    let db = tmp.path().join("state.sqlite");
    drop(store(&db, V1));
    for path in [&db, &wal(&db)] {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "t3_exclusion_child", "--nocapture"])
            .env("FAD_T3_EXCLUSION_DB", &db)
            .env("CASS_EXCLUDE_PATHS", path)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn t3_exclusion_child() {
    let Some(db) = std::env::var_os("FAD_T3_EXCLUSION_DB") else {
        return;
    };
    let path = Path::new(&db);
    assert!(
        T3CodeConnector::new()
            .discover_source_files(&context(path, None))
            .unwrap()
            .is_empty()
    );
    assert!(scan(path).is_empty());
}

#[test]
fn v2_search_uses_settled_authored_text_and_preserves_provider_handoffs() {

    const PLACEHOLDER: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("statev2.sqlite");
    let writer = store(&file, V1);
    writer.execute_batch(V2).unwrap();
    writer.execute_batch(MIXED).unwrap();
    writer.execute_batch(r#"
        ALTER TABLE orchestration_v2_projection_messages ADD COLUMN search_text TEXT;
        CREATE TABLE orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT, provider TEXT);
        INSERT INTO orchestration_v2_projection_runs VALUES ('a','legacy','codex'), ('b','legacy','claude-agent');
        UPDATE orchestration_v2_projection_messages SET payload_json='{"text":"GENERATED","createdBy":"system"}', search_text='HIDDEN readable notice' WHERE message_id='first';
        UPDATE orchestration_v2_projection_messages SET run_id='a', payload_json='{"text":"[Assistant quote](t3-citation://v1/env/thread/message?text=a%20citation)","createdBy":"agent"}', search_text='Shared citation' WHERE message_id='third';
    "#).unwrap();
    let near = format!("{PLACEHOLDER} Explain that notice.");
    writer.execute_batch(&format!(r#"
        INSERT INTO orchestration_v2_projection_messages
            (message_id,thread_id,run_id,role,streaming,created_at,updated_at,payload_json) VALUES
        ('second','legacy','b','assistant',1,'2026-01-02T03:04:10Z','2026-01-02T03:04:10Z','{{"text":"Live delta"}}'),
        ('bootstrap','legacy','b','user',0,'2026-01-02T03:04:10Z','2026-01-02T03:04:10Z','{{"text":"{PLACEHOLDER}"}}'),
        ('effort','legacy','b','user',0,'2026-01-02T03:04:10Z','2026-01-02T03:04:10Z','{{"text":"uLtRaThiNk:\ufeff\n{PLACEHOLDER}"}}'),
        ('near','legacy','b','user',0,'2026-01-02T03:04:10Z','2026-01-02T03:04:10Z','{{"text":"{near}","createdBy":"user"}}'),
        ('reply','legacy','b','assistant',0,'2026-01-02T03:04:10Z','2026-01-02T03:04:10Z','{{"text":"Shared answer"}}');
    "#)).unwrap();
    let conv = scan(&file)
        .into_iter()
        .find(|c| c.external_id.as_deref() == Some("legacy"))
        .unwrap();
    assert_eq!(
        contents(&conv),
        ["Shared citation", near.as_str(), "Shared answer"]
    );
    let providers: Vec<_> = conv
        .messages
        .iter()
        .filter(|m| m.content.contains("Shared"))
        .map(|m| m.extra["provider"].as_str().unwrap())
        .collect();
    assert_eq!(providers, ["codex", "claude-agent"]);

    // The same row becomes searchable as soon as its provider settles it.
    writer
        .execute(
            "UPDATE orchestration_v2_projection_messages SET streaming=0 WHERE message_id='second'",
        )
        .unwrap();
    assert!(
        scan(&file)
            .iter()
            .flat_map(|c| &c.messages)
            .any(|m| m.content == "Live delta")
    );
}

#[test]
fn subagent_filter_uses_thread_lineage_without_resurrecting_legacy_messages() {
    const TEST: &str = "subagent_filter_uses_thread_lineage_without_resurrecting_legacy_messages";
    if let Some(db) = std::env::var_os("FAD_T3_LINEAGE_DB") {
        let rows = scan(Path::new(&db));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].external_id.as_deref(), Some("legacy-only"));
        return;
    }
    let tmp = tempdir().unwrap();
    let file = tmp.path().join("statev2.sqlite");
    let writer = store(&file, V1);
    writer.execute_batch(V2).unwrap();
    writer.execute_batch(MIXED).unwrap();
    writer.execute(r#"UPDATE orchestration_v2_projection_threads SET payload_json='{"lineage":{"relationshipToParent":"subagent"}}' WHERE thread_id='legacy'"#).unwrap();
    drop(writer);
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env("CASS_SKIP_SUBAGENTS", "1")
        .env("FAD_T3_LINEAGE_DB", &file)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
