//! openai/codex@7c52ddd, thread-store live_thread.rs and thread_history_materialization.rs.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;

use franken_agent_detection::{
    CodexConnector, Connector, ScanContext, ScanRoot, SourceScanHooks, extract_codex_tokens,
};
use serde_json::{Value, json};

fn write(path: &Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn scope(path: &Path) -> ScanContext {
    ScanContext::with_roots(path.join("cass"), vec![ScanRoot::local(path.into())], None)
}

fn owner() -> Value {
    json!({"type":"session_meta","ordinal":0,"payload":{
        "id":"worker","cwd":"/child","model_provider":"child-provider","thread_source":"subagent",
        "history_mode":"paginated","subagent_history_start_ordinal":20}})
}

fn say(ordinal: u64, role: &str, text: &str) -> Value {
    json!({"type":"response_item","ordinal":ordinal,"payload":{"type":"message","role":role,
        "content":[{"type":if role == "user" { "input_text" } else { "output_text" },"text":text}]}})
}

#[test]
fn child_turns_and_accounting_start_at_the_producers_ordinal() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-worker.jsonl");
    write(
        &path,
        &[
            owner(),
            json!({"type":"session_meta","ordinal":1,"payload":{"id":"parent","cwd":"/parent","model_provider":"parent-provider"}}),
            say(2, "user", "private parent question"),
            json!({"type":"realtime_item","ordinal":3,"payload":{"type":"transcript_segment","id":"voice","realtime_session_id":"v","role":"user","text":"parent speech"}}),
            json!({"type":"turn_context","ordinal":5,"payload":{"turn_id":"parent-turn","model":"parent-model"}}),
            say(8, "assistant", "parent answer"),
            json!({"type":"event_msg","ordinal":9,"payload":{"type":"thread_rolled_back","num_turns":1}}),
            json!({"type":"response_item","payload":{"role":"user","content":"missing paginated ordinal"}}),
            say(20, "user", "worker question"),
            json!({"type":"turn_context","ordinal":21,"payload":{"turn_id":"worker-turn","model":"worker-model"}}),
            say(22, "assistant", "worker answer"),
            json!({"type":"token_usage_record","ordinal":23,"payload":{"thread_id":"worker","turn_id":"worker-turn","response_id":"r","usage":{"input_tokens":4,"output_tokens":3}}}),
        ],
    );
    let conv = CodexConnector::new()
        .scan(&scope(&path))
        .unwrap()
        .pop()
        .unwrap();
    let messages: Vec<_> = conv.messages.iter().map(|m| m.content.as_str()).collect();
    assert_eq!(messages, ["worker question", "worker answer"]);
    assert_eq!(conv.title.as_deref(), Some("worker question"));
    assert_eq!(conv.workspace.as_deref(), Some(Path::new("/child")));
    assert_eq!(conv.metadata["codex"]["subagent_history_start_ordinal"], 20);
    assert!(conv.metadata["codex"].get("rollback").is_none());
    let answer = &conv.messages[1];
    assert_eq!(answer.extra["cass"]["thread_id"], "worker");
    assert_eq!(extract_codex_tokens(&answer.extra).output_tokens, Some(3));
}

#[test]
fn unfinished_worker_prefix_cannot_certify_a_conversation_or_hide_an_ordinary_fork() {
    let tmp = tempfile::tempdir().unwrap();
    let worker = tmp.path().join("rollout-worker.jsonl");
    write(&worker, &[owner(), say(3, "user", "copied context")]);
    let fork = tmp.path().join("rollout-fork.jsonl");
    write(
        &fork,
        &[
            json!({"type":"session_meta","ordinal":0,"payload":{"id":"fork","history_mode":"paginated","forked_from_id":"worker"}}),
            owner(),
            say(3, "user", "visible in ordinary fork"),
        ],
    );
    let connector = CodexConnector::new();
    let mut completed = Vec::new();
    let mut delivered = Vec::new();
    connector
        .scan_with_source_boundaries(
            &scope(tmp.path()),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |event| {
                    completed.push(event.source.source_path.clone());
                    Ok(())
                }),
                ..Default::default()
            },
            &mut |conv| {
                delivered.push(conv.source_path);
                assert_eq!(conv.title.as_deref(), Some("visible in ordinary fork"));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, [fork.clone()]);
    assert_eq!(completed, [fork]);

    write(
        &worker,
        &[
            owner(),
            say(3, "user", "copied context"),
            say(20, "user", "own work"),
        ],
    );
    let conv = connector.scan(&scope(&worker)).unwrap().pop().unwrap();
    assert_eq!(conv.messages.len(), 1);
    assert_eq!(conv.messages[0].content, "own work");
}
