//! Print mode --output-format json yields the native SDK result object.
//! With --verbose it yields the SDK event array (anthropics/claude-code#84784).
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::{Value, json};

fn result() -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"duration_ms":840,
        "duration_api_ms":600,"num_turns":1, "session_id":"run-1","uuid":"result-uuid",
        "total_cost_usd":0.011,"usage":{"input_tokens":45, "output_tokens":17},"result":"Final answer"})
}

fn write(temp: &Path, value: &Value) -> PathBuf {
    let file = temp.join("automation-run.json");
    fs::write(&file, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    file
}

fn write_stream(temp: &Path, events: &[Value]) -> PathBuf {
    let file = temp.join("automation-run.jsonl");
    let body = events
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\r\n");
    fs::write(&file, body).unwrap();
    file
}

fn scan(file: &Path) -> Vec<NormalizedConversation> {
    ClaudeCodeConnector::new()
        .scan(&ScanContext::local_default(file.to_path_buf(), None))
        .unwrap()
}

#[test]
fn successful_result_only_output_recovers_answer_and_run_usage() {
    let temp = tempfile::tempdir().unwrap();
    let file = write(temp.path(), &result());
    let rows = scan(&file);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.metadata["sessionId"], "run-1");
    assert_eq!(row.metadata["source"], "claude_code_headless");
    assert_eq!(row.metadata["headless_result"]["usage"]["input_tokens"], 45);
    assert_eq!(row.messages.len(), 1);
    assert_eq!(row.messages[0].role, "assistant");
    assert_eq!(row.messages[0].content, "Final answer");
    assert!(row.messages[0].extra.get("usage").is_none());
    let mut foreign = result();
    foreign.as_object_mut().unwrap().remove("duration_api_ms");
    assert!(scan(&write(temp.path(), &foreign)).is_empty());
}

