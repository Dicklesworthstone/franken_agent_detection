//! Historical wire formats from openai/codex rust-v0.2.0 and rust-v0.20.0.
#![cfg(feature = "connectors")]

use franken_agent_detection::{CodexConnector, Connector, ScanContext, ScanRoot, SourceScanHooks};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

const ID: &str = "5973b6c0-94b8-487b-a530-2aeb6098ae0e";
const START: &str = "2025-05-07T17:24:21.597Z";

fn header() -> Value {
    json!({"id":ID,"timestamp":START,"instructions":"private initialization text"})
}

fn records() -> Vec<Value> {
    vec![
        json!({"type":"message","id":null,"role":"user","content":[{"type":"input_text","text":"Inspect the build output"}]}),
        json!({"type":"function_call","name":"build","arguments":"{\"target\":\"lib\"}","call_id":"build-1"}),
        json!({"type":"function_call_output","call_id":"build-1","output":"Compiled the library"}),
        json!({"type":"local_shell_call","id":"old-shell","status":"completed","action":{"type":"exec","command":["pwd"]}}),
        json!({"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"Checked the output"}],"encrypted_content":"opaque-secret"}),
        json!({"type":"reasoning","id":"r2","summary":[],"encrypted_content":"opaque-secret"}),
        json!({"type":"message","id":"a","role":"assistant","content":[{"type":"output_text","text":"The build passed"}]}),
    ]
}

#[test]
fn original_jsonl_and_saved_json_recover_the_same_authored_turns_and_tools() {
    let tmp = tempfile::tempdir().unwrap();
    for ext in ["jsonl", "json"] {
        let path = tmp.path().join(format!("rollout-restored.{ext}"));
        let rows = records();
        let bytes = if ext == "jsonl" {
            std::iter::once(header())
                .chain(rows)
                .chain([json!({"record_type":"state"})])
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            json!({"session":header(),"items":rows}).to_string()
        };
        fs::write(&path, bytes).unwrap();
        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.clone())], None);
        let connector = CodexConnector::new();
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
        let mut receipts = vec![];
        let mut sessions = vec![];
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt| {
                        receipts.push((
                            receipt.source.source_path.clone(),
                            receipt.conversations_emitted,
                        ));
                        Ok(())
                    }),
                },
                &mut |session| {
                    sessions.push(session);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(receipts, [(path, 1)]);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.metadata["codex"]["thread_id"], ID);
        assert_eq!(session.title.as_deref(), Some("Inspect the build output"));
        assert_eq!(session.started_at, Some(1_746_638_661_597));
        let messages = &session.messages;
        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            [
                "user",
                "assistant",
                "tool",
                "assistant",
                "assistant",
                "assistant"
            ]
        );
        assert_eq!(
            messages[1].invocations[0].arguments,
            Some(json!({"target":"lib"}))
        );
        assert_eq!(
            messages[1].invocations[0].call_id.as_deref(),
            Some("build-1")
        );
        assert_eq!(messages[2].extra["cass"]["call_id"], "build-1");
        assert_eq!(messages[2].content, "Compiled the library");
        assert_eq!(
            messages[3].invocations[0].call_id.as_deref(),
            Some("old-shell")
        );
        assert_eq!(messages[3].invocations[0].name, "local_shell");
        assert_eq!(messages[4].content, "Checked the output");
        assert_eq!(messages[4].author.as_deref(), Some("reasoning"));
        assert_eq!(messages[5].content, "The build passed");
        assert!(messages.iter().all(|m| m.created_at.is_none()));
        assert!(!format!("{session:?}").contains("opaque-secret"));
        assert!(!format!("{session:?}").contains("private initialization text"));
    }
}

#[test]
fn unframed_records_require_the_original_header_and_do_not_widen_modern_history() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-mixed.jsonl");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.clone())], None);
    let connector = CodexConnector::new();
    let raw = records().remove(0);
    for first in [
        json!({"id":"unrelated","timestamp":START}),
        json!({"type":"session_meta","payload":{"id":ID}}),
    ] {
        fs::write(&path, format!("{first}\n{raw}\n")).unwrap();
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
    let modern = json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Resumed"}]}});
    fs::write(
        &path,
        format!(
            "{}\n{raw}\n{}\n{modern}\n",
            header(),
            json!({"record_type":"state","content":"state-only"})
        ),
    )
    .unwrap();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows[0].messages.len(), 2);
    assert_eq!(rows[0].messages[1].content, "Resumed");
}
