//! Crush's writer stores typed parts under `data`, not beside `type`.
//!
//! Producer contract: charmbracelet/crush commit
//! 53032942c48d498a3cfd108183b2b47ed3d20092, `internal/message/message.go`
//! (`marshalParts`), `internal/message/content.go` (part payloads), and
//! `internal/db/migrations/20250424200609_initial.sql` (Unix-second timestamps).
//! Fixtures use those persisted shapes directly.
#![cfg(feature = "crush")]

use std::fs;
use std::path::PathBuf;

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::token_extraction::extract_tokens_for_agent;
use franken_agent_detection::{Connector, CrushConnector, ScanContext, ScanRoot, TokenDataSource};
use frankensqlite::params;
use serde_json::{Value, json};

fn store(rows: &[(&str, Value, i64)]) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("crush.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, title TEXT, prompt_tokens INTEGER,
                completion_tokens INTEGER, cost REAL
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY, session_id TEXT, role TEXT, parts TEXT,
                created_at INTEGER, model TEXT, provider TEXT
            );
            INSERT INTO sessions VALUES ('native-session', 'Native Crush', 120, 40, 0.01);",
        )
        .unwrap();
    for (index, (role, parts, created_at)) in rows.iter().enumerate() {
        writer
            .execute_compat(
                "INSERT INTO messages VALUES (
                    ?1, 'native-session', ?2, ?3, ?4, 'claude-sonnet-4', 'anthropic'
                )",
                params![index.to_string(), *role, parts.to_string(), *created_at],
            )
            .unwrap();
    }
    drop(writer);
    (directory, path)
}

fn context(path: PathBuf) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path)], None)
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_envelopes_reconstruct_text_reasoning_and_correlated_tool_results() {
    let (_directory, path) = store(&[
        (
            "user",
            json!([{"type":"text","data":{"text":"Find the failing test"}}]),
            1_733_000_000,
        ),
        (
            "assistant",
            json!([
                {"type":"reasoning","data":{
                    "thinking":"First inspect the test output","signature":"opaque-signature"
                }},
                {"type":"text","data":{"text":"I will run the test"}},
                {"type":"tool_call","data":{
                    "id":"call-1","name":"bash",
                    "input":"{\"command\":\"cargo test\"}","finished":true
                }}
            ]),
            1_733_000_001,
        ),
        (
            "tool",
            json!([{"type":"tool_result","data":{
                "tool_call_id":"call-1","name":"bash",
                "content":"test parser failed: expected 42",
                "is_error":true,"mime_type":"text/plain","data":"opaque-binary-data"
            }}]),
            1_733_000_002,
        ),
        (
            "assistant",
            json!([
                {"type":"text","data":{"text":"The parser assertion is wrong"}},
                {"type":"finish","data":{"reason":"end_turn","time":1_733_000_003}}
            ]),
            1_733_000_003,
        ),
    ]);
    let bytes_before = fs::read(&path).unwrap();
    let ctx = context(path.clone());
    let connector = CrushConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some("native-session"));
    assert_eq!(conversation.title.as_deref(), Some("Native Crush"));
    assert_eq!(conversation.source_path, path);
    assert_eq!(conversation.started_at, Some(1_733_000_000_000));
    assert_eq!(conversation.ended_at, Some(1_733_000_003_000));
    assert_eq!(conversation.metadata["prompt_tokens"], 120);
    assert_eq!(conversation.metadata["completion_tokens"], 40);
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(conversation.messages[0].content, "Find the failing test");
    let assistant = &conversation.messages[1];
    assert_eq!(
        assistant.content,
        "First inspect the test output\nI will run the test"
    );
    assert_eq!(assistant.author.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(assistant.extra["model"], "claude-sonnet-4");
    assert_eq!(assistant.extra["provider"], "anthropic");
    assert_eq!(assistant.extra["cass"]["has_reasoning"], true);
    assert_eq!(assistant.invocations.len(), 1);
    assert_eq!(assistant.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        assistant.invocations[0].arguments,
        Some(json!({"command":"cargo test"}))
    );
    let result = &conversation.messages[2];
    assert_eq!(result.role, "tool");
    assert_eq!(result.author.as_deref(), Some("bash"));
    assert_eq!(result.content, "test parser failed: expected 42");
    assert!(result.invocations.is_empty());
    assert_eq!(
        result.extra["cass"]["tool_results"],
        json!([{
            "tool_call_id":"call-1","name":"bash","mime_type":"text/plain","is_error":true
        }])
    );
    assert_eq!(
        conversation.messages[3].extra["cass"]["finish_reason"],
        "end_turn"
    );
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        let usage =
            extract_tokens_for_agent("crush", &message.extra, &message.content, &message.role);
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert_eq!(usage.tool_call_count, u32::from(index == 1));
    }
    let serialized = serde_json::to_string(conversation).unwrap();
    assert!(!serialized.contains("opaque-signature"));
    assert!(!serialized.contains("opaque-binary-data"));
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(conversations).unwrap()
    );
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes_before,
        "source database is read-only"
    );
}

