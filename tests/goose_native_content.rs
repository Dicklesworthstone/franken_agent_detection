//! Native fixture contracts are pinned to Goose 60ff58bfce225d74828bf45834d1f8a4e221e67c:
//! <https://github.com/aaif-goose/goose/blob/60ff58bfce225d74828bf45834d1f8a4e221e67c/crates/oi-kit-provider-types/src/conversation/message.rs>
//! <https://github.com/aaif-goose/goose/blob/60ff58bfce225d74828bf45834d1f8a4e221e67c/crates/oi-kit-provider-types/src/conversation/tool_result_serde.rs>
//! <https://github.com/aaif-goose/goose/blob/60ff58bfce225d74828bf45834d1f8a4e221e67c/crates/goose/src/session/session_manager.rs>
//! The producer orders same-second SQLite messages by its integer id, and
//! accepts both CallToolResult objects and legacy content arrays in success values.
#![cfg(feature = "goose")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::token_extraction::extract_tokens_for_agent;
use franken_agent_detection::{
    Connector, GooseConnector, NormalizedConversation, NormalizedMessage, ScanContext, ScanRoot,
    TokenDataSource,
};
use frankensqlite::params;
use serde_json::{Value, json};

const CREATED: i64 = 1_700_000_000;

fn scan(path: &Path) -> NormalizedConversation {
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    );
    let mut conversations = GooseConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1, "{}", path.display());
    let conversation = conversations.pop().unwrap();
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    conversation
}

fn jsonl(path: &Path, messages: &[Value]) {
    fs::write(
        path,
        messages
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
}

fn sqlite(path: &Path, messages: &[Value]) {
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, description TEXT, working_dir TEXT,
                created_at INTEGER, updated_at INTEGER, provider_name TEXT,
                model_config_json TEXT, session_type TEXT
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
                role TEXT, content_json TEXT, created_timestamp INTEGER,
                tokens INTEGER, metadata_json TEXT
            );
            INSERT INTO sessions VALUES (
                'native', 'Native Goose', '/work', 1700000000, 1700000001,
                'session-provider', '{\"model_name\":\"session-model\"}', 'user'
            );",
        )
        .unwrap();
    for message in messages {
        writer
            .execute_compat(
                "INSERT INTO messages
                 (message_id, session_id, role, content_json, created_timestamp, metadata_json)
                 VALUES (?1, 'native', ?2, ?3, ?4, ?5)",
                params![
                    message["id"].as_str().unwrap(),
                    message["role"].as_str().unwrap(),
                    message["content"].to_string(),
                    message.get("created").and_then(Value::as_i64),
                    message.get("metadata").map(Value::to_string),
                ],
            )
            .unwrap();
    }
}

fn both_stores(messages: &[Value], check: impl Fn(&NormalizedConversation)) {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("native.jsonl");
    jsonl(&file, messages);
    check(&scan(&file));

    let database = directory.path().join("sessions.db");
    sqlite(&database, messages);
    check(&scan(&database));
}

fn message(id: &str, role: &str, content: Value) -> Value {
    json!({"id": id, "role": role, "created": CREATED, "content": content})
}

fn assert_no_api_usage(message: &NormalizedMessage) {
    let usage = extract_tokens_for_agent("goose", &message.extra, &message.content, &message.role);
    assert_ne!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.tool_call_count, 0);
    assert!(message.invocations.is_empty());
}

