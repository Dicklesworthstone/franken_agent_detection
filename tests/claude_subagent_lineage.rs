//! Claude Agent SDK _internal/sessions.py at 57b4e4b reads sibling
//! agent-<id>.meta.json for the spawning tool and nested parent agent.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use serde_json::json;

fn scope(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp
        .path()
        .join(".claude/projects/work/session-one/subagents/workflows/run-one");
    fs::create_dir_all(&dir).unwrap();
    let body = dir.join("agent-worker.jsonl");
    let meta = dir.join("agent-worker.meta.json");
    fs::write(&body, r#"{"type":"assistant","sessionId":"session-one","message":{"role":"assistant","content":"worker found the answer"}}"#).unwrap();
    fs::write(&meta, json!({"toolUseId":"toolu_01", "parentAgentId":"lead", "agentType":"Explore", "messages":[{"role":"user","content":"metadata is not a transcript"}]}).to_string()).unwrap();
    (temp, body, meta)
}

#[test]
fn nested_subagents_link_to_the_spawning_tool_and_replay_on_sidecar_changes() {
    let (temp, body, meta) = fixture();
    let root = temp.path().join(".claude/projects");
    let connector = ClaudeCodeConnector::new();
    let ctx = scope(&root);
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].source_path, body);
    assert_eq!(files[1].source_path, meta);
    assert_eq!(files[1].role, DiscoveredSourceRole::MetadataSidecar);

    let mut receipts = Vec::new();
    let mut rows = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |file| file.source_path == meta),
                on_source_complete: Some(&mut |event| {
                    receipts.push(event.clone());
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].source, files[0]);
    assert_eq!(receipts[0].required_sidecars, [files[1].clone()]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].metadata["sidechain"], true);
    assert_eq!(rows[0].metadata["parentSessionId"], "session-one");
    assert_eq!(rows[0].metadata["agentId"], "worker");
    assert_eq!(rows[0].metadata["parentAgentId"], "lead");
    assert_eq!(rows[0].metadata["parentToolUseId"], "toolu_01");
    assert_eq!(rows[0].messages.len(), 1);
    assert_eq!(rows[0].messages[0].content, "worker found the answer");

    fs::File::options()
        .write(true)
        .open(&body)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    fs::File::options()
        .write(true)
        .open(&meta)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_800_000_000))
        .unwrap();
    let mut incremental = scope(&root);
    incremental.since_ts = Some(1_700_000_000_000);
    assert_eq!(connector.scan(&incremental).unwrap().len(), 1);
    fs::write(&meta, r#"{"toolUseId":"reassigned"}"#).unwrap();
    let updated = connector.scan(&scope(&meta)).unwrap();
    assert_eq!(updated[0].source_path, body);
    assert_eq!(updated[0].metadata["parentToolUseId"], "reassigned");
    assert!(updated[0].metadata.get("parentAgentId").is_none());

    fs::remove_file(&meta).unwrap();
    let mut deleted = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.clone()), ScanRoot::local(meta.clone())],
        None,
    );
    deleted.since_ts = Some(i64::MAX);
    let mut replayed = Vec::new();
    connector
        .scan_with_source_boundaries(
            &deleted,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| false),
                on_source_complete: None,
            },
            &mut |row| {
                replayed.push(row);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(replayed.len(), 1);
    assert_eq!(replayed[0].source_path, body);
    assert!(replayed[0].metadata.get("parentToolUseId").is_none());
}

#[test]
fn changed_sidecar_prevents_certifying_stale_lineage() {
    let (temp, _, meta) = fixture();
    let mut completed = false;
    let result = ClaudeCodeConnector::new().scan_with_source_boundaries(
        &scope(temp.path()),
        &mut SourceScanHooks {
            should_scan_source: None,
            on_source_complete: Some(&mut |_| {
                completed = true;
                Ok(())
            }),
        },
        &mut |_| {
            fs::write(&meta, r#"{"toolUseId":"changed-while-delivering"}"#)?;
            Ok(())
        },
    );
    assert!(result.is_err());
    assert!(!completed);
}

#[test]
fn an_individually_copied_child_cannot_consume_an_unselected_transport_sibling() {
    let (_src, body, meta) = fixture();
    let copy = tempfile::tempdir().unwrap();
    fs::copy(body, copy.path().join("agent-worker.jsonl")).unwrap();
    fs::copy(meta, copy.path().join("agent-worker.meta.json")).unwrap();
    let select = |suffix: &str| {
        ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::remote(copy.path().to_path_buf(), Origin::remote("laptop"), None)
                    .with_mirrored_source_path(format!(
                        "~/.claude/projects/work/session-one/subagents/workflows/run-one/{suffix}"
                    )),
            ],
            None,
        )
    };
    let connector = ClaudeCodeConnector::new();
    let ctx = select("agent-worker.jsonl");
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].metadata["agentId"], "worker");
    assert!(rows[0].metadata.get("parentToolUseId").is_none());
    assert!(
        connector
            .scan(&select("agent-worker.meta.json"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn subagent_filter_keeps_the_parent_transcript() {
    const CHILD: &str = "FAD_TEST_CLAUDE_CHILD_FILTER";
    if let Some(root) = std::env::var_os(CHILD) {
        let ctx = scope(Path::new(&root));
        let connector = ClaudeCodeConnector::new();
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].messages[0].content, "parent prompt");
        return;
    }
    let (temp, _, _) = fixture();
    let root = temp.path().join(".claude/projects");
    fs::write(
        root.join("work/session-one.jsonl"),
        r#"{"type":"user","message":{"role":"user","content":"parent prompt"}}"#,
    )
    .unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "subagent_filter_keeps_the_parent_transcript"])
        .env(CHILD, root)
        .env("CASS_SKIP_SUBAGENTS", "true")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}
