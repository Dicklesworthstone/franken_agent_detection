//! Native Codex thread IDs correlate forks and spawned workers across rollout files.
#![cfg(feature = "connectors")]

use franken_agent_detection::{CodexConnector, Connector, ScanContext, ScanRoot};
use serde_json::{Value, json};
use std::fs;

#[test]
fn fork_and_spawn_edges_resolve_to_native_thread_ids() {
    let temp = tempfile::tempdir().unwrap();
    let sessions = temp.path().join("sessions");
    fs::create_dir(&sessions).unwrap();
    let headers = [
        (
            "parent",
            json!({"id":"root","session_id":"root","creator_account_id":"private"}),
        ),
        (
            "fork",
            json!({"id":"branch","forked_from_id":"root","session_id":"branch"}),
        ),
        (
            "worker",
            json!({"id":"worker","session_id":"root","thread_source":"subagent",
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":"root","depth":1}}}}),
        ),
        (
            "nested",
            json!({"id":"leaf","parent_thread_id":"worker","source":{"subagent":{
            "thread_spawn":{"parent_thread_id":"old-parent"}}}}),
        ),
        ("legacy", json!({"cwd":"/tmp/project"})),
    ];
    for (name, payload) in headers {
        let meta = json!({"type":"session_meta","payload":payload});
        let text = json!({"type":"response_item","payload":{"role":"user","content":name}});
        fs::write(
            sessions.join(format!("rollout-{name}.jsonl")),
            format!("{meta}\n{text}\n"),
        )
        .unwrap();
    }
    let ctx = ScanContext::with_roots(
        temp.path().join("cass"),
        vec![ScanRoot::local(temp.path().to_owned())],
        None,
    );
    let conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 5);
    let meta = |name: &str| -> &Value {
        let id = format!("rollout-{name}");
        &conversations
            .iter()
            .find(|c| c.external_id.as_deref() == Some(&id))
            .unwrap()
            .metadata["codex"]
    };
    assert_eq!(
        *meta("parent"),
        json!({"thread_id":"root","session_id":"root"})
    );
    assert_eq!(meta("fork")["forked_from_id"], meta("parent")["thread_id"]);
    assert!(meta("fork").get("parent_thread_id").is_none());
    assert_eq!(
        meta("worker")["parent_thread_id"],
        meta("parent")["thread_id"]
    );
    assert_eq!(meta("worker")["thread_source"], "subagent");
    assert_eq!(
        meta("nested")["parent_thread_id"],
        meta("worker")["thread_id"]
    );
    assert!(meta("legacy").is_null());
}
