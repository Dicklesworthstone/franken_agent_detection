//! A qualified Qwen copy names a single source inside its transport container.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{Connector, Origin, QwenConnector, ScanContext, ScanRoot};
use serde_json::json;

const ID: &str = "11111111-2222-3333-4444-555555555555";

fn put(path: &Path, payload: serde_json::Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, payload.to_string()).unwrap();
}

fn native() -> serde_json::Value {
    json!({"uuid":"u","parentUuid":null,"sessionId":ID,"type":"user","cwd":"/old/work",
        "message":{"parts":[{"text":"native"}]}})
}

fn legacy() -> serde_json::Value {
    json!({"sessionId":"legacy","messages":[{"type":"user","content":"legacy"}]})
}

fn ctx(container: &Path, source: &str) -> ScanContext {
    let root = ScanRoot::remote(container.to_owned(), Origin::remote("qwen-host"), None)
        .with_rewrite("/old", "/mapped")
        .with_mirrored_source_path(source);
    ScanContext::with_roots(PathBuf::new(), vec![root], None)
}

#[test]
fn application_and_home_copies_include_current_and_legacy_stores() {
    for (source, layout) in [
        ("~/.qwen", ".qwen"),
        ("~/.qwen/", ""),
        ("/home/alice", "alice/.qwen"),
        ("~/", ".qwen"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        let payload = container.join(layout);
        let current = payload.join(format!("projects/p/chats/{ID}.jsonl"));
        let previous = payload.join("tmp/p/chats/session-legacy.json");
        put(&current, native());
        put(&previous, legacy());
        put(&container.join("decoy/chats/session-x.json"), legacy());
        let connector = QwenConnector::new();
        let ctx = ctx(&container, source);
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 2, "{source}");
        let mut scanned: Vec<_> = connector
            .scan(&ctx)
            .unwrap()
            .into_iter()
            .map(|c| c.source_path)
            .collect();
        scanned.sort();
        assert_eq!(scanned, [current, previous], "{source}");
    }
}

#[test]
fn invalid_selected_source_never_imports_transport_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    put(
        &container.join(format!(".qwen/projects/decoy/chats/{ID}.jsonl")),
        native(),
    );
    for source in [
        "~/.qwen/projects/missing",
        "~/.claude/projects/decoy",
        "~/.qwen/projects/../projects/decoy",
    ] {
        let ctx = ctx(&container, source);
        assert!(
            QwenConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty(),
            "{source}"
        );
        assert!(
            QwenConnector::new().scan(&ctx).unwrap().is_empty(),
            "{source}"
        );
    }
}

#[test]
fn exact_and_contents_copies_use_the_remote_chat_layout() {
    for (source, leaf) in [
        (
            format!("~/.qwen/projects/p/chats/{ID}.jsonl"),
            format!("{ID}.jsonl"),
        ),
        (
            "~/.qwen/projects/p/chats/archive/".into(),
            format!("{ID}.jsonl"),
        ),
        (
            "~/.qwen/projects/p/chats/".into(),
            format!("archive/{ID}.jsonl"),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        let selected = container.join(leaf);
        put(&selected, native());
        put(&container.join("decoy/chats/session-other.json"), legacy());
        let ctx = ctx(&container, &source);
        let sources = QwenConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1, "{source}");
        assert_eq!(sources[0].source_path, selected);
        assert_eq!(sources[0].origin, Origin::remote("qwen-host"));
        let sessions = QwenConnector::new().scan(&ctx).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].source_path, selected);
        assert_eq!(
            sessions[0].workspace.as_deref(),
            Some(Path::new("/mapped/work"))
        );
    }
}

#[test]
fn exact_subagent_retains_parent_identity_and_ignores_unselected_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let file = container.join("agent-helper.jsonl");
    let mut row = native();
    row["agentId"] = "helper".into();
    row["isSidechain"] = true.into();
    put(&file, row);
    put(
        &file.with_extension("meta.json"),
        json!({"agentId":"helper","parentSessionId":ID,"description":"sibling"}),
    );
    let source = format!("~/.qwen/projects/p/subagents/{ID}/agent-helper.jsonl");
    let selected = ctx(&container, &source);
    assert_eq!(
        QwenConnector::new()
            .discover_source_files(&selected)
            .unwrap()
            .len(),
        1
    );
    let sessions = QwenConnector::new().scan(&selected).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].metadata["parent_session_id"], ID);
    assert_eq!(sessions[0].metadata["agent_id"], "helper");
    assert_eq!(sessions[0].title.as_deref(), Some("native"));
    assert!(
        QwenConnector::new()
            .scan(&ctx(&container, &source.replace(ID, "other")))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn overlapping_copies_try_distinct_subagent_identities_and_emit_once() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let mut row = native();
    row["agentId"] = "helper".into();
    row["isSidechain"] = true.into();
    let file = container.join("agent-helper.jsonl");
    put(&file, row);
    let mut selections = ctx(
        &container,
        "~/.qwen/projects/p/subagents/other/agent-helper.jsonl",
    );
    let selected = format!("~/.qwen/projects/.qwen/subagents/{ID}/agent-helper.jsonl");
    selections
        .scan_roots
        .extend(ctx(&container, &selected).scan_roots);
    let connector = QwenConnector::new();
    assert_eq!(
        connector.discover_source_files(&selections).unwrap().len(),
        1
    );
    let conversations = connector.scan(&selections).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["parent_session_id"], ID);
}

#[test]
fn stale_exact_selection_does_not_hide_fresh_metadata_in_a_selected_project() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let project = container.join(".qwen/tmp/p");
    let chats = project.join("chats");
    let file = chats.join("session-legacy.json");
    put(&file, legacy());
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(10))
        .unwrap();
    put(
        &project.join("config.json"),
        json!({"workspace":"/old/legacy"}),
    );
    let mut selections = ctx(&chats, "~/.qwen/tmp/p/chats/session-legacy.json");
    selections
        .scan_roots
        .extend(ctx(&container, "~/.qwen").scan_roots);
    selections.since_ts = Some(2_000_000);
    let connector = QwenConnector::new();
    let sources = connector.discover_source_files(&selections).unwrap();
    assert_eq!(sources.len(), 2);
    let conversations = connector.scan(&selections).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/mapped/legacy"))
    );
}

#[cfg(unix)]
#[test]
fn selected_project_skips_symlinked_directories_and_sidecars() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let external = temp.path().join("elsewhere");
    let project = container.join("p");
    let file = project.join("chats/session-real.json");
    put(&file, legacy());
    put(&external.join("chats/session-outside.json"), legacy());
    put(
        &external.join("config.json"),
        json!({"workspace":"/outside"}),
    );
    symlink(external.join("config.json"), project.join("config.json")).unwrap();
    symlink(&external, project.join("alias")).unwrap();
    let context = ctx(&container, "~/.qwen/tmp/p");
    let connector = QwenConnector::new();
    assert_eq!(connector.discover_source_files(&context).unwrap().len(), 1);
    let conversations = connector.scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, file);
    assert!(conversations[0].workspace.is_none());
}
