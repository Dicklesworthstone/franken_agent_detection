//! Public stdout schema and event fixtures: openai/codex@7c52dddf6dd18fe3e7f55c90ec95e436fe183c51,
//! codex-rs/exec/{src/exec_events.rs,tests/event_processor_with_json_output.rs}.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    CodexConnector, Connector, ScanContext, ScanRoot, SourceScanHooks, extract_codex_tokens,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn context(paths: &[&Path]) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        paths
            .iter()
            .map(|p| ScanRoot::local(p.to_path_buf()))
            .collect(),
        None,
    )
}

fn write(path: &Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
}

fn header() -> Value {
    json!({"type":"thread.started","thread_id":"8bd0fefe-d875-4c7e-b19f-71c1dc76ef66"})
}

fn item(event: &str, payload: Value) -> Value {
    json!({"type":event,"item":payload})
}

#[test]
fn reconstructs_interleaved_stdout_items_once_and_preserves_thread_usage() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("job-transcript.jsonl");
    let command = json!({"id":"item_0","type":"command_execution","command":"cargo test",
        "aggregated_output":"","exit_code":null,"status":"in_progress"});
    let mut finished_command = command.clone();
    finished_command["aggregated_output"] = "failed test".into();
    finished_command["exit_code"] = 1.into();
    finished_command["status"] = "failed".into();
    let mcp = json!({"id":"item_1","type":"mcp_tool_call","server":"workspace","tool":"lookup",
        "arguments":{"key":"build"},"result":null,"error":null,"status":"in_progress"});
    let mut finished_mcp = mcp.clone();
    finished_mcp["status"] = "completed".into();
    finished_mcp["result"] = json!({"content":[{"type":"image","data":"omit-binary"},{"type":"text","text":"build 7"}],"structured_content":null});
    let usage = json!({"input_tokens":123,"cached_input_tokens":20,"cache_write_input_tokens":5,
        "output_tokens":23,"reasoning_output_tokens":4});
    write(
        &path,
        &[
            header(),
            json!({"type":"turn.started"}),
            item("item.started", command),
            item("item.started", mcp),
            item("item.completed", finished_command.clone()),
            item("item.completed", finished_command),
            item("item.completed", finished_mcp),
            item(
                "item.completed",
                json!({"id":"item_2","type":"reasoning","text":"Inspect status"}),
            ),
            item(
                "item.completed",
                json!({"id":"item_3","type":"agent_message","phase":"final_answer","text":"One test failed."}),
            ),
            json!({"type":"turn.completed","usage":usage}),
        ],
    );
    let connector = CodexConnector::new();
    let ctx = context(&[&path]);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    let mut receipts = Vec::new();
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |r| {
                    receipts.push((r.source.source_path.clone(), r.conversations_emitted));
                    Ok(())
                }),
            },
            &mut |c| {
                conversations.push(c);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(receipts, [(path, 1)]);
    let conv = &conversations[0];
    assert_eq!(conv.title.as_deref(), Some("One test failed."));
    assert_eq!(conv.started_at, None);
    assert_eq!(conv.metadata["codex"]["thread_id"], header()["thread_id"]);
    assert_eq!(conv.metadata["codex"]["thread_token_usage"], usage);
    assert_eq!(conv.metadata["source"], "exec_jsonl");
    let m = &conv.messages;
    assert_eq!(
        m.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        [
            "assistant",
            "assistant",
            "tool",
            "tool",
            "assistant",
            "assistant"
        ]
    );
    assert_eq!(
        m[0].invocations[0].arguments,
        Some(json!({"cmd":"cargo test"}))
    );
    assert_eq!(m[1].invocations[0].name, "mcp__workspace__lookup");
    assert_eq!(m[2].content, "failed test");
    assert_eq!(m[2].extra["cass"]["call_id"], "item_0");
    assert_eq!(m[2].extra["cass"]["exit_code"], 1);
    assert_eq!(m[2].extra["cass"]["is_error"], true);
    assert_eq!(m[3].content, "build 7");
    assert_eq!(m[4].author.as_deref(), Some("reasoning"));
    assert!(
        m.iter()
            .all(|m| extract_codex_tokens(&m.extra).input_tokens.is_none())
    );
    assert_eq!(
        m.iter()
            .map(|m| extract_codex_tokens(&m.extra).tool_call_count)
            .sum::<u32>(),
        2
    );
    assert!(!format!("{conv:?}").contains("omit-binary"));
}

#[test]
fn recognizes_only_selected_captures_and_keeps_rollouts_and_failures() {
    let temp = tempfile::tempdir().unwrap();
    let foreign = temp.path().join("foreign.jsonl");
    let path = temp.path().join("export.ndjson");
    let legacy = temp.path().join("rollout-native.jsonl");
    write(
        &foreign,
        &[
            json!({"type":"system","subtype":"init"}),
            header(),
            item(
                "item.completed",
                json!({"id":"other","type":"agent_message","text":"Not owned"}),
            ),
        ],
    );
    write(
        &legacy,
        &[
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":"Native prompt"}}),
        ],
    );
    write(
        &path,
        &[
            header(),
            json!({"type":"turn.started"}),
            item(
                "item.started",
                json!({"id":"plan","type":"todo_list","items":[{"text":"check","completed":false}]}),
            ),
            item(
                "item.updated",
                json!({"id":"plan","type":"todo_list","items":[{"text":"check","completed":true}]}),
            ),
            json!({"type":"error","message":"access denied"}),
            json!({"type":"turn.failed","error":{"message":"access denied"}}),
        ],
    );
    let connector = CodexConnector::new();
    assert_eq!(
        connector
            .discover_source_files(&context(&[temp.path()]))
            .unwrap()
            .len(),
        1
    );
    let ctx = context(&[&path, &foreign, temp.path()]);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|s| s.source_path != foreign));
    let mut gated = Vec::new();
    let mut emitted = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |s| {
                    gated.push(s.source_path.clone());
                    true
                }),
                on_source_complete: None,
            },
            &mut |c| {
                emitted.push(c);
                Ok(())
            },
        )
        .unwrap();
    assert!(!gated.contains(&foreign));
    assert_eq!(emitted.len(), 2);
    let capture = emitted.iter().find(|c| c.source_path == path).unwrap();
    assert_eq!(capture.metadata["codex"]["turn_status"], "failed");
    assert_eq!(
        capture
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        ["[x] check", "access denied"]
    );
}

#[test]
fn replacement_between_discovery_and_parse_cannot_certify_foreign_content() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("stdout.jsonl");
    write(
        &path,
        &[
            header(),
            item(
                "item.completed",
                json!({"id":"i","type":"agent_message","text":"Original"}),
            ),
        ],
    );
    let mut delivered = 0;
    let mut receipts = 0;
    let err = CodexConnector::new().scan_with_source_boundaries(&context(&[&path]), &mut SourceScanHooks {
        should_scan_source:Some(&mut |_| {
            write(&path,&[json!({"type":"response_item","payload":{"role":"user","content":"Unowned"}})]);
            true
        }),
        on_source_complete:Some(&mut |_| { receipts+=1; Ok(()) }),
    },&mut |_| { delivered+=1; Ok(()) }).unwrap_err();
    assert!(format!("{err:#}").contains("header changed"));
    assert_eq!((delivered, receipts), (0, 0));
}
