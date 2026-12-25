#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, Origin, ScanContext, ScanRoot, SourceScanHooks, WindsurfConnector,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;

fn write(path: &Path, steps: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        steps
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn prompt(text: &str) -> Value {
    json!({"type":"user_input","status":"done","user_input":{"user_response":text,"rules_applied":{"always_on":["RULE_BODY"]}}})
}
fn ctx(base: &Path, root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(base.to_owned(), vec![root], None)
}

#[test]
fn native_hook_records_preserve_roles_and_recorded_actions_in_order() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(".windsurf/transcripts/trajectory-1.jsonl");
    write(
        &file,
        &[
            prompt("Investigate the timeout"),
            json!({"type":"planner_response","status":"done","planner_response":{"response":"Checking the build."}}),
            json!({"type":"run_command","status":"done","run_command":{"command":"cargo test","cwd":"/project","output":"test failed: timeout","exit_code":1}}),
            json!({"type":"code_action","status":"done","code_action":{"path":"config.toml","new_content":"delay = 5","original_content":"OLD_FILE_BODY"}}),
            json!({"type":"view_file","view_file":{"path":"README","content":"readable file contents","start_line":0,"end_line":2}}),
            json!({"type":"mcp_tool_use","mcp_tool_use":{"mcp_server_name":"tracker","mcp_tool_name":"search","mcp_tool_arguments":{"query":"timeout"}}}),
            json!({"type":"unknown","debug_context":"UNKNOWN_BODY"}),
            json!({"type":"planner_response","planner_response":{"response":"Fixed."}}),
        ],
    );
    let c = WindsurfConnector::new();
    let scanned = c
        .scan(&ctx(temp.path(), ScanRoot::local(temp.path().to_owned())))
        .unwrap();
    assert_eq!(scanned.len(), 1);
    let conv = &scanned[0];
    assert_eq!(conv.external_id.as_deref(), Some("trajectory-1"));
    assert_eq!(conv.title.as_deref(), Some("Investigate the timeout"));
    assert_eq!(conv.workspace, None);
    let msgs = &conv.messages;
    assert_eq!(
        msgs.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        [
            "user",
            "assistant",
            "assistant",
            "tool",
            "tool",
            "tool",
            "assistant",
            "assistant"
        ]
    );
    assert_eq!(
        msgs[2].invocations[0].arguments.as_ref().unwrap()["cwd"],
        "/project"
    );
    assert_eq!(msgs[3].content, "test failed: timeout");
    assert_eq!(msgs[3].extra["exit_code"], 1);
    assert!(msgs[4].content.contains("delay = 5"));
    assert!(msgs[5].content.contains("readable file contents"));
    assert_eq!(msgs[6].invocations[0].name, "mcp__tracker__search");
    assert_eq!(
        msgs.iter()
            .map(
                |m| extract_tokens_for_agent("windsurf", &m.extra, &m.content, &m.role)
                    .tool_call_count
            )
            .sum::<u32>(),
        2
    );
    let serialized = serde_json::to_string(conv).unwrap();
    for hidden in ["UNKNOWN_BODY", "RULE_BODY", "OLD_FILE_BODY"] {
        assert!(!serialized.contains(hidden));
    }
    for (idx, m) in msgs.iter().enumerate() {
        assert_eq!(usize::try_from(m.idx).unwrap(), idx);
    }
}

#[test]
fn remote_exact_selection_and_missing_file_do_not_import_transport_siblings() {
    let temp = tempfile::tempdir().unwrap();
    for name in ["first", "second"] {
        write(&temp.path().join(format!("{name}.jsonl")), &[prompt(name)]);
    }
    let connector = WindsurfConnector::new();
    let context = |name: &str| {
        ctx(
            temp.path(),
            ScanRoot::remote(temp.path().to_owned(), Origin::remote("host"), None)
                .with_mirrored_source_path(format!("~/.windsurf/transcripts/{name}.jsonl")),
        )
    };
    let selected = context("first");
    let sources = connector.discover_source_files(&selected).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, temp.path().join("first.jsonl"));
    let mut completions = 0;
    let mut complete = |_: &franken_agent_detection::SourceCompletion| {
        completions += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut complete),
    };
    connector
        .scan_with_source_boundaries(&selected, &mut hooks, &mut |conv| {
            assert_eq!(conv.metadata["origin"]["source_id"], "host");
            assert_eq!(conv.title.as_deref(), Some("first"));
            Ok(())
        })
        .unwrap();
    assert_eq!(completions, 1);
    assert!(connector.scan(&context("missing")).unwrap().is_empty());
}

#[test]
fn incomplete_source_emits_no_prefix_and_still_delivers_healthy_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(".windsurf/transcripts");
    write(&dir.join("good.jsonl"), &[prompt("good")]);
    fs::write(
        dir.join("bad.jsonl"),
        format!("{}\n{{", prompt("incomplete")),
    )
    .unwrap();
    let ctx = ctx(temp.path(), ScanRoot::local(dir));
    let mut committed = Vec::new();
    let mut delivered = Vec::new();
    let mut complete = |event: &franken_agent_detection::SourceCompletion| {
        committed.push(event.source.source_path.clone());
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut complete),
    };
    let c = WindsurfConnector::new();
    assert!(
        c.scan_with_source_boundaries(&ctx, &mut hooks, &mut |conv| {
            delivered.push(conv.source_path);
            Ok(())
        })
        .is_err()
    );
    assert_eq!(committed, delivered);
    assert_eq!(delivered.len(), 1);
    assert!(delivered[0].ends_with("good.jsonl"));
    assert!(c.scan(&ctx).is_err());
}
