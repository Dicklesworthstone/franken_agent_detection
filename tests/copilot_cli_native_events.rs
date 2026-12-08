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
    let error = CopilotCliConnector::new()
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
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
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

fn write_event_sources(base: &Path, session: &str, events: &[Value]) -> [PathBuf; 2] {
    let jsonl = write_events(base, session, events);
    let snapshot = base
        .join(".copilot/history-session-state")
        .join(format!("{session}.json"));
    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    fs::write(&snapshot, json!({"events": events}).to_string()).unwrap();
    [jsonl, snapshot]
}

#[test]
fn native_reasoning_text_keeps_thinking_only_turns_across_scan_apis() {
    // The pinned native schema stores readable reasoningText separately from
    // opaque reasoning/signatures, with apiCallId linking its timeline event.
    let temp = tempfile::tempdir().unwrap();
    let row = event(
        "assistant.message",
        "thinking-only",
        json!({
            "messageId": "message-1", "apiCallId": "call-1", "model": "gpt-5",
            "content": "", "reasoningText": "Check the source before deciding.",
            "reasoningOpaque": "opaque-must-not-be-searchable",
            "encryptedContent": "encrypted-must-not-be-searchable",
            "reasoningBlocks": {"provider": "openai", "blocks": [
                {"type": "reasoning", "encrypted_content": "encrypted-block"}
            ]}
        }),
    );
    for source in write_event_sources(temp.path(), "thinking", std::slice::from_ref(&row)) {
        let connector = CopilotCliConnector::new();
        let ctx = context(&source);
        let collected = connector.scan(&ctx).unwrap();
        assert_eq!(collected.len(), 1);
        let conversation = &collected[0];
        assert_eq!(conversation.messages.len(), 1);
        let message = &conversation.messages[0];
        assert_eq!(message.idx, 0);
        assert_eq!(message.role, "assistant");
        assert_eq!(
            message.content,
            "[Thinking] Check the source before deciding."
        );
        assert_eq!(message.extra, row);
        assert!(message.invocations.is_empty());
        let usage = extract_tokens_for_agent(
            "copilot_cli",
            &message.extra,
            &message.content,
            &message.role,
        );
        assert_eq!(usage.model_name.as_deref(), Some("gpt-5"));
        assert_eq!(usage.tool_call_count, 0);

        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let mut complete = |receipt: &franken_agent_detection::SourceCompletion| {
            completed.push((
                receipt.source.source_path.clone(),
                receipt.conversations_emitted,
            ));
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
                    emitted.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(completed, [(source, 1)]);
        assert_eq!(
            serde_json::to_value(emitted).unwrap(),
            serde_json::to_value(collected).unwrap(),
        );
    }
}

#[test]
fn native_reasoning_text_preserves_answers_and_tool_requests() {
    let temp = tempfile::tempdir().unwrap();
    let rows = [
        event("user.message", "prompt", json!({"content": "Inspect it."})),
        event(
            "assistant.message",
            "answer",
            json!({
                "messageId": "answer-1", "apiCallId": "answer-call",
                "content": "The answer.", "reasoningText": "Consider the alternatives.",
            }),
        ),
        event(
            "assistant.message",
            "tool-request",
            json!({
                "messageId": "tools-1", "apiCallId": "tool-call",
                "content": "", "reasoningText": "Read the file to confirm.",
                "toolRequests": [{"toolCallId": "read-1", "name": "read_file",
                    "arguments": {"path": "src/lib.rs"}}],
            }),
        ),
    ];
    for source in write_event_sources(temp.path(), "mixed-reasoning", &rows) {
        let conversation = one(&source);
        assert_eq!(conversation.title.as_deref(), Some("Inspect it."));
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(
            conversation.messages[1].content,
            "[Thinking] Consider the alternatives.\nThe answer."
        );
        let tool = &conversation.messages[2];
        assert_eq!(
            tool.content,
            "[Thinking] Read the file to confirm.\n[Tool: read_file]"
        );
        assert_eq!(tool.invocations.len(), 1);
        assert_eq!(tool.invocations[0].call_id.as_deref(), Some("read-1"));
        assert_eq!(
            tool.invocations[0].arguments,
            Some(json!({"path": "src/lib.rs"}))
        );
        assert_eq!(
            extract_tokens_for_agent("copilot_cli", &tool.extra, &tool.content, &tool.role)
                .tool_call_count,
            1
        );
    }
}

#[test]
fn native_reasoning_event_owns_its_correlated_text_in_either_journal_order() {
    let temp = tempfile::tempdir().unwrap();
    let reasoning = event(
        "assistant.reasoning",
        "timeline-reasoning",
        json!({
            "apiCallId": "call-1", "reasoningId": "reasoning-1", "content": "Read the evidence."
        }),
    );
    for reverse in [false, true] {
        for answer in ["", "Here is the answer."] {
            let fallback = event(
                "assistant.message",
                "answer",
                json!({
                    "messageId": "answer-1", "apiCallId": "call-1",
                    "content": answer, "reasoningText": "Read the evidence."
                }),
            );
            let mut rows = vec![reasoning.clone(), fallback];
            if reverse {
                rows.reverse();
            }
            for source in write_event_sources(temp.path(), "correlated", &rows) {
                let conversation = one(&source);
                let expected_ids = if answer.is_empty() {
                    vec!["timeline-reasoning"]
                } else if reverse {
                    vec!["answer", "timeline-reasoning"]
                } else {
                    vec!["timeline-reasoning", "answer"]
                };
                assert_eq!(
                    conversation
                        .messages
                        .iter()
                        .map(|message| message.extra["id"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    expected_ids
                );
                assert_eq!(
                    conversation
                        .messages
                        .iter()
                        .filter(|message| message.content.contains("Read the evidence."))
                        .count(),
                    1
                );
                for (idx, message) in conversation.messages.iter().enumerate() {
                    assert_eq!(message.idx, i64::try_from(idx).unwrap());
                    if message.extra["id"] == "timeline-reasoning" {
                        assert_eq!(message.extra, reasoning);
                        assert_eq!(message.content, "Read the evidence.");
                    } else {
                        assert_eq!(message.content, answer);
                    }
                }
            }
        }
    }
}

#[test]
fn repeated_reasoning_is_independent_without_matching_agent_call_and_text() {
    let temp = tempfile::tempdir().unwrap();
    let mut rows = vec![event(
        "assistant.reasoning",
        "original",
        json!({
            "apiCallId": "call-1", "content": "Check again."
        }),
    )];
    for (id, api_call, agent, text) in [
        ("another-call", json!("call-2"), Value::Null, "Check again."),
        (
            "another-agent",
            json!("call-1"),
            json!("child-agent"),
            "Check again.",
        ),
        ("unknown-call", Value::Null, Value::Null, "Check again."),
        ("blank-call", json!("  "), Value::Null, "Check again."),
        ("unknown-agent", json!("call-1"), json!(17), "Check again."),
        ("blank-agent", json!("call-1"), json!("  "), "Check again."),
        (
            "other-reasoning",
            json!("call-1"),
            Value::Null,
            "A different explanation.",
        ),
    ] {
        let mut row = event(
            "assistant.message",
            id,
            json!({
                "messageId": id, "apiCallId": api_call, "content": "", "reasoningText": text
            }),
        );
        row["agentId"] = agent;
        rows.push(row);
    }
    for source in write_event_sources(temp.path(), "separate-calls", &rows) {
        let conversation = one(&source);
        assert_eq!(conversation.messages.len(), rows.len());
        for (message, original) in conversation.messages.iter().zip(&rows) {
            assert_eq!(message.extra, *original);
            assert!(!message.content.trim().is_empty());
        }
    }
}

#[test]
fn repeated_native_response_chunks_keep_reasoning_once_without_losing_answers() {
    let temp = tempfile::tempdir().unwrap();
    let rows: Vec<_> = ["First answer.", "Second answer."]
        .into_iter()
        .enumerate()
        .map(|(idx, content)| {
            event(
                "assistant.message",
                &format!("chunk-{idx}"),
                json!({
                    "messageId": format!("message-{idx}"), "apiCallId": "split-response",
                    "chunkIndex": idx, "chunkCount": 2, "content": content,
                    "reasoningText": "Consider both parts."
                }),
            )
        })
        .collect();
    for source in write_event_sources(temp.path(), "chunks", &rows) {
        let conversation = one(&source);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(
            conversation.messages[0].content,
            "[Thinking] Consider both parts.\nFirst answer."
        );
        assert_eq!(conversation.messages[1].content, "Second answer.");
    }
}

#[test]
fn opaque_transient_or_invalid_reasoning_never_becomes_searchable_text() {
    let temp = tempfile::tempdir().unwrap();
    let mut rows = vec![event(
        "user.message",
        "prompt",
        json!({"content": "Explain."}),
    )];
    for (idx, reasoning) in [
        Value::Null,
        json!(" \t"),
        json!({"text": "not readable text"}),
    ]
    .into_iter()
    .enumerate()
    {
        rows.push(event(
            "assistant.message",
            &format!("opaque-{idx}"),
            json!({
                "messageId": format!("opaque-message-{idx}"), "content": "",
                "reasoningText": reasoning, "reasoningOpaque": "opaque-data",
                "encryptedContent": "encrypted-data",
                "reasoningBlocks": {"provider": "anthropic", "blocks": [
                    {"type": "redacted_thinking", "data": "opaque-block", "text": "not-readable"}
                ]}
            }),
        ));
    }
    let mut transient = event(
        "assistant.message",
        "transient",
        json!({
            "messageId": "transient-message", "content": "", "reasoningText": "Transient preview."
        }),
    );
    transient["ephemeral"] = json!(true);
    rows.push(transient);
    rows.push(event(
        "assistant.usage",
        "usage",
        json!({
            "reasoningText": "Usage metadata is not reasoning.", "outputTokens": 900
        }),
    ));
    for source in write_event_sources(temp.path(), "opaque", &rows) {
        let conversation = one(&source);
        assert_eq!(conversation.messages.len(), 1);
        assert_eq!(conversation.messages[0].content, "Explain.");
    }
}

#[test]
fn anonymous_legacy_archive_sessions_keep_distinct_repeatable_identities() {
    let dir = tempfile::tempdir().unwrap();
    let history = dir.path().join(".copilot/history-session-state");
    fs::create_dir_all(&history).unwrap();
    let source = history.join("batch.json");
    let anonymous = || json!({"messages":[{"role":"user","content":"same prompt"}]});
    let mut archive = json!([null, anonymous(), [anonymous()], {
        "session_id": " ", "sessionId": "provider-session",
        "events": [{"role":"user","content":"root wrapper"}]
    }, {"events": native_history()}]);
    fs::write(&source, archive.to_string()).unwrap();

    let connector = CopilotCliConnector::new();
    let ids = |path: &Path| -> Vec<String> {
        connector
            .scan(&context(path))
            .unwrap()
            .into_iter()
            .map(|conv| conv.external_id.unwrap())
            .collect()
    };
    let original = ids(&source);
    assert_eq!(original.len(), 4);
    assert_ne!(original[0], original[1]);
    assert_eq!(&original[2..], ["provider-session", "native-session-id"]);
    assert_eq!(ids(&source), original);

    // Identically named archives from different roots are independent.
    let other = dir
        .path()
        .join("second/.copilot/history-session-state/batch.json");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::copy(&source, &other).unwrap();
    let other_ids = ids(&other);
    assert_ne!(other_ids[0], original[0]);
    assert_ne!(other_ids[1], original[1]);
    assert_eq!(other_ids[2..], original[2..]);

    // Filling a previously unreadable slot leaves existing positions intact.
    archive[0] = anonymous();
    fs::write(&source, archive.to_string()).unwrap();
    assert_eq!(&ids(&source)[1..], original.as_slice());

    // A later explicit provider ID always wins over a generated spelling.
    let mut named = anonymous();
    named["id"] = json!(original[0]);
    archive.as_array_mut().unwrap().push(named);
    fs::write(&source, archive.to_string()).unwrap();
    let updated = ids(&source);
    assert_ne!(updated[1], original[0]);
    assert_eq!(updated[5], original[0]);
    assert_eq!(&updated[2..5], &original[1..]);
    assert_eq!(
        updated
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        6
    );
}

#[test]
fn attachments_preserve_user_turns_and_selected_text_in_both_storage_formats() {
    let dir = tempfile::tempdir().unwrap();
    let image = event(
        "user.message",
        "blob",
        json!({
            "content": "", "attachments": [
                {"type":"blob","mimeType":"image/png","data":"A".repeat(65_536)},
                {"type":"file","path":"brief.txt","taggedFilesEntry":"whole file body"},
                {"type":"extension_context","title":"Live view","payload":{"data":"private payload"}}
            ],
            "transformedContent": "not user-authored"
        }),
    );
    let prompt = event(
        "user.message",
        "mixed",
        json!({
            "content": "Compare these", "attachments": [
                {"type":"file","displayName":"brief.md","path":"/p/brief.md","taggedFilesEntry":"HIDDEN"},
                {"type":"directory","path":"/p/docs"},
                {"type":"selection","filePath":"src/main.rs","text":"fn selected() {}"},
                {"type":"github_reference","url":"https://github.com/o/r/issues/8"},
                {"type":"session_reference","sessionId":"earlier-session"},
                {"type":"extension_context","title":"Preview","payload":{"text":"HIDDEN"}},
                {"type":"unrecognized","text":"FUTURE_DATA"}
            ]
        }),
    );
    let empty = event(
        "user.message",
        "empty",
        json!({"content":"","attachments":[
            null, {"type":"file","displayName":" "}, {"type":"unknown","text":"not a prompt"}
        ]}),
    );
    let mut transient = image.clone();
    transient["ephemeral"] = json!(true);
    transient["id"] = json!("preview");
    let events = [image, prompt.clone(), empty, transient];
    for source in write_event_sources(dir.path(), "attachments", &events) {
        let conversation = one(&source);
        assert_eq!(conversation.messages.len(), 2);
        let first = &conversation.messages[0];
        assert_eq!(
            first.content,
            "[Attachment: image/png]\n[Attachment: brief.txt]\n[Attachment: Live view]"
        );
        assert_eq!(first.extra["id"], "blob");
        assert_eq!(
            first.extra["data"]["attachments"],
            json!([
                {"type":"blob","mimeType":"image/png"},
                {"type":"file","path":"brief.txt"},
                {"type":"extension_context","title":"Live view"}
            ])
        );
        assert!(first.extra["data"].get("transformedContent").is_none());
        assert_eq!(conversation.messages[1].role, "user");
        assert_eq!(conversation.messages[1].extra, prompt);
        assert_eq!(
            conversation.messages[1].content,
            concat!(
                "Compare these\n[Attachment: brief.md]\n[Attachment: /p/docs]\n",
                "[Attachment: src/main.rs]\nfn selected() {}\n",
                "[Attachment: https://github.com/o/r/issues/8]\n",
                "[Attachment: earlier-session]\n[Attachment: Preview]"
            )
        );
    }
}

#[test]
fn a_standalone_attachment_only_chat_is_delivered_and_completed() {
    let dir = tempfile::tempdir().unwrap();
    let photo = event(
        "user.message",
        "m1",
        json!({"content":"","attachments":[
            {"type":"blob","displayName":"diagram.png","mimeType":"image/png"}
        ]}),
    );
    let source = write_events(dir.path(), "photo", &[photo]);
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &context(&source),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push((
                        receipt.source.source_path.clone(),
                        receipt.conversations_emitted,
                    ));
                    Ok(())
                }),
            },
            &mut |conversation| {
                delivered.push(conversation.messages[0].content.clone());
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, ["[Attachment: diagram.png]"]);
    assert_eq!(completed, [(source, 1)]);
}

