//! Checkpoints for transcripts with optional or shared reconstruction inputs.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use franken_agent_detection::{
    Connector, FactoryConnector, KimiConnector, NormalizedConversation, ScanContext, ScanRoot,
    SourceGroup, SourceGroupHooks,
};

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(path.into(), vec![ScanRoot::local(path.into())], None)
}

fn resume(
    connector: &dyn Connector,
    ctx: &ScanContext,
    saved: &[SourceGroup],
) -> (Vec<NormalizedConversation>, Vec<SourceGroup>) {
    assert!(connector.supports_source_groups());
    assert!(!connector.supports_source_boundaries());
    let mut rows = Vec::new();
    let mut receipts = Vec::new();
    connector
        .scan_with_source_groups(
            ctx,
            &mut SourceGroupHooks {
                should_scan_group: Some(&mut |group| !saved.contains(group)),
                on_group_complete: Some(&mut |group, count| {
                    assert_eq!(count, 1);
                    let bytes = serde_json::to_vec(group)?;
                    let restored: SourceGroup = serde_json::from_slice(&bytes)?;
                    assert_eq!(&restored, group);
                    receipts.push(restored);
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    (rows, receipts)
}

const MESSAGE: &str = r#"{"type":"message","message":{"role":"user","content":"Hi"}}"#;

#[test]
fn factory_skips_before_parsing_and_resumes_on_metadata_creation_change_and_removal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let settings = path.with_extension("settings.json");
    fs::write(&path, MESSAGE).unwrap();
    let ctx = context(&path);
    let connector = FactoryConnector::new();
    let (rows, saved) = resume(&connector, &ctx, &[]);
    assert_eq!(rows.len(), 1);
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].files,
        connector.discover_source_files(&ctx).unwrap()
    );
    let skip = context(&path).with_progress_tick(Arc::new(|| panic!("parsed skipped file")));
    let (rows, completed) = resume(&connector, &skip, &saved);
    assert!(rows.is_empty() && completed.is_empty());

    fs::write(&settings, r#"{"model":"first"}"#).unwrap();
    let (rows, saved) = resume(&connector, &ctx, &saved);
    assert_eq!(rows[0].metadata["model"], "first");
    assert_eq!(
        saved[0].files,
        connector.discover_source_files(&ctx).unwrap()
    );
    fs::write(&settings, r#"{"model":"second"}"#).unwrap();
    let (rows, saved) = resume(&connector, &ctx, &saved);
    assert_eq!(rows[0].metadata["model"], "second");
    assert_eq!(saved.len(), 1);
    fs::remove_file(&settings).unwrap();
    let (rows, saved) = resume(&connector, &ctx, &saved);
    assert!(rows[0].metadata["model"].is_null());
    assert_eq!(saved[0].files.len(), 1);
}

#[test]
fn shared_kimi_state_invalidates_each_dependent_agent() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join(".kimi-code/sessions");
    let session = sessions.join("work/session");
    for agent in ["main", "sub-1"] {
        let path = session.join("agents").join(agent);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("wire.jsonl"),
            r#"{"type":"turn.prompt","input":"hello"}"#,
        )
        .unwrap();
    }
    let ctx = context(&sessions);
    let connector = KimiConnector::new();
    let (_, saved) = resume(&connector, &ctx, &[]);
    assert_eq!(saved.len(), 2);
    let state = session.join("state.json");
    fs::write(&state, r#"{"workDir":"/demo"}"#).unwrap();
    let (rows, saved) = resume(&connector, &ctx, &saved);
    assert_eq!(rows.len(), 2);
    assert_eq!(saved.len(), 2);
    for group in &saved {
        assert_eq!(group.files[1].source_path, state);
    }
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 3);
    let (rows, completed) = resume(&connector, &ctx, &saved);
    assert!(rows.is_empty() && completed.is_empty());
}

#[test]
fn changes_during_delivery_and_consumer_errors_withhold_completion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, MESSAGE).unwrap();
    let ctx = context(&path);
    let connector = FactoryConnector::new();
    let mut unexpected =
        |_: &SourceGroup, _: usize| -> anyhow::Result<()> { panic!("completed unstable group") };
    let mut hooks = SourceGroupHooks {
        should_scan_group: None,
        on_group_complete: Some(&mut unexpected),
    };
    let mut delivered = 0;
    let result = connector.scan_with_source_groups(&ctx, &mut hooks, &mut |_| {
        delivered += 1;
        fs::write(path.with_extension("settings.json"), "{}")?;
        Ok(())
    });
    assert_eq!(delivered, 1);
    assert!(result.is_err());
    let error = connector
        .scan_with_source_groups(&ctx, &mut hooks, &mut |_| anyhow::bail!("cancelled"))
        .unwrap_err();
    assert_eq!(error.to_string(), "cancelled");
}

#[test]
fn membership_change_in_skip_predicate_requires_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    fs::write(&path, MESSAGE).unwrap();
    let mut called = false;
    let result = FactoryConnector::new().scan_with_source_groups(
        &context(&path),
        &mut SourceGroupHooks {
            should_scan_group: Some(&mut |_| {
                called = true;
                fs::write(path.with_extension("settings.json"), "{}").unwrap();
                false
            }),
            on_group_complete: Some(&mut |_, _| panic!("completed skipped group")),
        },
        &mut |_| panic!("emitted skipped group"),
    );
    assert!(called);
    assert!(result.is_err());
}
