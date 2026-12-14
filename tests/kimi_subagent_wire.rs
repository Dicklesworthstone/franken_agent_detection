//! Python Kimi relays child wire envelopes and persists independent child logs.
//! Fixtures follow MoonshotAI/kimi-cli@9ab1286b8fe4e6bcd116949a27ce5e0ac3389c82,
//! `wire/types.py`, `subagents/runner.py`, and `subagents/store.py`.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, KimiConnector, NormalizedConversation, Origin, ScanContext,
    ScanRoot, SourceGroup, SourceGroupHooks, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn event(kind: &str, payload: Value) -> Value {
    json!({"type": kind, "payload": payload})
}

fn text(value: &str) -> Value {
    event("ContentPart", json!({"type": "text", "text": value}))
}

fn usage(input: i64, output: i64) -> Value {
    event(
        "StatusUpdate",
        json!({"token_usage": {
            "input_other": input, "output": output,
            "input_cache_read": 2, "input_cache_creation": 1
        }}),
    )
}

fn relay(agent: &str, parent: &str, message: Value) -> Value {
    event(
        "SubagentEvent",
        json!({
            "agent_id": agent, "parent_tool_call_id": parent,
            "subagent_type": "coder", "event": message
        }),
    )
}

fn write_wire(path: &Path, events: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut lines = vec![json!({"type": "metadata", "protocol_version": "1.10"}).to_string()];
    for (index, message) in events.iter().enumerate() {
        lines.push(
            json!({
                "timestamp": 1_700_000_000usize + index,
                "message": message
            })
            .to_string(),
        );
    }
    fs::write(path, lines.join("\n")).unwrap();
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.into())], None)
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    KimiConnector::new().scan(&context(path)).unwrap()
}

fn api_totals(rows: &[NormalizedConversation]) -> (i64, i64, u32) {
    let mut input = 0;
    let mut output = 0;
    let mut calls = 0;
    for message in rows.iter().flat_map(|row| &row.messages) {
        let usage =
            extract_tokens_for_agent("kimi", &message.extra, &message.content, &message.role);
        if usage.data_source == TokenDataSource::Api {
            input += usage.input_tokens.unwrap_or(0);
            output += usage.output_tokens.unwrap_or(0);
        }
        calls += usage.tool_call_count;
    }
    (input, output, calls)
}

