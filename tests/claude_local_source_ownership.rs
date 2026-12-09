#![cfg(feature = "connectors")]

use std::{fs, path::Path};

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, ScanContext, ScanRoot, SourceScanHooks,
};

const CLAUDE: &str = r#"{"type":"user","uuid":"c1","sessionId":"s1","message":{"role":"user","content":"Claude prompt"}}"#;
const PI: &str = concat!(
    r#"{"type":"session","version":3,"id":"pi-1","cwd":"/work","timestamp":"2026-01-01T00:00:00Z"}"#,
    "\n",
    r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"Pi prompt"}}"#,
);

fn write(file: &Path, content: &str) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

#[test]
fn copied_local_home_only_admits_claude_stores_for_discovery_scans_and_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let claude = home.join(".claude/projects/demo/s1.jsonl");
    write(&claude, CLAUDE);
    write(&home.join(".pi/agent/sessions/demo/pi.jsonl"), PI);
    write(&home.join("unrelated/export.jsonl"), CLAUDE);
    let mut root = ScanRoot::local(home.into());
    root.origin.source_id = "demo".into();
    let ctx = ScanContext::with_roots(home.into(), vec![root], None);
    let connector = ClaudeCodeConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, claude);
    assert_eq!(sources[0].origin.source_id, "demo");
    let mut receipts = Vec::new();
    let mut ids = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    receipts.push(done.source.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                ids.push(conversation.external_id.unwrap());
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(ids, [claude.strip_prefix(home).unwrap().to_str().unwrap()]);
    assert_eq!(receipts, sources);
}

#[test]
fn direct_pi_files_subtrees_and_renamed_pi_logs_never_emit_claude_turns() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let pi = home.join(".pi/agent/sessions/demo/pi.jsonl");
    let renamed = home.join("loose/archive.jsonl");
    let loose_claude = home.join("loose/genuine.jsonl");
    write(&pi, PI);
    write(&renamed, PI);
    write(&loose_claude, CLAUDE);
    let connector = ClaudeCodeConnector::new();
    for target in [pi.clone(), pi.parent().unwrap().into(), home.join(".pi")] {
        let ctx = ScanContext::with_roots(home.into(), vec![ScanRoot::local(target)], None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
    let ctx = ScanContext::with_roots(home.into(), vec![ScanRoot::local(home.join("loose"))], None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, loose_claude);
}