#[test]
fn reasoning_and_tool_only_turns_survive_and_empty_results_keep_their_call_links() {
    let (_directory, path) = store(&[
        (
            "assistant",
            json!([{"type":"reasoning","data":{
                "thinking":"An independent reasoning-only answer"
            }}]),
            1_733_000_000,
        ),
        (
            "assistant",
            json!([
                {"type":"tool_call","data":{
                    "id":"call-1","name":"load_skill","input":"{\"name\":\"rust-testing\"}"
                }},
                {"type":"tool_call","data":{
                    "id":"call-2","name":"bash","input":"{\"command\":\"true\"}"
                }}
            ]),
            1_733_000_001,
        ),
        (
            "tool",
            json!([{"type":"tool_result","data":{
                "tool_call_id":"call-2","name":"bash","content":"","is_error":false
            }}]),
            1_733_000_002,
        ),
        (
            "assistant",
            json!([{"type":"finish","data":{
                "reason":"error","message":"The response was interrupted",
                "details":"connection closed"
            }}]),
            1_733_000_003,
        ),
    ]);
    let conversations = CrushConnector::new().scan(&context(path)).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0].content, "An independent reasoning-only answer");
    assert_eq!(messages[1].invocations.len(), 2);
    assert_eq!(messages[1].invocations[0].kind, "skill");
    assert_eq!(messages[1].invocations[0].name, "rust-testing");
    assert_eq!(
        messages[1].invocations[0].raw_name.as_deref(),
        Some("load_skill")
    );
    assert!(messages[1].content.contains("[Tool: bash]"));
    assert_eq!(messages[1].extra["cass"]["tool_call_count"], 2);
    assert_eq!(messages[2].content, "[Tool result: bash]");
    assert_eq!(
        messages[2].extra["cass"]["tool_results"][0]["tool_call_id"],
        "call-2"
    );
    assert_eq!(
        messages[2].extra["cass"]["tool_results"][0]["is_error"],
        false
    );
    assert_eq!(messages[2].extra["cass"]["tool_call_count"], 0);
    assert_eq!(
        messages[3].content,
        "The response was interrupted\nconnection closed"
    );
    assert_eq!(messages[3].extra["cass"]["finish_reason"], "error");
}

#[test]
fn native_payloads_are_authoritative_and_opaque_or_hidden_parts_are_not_indexed() {
    let (_directory, path) = store(&[
        (
            "user",
            json!([
                {"type":"text","text":"flat-decoy","data":{
                    "text":"authored prompt","context":"injected-context"
                }},
                {"type":"text","data":{"text":"generated-continuation","hidden":true}},
                {"type":"image_url","data":{"url":"data:image/png;base64,encoded-image"}},
                {"type":"binary","data":{
                    "Path":"/tmp/image.png","MIMEType":"image/png","Data":"encoded-binary"
                }},
                {"type":"reasoning","data":{
                    "signature":"opaque-signed-reasoning","thought_signature":"opaque-thought"
                }},
                {"type":"future_kind","data":{"text":"unrecognized-payload"}},
                {"type":"text","text":"broken-wrapper-decoy","data":null}
            ]),
            1_733_000_000,
        ),
        (
            "user",
            json!([{"type":"text","data":{"text":"hidden-only","hidden":true}}]),
            1_733_000_001,
        ),
        (
            "assistant",
            json!([{"type":"reasoning","data":{"signature":"opaque-only"}}]),
            1_733_000_002,
        ),
    ]);
    let conversations = CrushConnector::new().scan(&context(path)).unwrap();
    assert_eq!(conversations[0].messages.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "authored prompt");
    let serialized = serde_json::to_string(&conversations).unwrap();
    for opaque in [
        "decoy",
        "injected-context",
        "generated-continuation",
        "encoded-",
        "opaque-",
        "unrecognized-payload",
        "hidden-only",
    ] {
        assert!(
            !serialized.contains(opaque),
            "unexpected retained field: {opaque}"
        );
    }
}