#[test]
fn parent_only_scan_preserves_delegated_content_lineage_and_scoped_usage() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("sessions/work/session/wire.jsonl");
    write_wire(
        &file,
        &[
            event("TurnBegin", json!({"user_input": "Review the package"})),
            event("StepBegin", json!({"n": 1})),
            text("I will delegate the review."),
            relay(
                "a-review",
                "parent-call",
                event(
                    "TurnBegin",
                    json!({
                        "user_input": [
                            {"type": "text", "text": "Inspect the dependency"},
                            {"type": "image_url", "image_url": {"url": "data:image/png;base64,PRIVATE_MEDIA"}}
                        ]
                    }),
                ),
            ),
            relay(
                "a-review",
                "parent-call",
                event("StepBegin", json!({"n": 1})),
            ),
            relay(
                "a-review",
                "parent-call",
                event(
                    "ContentPart",
                    json!({
                        "type": "think", "think": "Read the version.", "encrypted": "PRIVATE_SIGNATURE"
                    }),
                ),
            ),
            relay(
                "a-review",
                "parent-call",
                event(
                    "ToolCall",
                    json!({
                        "type": "function", "id": "read-call",
                        "function": {"name": "ReadFile", "arguments": "{\"path\":\"Cargo.toml\"}"}
                    }),
                ),
            ),
            relay(
                "a-review",
                "parent-call",
                event(
                    "ToolResult",
                    json!({
                        "tool_call_id": "read-call", "return_value": {
                            "is_error": false,
                            "output": [{"type": "text", "text": "version = '1.0'"}],
                            "message": "One line read", "display": [{"type": "brief", "text": "DISPLAY_COPY"}]
                        }
                    }),
                ),
            ),
            relay(
                "a-review",
                "parent-call",
                text("The dependency is current."),
            ),
            usage(10, 3),
            relay("a-review", "parent-call", usage(20, 4)),
            relay("a-review", "parent-call", event("TurnEnd", json!({}))),
            event("TurnEnd", json!({})),
        ],
    );
    let rows = scan(&file);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.external_id.as_deref(), Some("session"));
    assert_eq!(row.title.as_deref(), Some("Review the package"));
    let content: Vec<_> = row
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        content,
        [
            "Review the package",
            "I will delegate the review.",
            "Inspect the dependency",
            "Read the version.",
            "[Tool: ReadFile - Cargo.toml]",
            "version = '1.0'\nOne line read",
            "The dependency is current."
        ]
    );
    let call = &row.messages[4];
    assert_eq!(call.author.as_deref(), Some("subagent:a-review"));
    assert_eq!(call.invocations[0].call_id.as_deref(), Some("read-call"));
    assert_eq!(
        call.invocations[0].arguments,
        Some(json!({"path": "Cargo.toml"}))
    );
    assert_eq!(
        call.extra["cass"]["subagent"]["parent_tool_call_id"],
        "parent-call"
    );
    assert_eq!(row.messages[3].author.as_deref(), Some("reasoning"));
    assert_eq!(
        row.messages[5].extra["message"]["payload"]["tool_call_id"],
        "read-call"
    );
    assert_eq!(row.messages[5].created_at, Some(1_700_000_007_000));
    assert_eq!(
        row.messages[6].extra["cass"]["subagent"]["token_usage"]["input_other"],
        20
    );
    assert!(row.messages[6].extra["cass"].get("token_usage").is_none());
    assert_eq!(api_totals(&rows), (10, 3, 0));
    for (index, message) in row.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        if index >= 2 {
            assert_eq!(
                message.extra["cass"]["subagent"]["lineage"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            let usage =
                extract_tokens_for_agent("kimi", &message.extra, &message.content, &message.role);
            assert_eq!(usage.data_source, TokenDataSource::Suppressed);
            assert_eq!(usage.tool_call_count, 0);
            assert!(!usage.has_token_data());
        }
    }
    let encoded = serde_json::to_string(row).unwrap();
    for excluded in [
        "PRIVATE_MEDIA",
        "PRIVATE_SIGNATURE",
        "DISPLAY_COPY",
        "SubagentEvent",
    ] {
        assert!(!encoded.contains(excluded), "retained {excluded}");
    }
    let discovered = KimiConnector::new()
        .discover_source_files(&context(&file))
        .unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].source_path, file);
}

