//! The native /export-session command serializes SessionSelector's ConversationRecord.
//! google-gemini/gemini-cli 47337ee168e88a99efc7a3f88fefcb539156d9e6,
//! packages/cli/src/ui/commands/exportSessionCommand.ts.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, GeminiConnector, Origin, Platform, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

fn document() -> Value {
    json!({
        "sessionId": "731fbd15-a5eb-4519-ada0-95ed6c04bf8a",
        "projectHash": "ab".repeat(32),
        "startTime":"2026-08-06T13:00:01.000Z", "lastUpdated":"2026-08-06T13:00:11.123Z",
        "summary":"Repair the missing index", "kind":"main",
        "messages":[
            {"id":"u","type":"user","timestamp":"2026-08-06T13:00:01.000Z",
             "content":[{"text":"Expanded file"}, {"text":"Fix this"}], "displayContent":"Fix @index.rs"},
            {"id":"g","type":"gemini","timestamp":"2026-08-06T13:00:11.123Z",
             "content":"Found the problem.","model":"gemini-2.5-pro","tokens":{"input":10,"output":3,"total":13},
             "toolCalls":[{"name":"read_file","id":"call-1","args":{"path":"index.rs"},
                          "result":{"functionResponse":{"response":{"output":"Missing key"}}}}]}
        ],"messageCount":2,"userMessageCount":1,"hasResumableContent":true
    })
}

#[test]
fn explicit_file_imports_the_saved_record_and_completes_only_that_file() {
    let temp = tempfile::tempdir().unwrap();
    let export = temp.path().join("review-archive.JSON");
    let foreign = temp.path().join("other-session.json");
    fs::write(&export, document().to_string()).unwrap();
    let mut imitation = document();
    imitation["projectHash"] = json!("some unrelated project");
    fs::write(&foreign, imitation.to_string()).unwrap();
    let roots = [export.clone(), foreign].map(ScanRoot::local);
    let ctx = ScanContext::with_roots(PathBuf::new(), roots.into(), None);
    let connector = GeminiConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, export);
    let mut visited = Vec::new();
    let mut receipts = Vec::new();
    let mut records = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |s| {
                    visited.push(s.clone());
                    true
                }),
                on_source_complete: Some(&mut |c| {
                    receipts.push((c.source.clone(), c.conversations_emitted));
                    Ok(())
                }),
            },
            &mut |c| {
                records.push(c);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(visited, sources);
    assert_eq!(receipts, [(sources[0].clone(), 1)]);
    assert_eq!(records.len(), 1);
    let c = &records[0];
    assert_eq!(c.source_path, export);
    assert_eq!(
        c.external_id.as_deref(),
        Some("731fbd15-a5eb-4519-ada0-95ed6c04bf8a")
    );
    assert_eq!(c.title.as_deref(), Some("Repair the missing index"));
    assert_eq!(c.metadata["format"], "session-export");
    assert!(c.workspace.is_none());
    assert_eq!(c.messages.len(), 2);
    assert_eq!(c.messages[0].content, "Fix @index.rs");
    assert_eq!(c.messages[1].role, "assistant");
    assert!(c.messages[1].content.contains("Missing key"));
    assert_eq!(
        c.messages[1].invocations[0].call_id.as_deref(),
        Some("call-1")
    );
    assert_eq!(c.messages[1].extra["tokens"]["input"], 10);
    // Nothing in an unselected folder establishes provider ownership.
    let whole_folder = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(temp.path().into())],
        None,
    );
    assert!(
        connector
            .discover_source_files(&whole_folder)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn mirrored_export_uses_the_named_copy_and_rewrites_its_recorded_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let export = temp.path().join("review.json");
    let mut doc = document();
    doc["directories"] = json!(["/src/index"]);
    fs::write(&export, doc.to_string()).unwrap();
    fs::write(
        temp.path().join("another-export.json"),
        document().to_string(),
    )
    .unwrap();
    let root = ScanRoot::remote(
        temp.path().into(),
        Origin::remote("build"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path("/archives/review.json")
    .with_rewrite("/src", "/mnt/build");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = GeminiConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, export);
    assert_eq!(sources[0].origin.source_id, "build");
    let records = connector.scan(&ctx).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].source_path, export);
    assert_eq!(
        records[0].workspace,
        Some(PathBuf::from("/mnt/build/index"))
    );
    assert_eq!(records[0].metadata["origin"]["source_id"], "build");

    let mut completed = false;
    let mut delivered = false;
    let err = connector.scan_with_source_boundaries(
        &ctx,
        &mut SourceScanHooks {
            should_scan_source: Some(&mut |_| {
                fs::write(&export, "{}").unwrap();
                true
            }),
            on_source_complete: Some(&mut |_| {
                completed = true;
                Ok(())
            }),
        },
        &mut |_| {
            delivered = true;
            Ok(())
        },
    );
    assert!(err.is_err());
    assert!(!completed && !delivered);
}