#[test]
fn legacy_flat_parts_and_millisecond_timestamps_remain_supported() {
    let (_directory, path) = store(&[
        ("user", json!([{"text":"Legacy prompt"}]), 1_733_000_000_000),
        (
            "assistant",
            json!([
                {"type":"text","text":"Legacy answer"},
                {"type":"tool_use","id":"legacy-call","name":"bash","input":{
                    "command":"cargo check"
                }}
            ]),
            1_733_000_001_000,
        ),
        (
            "assistant",
            json!([{"type":"text","data":{"text":"Native answer in a mixed store"}}]),
            1_733_000_002_000,
        ),
    ]);
    let conversations = CrushConnector::new().scan(&context(path)).unwrap();
    let conversation = &conversations[0];
    assert_eq!(conversation.started_at, Some(1_733_000_000_000));
    assert_eq!(conversation.ended_at, Some(1_733_000_002_000));
    assert_eq!(conversation.messages[0].content, "Legacy prompt");
    assert_eq!(conversation.messages[1].content, "Legacy answer");
    assert_eq!(
        conversation.messages[1].invocations[0].arguments,
        Some(json!({"command":"cargo check"}))
    );
    assert_eq!(
        conversation.messages[2].content,
        "Native answer in a mixed store"
    );
}

#[test]
fn oversized_native_arguments_are_omitted_without_losing_the_tool_call() {
    let (_directory, path) = store(&[(
        "assistant",
        json!([
            {"type":"tool_call","data":{
                "id":"large","name":"write_file","input":"x".repeat(64 * 1024 + 1)
            }},
            {"type":"tool_call","data":{
                "id":"boundary","name":"bash","input":"x".repeat(64 * 1024)
            }},
            {"type":"tool_call","data":{
                "id":"invalid","name":"bash","input":"historical opaque arguments"
            }},
            {"type":"tool_use","id":"large-object","name":"write_file",
                "input":{"content":"x".repeat(64 * 1024)}
            },
            {"type":"tool_use","id":"boundary-object","name":"write_file",
                "input":{"content":"x".repeat(64 * 1024 - 14)}
            }
        ]),
        1_733_000_000,
    )]);
    let conversations = CrushConnector::new().scan(&context(path)).unwrap();
    let message = &conversations[0].messages[0];
    assert_eq!(message.invocations.len(), 5);
    assert_eq!(message.invocations[0].call_id.as_deref(), Some("large"));
    assert!(message.invocations[0].arguments.is_none());
    assert_eq!(
        message.invocations[1]
            .arguments
            .as_ref()
            .and_then(Value::as_str)
            .unwrap()
            .len(),
        64 * 1024
    );
    assert_eq!(
        message.invocations[2].arguments,
        Some(json!("historical opaque arguments"))
    );
    assert_eq!(
        message.invocations[3].call_id.as_deref(),
        Some("large-object")
    );
    assert!(message.invocations[3].arguments.is_none());
    assert_eq!(
        serde_json::to_vec(message.invocations[4].arguments.as_ref().unwrap())
            .unwrap()
            .len(),
        64 * 1024
    );
    assert_eq!(message.extra["cass"]["tool_call_count"], 5);
}

#[test]
fn original_native_database_without_provider_column_still_delivers_history() {
    // charmbracelet/crush 6db1e6d3, initial migration 20250424200609.
    // The provider migration (20250627000000) is optional for read-only replay.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("crush.db");
    let writer = Connection::open(path.to_str().unwrap()).unwrap();
    writer
        .execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY, parent_session_id TEXT, title TEXT NOT NULL,
                 message_count INTEGER NOT NULL DEFAULT 0, prompt_tokens INTEGER NOT NULL DEFAULT 0,
                 completion_tokens INTEGER NOT NULL DEFAULT 0, cost REAL NOT NULL DEFAULT 0.0,
                 updated_at INTEGER NOT NULL, created_at INTEGER NOT NULL
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL, role TEXT NOT NULL,
                 parts TEXT NOT NULL DEFAULT '[]', model TEXT, created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL, finished_at INTEGER
             );
             INSERT INTO sessions (id, title, updated_at, created_at)
                 VALUES ('old-session', 'Original history', 1733000001, 1733000000);
             INSERT INTO messages VALUES
                 ('m1', 'old-session', 'user', '[{\"type\":\"text\",\"data\":{\"text\":\"Question\"}}]',
                  NULL, 1733000000, 1733000000, NULL),
                 ('m2', 'old-session', 'assistant', '[{\"type\":\"text\",\"data\":{\"text\":\"Answer\"}}]',
                  'saved-model', 1733000001, 1733000001, 1733000001);",
        )
        .unwrap();
    drop(writer);

    let before = fs::read(&path).unwrap();
    let conversations = CrushConnector::new().scan(&context(path.clone())).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some("old-session"));
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[0].content, "Question");
    let answer = &conversation.messages[1];
    assert_eq!(answer.content, "Answer");
    assert_eq!(answer.author.as_deref(), Some("saved-model"));
    assert_eq!(answer.extra["model"], "saved-model");
    assert!(answer.extra["provider"].is_null());
    assert_eq!(answer.created_at, Some(1_733_000_001_000));
    assert_eq!(before, fs::read(path).unwrap());
}

