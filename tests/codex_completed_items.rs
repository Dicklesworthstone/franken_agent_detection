//! Native producer contracts pinned to openai/codex
//! c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec:
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/protocol/src/items.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/rollout/src/policy.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/core/src/event_mapping.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/core/src/tools/events.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/core/src/hook_runtime.rs
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{Read, Write};

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const THREAD: &str = "01980000-0000-7000-8000-000000000001";
const COMPLETED: i64 = 1_766_000_002_000;

fn session() -> Value {
    json!({"type":"session_meta","payload":{
        "id":THREAD,"cwd":"/project","model_provider":"openai","history_mode":"paginated"
    }})
}

fn turn(id: &str) -> Value {
    json!({"type":"turn_context","payload":{"turn_id":id,"model":"gpt-5.3"}})
}

fn completed(turn: &str, item: Value) -> Value {
    json!({"type":"event_msg","timestamp":"2025-12-18T11:33:22Z","payload":{
        "type":"item_completed","thread_id":THREAD,"turn_id":turn,"item":item,
        "started_at_ms":COMPLETED-1_000,"completed_at_ms":COMPLETED
    }})
}

fn response(payload: Value) -> Value {
    json!({"type":"response_item","timestamp":"2025-12-18T11:33:22Z","payload":payload})
}

fn usage(turn: &str, response: &str, output: i64) -> Value {
    json!({"type":"token_usage_record","payload":{
        "thread_id":THREAD,"turn_id":turn,"session_id":"session","root_turn_id":turn,
        "response_id":response,"model":"gpt-5.3",
        "usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":output,"reasoning_output_tokens":2,"total_tokens":100+output},
        "turn_token_usage":{"input_tokens":9900,"output_tokens":9900},
        "thread_token_usage":{"input_tokens":99999,"output_tokens":99999}
    }})
}

fn notification(output: i64) -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "last_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":output,"reasoning_output_tokens":2},
        "total_token_usage":{"input_tokens":900000,"output_tokens":900000}
    }}})
}

fn scan(records: &[Value], compact: bool) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-native.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    for row in records {
        writeln!(file, "{row}").unwrap();
    }
    if compact {
        std::io::copy(&mut std::io::repeat(b' ').take(32 * 1024 * 1024), &mut file).unwrap();
        file.write_all(b"\n").unwrap();
    }
    drop(file);
    let ctx = ScanContext::with_roots(tmp.path().join("cass"), vec![ScanRoot::local(path)], None);
    let mut conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = conversations.remove(0);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    conversation
}

fn command(id: &str) -> Value {
    json!({"type":"CommandExecution","id":id,"command":["sh","-c","printf hello"],
        "cwd":"/project","parsed_cmd":[],"source":"agent","status":"completed",
        "aggregated_output":"hello from shell","exit_code":0})
}