#[test]
fn durable_answers_and_plan_reviews_keep_actor_order_and_request_identity() {
    // github/copilot-sdk d225d979, generated HumanResponseRecordedData.
    let temp = tempfile::tempdir().unwrap();
    let response = |id: &str, actor: &str, answer: Value| {
        event(
            "human_response.recorded",
            id,
            json!({
                "requestId":format!("request-{id}"), "toolCallId":"ask-1",
                "actor":actor, "response":answer
            }),
        )
    };
    let answer = response(
        "freeform",
        "human_response",
        json!({
            "responseKind":"user_input","question":"Which target?", "choices":["other"],
            "answer":"Use staging", "wasFreeform":true
        }),
    );
    let mut transient = answer.clone();
    transient["ephemeral"] = json!(true);
    transient["id"] = json!("transient");
    let events = [
        transient,
        answer.clone(),
        answer,
        response(
            "form",
            "human_response",
            json!({
                "responseKind":"ask_user","message":"Choose settings", "requestedSchema":{"type":"object"},
                "content":{"replicas":2,"target":"staging"}
            }),
        ),
        response(
            "review",
            "human_response",
            json!({
                "responseKind":"exit_plan_mode", "approved":false, "feedback":"Keep the existing index",
                "actions":["interactive"],"recommendedAction":"interactive", "planContent":"Unaccepted plan", "summary":"Rewrite the index"
            }),
        ),
        response(
            "automated",
            "host_automation",
            json!({
                "responseKind":"exit_plan_mode","approved":true, "actions":["interactive","exit_only"], "recommendedAction":"interactive",
                "selectedAction":"exit_only","summary":"CI plan","planContent":"Full proposed text"
            }),
        ),
        response(
            "dismissed",
            "unknown",
            json!({
                "responseKind":"user_input","question":"Proceed?","answer":"", "wasFreeform":false, "dismissed":true
            }),
        ),
        response(
            "declined",
            "human_response",
            json!({
                "responseKind":"ask_user","action":"decline", "message":"Which region?", "requestedSchema":{}, "content":{}
            }),
        ),
        response(
            "empty-form",
            "human_response",
            json!({
                "responseKind":"ask_user", "message":"Submit optional fields", "content":{}
            }),
        ),
        response(
            "no-selection",
            "human_response",
            json!({
                "responseKind":"exit_plan_mode", "approved":true, "recommendedAction":"autopilot"
            }),
        ),
        response(
            "future",
            "human_response",
            json!({"responseKind":"future","content":"Unknown payload"}),
        ),
        response(
            "future-actor",
            "future_actor",
            json!({"responseKind":"user_input","answer":"Unknown provenance"}),
        ),
    ];
    let source = write_events(temp.path(), "responses", &events);
    let conversation = one(&source);
    let msgs = &conversation.messages;
    assert_eq!(
        msgs.iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect::<Vec<_>>(),
        [
            ("user", "Use staging"),
            ("user", "replicas: 2\ntarget: staging"),
            ("user", "[Plan not approved]\nKeep the existing index"),
            ("system", "[Plan approved: exit_only]"),
            ("system", "[Question dismissed]"),
            ("user", "[Question declined]"),
            ("user", "[Form submitted]"),
            ("user", "[Plan approved]")
        ]
    );
    assert_eq!(msgs[0].extra["data"]["requestId"], "request-freeform");
    assert_eq!(
        msgs[1].extra["data"]["response"]["message"],
        "Choose settings"
    );
    assert_eq!(msgs[3].extra["data"]["actor"], "host_automation");
    for (idx, msg) in msgs.iter().enumerate() {
        assert_eq!(usize::try_from(msg.idx).unwrap(), idx);
        assert!(msg.invocations.is_empty());
        assert_eq!(
            msg.extra["cass"]["referenced_tool_call_ids"],
            json!(["ask-1"])
        );
        assert_eq!(msg.extra["cass"]["tool_call_count"], 0);
    }
}