#[test]
fn native_tool_cycles_keep_readable_outputs_reasoning_and_call_identity() {
    let rows = [
        message(
            "z-prompt",
            "user",
            json!([{"type": "text", "text": "Inspect the project"}]),
        ),
        message(
            "y-call",
            "assistant",
            json!([
                {"type": "thinking", "thinking": "Check the configuration first", "signature": "OPAQUE_SIGNATURE"},
                {"type": "text", "text": "Reading the files"},
                {"type": "toolRequest", "id": "call-read", "toolCall": {
                    "status": "success", "value": {"name": "developer__read", "arguments": {"path": "config.toml"}}
                }},
                {"type": "toolRequest", "id": "call-old", "toolCall": {
                    "status": "success", "value": {"name": "developer__shell", "arguments": {"command": "ls"}}
                }},
                {"type": "redactedThinking", "data": "OPAQUE_REDACTED", "text": "OPAQUE_REDACTED_TEXT"},
            ]),
        ),
        message(
            "x-results",
            "user",
            json!([
                {"type": "toolResponse", "id": "call-read", "toolResult": {
                    "status": "success", "value": {"content": [
                        {"type": "text", "text": "configuration contents"},
                        {"type": "resource", "resource": {"uri": "file:///work/README.md", "text": "embedded resource text"}},
                        {"type": "image", "mimeType": "image/png", "data": "OPAQUE_IMAGE", "text": "OPAQUE_IMAGE_TEXT"},
                        {"type": "resource", "resource": {"uri": "file:///work/binary", "blob": "OPAQUE_BLOB"}},
                    ], "isError": false}
                }},
                {"type": "toolResponse", "id": "call-old", "toolResult": {
                    "status": "success", "value": [{"type": "text", "text": "legacy native result"}]
                }},
            ]),
        ),
        message(
            "w-errors",
            "user",
            json!([
                {"type": "toolResponse", "id": "call-missing", "toolResult": {
                    "status": "error", "error": "-32603: older formatted error",
                    "error_data": {"code": -32603, "message": "permission denied", "data": {"opaque": "OPAQUE_ERROR_DATA"}}
                }},
                {"type": "toolResponse", "id": "call-failed", "toolResult": {
                    "status": "success", "value": {"content": [{"type": "text", "text": "command failed"}], "isError": true}
                }},
                {"type": "toolResponse", "id": "call-legacy-error", "toolResult": {
                    "status": "error", "error": "older error text"
                }},
            ]),
        ),
        message(
            "v-mixed",
            "user",
            json!([
                {"type": "text", "text": "before the result"},
                {"type": "toolResponse", "id": "call-mixed", "toolResult": {
                    "status": "success", "value": [{"type": "text", "text": "mixed result"}]
                }},
                {"type": "text", "text": "after the result"},
            ]),
        ),
        message(
            "a-final",
            "assistant",
            json!([{"type": "text", "text": "Inspection complete"}]),
        ),
    ];

    both_stores(&rows, |conversation| {
        let messages = &conversation.messages;
        assert_eq!(messages.len(), rows.len());
        assert_eq!(
            messages
                .iter()
                .map(|m| m.extra["message_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "z-prompt",
                "y-call",
                "x-results",
                "w-errors",
                "v-mixed",
                "a-final"
            ]
        );
        assert!(
            messages
                .iter()
                .all(|m| m.created_at == Some(CREATED * 1000))
        );
        assert_eq!(
            messages[1].content,
            "[Thinking] Check the configuration first\n\nReading the files"
        );
        assert_eq!(messages[1].invocations.len(), 2);
        assert_eq!(
            messages[1].invocations[0].call_id.as_deref(),
            Some("call-read")
        );
        assert_eq!(
            messages[1].invocations[0].arguments,
            Some(json!({"path": "config.toml"}))
        );
        assert_eq!(messages[1].extra["cass"]["tool_call_count"], 2);

        assert_eq!(messages[2].role, "tool");
        assert_eq!(messages[2].author, None);
        assert_eq!(messages[2].extra["cass"]["original_role"], "user");
        assert_eq!(
            messages[2].content,
            "[Tool Result]\nconfiguration contents\nembedded resource text\n\n[Tool Result]\nlegacy native result"
        );
        assert_eq!(
            messages[2].extra["cass"]["tool_results"],
            json!([
                {"tool_call_id": "call-read", "is_error": false},
                {"tool_call_id": "call-old", "is_error": false},
            ])
        );
        assert_eq!(
            messages[3].content,
            "[Tool Error]\npermission denied\n\n[Tool Error]\ncommand failed\n\n[Tool Error]\nolder error text"
        );
        assert_eq!(
            messages[3].extra["cass"]["tool_results"],
            json!([
                {"tool_call_id": "call-missing", "is_error": true},
                {"tool_call_id": "call-failed", "is_error": true},
                {"tool_call_id": "call-legacy-error", "is_error": true},
            ])
        );
        assert_eq!(messages[4].role, "user");
        assert_eq!(
            messages[4].content,
            "before the result\n\n[Tool Result]\nmixed result\n\nafter the result"
        );
        for result in &messages[2..5] {
            assert_no_api_usage(result);
        }
        assert!(messages.iter().all(|m| !m.content.contains("OPAQUE")));
    });
}

#[test]
fn native_metadata_retains_per_turn_models_usage_and_usage_only_assistants() {
    let metadata = json!({
        "userVisible": true, "agentVisible": true,
        "inference": {"provider": "anthropic", "requestedModel": "requested-alias", "resolvedModel": "claude-native-reply"},
        "usage": {"inputTokens": 100, "outputTokens": 20, "totalTokens": 120, "cacheReadTokens": 30, "cacheWriteTokens": 10},
    });
    let mut thinking = message(
        "z-thinking",
        "assistant",
        json!([
            {"type": "thinking", "thinking": "Check the changed file", "signature": "OPAQUE_SIGNATURE"}
        ]),
    );
    thinking["metadata"] = metadata.clone();
    let mut usage_only = message(
        "y-usage-only",
        "assistant",
        json!([
            {"type": "redactedThinking", "data": "OPAQUE_REDACTED"}
        ]),
    );
    usage_only["metadata"] = json!({
        "inference": {"provider": "openai", "requestedModel": "gpt-native-zero"},
        "usage": {"inputTokens": 0, "outputTokens": 0},
    });
    let mut result = message(
        "x-result",
        "user",
        json!([
            {"type": "toolResponse", "id": "call-orphan", "toolResult": {
                "status": "success", "value": {"content": [{"type": "text", "text": "tool output"}]}
            }}
        ]),
    );
    // Provider metadata may be copied onto a result row. It is retained as
    // provenance but must not become another assistant API call.
    result["metadata"] = metadata.clone();
    let opaque_only = message(
        "w-hidden",
        "assistant",
        json!([
            {"type": "redactedThinking", "data": "OPAQUE_REDACTED"},
            {"type": "image", "data": "OPAQUE_IMAGE"},
        ]),
    );
    let mut final_reply = message(
        "a-final",
        "assistant",
        json!([{"type": "text", "text": "Done"}]),
    );
    final_reply["metadata"] = json!({
        "inference": {"provider": "openai", "requestedModel": "gpt-native-final", "resolvedModel": " "},
        "model": "stale-model", "provider": "stale-provider",
        "usage": {"outputTokens": 7},
    });

    both_stores(
        &[thinking, usage_only, result, opaque_only, final_reply],
        |conversation| {
            let messages = &conversation.messages;
            assert_eq!(messages.len(), 4);
            assert_eq!(messages[0].extra["metadata"], metadata);
            assert_eq!(messages[0].author.as_deref(), Some("claude-native-reply"));
            assert_eq!(messages[0].extra["model"], "claude-native-reply");
            assert_eq!(messages[0].extra["provider"], "anthropic");
            let usage = extract_tokens_for_agent(
                "goose",
                &messages[0].extra,
                &messages[0].content,
                &messages[0].role,
            );
            assert_eq!(usage.data_source, TokenDataSource::Api);
            assert_eq!(usage.model_name.as_deref(), Some("claude-native-reply"));
            assert_eq!(usage.provider.as_deref(), Some("anthropic"));
            assert_eq!(usage.input_tokens, Some(60));
            assert_eq!(usage.output_tokens, Some(20));
            assert_eq!(usage.cache_read_tokens, Some(30));
            assert_eq!(usage.cache_creation_tokens, Some(10));
            assert_eq!(usage.total_tokens(), Some(120));

            assert!(messages[1].content.is_empty());
            assert_eq!(messages[1].author.as_deref(), Some("gpt-native-zero"));
            let zero = extract_tokens_for_agent("goose", &messages[1].extra, "", &messages[1].role);
            assert_eq!(zero.data_source, TokenDataSource::Api);
            assert_eq!(zero.total_tokens(), Some(0));
            assert_eq!(messages[2].role, "tool");
            assert_eq!(messages[2].extra["metadata"], metadata);
            assert_no_api_usage(&messages[2]);

            assert_eq!(messages[3].author.as_deref(), Some("gpt-native-final"));
            assert_eq!(messages[3].extra["provider"], "openai");
            assert_eq!(messages[3].extra["metadata"]["usage"]["outputTokens"], 7);
            assert!(messages.iter().all(|m| !m.content.contains("OPAQUE")));
        },
    );
}

#[test]
fn jsonl_native_and_legacy_timestamps_preserve_source_order_for_ties() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("timestamps.jsonl");
    let rows = [
        json!({"id": "later", "role": "assistant", "created": CREATED + 2, "content": "later"}),
        json!({"id": "z-first", "role": "user", "created": CREATED, "content": "native seconds"}),
        json!({"id": "a-same", "role": "assistant", "created_at": CREATED * 1000, "content": "legacy milliseconds"}),
        json!({"id": "iso", "role": "assistant", "created_at": "2023-11-14T22:13:21.500Z", "content": "legacy ISO-8601"}),
        json!({"id": "z-missing", "role": "assistant", "content": "first without timestamp"}),
        json!({"id": "a-missing", "role": "assistant", "content": "second without timestamp"}),
    ];
    jsonl(&path, &rows);
    let conversation = scan(&path);
    assert_eq!(conversation.started_at, Some(CREATED * 1000));
    assert_eq!(conversation.ended_at, Some((CREATED + 2) * 1000));
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|m| m.extra["message_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "z-first",
            "a-same",
            "iso",
            "later",
            "z-missing",
            "a-missing"
        ]
    );
    assert_eq!(
        conversation.messages[2].created_at,
        Some(CREATED * 1000 + 1500)
    );
}