#[test]
fn native_paginated_history_keeps_messages_reasoning_tools_and_response_usage() {
    let rows = vec![
        session(),
        turn("turn-a"),
        completed(
            "turn-a",
            json!({"type":"UserMessage","id":"user-a","content":[{"type":"text","text":"Inspect the checkout","text_elements":[]}]}),
        ),
        completed(
            "turn-a",
            json!({"type":"Reasoning","id":"reason-a","summary_text":["Checking the repository"],"raw_content":["Need to inspect its files"],"encrypted_content":"OPAQUE_REASONING"}),
        ),
        completed(
            "turn-a",
            json!({"type":"Plan","id":"plan-a","text":"Run the validation suite"}),
        ),
        completed("turn-a", command("call-a")),
        notification(8),
        usage("turn-a", "resp-a", 9),
        completed(
            "turn-a",
            json!({"type":"McpToolCall","id":"call-b","server":"docs","tool":"lookup","arguments":{"topic":"Rust"},"status":"completed","result":{"content":[{"type":"text","text":"Documentation found"},{"type":"image","data":"OPAQUE_IMAGE","mimeType":"image/png"}]}}),
        ),
        usage("turn-a", "resp-b", 10),
        completed(
            "turn-a",
            json!({"type":"AgentMessage","id":"msg-a","phase":"final_answer","content":[{"type":"Text","text":"Validation completed"}]}),
        ),
        usage("turn-a", "resp-c", 11),
        notification(999),
    ];
    for compact in [false, true] {
        let conversation = scan(&rows, compact);
        assert_eq!(conversation.title.as_deref(), Some("Inspect the checkout"));
        let messages = &conversation.messages;
        assert_eq!(messages.len(), 8);
        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            [
                "user",
                "assistant",
                "assistant",
                "assistant",
                "tool",
                "assistant",
                "tool",
                "assistant"
            ]
        );
        assert_eq!(messages[1].author.as_deref(), Some("reasoning"));
        assert!(messages[1].content.contains("Checking the repository"));
        assert!(messages[1].content.contains("Need to inspect its files"));
        assert_eq!(messages[2].content, "Run the validation suite");
        assert_eq!(
            messages[3].invocations[0].call_id.as_deref(),
            Some("call-a")
        );
        assert_eq!(messages[3].created_at, Some(COMPLETED - 1_000));
        assert_eq!(messages[4].created_at, Some(COMPLETED));
        assert_eq!(messages[4].extra["cass"]["call_id"], "call-a");
        assert_eq!(messages[4].extra["cass"]["completed_item"]["exit_code"], 0);
        assert_eq!(messages[5].invocations[0].name, "mcp__docs__lookup");
        assert_eq!(messages[6].content, "Documentation found");
        assert_eq!(messages[7].content, "Validation completed");
        assert_eq!(
            messages[7].extra["cass"]["completed_item"]["phase"],
            "final_answer"
        );
        let extracted: Vec<_> = messages
            .iter()
            .map(|m| extract_tokens_for_agent("codex", &m.extra, &m.content, &m.role))
            .collect();
        let api: Vec<_> = extracted
            .iter()
            .filter(|usage| usage.data_source == TokenDataSource::Api)
            .collect();
        assert_eq!(api.len(), 3);
        assert_eq!(
            api.iter()
                .map(|usage| usage.output_tokens.unwrap())
                .sum::<i64>(),
            30
        );
        assert!(
            api.iter()
                .all(|usage| usage.input_tokens == Some(60) && usage.cache_read_tokens == Some(40))
        );
        assert!(
            api.iter()
                .all(|usage| usage.model_name.as_deref() == Some("gpt-5.3"))
        );
        assert_eq!(
            extracted
                .iter()
                .map(|usage| usage.tool_call_count)
                .sum::<u32>(),
            2
        );
        assert!(messages.iter().all(|m| !m.content.contains("OPAQUE_")));
        for index in [4, 6] {
            assert!(messages[index].invocations.is_empty());
            assert_eq!(extracted[index].data_source, TokenDataSource::Estimated);
        }
    }
}