#[test]
fn parent_and_native_child_copy_count_usage_and_calls_once() {
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("sessions/work/session");
    let parent = session.join("wire.jsonl");
    let child = session.join("subagents/a-review/wire.jsonl");
    let child_events = vec![
        event("TurnBegin", json!({"user_input": "Inspect the dependency"})),
        event("StepBegin", json!({"n": 1})),
        event(
            "ToolCall",
            json!({"type": "function", "id": "read-call",
            "function": {"name": "ReadFile", "arguments": "{}"}}),
        ),
        text("Child answer"),
        usage(20, 4),
        event("TurnEnd", json!({})),
    ];
    let mut parent_events = vec![
        event("TurnBegin", json!({"user_input": "Review the package"})),
        event("StepBegin", json!({"n": 1})),
        event(
            "ToolCall",
            json!({"type": "function", "id": "parent-call",
            "function": {"name": "Agent", "arguments": "{}"}}),
        ),
    ];
    parent_events.extend(
        child_events
            .iter()
            .cloned()
            .map(|event| relay("a-review", "parent-call", event)),
    );
    parent_events.extend([
        text("Parent answer"),
        usage(10, 3),
        event("TurnEnd", json!({})),
    ]);
    write_wire(&parent, &parent_events);
    write_wire(&child, &child_events);
    fs::write(session.join("state.json"), r#"{"cwd":"/projects/review"}"#).unwrap();

    let broad = scan(&session);
    assert_eq!(broad.len(), 2);
    assert_eq!(api_totals(&broad), (30, 7, 2));
    let native = broad.iter().find(|row| row.source_path == child).unwrap();
    assert_eq!(native.external_id.as_deref(), Some("session:a-review"));
    assert_eq!(native.metadata["sessionId"], "session");
    assert_eq!(native.metadata["agentId"], "a-review");
    assert_eq!(
        native.workspace.as_deref(),
        Some(Path::new("/projects/review"))
    );
    assert_eq!(
        serde_json::to_value(native).unwrap(),
        serde_json::to_value(&scan(&child)[0]).unwrap()
    );
    assert_eq!(api_totals(&scan(&parent)), (10, 3, 1));
    assert_eq!(api_totals(&scan(&child)), (20, 4, 1));
    assert!(broad.iter().all(|row| {
        row.messages
            .iter()
            .any(|message| message.content == "Child answer")
    }));
}

#[test]
fn interleaved_agents_legacy_parent_ids_and_nested_lineage_keep_usage_separate() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("session/wire.jsonl");
    write_wire(
        &file,
        &[
            event("TurnBegin", json!({"user_input": "Parent prompt"})),
            event("StepBegin", json!({"n": 1})),
            text("Parent text"),
            relay("a", "call-a", event("StepBegin", json!({"n": 1}))),
            relay("b", "call-b", event("StepBegin", json!({"n": 1}))),
            relay("a", "call-a", text("Agent A text")),
            relay("b", "call-b", text("Agent B text")),
            relay(
                "a",
                "call-a",
                relay("nested", "inner-call", text("Nested text")),
            ),
            relay("a", "call-a", relay("nested", "inner-call", usage(40, 4))),
            event_with_legacy_parent(text("Legacy child text")),
            event_with_legacy_parent(usage(50, 5)),
            relay("a", "call-a", usage(20, 2)),
            relay("b", "call-b", usage(30, 3)),
            relay("a", "call-a", event("StepBegin", json!({"n": 2}))),
            relay("a", "call-a", usage(900, 900)), // no output in this child step
            usage(10, 1),
            event("TurnEnd", json!({})),
        ],
    );
    let rows = scan(&file);
    assert_eq!(api_totals(&rows), (10, 1, 0));
    let messages = &rows[0].messages;
    for (text, input) in [
        ("Agent A text", 20),
        ("Agent B text", 30),
        ("Nested text", 40),
        ("Legacy child text", 50),
    ] {
        let message = messages
            .iter()
            .find(|message| message.content == text)
            .unwrap();
        assert_eq!(
            message.extra["cass"]["subagent"]["token_usage"]["input_other"],
            input
        );
    }
    let nested = messages
        .iter()
        .find(|message| message.content == "Nested text")
        .unwrap();
    assert_eq!(
        nested.extra["cass"]["subagent"]["lineage"],
        json!([
            {"agent_id":"a", "parent_tool_call_id":"call-a", "subagent_type":"coder"},
            {"agent_id":"nested", "parent_tool_call_id":"inner-call", "subagent_type":"coder"}
        ])
    );
    let legacy = messages
        .iter()
        .find(|message| message.content == "Legacy child text")
        .unwrap();
    assert_eq!(
        legacy.extra["cass"]["subagent"]["parent_tool_call_id"],
        "legacy-call"
    );
    assert!(legacy.extra["cass"]["subagent"].get("agent_id").is_none());
    assert!(messages.iter().all(|message| {
        message
            .extra
            .pointer("/cass/subagent/token_usage/input_other")
            != Some(&json!(900))
    }));
}

fn event_with_legacy_parent(message: Value) -> Value {
    event(
        "SubagentEvent",
        json!({"task_tool_call_id": "legacy-call", "event": message}),
    )
}