#[test]
fn native_bang_shells_and_delivered_reports_survive_with_distinct_authorship() {
    // charmbracelet/crush 6db1e6d3: internal/message/{message,content}.go
    // encodes both part types. internal/shell/persist_message.go writes bang
    // commands with role=user. Detached reports also use user-role envelopes.
    let (_directory, path) = store(&[
        (
            "user",
            json!([
                {"type":"shell_command","data":{"command":"cargo test","output":"2 tests failed","exit_code":101}},
                {"type":"finish","data":{"reason":"stop"}}
            ]),
            1_733_000_000,
        ),
        (
            "user",
            json!([
                {"type":"sub_agent_report","data":{
                    "label":"parser review","output":"Two checks are missing",
                    "failed":false,"model":"anthropic/claude","mid_turn":true
                }},
                {"type":"finish","data":{"reason":"stop"}}
            ]),
            1_733_000_001,
        ),
        (
            "user",
            json!([{"type":"sub_agent_report","data":{
                "job":"07A","label":"integration tests","output":"fixture missing","failed":true
            }}]),
            1_733_000_002,
        ),
    ]);
    let connector = CrushConnector::new();
    let conversations = connector.scan(&context(path)).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 3);
    let shell = &messages[0];
    assert_eq!(shell.role, "user");
    assert_eq!(shell.author.as_deref(), Some("user"));
    assert_eq!(shell.content, "$ cargo test\n2 tests failed");
    assert_eq!(
        shell.extra["cass"]["shell_commands"],
        json!([{"exit_code":101}])
    );
    let child = &messages[1];
    assert_eq!(child.role, "tool");
    assert_eq!(child.author.as_deref(), Some("subagent"));
    assert_eq!(
        child.content,
        "[Subagent: parser review]\nTwo checks are missing"
    );
    assert_eq!(child.extra["cass"]["native_role"], "user");
    assert_eq!(
        child.extra["cass"]["subagent_reports"],
        json!([{"label":"parser review","failed":false,"model":"anthropic/claude","mid_turn":true}])
    );
    let job = &messages[2];
    assert_eq!(job.role, "tool");
    assert_eq!(job.author.as_deref(), Some("background_job"));
    assert_eq!(
        job.content,
        "[Background job 07A: integration tests]\nfixture missing"
    );
    assert_eq!(job.extra["cass"]["subagent_reports"][0]["job"], "07A");
    assert_eq!(job.extra["cass"]["subagent_reports"][0]["failed"], true);
    for message in messages {
        assert!(message.invocations.is_empty());
        assert_eq!(message.extra["cass"]["tool_call_count"], 0);
    }
}

#[test]
fn mixed_native_parts_preserve_order_and_keep_authored_text_attributed_to_the_user() {
    let (_directory, path) = store(&[
        (
            "user",
            json!([
                {"type":"text","data":{"text":"Inspect these results"}},
                {"type":"sub_agent_report","data":{"label":"review","output":"done"}},
                {"type":"shell_command","data":{"command":"pwd","output":"/project","exit_code":0}},
                {"type":"text","data":{"text":"What next?"}},
                {"type":"text","data":{"hidden":true,"text":"hidden continuation"}}
            ]),
            1_733_000_000,
        ),
        (
            "user",
            json!([
                {"type":"sub_agent_report","data":{"job":"job-1","label":"build","output":""}},
                {"type":"sub_agent_report","data":{"label":"review","output":"second result"}}
            ]),
            1_733_000_001,
        ),
    ]);
    let conversations = CrushConnector::new().scan(&context(path)).unwrap();
    let mixed = &conversations[0].messages[0];
    assert_eq!(mixed.role, "user");
    assert_eq!(
        mixed.content,
        "Inspect these results\n[Subagent: review]\ndone\n$ pwd\n/project\nWhat next?"
    );
    assert!(mixed.extra["cass"]["native_role"].is_null());
    assert_eq!(mixed.extra["cass"]["shell_commands"][0]["exit_code"], 0);
    let reports = &conversations[0].messages[1];
    assert_eq!(reports.role, "tool");
    assert_eq!(reports.author.as_deref(), Some("tool"));
    assert_eq!(
        reports.content,
        "[Background job job-1: build]\n[Subagent: review]\nsecond result"
    );
    assert_eq!(
        reports.extra["cass"]["subagent_reports"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}
