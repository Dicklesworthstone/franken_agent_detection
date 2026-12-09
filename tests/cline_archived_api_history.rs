//! Native replay fixtures follow Cline v3.18.0 disk.ts and Roo Code
//! b867ec9145750d0ae1ff7f02d35406e9bf2a0b16 getEffectiveApiHistory.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{ClineConnector, Connector, Origin, ScanContext, ScanRoot};
use serde_json::{Value, json};

fn write(path: &Path, records: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(records).unwrap()).unwrap();
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        None,
    )
}

#[test]
fn old_cline_ui_and_roo_api_histories_keep_native_precedence_and_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let cline = tmp.path().join("saoudrizwan.claude-dev/tasks/old-cline");
    let roo = tmp.path().join("rooveterinaryinc.roo-cline/tasks/old-roo");
    let ui = json!([
        {"type":"say", "say":"task", "text":"old Cline prompt", "ts":1700000000000_i64},
        {"type":"say", "say":"api_req_started", "text":"{\"request\":\"legacy\"}", "ts":1700000001000_i64},
        {"type":"say", "say":"api_req_finished", "text":"{\"tokensIn\":30,\"tokensOut\":11}", "ts":1700000002000_i64}
    ]);
    let api = json!([
        {"role":"user", "content":"old Roo prompt"},
        {"role":"assistant", "content":"old Roo reply", "ts":1700000000000_i64}
    ]);
    write(&cline.join("claude_messages.json"), &ui);
    write(&roo.join("claude_messages.json"), &api);
    let connector = ClineConnector::new();

    for (task, format) in [(&cline, "ui"), (&roo, "api")] {
        let original = task.join("claude_messages.json");
        let before = fs::read(&original).unwrap();
        for root in [original.as_path(), task.as_path(), task.parent().unwrap()] {
            let ctx = context(root);
            let files = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].source_path, original);
            let sessions = connector.scan(&ctx).unwrap();
            assert_eq!(sessions.len(), 1);
            let conv = &sessions[0];
            assert_eq!(conv.source_path, original);
            assert_eq!(conv.metadata["history_format"], format);
            assert_eq!(conv.messages[0].role, "user");
            if format == "ui" {
                assert_eq!(conv.messages.len(), 3);
                assert_eq!(conv.messages[0].content, "old Cline prompt");
                assert_eq!(
                    conv.messages[1].extra["cass"]["token_usage"]["tokensIn"],
                    30
                );
                assert_eq!(
                    conv.messages[1].extra["cass"]["token_usage"]["tokensOut"],
                    11
                );
            } else {
                assert_eq!(conv.messages.len(), 2);
                assert_eq!(conv.messages[0].content, "old Roo prompt");
                assert_eq!(conv.messages[1].content, "old Roo reply");
            }
        }
        assert_eq!(fs::read(&original).unwrap(), before);
        write(
            &task.join("api_conversation_history.json"),
            &json!([
                {"role":"user","content":"modern API"}
            ]),
        );
        let sessions = connector.scan(&context(task)).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].messages[0].content,
            if format == "ui" {
                "old Cline prompt"
            } else {
                "modern API"
            }
        );
        write(
            &task.join("ui_messages.json"),
            &json!([
                {"type":"say","say":"task","text":"modern UI","ts":1700000000000_i64}
            ]),
        );
        let sessions = connector.scan(&context(task)).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].messages[0].content, "modern UI");
    }
}