#[test]
fn malformed_and_overdeep_relays_are_tolerated_without_losing_later_parent_content() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("session/wire.jsonl");
    let mut allowed = text("At the nesting limit");
    for _ in 0..16 {
        allowed = relay("a", "call", allowed);
    }
    let excessive = relay("a", "call", allowed.clone());
    write_wire(
        &file,
        &[
            relay(
                "early",
                "first-call",
                event("TurnBegin", json!({"user_input": "Delegated title"})),
            ),
            event("TurnBegin", json!({"user_input": "Actual parent title"})),
            event("SubagentEvent", json!(null)),
            event("SubagentEvent", json!({"agent_id":"a"})),
            event(
                "SubagentEvent",
                json!({"agent_id":42, "event":text("Invalid identity")}),
            ),
            relay("a", "call", json!({"type":"ContentPart", "payload":42})),
            relay(&"x".repeat(1025), "call", text("Oversized identity")),
            excessive,
            allowed,
            event("SubagentEvent", json!({"event":text("Anonymous child")})),
            event("SubagentEvent", json!({"event":usage(999, 999)})),
            event(
                "SubagentEvent",
                json!({
                    "parent_tool_call_id": null, "task_tool_call_id": "do-not-use-legacy",
                    "event": text("Explicitly anonymous child")
                }),
            ),
            text("Parent survives"),
            usage(8, 2),
            event("TurnEnd", json!({})),
        ],
    );
    let rows = scan(&file);
    assert_eq!(rows[0].title.as_deref(), Some("Actual parent title"));
    let contents: Vec<_> = rows[0]
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        contents,
        [
            "Delegated title",
            "Actual parent title",
            "At the nesting limit",
            "Anonymous child",
            "Explicitly anonymous child",
            "Parent survives"
        ]
    );
    assert_eq!(api_totals(&rows), (8, 2, 0));
    let anonymous = rows[0]
        .messages
        .iter()
        .find(|message| message.content == "Anonymous child")
        .unwrap();
    assert!(
        anonymous.extra["cass"]["subagent"]
            .get("token_usage")
            .is_none()
    );
    let explicit = rows[0]
        .messages
        .iter()
        .find(|message| message.content == "Explicitly anonymous child")
        .unwrap();
    assert!(
        explicit.extra["cass"]["subagent"]
            .get("parent_tool_call_id")
            .is_none()
    );
}

#[test]
fn many_unfinished_child_streams_keep_content_without_unbounded_active_usage_state() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("session/wire.jsonl");
    let mut events = vec![text("Parent output"), usage(5, 1)];
    for index in 0..1025 {
        let agent = format!("a-{index}");
        events.push(relay(&agent, "call", text(&format!("Child {index}"))));
        events.push(relay(&agent, "call", usage(10, 1)));
    }
    write_wire(&file, &events);
    let rows = scan(&file);
    assert_eq!(rows[0].messages.len(), 1026);
    assert_eq!(rows[0].messages[1].content, "Child 0");
    assert_eq!(rows[0].messages[1025].content, "Child 1024");
    assert_eq!(api_totals(&rows), (5, 1, 0));
    assert!(
        rows[0].messages[1..].iter().all(|message| {
            message.extra["cass"]["subagent"]["token_usage"]["input_other"] == 10
        })
    );
}

#[test]
fn native_child_ids_state_events_and_discovery_stay_scoped_to_the_owning_session() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    for session in ["first", "second"] {
        let root = store.join(session);
        write_wire(&root.join("wire.jsonl"), &[text("Parent")]);
        write_wire(&root.join("subagents/shared/wire.jsonl"), &[text("Child")]);
        fs::write(
            root.join("state.json"),
            json!({"cwd": format!("/projects/{session}")}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join("subagents/shared/state.json"),
            r#"{"cwd":"/unrelated"}"#,
        )
        .unwrap();
    }
    let rows = scan(&store);
    assert_eq!(rows.len(), 4);
    for session in ["first", "second"] {
        let wire = store.join(session).join("subagents/shared/wire.jsonl");
        let row = rows.iter().find(|row| row.source_path == wire).unwrap();
        assert_eq!(
            row.external_id.as_deref(),
            Some(format!("{session}:shared").as_str())
        );
        assert_eq!(
            row.workspace,
            Some(PathBuf::from(format!("/projects/{session}")))
        );
        assert_eq!(
            serde_json::to_value(row).unwrap(),
            serde_json::to_value(&scan(&wire)[0]).unwrap()
        );
        assert!(scan(&wire.with_file_name("state.json")).is_empty());
    }

    let state = store.join("first/state.json");
    let mut ctx = context(&state);
    ctx.since_ts = Some(i64::MAX);
    let connector = KimiConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row.source_path.starts_with(store.join("first")))
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 3);
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::MetadataSidecar)
            .count(),
        1
    );
    fs::remove_file(state).unwrap();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.workspace.is_none()));
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
}