#[test]
fn verbose_export_preserves_tool_timeline_without_duplicating_the_final_reply() {
    let temp = tempfile::tempdir().unwrap();
    let file = write(
        temp.path(),
        &json!([
            {"type":"system","subtype":"init","session_id":"run-1","cwd":"/remote/app","model":"claude-model","permissionMode":"default"},
            {"type":"rate_limit_event","session_id":"run-1","text":"rate limit details"},
            {"type":"user","session_id":"run-1","message":{"role":"user","content":"Check the file"}},
            {"type":"assistant","session_id":"run-1","message":{"role":"assistant","model":"claude-model","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"demo.rs"}}]}},
            {"type":"user","session_id":"run-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"payload from the file"}]}},
            {"type":"assistant","session_id":"run-1","message":{"role":"assistant","model":"claude-model","content":[{"type":"thinking","thinking":"verify the file"},{"type":"text","text":"Final answer"}]}},
            {"type":"assistant","session_id":"some-other-run","message":{"role":"assistant","content":"foreign reply"}},
            result()
        ]),
    );
    let root = ScanRoot::local(file).with_rewrite("/remote", "/local");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let mut rows = Vec::new();
    let mut receipts = Vec::new();
    ClaudeCodeConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    receipts.push(done.clone());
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
    let row = &rows[0];
    assert_eq!(row.title.as_deref(), Some("Check the file"));
    assert_eq!(row.workspace.as_deref(), Some(Path::new("/local/app")));
    assert_eq!(row.metadata["permissionMode"], "default");
    assert_eq!(row.messages.len(), 4);
    assert_eq!(row.messages[1].invocations[0].name, "Read");
    assert_eq!(row.messages[2].role, "tool");
    assert_eq!(row.messages[2].content, "payload from the file");
    assert_eq!(row.messages[2].extra["tool_use_id"], "toolu_1");
    assert!(row.messages[3].content.contains("verify the file"));
    assert!(row.messages[3].content.ends_with("Final answer"));
}

#[test]
fn structured_results_and_failed_runs_remain_searchable() {
    let temp = tempfile::tempdir().unwrap();
    let mut value = result();
    value.as_object_mut().unwrap().remove("result");
    value["structured_output"] = json!({"count":3});
    let rows = scan(&write(temp.path(), &value));
    assert_eq!(rows[0].messages[0].content, r#"{"count":3}"#);
    assert_eq!(rows[0].messages[0].role, "assistant");
    value.as_object_mut().unwrap().remove("structured_output");
    value["subtype"] = json!("error_max_turns");
    value["errors"] = json!(["Turn budget exhausted"]);
    let rows = scan(&write(temp.path(), &value));
    assert_eq!(rows[0].messages[0].content, "Turn budget exhausted");
    assert_eq!(rows[0].messages[0].role, "system");
    value.as_object_mut().unwrap().remove("errors");
    let rows = scan(&write(temp.path(), &value));
    assert_eq!(rows[0].messages[0].content, "error_max_turns");
}

#[test]
fn forwarded_subagent_events_keep_their_owner_and_respect_the_child_filter() {
    const FIXTURE: &str = "FAD_TEST_CLAUDE_HEADLESS_CHILDREN";
    if let Some(path) = std::env::var_os(FIXTURE) {
        let rows = scan(Path::new(&path));
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.title.as_deref(), Some("Root question"));
        let all = &row.messages;
        let root = all
            .iter()
            .filter(|m| m.extra["parent_tool_use_id"].is_null());
        assert_eq!(
            root.map(|m| m.content.as_str()).collect::<Vec<_>>(),
            ["Root question", "Child completed", "Final answer"]
        );
        assert_eq!(row.metadata["headless_result"]["num_turns"], 1);
        if std::env::var("CASS_SKIP_SUBAGENTS").as_deref() == Ok("1") {
            assert_eq!(all.len(), 3);
        } else {
            assert_eq!(all.len(), 6);
            let children: Vec<_> = all
                .iter()
                .filter(|m| m.extra["parent_tool_use_id"] == "agent-call")
                .collect();
            assert_eq!(children.len(), 3);
            assert!(children.iter().all(|m| m.extra["agent_id"] == "worker-1"));
            assert_eq!(children[0].content, "Child briefing");
            assert_eq!(children[0].extra["image_count"], 1);
            assert_eq!(children[1].invocations[0].name, "Read");
            assert_eq!(children[2].role, "tool");
            assert_eq!(children[2].content, "Child tool output");
            assert_eq!(children[2].extra["tool_use_id"], "read-1");
        }
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let events = json!([
        {"type":"system","subtype":"init","session_id":"run-1"},
        {"type":"user","session_id":"run-1","parent_tool_use_id":"agent-call","agent_id":"worker-1",
         "message":{"role":"user","content":[{"type":"image","source":{"type":"base64","data":"AA=="}},{"type":"text","text":"Child briefing"}]}},
        {"type":"assistant","session_id":"run-1","parent_tool_use_id":"agent-call","agent_id":"worker-1",
         "message":{"role":"assistant","content":[{"type":"tool_use","id":"read-1","name":"Read","input":{"file_path":"child.txt"}}]}},
        {"type":"user","session_id":"run-1","parent_tool_use_id":"agent-call","agent_id":"worker-1",
         "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"read-1","content":"Child tool output"}]}},
        {"type":"user","session_id":"run-1","parent_tool_use_id":null,
         "message":{"role":"user","content":"Root question"}},
        {"type":"user","session_id":"run-1","parent_tool_use_id":null,
         "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"agent-call","content":"Child completed"}]}},
        result()
    ]);
    for file in [
        write(temp.path(), &events),
        write_stream(temp.path(), events.as_array().unwrap()),
    ] {
        for setting in ["0", "1"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "forwarded_subagent_events_keep_their_owner_and_respect_the_child_filter",
                ])
                .env(FIXTURE, &file)
                .env("CASS_SKIP_SUBAGENTS", setting)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "CASS_SKIP_SUBAGENTS={setting}\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
fn stream_json_matches_verbose_json_without_replaying_partial_events() {
    let temp = tempfile::tempdir().unwrap();
    let mut done = result();
    done["timestamp"] = json!("2026-09-01T01:02:04Z");
    let events = json!([
        {"type":"system","subtype":"hook_started","session_id":"run-1"},
        {"type":"system","subtype":"init","session_id":"run-1","cwd":"/remote/app",
            "model":"claude-model","permissionMode":"default"},
        {"type":"user","session_id":"run-1","message":{"role":"user","content":"Read it"},
            "timestamp":"2026-09-01T01:02:03Z"},
        {"type":"assistant","session_id":"run-1","message":{"role":"assistant","content":[
            {"type":"tool_use","id":"r","name":"Read","input":{"file_path":"sample.txt"}}]}},
        {"type":"user","session_id":"run-1","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"r","content":"recorded output"}]}},
        {"type":"stream_event","session_id":"run-1","event":{"delta":{"text":"partial"}}},
        {"type":"assistant","session_id":"run-1","message":{"role":"assistant","content":[
            {"type":"thinking","thinking":"check"},{"type":"text","text":"Final answer"}],
            "usage":{"input_tokens":8,"output_tokens":4}}},
        {"type":"assistant","session_id":"foreign","message":{"role":"assistant","content":"other"}},
        done
    ]);
    let expected = scan(&write(temp.path(), &events)).remove(0);
    let file = write_stream(temp.path(), events.as_array().unwrap());
    let ctx = ScanContext::local_default(file, None);
    let mut rows = Vec::new();
    let mut receipts = Vec::new();
    ClaudeCodeConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    receipts.push(done.clone());
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(receipts.len(), 1);
    let row = &rows[0];
    assert_eq!(row.messages.len(), 4);
    assert_eq!(row.title, expected.title);
    assert_eq!(row.workspace, expected.workspace);
    assert_eq!(row.started_at, expected.started_at);
    assert_eq!(row.ended_at, expected.ended_at);
    assert_eq!(row.metadata, expected.metadata);
    assert_eq!(json!(row.messages), json!(expected.messages));
}

#[test]
fn live_torn_or_mismatched_streams_never_receive_a_completion() {
    let temp = tempfile::tempdir().unwrap();
    let init = json!({"type":"system","subtype":"init","session_id":"run-1"});
    let reply = json!({"type":"assistant","session_id":"run-1","message":{"content":"draft"}});
    let mut foreign = result();
    foreign["session_id"] = json!("other");
    let mut invalid = result();
    invalid.as_object_mut().unwrap().remove("duration_ms");
    for tail in [
        String::new(),
        r#"{"type":"result""#.to_owned(),
        foreign.to_string(),
        invalid.to_string(),
        format!("{}\n{{", result()),
        format!("{}\n{init}", result()),
    ] {
        let file = temp.path().join("capture.jsonl");
        fs::write(&file, format!("{init}\n{reply}\n{tail}")).unwrap();
        ClaudeCodeConnector::new()
            .scan_with_source_boundaries(
                &ScanContext::local_default(file, None),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| panic!("completed an invalid capture")),
                },
                &mut |_| panic!("projected an invalid capture"),
            )
            .unwrap();
    }
}

#[test]
fn stream_json_recovers_terminal_only_and_structured_answers_and_errors() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_stream(temp.path(), &[result()]);
    assert_eq!(scan(&file)[0].messages[0].content, "Final answer");
    let init = json!({"type":"system","subtype":"init","session_id":"run-1","model":"small"});
    let mut done = result();
    done["result"] = Value::Null;
    done["structured_output"] = json!({"total":8});
    let file = write_stream(temp.path(), &[init.clone(), done.clone()]);
    let rows = scan(&file);
    assert_eq!(rows[0].messages[0].content, r#"{"total":8}"#);
    assert_eq!(rows[0].messages[0].author.as_deref(), Some("small"));
    done["structured_output"] = Value::Null;
    done["subtype"] = json!("error_max_turns");
    done["errors"] = json!(["turn limit"]);
    let rows = scan(&write_stream(temp.path(), &[init, done]));
    assert_eq!(rows[0].messages[0].content, "turn limit");
    assert_eq!(rows[0].messages[0].role, "system");
}

#[test]
fn native_jsonl_remains_searchable_without_a_terminal_result() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_stream(
        temp.path(),
        &[
            json!({"type":"system","subtype":"init","sessionId":"native","cwd":"/project"}),
            json!({"type":"user","sessionId":"native","message":{"content":"question"}}),
            json!({"type":"assistant","sessionId":"native","message":{"content":"reply"}}),
        ],
    );
    let rows = scan(&file);
    assert_eq!(rows[0].metadata["source"], "claude_code");
    assert_eq!(rows[0].metadata["sessionId"], "native");
    assert_eq!(rows[0].messages.len(), 2);
    assert_eq!(rows[0].messages[1].content, "reply");
}