#[test]
fn roo_compaction_keeps_archive_order_and_labels_the_effective_context() {
    let tmp = tempfile::tempdir().unwrap();
    let task = tmp.path().join("tasks/roo-task");
    let path = task.join("api_conversation_history.json");
    let rows = json!([
        {"role":"user","content":"original prompt","ts":1700000010000_i64},
        {"role":"assistant","content":[{"type":"tool_use","name":"read","id":"old","input":{}}]},
        {"role":"user","isSummary":true,"condenseId":"first","content":"superseded summary"},
        {"role":"user","isSummary":true,"condenseId":"current","content":"current summary","ts":1700000000000_i64},
        {"role":"assistant","content":[{"type":"tool_use","name":"read","id":"live","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"old","content":"archived answer"}]},
        {"role":"user","content":[
            {"type":"text","text":"mixed prompt"},
            {"type":"tool_result","tool_use_id":"old","content":"old mixed result"},
            {"type":"tool_result","tool_use_id":"live","content":"current result"}
        ]},
        {"role":"assistant","truncationParent":"window","content":"slid out"},
        {"role":"user","isTruncationMarker":true,"truncationId":"window","content":"window marker"},
        {"role":"assistant","truncationParent":"removed-by-rewind","content":"restored"},
        {"role":"user","content":"next prompt","ts":1700000001000_i64}
    ]);
    write(&path, &rows);
    let connector = ClineConnector::new();
    let conv = connector.scan(&context(&path)).unwrap().remove(0);
    assert_eq!(conv.messages.len(), 11);
    assert_eq!(conv.title.as_deref(), Some("original prompt"));
    assert_eq!(conv.started_at, Some(1_700_000_000_000));
    assert_eq!(conv.ended_at, Some(1_700_000_010_000));
    let active = [
        false, false, false, true, true, false, true, false, true, true, true,
    ];
    for (i, (message, active)) in conv.messages.iter().zip(active).enumerate() {
        assert_eq!(message.idx, i64::try_from(i).unwrap());
        assert_eq!(message.extra["cass"]["in_active_context"], active);
        assert_eq!(message.extra["content"], rows[i]["content"]);
    }
    assert_eq!(conv.messages[2].role, "system");
    assert_eq!(conv.messages[3].extra["cass"]["context_record"], "summary");
    assert_eq!(conv.messages[8].role, "system");
    assert_eq!(
        conv.messages[8].extra["cass"]["context_record"],
        "truncation"
    );
    assert_eq!(
        conv.messages[4].invocations[0].call_id.as_deref(),
        Some("live")
    );
    assert_eq!(conv.messages[5].role, "tool");
    assert!(conv.messages[6].content.contains("old mixed result"));
    assert_eq!(
        conv.messages[6].extra["cass"]["inactive_content_block_indices"],
        json!([1])
    );
}

#[test]
fn removing_native_markers_restores_context_without_erasing_previous_turns() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("tasks/rewind/claude_messages.json");
    let one = json!({"role":"user","condenseParent":"removed","content":"old user prompt"});
    let two = json!({"role":"assistant","truncationParent":"window","content":"prior reply"});
    let mark =
        json!({"role":"user","isTruncationMarker":true,"truncationId":"window","content":"hidden"});
    let tool = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"not-recorded","content":"original tool response"}]});
    let connector = ClineConnector::new();
    write(&path, &json!([one, two, mark, tool]));
    let first = connector.scan(&context(&path)).unwrap().remove(0);
    assert_eq!(first.messages.len(), 4);
    assert_eq!(first.messages[0].extra["cass"]["in_active_context"], true);
    assert_eq!(first.messages[1].extra["cass"]["in_active_context"], false);
    assert_eq!(first.messages[3].extra["cass"]["in_active_context"], true);

    write(&path, &json!([one, two, tool]));
    let after = connector.scan(&context(&path)).unwrap().remove(0);
    assert_eq!(first.external_id, after.external_id);
    assert_eq!(after.messages.len(), 3);
    assert!(
        after
            .messages
            .iter()
            .all(|m| m.extra["cass"]["in_active_context"] == true)
    );
}

#[test]
fn historical_ui_takes_precedence_in_opaque_copies_of_cline_task_subtrees() {
    let tmp = tempfile::tempdir().unwrap();
    let native_tasks = "/home/alice/.config/Code/User/globalStorage/saoudrizwan.claude-dev/tasks";
    for (copy, native, task_suffix) in [
        ("selected-task", format!("{native_tasks}/old"), "old"),
        ("selected-tasks", native_tasks.to_owned(), "tasks/old"),
    ] {
        let container = tmp.path().join(copy);
        let task = container.join(task_suffix);
        let original = task.join("claude_messages.json");
        write(
            &original,
            &json!([{"type":"say","say":"task","text":"complete UI prompt"}]),
        );
        write(
            &task.join("api_conversation_history.json"),
            &json!([
                {"role":"user","content":"partial API snapshot"}
            ]),
        );
        let root = ScanRoot::remote(container, Origin::remote("laptop"), None)
            .with_mirrored_source_path(native);
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let connector = ClineConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source_path, original);
        let conv = connector.scan(&ctx).unwrap().remove(0);
        assert_eq!(conv.messages[0].content, "complete UI prompt");
        assert_eq!(conv.metadata["history_format"], "ui");
    }
}

#[test]
fn unowned_historical_roo_api_survives_a_migrated_sdk_with_the_same_id() {
    let tmp = tempfile::tempdir().unwrap();
    let id = "shared-task";
    let legacy = tmp.path().join("copied/tasks").join(id);
    let sdk = tmp.path().join(".cline/data/sessions").join(id);
    let api_file = legacy.join("claude_messages.json");
    let sdk_file = sdk.join(format!("{id}.messages.json"));
    write(
        &api_file,
        &json!([{"role":"user", "content":"independent Roo history"}]),
    );
    write(
        &sdk.join(format!("{id}.json")),
        &json!({
            "version":1, "session_id":id, "source":"cline", "metadata":{"legacyTask":true}
        }),
    );
    write(
        &sdk_file,
        &json!({
            "version":1, "agent":"lead", "sessionId":id, "origin":{"source":"cline","sessionId":id},
            "messages":[{"role":"user","content":"migrated Cline prompt"}]
        }),
    );
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(legacy), ScanRoot::local(sdk)],
        None,
    );
    let connector = ClineConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    for source in [&api_file, &sdk_file] {
        assert!(discovered.iter().any(|entry| {
            entry.source_path == *source
                && entry.role == franken_agent_detection::DiscoveredSourceRole::PrimarySessionLog
        }));
    }
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 2);
    assert!(
        convs
            .iter()
            .any(|c| c.messages[0].content == "independent Roo history")
    );
    assert!(
        convs
            .iter()
            .any(|c| c.messages[0].content == "migrated Cline prompt")
    );
}
