//! Copilot CLI Chronicle fixtures follow microsoft/copilot-sdk at
//! d6df9a8f5298a740075c5dc8980512dccf7bf259,
//! nodejs/src/generated/session-events.ts.
#![cfg(feature = "connectors")]

use std::cell::RefCell;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, CopilotCliConnector, NormalizedConversation, Origin, Platform, ScanContext,
    ScanRoot, SourceScanHooks, extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn event(kind: &str, id: &str, data: Value) -> Value {
    let mut envelope = json!({
        "type": kind,
        "id": id,
        "parentId": null,
        "timestamp": "2026-03-01T10:00:00Z"
    });
    envelope["data"] = data;
    envelope
}

fn write_events(base: &Path, session: &str, events: &[Value]) -> PathBuf {
    let path = base
        .join(".copilot/session-state")
        .join(session)
        .join("events.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut content = String::new();
    for row in events {
        writeln!(content, "{row}").unwrap();
    }
    fs::write(&path, content).unwrap();
    path
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::from("/unused-cass-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn one(path: &Path) -> NormalizedConversation {
    let mut conversations = CopilotCliConnector::new().scan(&context(path)).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.pop().unwrap()
}

fn native_history() -> Vec<Value> {
    vec![
        event(
            "session.start",
            "start-event-id",
            json!({
                "sessionId": "native-session-id", "version": 1,
                "producer": "copilot-agent", "copilotVersion": "0.0.342",
                "startTime": "2026-03-01T10:00:00Z",
                "cwd": "/stale/project", "context": {"cwd": "/remote/project"}
            }),
        ),
        event(
            "user.message",
            "prompt-event-id",
            json!({"content": "Inspect the project"}),
        ),
        event(
            "assistant.message",
            "request-event-id",
            json!({
                "messageId": "assistant-message-id", "content": "",
                "toolRequests": [{
                    "toolCallId": "call-1", "name": "read_file",
                    "arguments": {"path": "src/main.rs"}
                }]
            }),
        ),
        event(
            "tool.execution_start",
            "execution-start-id",
            json!({
                "toolCallId": "call-1", "toolName": "read_file",
                "arguments": {"path": "src/main.rs"}
            }),
        ),
        event(
            "tool.execution_complete",
            "execution-complete-id",
            json!({
                "toolCallId": "call-1", "success": true,
                "result": {
                    "content": "fn main() {}",
                    "detailedContent": "fn main() {\n    run();\n}"
                }
            }),
        ),
        event(
            "assistant.message",
            "reply-event-id",
            json!({"messageId": "reply-message-id", "content": "The entrypoint calls run."}),
        ),
    ]
}

#[test]
fn native_session_identity_workspace_and_tool_results_survive_all_scan_apis() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_events(temp.path(), "directory-fallback", &native_history());
    let root = ScanRoot::remote(
        source.parent().unwrap().to_path_buf(),
        Origin::remote("workstation"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/local");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = CopilotCliConnector::new();
    let collected = connector.scan(&ctx).unwrap();
    assert_eq!(collected.len(), 1);
    let conversation = &collected[0];
    assert_eq!(
        conversation.external_id.as_deref(),
        Some("native-session-id")
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/local/project"))
    );
    assert_eq!(conversation.source_path, source);
    assert_eq!(conversation.title.as_deref(), Some("Inspect the project"));
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "assistant"]
    );
    let request = &conversation.messages[1];
    assert_eq!(request.content, "[Tool: read_file]");
    assert_eq!(request.extra["id"], "request-event-id");
    assert_eq!(request.invocations.len(), 1);
    assert_eq!(request.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        request.invocations[0].arguments,
        Some(json!({"path": "src/main.rs"}))
    );
    let result = &conversation.messages[2];
    assert_eq!(result.content, "fn main() {\n    run();\n}");
    assert_eq!(result.author.as_deref(), Some("read_file"));
    assert_eq!(result.extra["id"], "execution-complete-id");
    assert_eq!(result.extra["data"]["toolCallId"], "call-1");
    assert_eq!(
        result.extra["cass"]["referenced_tool_call_ids"],
        json!(["call-1"])
    );
    assert!(result.invocations.is_empty());
    let calls: u32 = conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent(
                "copilot_cli",
                &message.extra,
                &message.content,
                &message.role,
            )
            .tool_call_count
        })
        .sum();
    assert_eq!(
        calls, 1,
        "request/start/completion must count one invocation"
    );

    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].source_path, source);
    assert_eq!(discovered[0].origin, Origin::remote("workstation"));
    let emitted = RefCell::new(Vec::new());
    let mut completed = Vec::new();
    let mut complete = |receipt: &franken_agent_detection::SourceCompletion| {
        assert_eq!(emitted.borrow().len(), 1);
        completed.push(receipt.source.source_path.clone());
        assert_eq!(receipt.conversations_emitted, 1);
        assert!(receipt.required_sidecars.is_empty());
        Ok(())
    };
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                emitted.borrow_mut().push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, [source]);
    assert_eq!(
        serde_json::to_value(emitted.into_inner()).unwrap(),
        serde_json::to_value(collected).unwrap()
    );
}