#[test]
fn legacy_results_and_failed_native_requests_do_not_create_fake_calls() {
    let rows = [
        message(
            "z-legacy",
            "user",
            json!([{"type": "toolResult", "result": "legacy output"}]),
        ),
        message(
            "y-failed-call",
            "assistant",
            json!([
                {"type": "toolRequest", "id": "call-invalid", "toolCall": {
                    "status": "error", "error": "arguments could not be decoded"
                }}
            ]),
        ),
        message(
            "x-image-result",
            "user",
            json!([
                {"type": "toolResponse", "id": "call-image", "toolResult": {
                    "status": "success", "value": {"content": [{"type": "image", "data": "OPAQUE_IMAGE"}]}
                }}
            ]),
        ),
        message(
            "w-malformed",
            "user",
            json!([
                {"type": "toolResponse", "id": "call-unknown", "toolResult": {
                    "status": "unknown", "text": "OPAQUE_INVALID_RESULT"
                }}
            ]),
        ),
        message(
            "a-legacy-call",
            "assistant",
            json!([
                {"type": "toolRequest", "id": "call-direct", "toolCall": {"name": "shell", "arguments": {"command": "pwd"}}}
            ]),
        ),
    ];
    both_stores(&rows, |conversation| {
        let messages = &conversation.messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "[Tool Result]\nlegacy output");
        assert!(messages[0].extra.get("cass").is_none());
        assert_eq!(
            messages[1].content,
            "[Tool Request Error]\narguments could not be decoded"
        );
        assert!(messages[1].invocations.is_empty());
        assert_eq!(messages[2].role, "tool");
        assert_eq!(messages[2].content, "[Tool Result]");
        assert_eq!(
            messages[2].extra["cass"]["tool_results"][0]["tool_call_id"],
            "call-image"
        );
        assert_eq!(messages[3].invocations.len(), 1);
        assert_eq!(
            messages[3].invocations[0].call_id.as_deref(),
            Some("call-direct")
        );
        assert!(messages.iter().all(|m| !m.content.contains("OPAQUE")));
    });
}