#[test]
fn raw_and_completed_tool_projections_merge_in_either_order_without_an_extra_model_call() {
    let raw_call = response(
        json!({"type":"function_call","id":"fc-a","call_id":"call-a","name":"functions.exec_command","arguments":"{\"cmd\":\"printf hello\",\"yield_time_ms\":250}"}),
    );
    let raw_result = response(
        json!({"type":"function_call_output","id":"output-a","call_id":"call-a","output":"hello from shell"}),
    );
    let native = completed("turn-a", command("call-a"));
    let actual_usage = |count| {
        let mut record = usage("turn-a", "resp-a", count);
        record["payload"]["model"] = Value::from("gpt-5.4");
        record
    };
    for raw_first in [false, true] {
        for compact in [false, true] {
            let mut rows = vec![session(), turn("turn-a")];
            if raw_first {
                rows.extend([
                    raw_call.clone(),
                    actual_usage(7),
                    raw_result.clone(),
                    native.clone(),
                ]);
            } else {
                rows.extend([
                    native.clone(),
                    actual_usage(7),
                    raw_call.clone(),
                    raw_result.clone(),
                ]);
            }
            // A late projection and duplicate notification do not open a new call.
            rows.extend([notification(99), actual_usage(8)]);
            let conversation = scan(&rows, compact);
            assert_eq!(conversation.messages.len(), 2);
            let call = &conversation.messages[0];
            let result = &conversation.messages[1];
            assert_eq!(call.invocations.len(), 1);
            assert_eq!(call.invocations[0].name, "functions.exec_command");
            assert_eq!(
                call.invocations[0].arguments.as_ref().unwrap()["yield_time_ms"],
                250
            );
            assert_eq!(call.extra["cass"]["item_id"], "fc-a");
            assert_eq!(call.extra["cass"]["completed_item"]["id"], "call-a");
            assert_eq!(call.extra["cass"]["usage_response_id"], "resp-a");
            let counted = extract_tokens_for_agent("codex", &call.extra, &call.content, &call.role);
            assert_eq!(counted.output_tokens, Some(8));
            assert_eq!(counted.tool_call_count, 1);
            assert_eq!(counted.model_name.as_deref(), Some("gpt-5.4"));
            assert_eq!(result.role, "tool");
            assert_eq!(result.content, "hello from shell");
            assert_eq!(result.extra["cass"]["call_id"], "call-a");
            assert!(result.invocations.is_empty());
        }
    }
}

#[test]
fn repeated_prose_distinct_turns_and_idless_items_are_not_global_duplicates() {
    let raw = |id| {
        response(
            json!({"type":"message","id":id,"role":"assistant","content":[{"type":"output_text","text":"Continue"}]}),
        )
    };
    let native = |turn, id| {
        completed(
            turn,
            json!({"type":"AgentMessage","id":id,"content":[{"type":"Text","text":"Continue"}]}),
        )
    };
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            raw("shared"),
            native("turn-a", "shared"),
            raw("independent"),
            raw("independent"),
            turn("turn-b"),
            native("turn-b", "shared"),
            raw("shared"),
            raw(""),
            native("turn-b", ""),
            completed(
                "turn-b",
                json!({"type":"FutureItem","id":"future","text":"SHOULD_NOT_SURFACE"}),
            ),
        ],
        false,
    );
    assert_eq!(conversation.messages.len(), 6);
    assert!(
        conversation
            .messages
            .iter()
            .all(|m| m.content == "Continue")
    );
    assert_eq!(conversation.messages[0].extra["cass"]["turn_id"], "turn-a");
    assert_eq!(conversation.messages[3].extra["cass"]["turn_id"], "turn-b");
}

#[test]
fn injected_function_output_matches_its_item_id_without_inventing_a_call_id() {
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            response(
                json!({"type":"function_call_output","id":"input-item-a","name":"create_thread","namespace":"codex_app","output":[{"type":"input_text","text":"Delegated task text"}]}),
            ),
            completed(
                "turn-a",
                json!({"type":"FunctionCallOutput","id":"input-item-a","name":"create_thread","namespace":"codex_app","output":[{"type":"input_text","text":"Delegated task text"},{"type":"encrypted_content","encrypted_content":"OPAQUE_OUTPUT"}]}),
            ),
        ],
        true,
    );
    assert_eq!(conversation.messages.len(), 1);
    let output = &conversation.messages[0];
    assert_eq!(output.role, "tool");
    assert_eq!(output.author.as_deref(), Some("create_thread"));
    assert_eq!(output.content, "Delegated task text");
    assert!(output.extra["cass"].get("call_id").is_none());
    assert!(output.invocations.is_empty());
    assert_eq!(
        extract_tokens_for_agent("codex", &output.extra, &output.content, &output.role)
            .tool_call_count,
        0
    );
}