#[test]
fn event_ids_never_replace_session_identity_even_before_a_late_start() {
    let temp = tempfile::tempdir().unwrap();
    let mut rows = vec![event(
        "user.message",
        "message-event-id",
        json!({"content": "hello"}),
    )];
    let source = write_events(temp.path(), "directory-session-id", &rows);
    assert_eq!(
        one(&source).external_id.as_deref(),
        Some("directory-session-id")
    );
    rows.push(event(
        "session.start",
        "late-start-event-id",
        json!({"sessionId": "authoritative-id", "context": {"cwd": "/real/project"}}),
    ));
    write_events(temp.path(), "directory-session-id", &rows);
    let conversation = one(&source);
    assert_eq!(
        conversation.external_id.as_deref(),
        Some("authoritative-id")
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/real/project"))
    );
    assert_eq!(conversation.messages[0].extra["id"], "message-event-id");
}

#[test]
fn native_tool_failures_orphan_results_and_duplicate_event_ids_are_preserved_once() {
    let temp = tempfile::tempdir().unwrap();
    let failure = event(
        "tool.execution_complete",
        "failed-result-id",
        json!({
            "toolCallId": "failed-call", "success": false,
            "error": {"message": "Permission denied", "code": "failure"}
        }),
    );
    let rows = vec![
        event(
            "tool.execution_start",
            "start-id",
            json!({
                "toolCallId": "failed-call", "toolName": "bash",
                "arguments": {"command": "build"}
            }),
        ),
        failure.clone(),
        failure,
        event(
            "tool.execution_complete",
            "orphan-id",
            json!({
                "toolCallId": "orphan-call", "success": true,
                "result": {
                    "content": "Orphan result remains searchable",
                    "detailedContent": "   "
                }
            }),
        ),
        event(
            "tool.execution_complete",
            "partial-error-id",
            json!({
                "toolCallId": "partial-call", "success": false,
                "result": {"content": "Partial output"},
                "error": {"message": "Command failed"}
            }),
        ),
    ];
    let source = write_events(temp.path(), "tools", &rows);
    let conversation = one(&source);
    let results: Vec<_> = conversation
        .messages
        .iter()
        .filter(|message| message.role == "tool")
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].content, "Permission denied");
    assert_eq!(results[0].author.as_deref(), Some("bash"));
    assert_eq!(results[0].extra["data"]["success"], false);
    assert_eq!(results[1].content, "Orphan result remains searchable");
    assert!(results[2].content.contains("Partial output"));
    assert!(results[2].content.contains("Command failed"));
    assert!(results.iter().all(|message| message.invocations.is_empty()));
    assert!(results.iter().all(|message| {
        extract_tokens_for_agent(
            "copilot_cli",
            &message.extra,
            &message.content,
            &message.role,
        )
        .tool_call_count
            == 0
    }));
}

#[test]
fn native_tool_names_are_correlated_within_the_originating_agent() {
    let temp = tempfile::tempdir().unwrap();
    let root_start = event(
        "tool.execution_start",
        "root-start",
        json!({"toolCallId": "same-call-id", "toolName": "root-tool"}),
    );
    let mut child_start = event(
        "tool.execution_start",
        "child-start",
        json!({"toolCallId": "same-call-id", "toolName": "child-tool"}),
    );
    child_start["agentId"] = json!("child-agent");
    let root_result = event(
        "tool.execution_complete",
        "root-result",
        json!({
            "toolCallId": "same-call-id", "success": true,
            "result": {"content": "Root output"}
        }),
    );
    let mut child_result = event(
        "tool.execution_complete",
        "child-result",
        json!({
            "toolCallId": "same-call-id", "success": true,
            "result": {"content": "Child output"}
        }),
    );
    child_result["agentId"] = json!("child-agent");
    let source = write_events(
        temp.path(),
        "agents",
        &[root_start, child_start, root_result, child_result],
    );
    let conversation = one(&source);
    let results: Vec<_> = conversation
        .messages
        .iter()
        .filter(|message| message.role == "tool")
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].author.as_deref(), Some("root-tool"));
    assert_eq!(results[1].author.as_deref(), Some("child-tool"));
}

#[test]
fn transient_deltas_and_assistant_telemetry_do_not_duplicate_durable_messages() {
    let temp = tempfile::tempdir().unwrap();
    let mut ephemeral = event(
        "assistant.message",
        "ephemeral",
        json!({"content": "preview"}),
    );
    ephemeral["ephemeral"] = json!(true);
    let source = write_events(
        temp.path(),
        "durable",
        &[
            event("user.message", "user", json!({"content": "Explain"})),
            ephemeral,
            event(
                "assistant.message_delta",
                "delta",
                json!({"content": "duplicate fragment"}),
            ),
            event(
                "assistant.reasoning_delta",
                "reasoning-delta",
                json!({"content": "duplicate thought"}),
            ),
            event(
                "assistant.turn_start",
                "turn",
                json!({"content": "telemetry"}),
            ),
            event(
                "assistant.reasoning",
                "reasoning",
                json!({"content": "Consider the evidence"}),
            ),
            event(
                "assistant.message",
                "final",
                json!({"content": "The answer"}),
            ),
        ],
    );
    let conversation = one(&source);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        ["Explain", "Consider the evidence", "The answer"]
    );
}