fn resume_child(
    path: &Path,
    saved: &[SourceGroup],
) -> (Vec<NormalizedConversation>, Vec<SourceGroup>) {
    let mut rows = Vec::new();
    let mut receipts = Vec::new();
    KimiConnector::new()
        .scan_with_source_groups(
            &context(path),
            &mut SourceGroupHooks {
                should_scan_group: Some(&mut |group| !saved.contains(group)),
                on_group_complete: Some(&mut |group, count| {
                    assert_eq!(count, 1);
                    receipts.push(group.clone());
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    (rows, receipts)
}

#[test]
fn python_child_checkpoints_include_parent_state_presence_changes_and_delivery_fences() {
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("session");
    let wire = session.join("subagents/a/wire.jsonl");
    let state = session.join("state.json");
    write_wire(&wire, &[text("Child output")]);
    assert_eq!(scan(&session).len(), 1);
    let (rows, saved) = resume_child(&wire, &[]);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].workspace.is_none());
    assert_eq!(saved[0].files.len(), 1);
    let (rows, receipts) = resume_child(&wire, &saved);
    assert!(rows.is_empty() && receipts.is_empty());

    fs::write(&state, r#"{"cwd":"/first"}"#).unwrap();
    let (rows, saved) = resume_child(&wire, &saved);
    assert_eq!(rows[0].workspace.as_deref(), Some(Path::new("/first")));
    assert_eq!(saved[0].files.len(), 2);
    assert_eq!(saved[0].files[1].source_path, state);
    fs::write(&state, r#"{"cwd":"/second"}"#).unwrap();
    let (rows, saved) = resume_child(&wire, &saved);
    assert_eq!(rows[0].workspace.as_deref(), Some(Path::new("/second")));
    fs::remove_file(&state).unwrap();
    let (rows, saved) = resume_child(&wire, &saved);
    assert!(rows[0].workspace.is_none());
    assert_eq!(saved[0].files.len(), 1);

    let result = KimiConnector::new().scan_with_source_groups(
        &context(&wire),
        &mut SourceGroupHooks {
            should_scan_group: None,
            on_group_complete: Some(&mut |_, _| panic!("unstable metadata completed")),
        },
        &mut |_| {
            fs::write(&state, r#"{"cwd":"/appeared"}"#)?;
            Ok(())
        },
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("metadata appeared during scanning"));
}

#[test]
fn copied_subagent_scopes_keep_remote_identity_without_reading_transport_metadata() {
    let temp = tempfile::tempdir().unwrap();
    for (index, scope) in ["subagents", "subagents/a"].into_iter().enumerate() {
        let container = temp.path().join(index.to_string()).join("opaque");
        let wire = if scope == "subagents" {
            container.join("subagents/a/wire.jsonl")
        } else {
            container.join("a/wire.jsonl")
        };
        write_wire(&wire, &[text("Remote child")]);
        fs::write(container.join("state.json"), r#"{"cwd":"/transport"}"#).unwrap();
        let root = ScanRoot::remote(container, Origin::remote("remote-host"), None)
            .with_mirrored_source_path(format!("~/.kimi/sessions/work/session/{scope}"));
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let rows = KimiConnector::new().scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].external_id.as_deref(), Some("session:a"));
        assert_eq!(rows[0].metadata["sessionId"], "session");
        assert!(rows[0].workspace.is_none());
        let sources = KimiConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].role, DiscoveredSourceRole::PrimarySessionLog);
    }
}

#[test]
fn excluded_parent_state_is_not_used_by_a_native_child() {
    const CHILD_ENV: &str = "FAD_KIMI_CHILD_STATE_EXCLUSION_TEST";
    if let Some(path) = std::env::var_os(CHILD_ENV) {
        let path = PathBuf::from(path);
        let rows = scan(&path);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].workspace.is_none());
        assert_eq!(
            KimiConnector::new()
                .discover_source_files(&context(&path))
                .unwrap()
                .len(),
            1
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("session");
    let wire = session.join("subagents/a/wire.jsonl");
    let state = session.join("state.json");
    write_wire(&wire, &[text("Child output")]);
    fs::write(&state, r#"{"cwd":"/excluded"}"#).unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("excluded_parent_state_is_not_used_by_a_native_child")
        .arg("--nocapture")
        .env(CHILD_ENV, &wire)
        .env("CASS_EXCLUDE_PATHS", &state)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
