//! Wire contracts from the producer's headless execution guide and recorded
//! stream-json fixtures at jazzyalex/agent-sessions@387c34adef39852e24a9c9310427bc5987299b29.
#![cfg(feature = "connectors")]

use franken_agent_detection::{Connector, FactoryConnector, Origin, ScanContext, ScanRoot};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn put(path: &Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

#[test]
fn exec_capture_replays_commands_outputs_and_final_response_under_the_native_session_id() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("recording.jsonl");
    put(
        &path,
        &[
            json!({"type":"system","subtype":"init","sessionId":"run","timestamp":1700000000000_i64,"model":"custom-m","cwd":"/remote/work","tools":["Execute","Read"]}),
            json!({"type":"message","role":"user","text":"Run tests","sessionId":"run","id":"m1"}),
            json!({"type":"tool_call","id":"c1","messageId":"m1","sessionId":"run","toolName":"Execute","parameters":{"command":"cargo test"}}),
            json!({"type":"tool_result","id":"c1","sessionId":"run","value":{"stdout":"details","stderr":"test failed","exitCode":2}}),
            json!({"type":"message","role":"assistant","subtype":"delta","text":"Test ","sessionId":"run"}),
            json!({"type":"message","role":"assistant","subtype":"delta","text":"failed.","sessionId":"run"}),
            json!({"type":"completion","finalText":"Test failed.","sessionId":"run","timestamp":1700000010000_i64,"usage":{"input_tokens":42,"output_tokens":3,"arbitrary":"private"}}),
        ],
    );
    let root = ScanRoot::remote(path.clone(), Origin::remote("builder"), None)
        .with_rewrite("/remote", "/local");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let rows = FactoryConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    let c = &rows[0];
    assert_eq!(c.external_id.as_deref(), Some("run"));
    assert_eq!(c.source_path, path);
    assert_eq!(c.metadata["origin"]["source_id"], "builder");
    assert_eq!(c.workspace.as_deref(), Some(Path::new("/local/work")));
    assert_eq!(c.title.as_deref(), Some("Run tests"));
    assert_eq!(
        c.metadata["usage"],
        json!({"input_tokens":42,"output_tokens":3})
    );
    assert_eq!(c.started_at, Some(1700000000000_i64));
    assert_eq!(c.ended_at, Some(1700000010000_i64));
    let m = &c.messages;
    assert_eq!(
        m.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
        ["user", "assistant", "tool", "assistant"]
    );
    assert_eq!(m[1].author.as_deref(), Some("custom-m"));
    assert_eq!(m[1].invocations[0].call_id.as_deref(), Some("c1"));
    assert_eq!(
        m[1].invocations[0].arguments,
        Some(json!({"command":"cargo test"}))
    );
    assert_eq!(m[2].content, "details\ntest failed");
    assert_eq!(m[2].extra["tool_use_id"], "c1");
    assert_eq!(m[2].extra["is_error"], true);
    assert_eq!(m[3].content, "Test failed.");
    assert_eq!(m[3].extra["message"]["content"], "Test failed.");
}

#[test]
fn headerless_captures_preserve_distinct_sessions_and_reject_unconfirmed_foreign_events() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("archive.jsonl");
    put(
        &path,
        &[
            json!({"type":"message","session_id":"a","role":"user","text":"First"}),
            json!({"type":"system","session_id":"unrelated","cwd":"/tmp","model":"foreign-model"}),
            json!({"type":"message","session_id":"unrelated","role":"user","text":"foreign"}),
            json!({"type":"message","session_id":"b","role":"user","text":"Second"}),
            json!({"type":"tool_call","session_id":"b","toolCallId":"id","toolName":"Read","parameters":{"file_path":"file"}}),
            json!({"type":"completion","session_id":"a","finalText":"First result"}),
            json!({"type":"tool_result","session_id":"b","toolCallId":"id","isError":false,"value":"contents"}),
        ],
    );
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.clone())], None);
    let connector = FactoryConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(
        rows.iter()
            .map(|c| c.external_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("a"), Some("b")]
    );
    assert_eq!(rows[0].messages.len(), 2);
    assert_eq!(rows[1].messages.len(), 3);
    assert_eq!(rows[1].messages[2].content, "contents");
    let directory = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(tmp.path().into())],
        None,
    );
    assert!(connector.scan(&directory).unwrap().is_empty());
    let mut count = 0;
    assert!(
        connector
            .scan_with_callback(&ctx, &mut |_| {
                count += 1;
                anyhow::bail!("stop")
            })
            .is_err()
    );
    assert_eq!(count, 1);
}

#[test]
fn exact_one_shot_exports_require_factory_accounting_and_keep_run_totals_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ci-result.json");
    let mut result = json!({"type":"result","subtype":"success","is_error":false,"duration_ms":5657,
      "num_turns":1,"result":"A TypeScript monorepo.","session_id":"8af22e0a-d222-42c6-8c7e-7a059e391b0b",
      "usage":{"input_tokens":4,"output_tokens":18,"cache_read_input_tokens":13528,
        "cache_creation_input_tokens":17913,"factory_credits":36947,"ttft_ms":2609,"unknown":"private"}});
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::remote(path.clone(), Origin::remote("ci"), None)],
        None,
    );
    let connector = FactoryConnector::new();
    fs::write(
        &path,
        format!("\u{feff}{}", serde_json::to_string_pretty(&result).unwrap()),
    )
    .unwrap();
    fs::write(path.with_extension("settings.json"), r#"{"model":"wrong"}"#).unwrap();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, path);
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    let run = &rows[0];
    assert_eq!(run.external_id.as_deref(), result["session_id"].as_str());
    assert_eq!(run.metadata["origin"]["source_id"], "ci");
    assert_eq!(run.metadata["usage"]["factory_credits"], 36947);
    assert_eq!(run.metadata["usage"]["output_tokens"], 18);
    assert!(run.metadata["usage"].get("unknown").is_none());
    assert_eq!(run.messages.len(), 1);
    assert_eq!(run.messages[0].role, "assistant");
    assert_eq!(run.messages[0].content, "A TypeScript monorepo.");
    assert!(run.messages[0].extra.get("usage").is_none());
    let directory = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(tmp.path().to_owned())],
        None,
    );
    assert!(connector.scan(&directory).unwrap().is_empty());
    result["is_error"] = true.into();
    result["result"] = "Service unavailable".into();
    fs::write(&path, result.to_string()).unwrap();
    assert_eq!(connector.scan(&ctx).unwrap()[0].messages[0].role, "system");
    result["usage"]
        .as_object_mut()
        .unwrap()
        .remove("factory_credits");
    fs::write(&path, result.to_string()).unwrap();
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}