#[test]
fn legacy_session_wrappers_keep_identity_and_explicit_roles_with_native_results() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp
        .path()
        .join(".copilot/history-session-state/legacy.json");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let snapshot = json!({
        "id": "legacy-session", "workspacePath": "/legacy/project",
        "events": [
            {"id": "system-message", "role": "system", "content": "System instructions"},
            {"id": "user-message", "role": "human", "content": "Question"},
            {"id": "assistant-message", "role": "assistant", "content": "Answer"},
            {"id": "legacy-tool", "role": "tool", "content": "Legacy output"},
            event("tool.execution_complete", "native-tool", json!({
                "toolCallId": "native-call", "success": true,
                "result": {"content": "Native output"}
            }))
        ]
    });
    fs::write(&source, snapshot.to_string()).unwrap();
    let conversation = one(&source);
    assert_eq!(conversation.external_id.as_deref(), Some("legacy-session"));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/legacy/project"))
    );
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["system", "user", "assistant", "tool", "tool"]
    );
    assert_eq!(conversation.messages[4].content, "Native output");
}

#[test]
fn callback_failure_never_completes_the_native_source() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_events(temp.path(), "callback", &native_history());
    let mut completed = 0;
    let mut complete = |_: &franken_agent_detection::SourceCompletion| {
        completed += 1;
        Ok(())
    };
    let error = CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &context(&source),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |_| anyhow::bail!("stop after concrete source"),
        )
        .unwrap_err();
    assert!(error.to_string().contains("stop after concrete source"));
    assert_eq!(completed, 0);
}

#[test]
fn native_invocation_ids_are_counted_once_and_scoped_to_each_agent() {
    let temp = tempfile::tempdir().unwrap();
    let request = event(
        "assistant.message",
        "request",
        json!({
            "content": "", "messageId": "logical-request",
            "toolRequests": [{"toolCallId": "call", "name": "read_file"}]
        }),
    );
    let mut replay = request.clone();
    replay["id"] = json!("replayed-request");
    let mut child_request = request.clone();
    child_request["id"] = json!("child-request");
    child_request["agentId"] = json!("child");
    let source = write_events(
        temp.path(),
        "invocations",
        &[request, replay, child_request],
    );
    let conversation = one(&source);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(
        conversation
            .messages
            .iter()
            .flat_map(|message| &message.invocations)
            .count(),
        2
    );
    assert_eq!(conversation.messages[0].extra["id"], "request");
    assert_eq!(conversation.messages[1].extra["id"], "child-request");
}

#[test]
fn native_session_metadata_inside_json_wrappers_ignores_forwarded_subagent_starts() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp
        .path()
        .join(".copilot/history-session-state/wrapped.json");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let mut child_start = event(
        "session.start",
        "child-start",
        json!({"sessionId": "child-session", "context": {"cwd": "/child/workspace"}}),
    );
    child_start["agentId"] = json!("child-agent");
    let mut rows = vec![child_start];
    rows.extend(native_history());
    fs::write(&source, json!({"events": rows}).to_string()).unwrap();
    let conversation = one(&source);
    assert_eq!(
        conversation.external_id.as_deref(),
        Some("native-session-id")
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/remote/project"))
    );
    assert_eq!(conversation.messages.len(), 4);
}

#[test]
fn vanished_source_emits_no_partial_history_or_completion() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_events(temp.path(), "vanished", &native_history());
    let mut completed = 0;
    let mut emitted = 0;
    let mut remove_before_parse = |found: &franken_agent_detection::DiscoveredSourceFile| {
        fs::remove_file(&found.source_path).unwrap();
        true
    };
    let mut complete = |_: &franken_agent_detection::SourceCompletion| {
        completed += 1;
        Ok(())
    };
    CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &context(&source),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut remove_before_parse),
                on_source_complete: Some(&mut complete),
            },
            &mut |_| {
                emitted += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(emitted, 0);
    assert_eq!(completed, 0);
}

#[test]
fn dotted_legacy_message_types_survive_without_a_chronicle_envelope() {
    let temp = tempfile::tempdir().unwrap();
    let rows = vec![
        json!({"type": "user.prompt", "content": "Legacy dotted prompt"}),
        json!({"type": "assistant.response", "content": "Legacy dotted answer"}),
        json!({"type": "tool.result", "role": "tool", "content": "Legacy dotted output"}),
    ];
    let jsonl = write_events(temp.path(), "dotted", &rows);
    let snapshot = temp
        .path()
        .join(".copilot/history-session-state/dotted.json");
    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    fs::write(&snapshot, json!({"history": rows}).to_string()).unwrap();

    for source in [jsonl, snapshot] {
        let conversation = one(&source);
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>(),
            [
                ("user", "Legacy dotted prompt"),
                ("assistant", "Legacy dotted answer"),
                ("tool", "Legacy dotted output"),
            ]
        );
    }
}