#[test]
fn native_usage_only_and_reasoning_only_responses_are_retained_once() {
    let mut foreign = usage("turn-a", "foreign", 99);
    foreign["payload"]["thread_id"] = Value::from("different-thread");
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            usage("turn-a", "usage-only", 3),
            usage("turn-a", "usage-only", 4),
            completed(
                "turn-a",
                json!({"type":"Reasoning","id":"reason-only","summary_text":["An explicit visible summary"],"raw_content":[]}),
            ),
            usage("turn-a", "reason-response", 5),
            usage("turn-a", "another-response", 6),
            foreign,
        ],
        false,
    );
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.messages[0].content, "");
    assert_eq!(
        conversation.messages[1].author.as_deref(),
        Some("reasoning")
    );
    assert_eq!(conversation.messages[2].content, "");
    let counts: Vec<_> = conversation
        .messages
        .iter()
        .map(|m| extract_tokens_for_agent("codex", &m.extra, &m.content, &m.role).output_tokens)
        .collect();
    assert_eq!(counts, [Some(4), Some(5), Some(6)]);
}

#[test]
fn late_native_usage_does_not_consume_the_active_turn_or_borrow_its_model() {
    let answer = |id, text| {
        response(
            json!({"type":"message","id":id,"role":"assistant","content":[{"type":"output_text","text":text}]}),
        )
    };
    let mut late = usage("turn-a", "resp-a", 7);
    late["payload"].as_object_mut().unwrap().remove("model");
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            answer("message-a", "Answer A"),
            turn("turn-b"),
            answer("message-b", "Answer B"),
            late,
            notification(8),
        ],
        false,
    );
    assert_eq!(conversation.messages.len(), 3);
    let messages = &conversation.messages;
    let usage_a = extract_tokens_for_agent(
        "codex",
        &messages[2].extra,
        &messages[2].content,
        &messages[2].role,
    );
    let usage_b = extract_tokens_for_agent(
        "codex",
        &messages[1].extra,
        &messages[1].content,
        &messages[1].role,
    );
    assert_eq!(usage_a.output_tokens, Some(7));
    assert_eq!(usage_a.model_name, None);
    assert_eq!(usage_b.output_tokens, Some(8));
    assert_eq!(usage_b.model_name.as_deref(), Some("gpt-5.3"));
    assert_eq!(messages[2].extra["cass"]["turn_id"], "turn-a");
    assert!(messages[0].extra["cass"].get("token_usage").is_none());
}

#[test]
fn response_item_ids_cannot_alias_tool_call_ids_or_smuggle_compact_metadata() {
    let mut native = command("shared-id");
    native["status"] = json!({"content":"MALFORMED_STATUS_BLOB"});
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            response(
                json!({"type":"message","id":"shared-id","role":"assistant","content":"Independent prose"}),
            ),
            response(
                json!({"type":"function_call_output","id":"shared-id","call_id":"other-call","output":"Independent result"}),
            ),
            completed("turn-a", native),
        ],
        true,
    );
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(conversation.messages[0].content, "Independent prose");
    assert_eq!(conversation.messages[1].content, "Independent result");
    assert_eq!(
        conversation.messages[2].invocations[0].call_id.as_deref(),
        Some("shared-id")
    );
    assert_eq!(conversation.messages[3].content, "hello from shell");
    for message in &conversation.messages[2..] {
        assert!(
            message.extra["cass"]["completed_item"]
                .get("status")
                .is_none()
        );
        assert!(!message.extra.to_string().contains("MALFORMED_STATUS_BLOB"));
    }
}

