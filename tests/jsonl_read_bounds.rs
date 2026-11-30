//! Oversized physical records must not be emitted or checkpointed as complete.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;

use franken_agent_detection::connectors::jsonl::MAX_JSONL_LINE_BYTES;
use franken_agent_detection::{
    ClaudeCodeConnector, Connector, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use tempfile::TempDir;

#[test]
fn oversized_line_discards_its_source_without_hiding_a_healthy_sibling() {
    let root = TempDir::new().unwrap();
    let oversized = root.path().join("a-oversized.jsonl");
    let healthy = root.path().join("b-healthy.jsonl");
    let prefix =
        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"healthy prompt\"}}\n";
    fs::write(&oversized, prefix).unwrap();
    fs::write(&healthy, prefix).unwrap();

    // A sparse tail exercises the production default without storing a giant
    // fixture. The healthy first record must not become a complete conversation
    // when a later physical line exceeds the bound. This file stays unchanged
    // throughout the scan, so withholding its completion requires read failure.
    let source_len = prefix.len() as u64 + MAX_JSONL_LINE_BYTES + 1;
    fs::OpenOptions::new()
        .write(true)
        .open(&oversized)
        .unwrap()
        .set_len(source_len)
        .unwrap();
    let ctx = ScanContext::with_roots(
        root.path().join("data"),
        vec![
            ScanRoot::local(oversized.clone()),
            ScanRoot::local(healthy.clone()),
        ],
        None,
    );
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let error = {
        let mut on_complete = |completion: &SourceCompletion| {
            assert_eq!(completion.conversations_emitted, 1);
            completed.push(completion.source.source_path.clone());
            Ok(())
        };
        ClaudeCodeConnector::new()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut on_complete),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages[0].content, "healthy prompt");
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err()
    };

    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(emitted.as_slice(), std::slice::from_ref(&healthy));
    assert_eq!(completed, [healthy]);
    assert_eq!(fs::metadata(&oversized).unwrap().len(), source_len);
}
