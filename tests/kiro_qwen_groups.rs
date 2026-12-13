//! Verify metadata-aware resume, including feature configurations that need
//! every input to establish authority.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use franken_agent_detection::{
    Connector, KiroConnector, NormalizedConversation, QwenConnector, ScanContext, ScanRoot,
    SourceGroup, SourceGroupHooks,
};

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(path.into(), vec![ScanRoot::local(path.into())], None)
}

fn capture(
    connector: &dyn Connector,
    ctx: &ScanContext,
    saved: Option<&SourceGroup>,
) -> (Vec<NormalizedConversation>, Option<SourceGroup>) {
    let mut rows = Vec::new();
    let mut completed = None;
    connector
        .scan_with_source_groups(
            ctx,
            &mut SourceGroupHooks {
                should_scan_group: Some(&mut |group| {
                    assert!(connector.supports_source_groups());
                    Some(group) != saved
                }),
                on_group_complete: Some(&mut |group, count| {
                    assert_eq!(count, 1);
                    assert!(completed.replace(group.clone()).is_none());
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    (rows, completed)
}

fn check_resume(connector: &dyn Connector, ctx: &ScanContext, metadata: &Path, body: &str) {
    let (rows, first) = capture(connector, ctx, None);
    assert_eq!(rows.len(), 1);
    let enabled = connector.supports_source_groups();
    assert_eq!(enabled, first.is_some());
    let (rows, skipped) = capture(connector, ctx, first.as_ref());
    assert_eq!(rows.is_empty(), enabled);
    assert!(skipped.is_none());
    fs::write(metadata, body).unwrap();
    let (rows, updated) = capture(connector, ctx, first.as_ref());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].workspace.as_deref(), Some(Path::new("/updated")));
    if enabled {
        let group = updated.unwrap();
        assert_eq!(group.files.len(), 2);
        assert_eq!(group.files[1].source_path, metadata);
        assert_eq!(group.files, connector.discover_source_files(ctx).unwrap());
    } else {
        assert!(updated.is_none());
    }
}

const PROMPT: &str = r#"{"version":"v1","kind":"Prompt","data":{"message_id":"m1","content":[{"kind":"text","data":"hello"}]}}"#;

#[test]
fn kiro_rechecks_metadata_even_when_only_the_primary_transcript_was_selected() {
    let temp = tempfile::tempdir().unwrap();
    let cli = temp.path().join(".kiro/sessions/cli");
    fs::create_dir_all(&cli).unwrap();
    let log = cli.join("916d2b72-aaaa-bbbb-cccc-000000000001.jsonl");
    let meta = log.with_extension("json");
    fs::write(&log, PROMPT).unwrap();
    let connector = KiroConnector::new();
    assert_eq!(
        connector.supports_source_groups(),
        !cfg!(feature = "kiro-sqlite")
    );
    check_resume(&connector, &context(&log), &meta, r#"{"cwd":"/updated"}"#);

    let ctx = context(&log).with_progress_tick(Arc::new(move || {
        fs::write(&meta, r#"{"cwd":"/replaced"}"#).unwrap();
    }));
    let result = connector.scan_with_source_groups(
        &ctx,
        &mut SourceGroupHooks {
            should_scan_group: None,
            on_group_complete: Some(&mut |_, _| panic!("completed changed source")),
        },
        &mut |_| panic!("delivered mixed state"),
    );
    assert!(result.is_err());
}

#[test]
fn kiro_v3_detects_session_metadata_created_after_indexing() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".kiro/sessions/work/sess_123");
    fs::create_dir_all(&dir).unwrap();
    let log = dir.join("messages.jsonl");
    fs::write(&log, r#"{"payload":{"type":"user","content":"question"}}"#).unwrap();
    check_resume(
        &KiroConnector::new(),
        &context(&log),
        &dir.join("session.json"),
        r#"{"id":"sess_123","workspacePaths":["/updated"]}"#,
    );
}

#[test]
fn qwen_replays_an_unchanged_session_after_project_configuration_appears() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".qwen/tmp/project");
    fs::create_dir_all(project.join("chats")).unwrap();
    let log = project.join("chats/session-1731107950138-ws.json");
    fs::write(
        &log,
        r#"{"sessionId":"sess-ws","messages":[{"type":"user","content":"hello"}]}"#,
    )
    .unwrap();
    let connector = QwenConnector::new();
    assert_eq!(
        connector.supports_source_groups(),
        !cfg!(feature = "qwen-managed")
    );
    check_resume(
        &connector,
        &context(&log),
        &project.join("config.json"),
        r#"{"workspace":"/updated"}"#,
    );
}