#[test]
fn native_dynamic_results_file_changes_and_manual_shell_keep_their_roles() {
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            completed(
                "turn-a",
                json!({"type":"DynamicToolCall","id":"dynamic-a","namespace":"functions","tool":"lookup","arguments":{"query":"hello"},"status":"failed","content_items":[{"type":"inputText","text":"Partial readable result"},{"type":"inputImage","imageUrl":"OPAQUE_DATA"}],"error":"lookup failed","success":false}),
            ),
            completed(
                "turn-a",
                json!({"type":"FileChange","id":"patch-a","changes":{"src/main.rs":{"type":"update","unified_diff":"- old\n+ new","move_path":null}},"status":"completed","stdout":"Patch applied","stderr":""}),
            ),
            completed(
                "turn-a",
                json!({"type":"WebSearch","id":"web-a","query":"Rust releases","action":{"type":"search","query":"Rust releases"}}),
            ),
            completed(
                "turn-a",
                json!({"type":"CommandExecution","id":"manual-a","source":"user_shell","command":["pwd"],"cwd":"/project","parsed_cmd":[],"status":"completed","aggregated_output":"/project","exit_code":0}),
            ),
        ],
        false,
    );
    let messages = conversation.messages;
    assert_eq!(messages.len(), 7);
    assert_eq!(messages[0].invocations[0].name, "functions.lookup");
    assert_eq!(
        messages[1].content,
        "Partial readable result\nlookup failed"
    );
    assert_eq!(
        messages[1].extra["cass"]["completed_item"]["success"],
        false
    );
    assert!(messages[2].content.contains("src/main.rs\n- old\n+ new"));
    assert_eq!(messages[3].content, "Patch applied");
    assert_eq!(messages[4].invocations[0].name, "web_search");
    assert_eq!(messages[5].role, "user");
    assert_eq!(messages[5].author.as_deref(), Some("shell"));
    assert!(messages[5].invocations.is_empty());
    assert_eq!(messages[6].role, "tool");
    assert!(messages.iter().all(|m| !m.content.contains("OPAQUE_")));
}

#[test]
fn collaboration_results_retain_each_childs_answer_status_and_error() {
    let item = json!({"type":"CollabAgentToolCall","id":"wait-call","tool":"wait","status":"completed",
        "sender_thread_id":THREAD,"receiver_thread_ids":["child-a","child-b","child-c"],
        "agents_states":{"child-a":{"completed":"The failing import was repaired."},
        "child-b":{"errored":"Could not open the session file."},"child-c":"running",
        "child-d":{"completed":null},"unknown":{"future":"not visible"}}});
    for compact in [false, true] {
        let c = scan(
            &[session(), turn("turn-a"), completed("turn-a", item.clone())],
            compact,
        );
        assert_eq!(c.messages.len(), 2);
        let (call, result) = (&c.messages[0], &c.messages[1]);
        assert_eq!(call.invocations[0].call_id.as_deref(), Some("wait-call"));
        assert_eq!(result.role, "tool");
        assert!(result.invocations.is_empty());
        assert_eq!(result.extra["cass"]["call_id"], "wait-call");
        let detail = &result.extra["cass"]["completed_item"];
        assert_eq!(detail["sender_thread_id"], THREAD);
        assert_eq!(detail["agents_states"]["child-a"], "completed");
        assert_eq!(detail["agents_states"]["child-b"], "errored");
        assert!(detail["agents_states"].get("unknown").is_none());
        for text in [
            "[child-a] completed\nThe failing import was repaired.",
            "[child-b] errored\nCould not open the session file.",
            "[child-c] running",
            "[child-d] completed",
        ] {
            assert!(result.content.contains(text), "{}", result.content);
        }
        assert!(!result.content.contains("not visible"));
    }
    let c = scan(
        &[
            session(),
            turn("turn-a"),
            completed("turn-a", item),
            response(json!({
                "type":"function_call_output","call_id":"wait-call","output":"The failing import was repaired."
            })),
        ],
        false,
    );
    assert_eq!(c.messages.iter().filter(|m| m.role == "tool").count(), 1);
    assert!(
        c.messages
            .iter()
            .any(|m| m.content.contains("Could not open the session file."))
    );
}
