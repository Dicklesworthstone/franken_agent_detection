//! Producer-shaped Cline/Roo message content through the public connector.
//!
//! Cline: fa6a3452b84b64cf6b04c59aebdb42f1386c540a, apps/vscode/src/
//! shared/ExtensionMessage.ts, shared/combineCommandSequences.ts, and
//! sdk/message-translator.ts (native UI tool and MCP payloads).
//! Roo: b867ec9145750d0ae1ff7f02d35406e9bf2a0b16, src/core/task/Task.ts,
//! tools/{ReadFileTool,UseMcpToolTool,ExecuteCommandTool}.ts and
//! task-persistence/apiMessages.ts (compaction and reasoning storage).
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::token_extraction::extract_tokens_for_agent;
use franken_agent_detection::{
    ClineConnector, Connector, NormalizedConversation, Origin, Platform, ScanContext, ScanRoot,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_task(root: &Path, extension: &str, filename: &str, rows: &Value) -> PathBuf {
    let directory = root.join(extension).join("tasks/native-content");
    fs::create_dir_all(&directory).unwrap();
    let file = directory.join(filename);
    fs::write(&file, serde_json::to_vec(rows).unwrap()).unwrap();
    file
}

fn scan_path(path: &Path) -> NormalizedConversation {
    let context = ScanContext::local_default(path.to_path_buf(), None);
    let mut conversations = ClineConnector::new().scan(&context).unwrap();
    assert_eq!(conversations.len(), 1, "selection={path:?}");
    conversations.pop().unwrap()
}

fn scan_rows(rows: &Value, api_history: bool) -> NormalizedConversation {
    let temp = TempDir::new().unwrap();
    let file = write_task(
        temp.path(),
        "rooveterinaryinc.roo-cline",
        if api_history {
            "api_conversation_history.json"
        } else {
            "ui_messages.json"
        },
        rows,
    );
    scan_path(&file)
}

fn tool_count(conversation: &NormalizedConversation) -> u32 {
    conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent("cline", &message.extra, &message.content, &message.role)
                .tool_call_count
        })
        .sum()
}

#[test]
fn native_tools_commands_mcp_and_skills_keep_arguments_without_inventing_ids() {
    let read = json!({"tool":"readFile", "path":"src/lib.rs", "content":"/project/src/lib.rs", "startLine":10});
    let edit = json!({"tool":"editedExistingFile", "path":"src/lib.rs", "diff":"-old\n+new"});
    let mcp = json!({"type":"use_mcp_tool", "serverName":"search-server", "toolName":"find_symbol",
        "arguments":json!({"query":"load_history","limit":0}).to_string()});
    let resource =
        json!({"type":"access_mcp_resource", "serverName":"docs", "uri":"docs://schema"});
    let skill = json!({"tool":"useSkill", "path":"review-history"});
    let rows = json!([
        {"type":"say", "say":"task", "text":"Restore native tool histories", "ts":1_760_000_000_000_i64},
        {"type":"ask", "ask":"tool", "text":read.to_string(), "partial":false, "isAnswered":true},
        {"type":"say", "say":"tool", "text":edit.to_string()},
        {"type":"ask", "ask":"command", "text":"cargo check", "partial":false},
        {"type":"say", "say":"command", "text":"cargo test\nOutput:\nall tests passed",
            "partial":false, "commandCompleted":true},
        {"type":"say", "say":"use_mcp_server", "text":mcp.to_string()},
        {"type":"ask", "ask":"use_mcp_server", "text":resource.to_string()},
        {"type":"say", "say":"mcp_server_response", "text":"symbol at src/lib.rs:10"},
        {"type":"say", "say":"tool", "text":skill.to_string()}
    ]);
    for extension in ["saoudrizwan.claude-dev", "rooveterinaryinc.roo-cline"] {
        let temp = TempDir::new().unwrap();
        let file = write_task(temp.path(), extension, "ui_messages.json", &rows);
        let original = fs::read(&file).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let conversation = scan_path(&temp.path().join(extension));
        assert_eq!(conversation.external_id.as_deref(), Some("native-content"));
        assert_eq!(conversation.source_path, file);
        assert_eq!(conversation.messages.len(), rows.as_array().unwrap().len());
        assert_eq!(tool_count(&conversation), 7);
        let calls = conversation
            .messages
            .iter()
            .flat_map(|message| &message.invocations)
            .collect::<Vec<_>>();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            [
                "readFile",
                "editedExistingFile",
                "command",
                "command",
                "find_symbol",
                "access_mcp_resource",
                "review-history"
            ]
        );
        assert!(calls.iter().all(|call| call.call_id.is_none()));
        assert_eq!(calls[0].arguments.as_ref(), Some(&read));
        assert_eq!(calls[1].arguments.as_ref(), Some(&edit));
        assert_eq!(calls[2].arguments, Some(json!({"command":"cargo check"})));
        assert_eq!(calls[3].arguments, Some(json!({"command":"cargo test"})));
        assert_eq!(calls[4].raw_name.as_deref(), Some("use_mcp_tool"));
        assert_eq!(
            calls[4].arguments.as_ref().unwrap()["serverName"],
            "search-server"
        );
        assert_eq!(
            calls[4].arguments.as_ref().unwrap()["arguments"],
            json!({"query":"load_history","limit":0})
        );
        assert_eq!(calls[5].arguments.as_ref(), Some(&resource));
        assert_eq!(calls[6].kind, "skill");
        assert_eq!(calls[6].raw_name.as_deref(), Some("useSkill"));
        assert!(
            conversation.messages[4]
                .content
                .contains("all tests passed")
        );
        assert_eq!(conversation.messages[7].role, "tool");
        for (index, message) in conversation.messages.iter().enumerate() {
            assert_eq!(message.idx, i64::try_from(index).unwrap());
            assert_eq!(message.extra["text"], rows[index]["text"]);
            assert_eq!(message.extra["type"], rows[index]["type"]);
        }
        let remote = ScanContext::with_roots(
            temp.path().join("unused"),
            vec![ScanRoot::remote(
                file.clone(),
                Origin::remote_with_host("fixture", "cline-host"),
                Some(Platform::Linux),
            )],
            None,
        );
        let mut emitted = Vec::new();
        ClineConnector::new()
            .scan_with_callback(&remote, &mut |item| {
                emitted.push(item);
                Ok(())
            })
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(
            serde_json::to_value(&emitted[0].messages).unwrap(),
            serde_json::to_value(&conversation.messages).unwrap()
        );
        assert_eq!(fs::read(&file).unwrap(), original);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
    }
}

#[test]
fn tool_only_tasks_keep_distinct_calls_and_unfinished_rows_do_not_claim_calls() {
    let payload =
        json!({"tool":"readFile", "batchFiles":[{"path":"src/lib.rs"},{"path":"Cargo.toml"}]})
            .to_string();
    let rows = json!([
        {"type":"ask", "ask":"tool", "text":payload, "ts":1_760_000_000_000_i64, "partial":true},
        {"type":"ask", "ask":"tool", "text":payload, "ts":1_760_000_000_001_i64, "partial":false},
        {"type":"ask", "ask":"tool", "text":payload, "ts":1_760_000_000_002_i64, "partial":false},
        {"type":"ask", "ask":"command", "text":"cargo te", "partial":true},
        {"type":"say", "say":"tool", "text":"{\"tool\":\"readFile\",\"path\":"},
        {"type":"say", "say":"text", "text":payload},
        {"role":"user", "type":"ask", "ask":"tool", "text":payload}
    ]);
    let conversation = scan_rows(&rows, false);
    assert_eq!(conversation.messages.len(), 7);
    assert_eq!(tool_count(&conversation), 2);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(
            message.invocations.len(),
            usize::from(index == 1 || index == 2)
        );
        assert_eq!(message.extra["text"], rows[index]["text"]);
    }
    assert_eq!(conversation.messages[6].role, "user");
    assert_eq!(
        conversation.messages[1].invocations[0]
            .arguments
            .as_ref()
            .unwrap()["batchFiles"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn malformed_mcp_arguments_stay_visible_without_fabricating_tools() {
    let rows = json!([
        {"type":"ask", "ask":"use_mcp_server", "text":json!({"type":"use_mcp_tool", "serverName":"s", "toolName":"t", "arguments":"{unfinished"}).to_string()},
        {"type":"ask", "ask":"use_mcp_server", "text":json!({"type":"future_operation", "serverName":"s", "toolName":"t"}).to_string()},
        {"type":"ask", "ask":"use_mcp_server", "text":json!({"type":"use_mcp_tool", "serverName":"s", "toolName":""}).to_string()},
        {"type":"say", "say":"tool", "text":json!({"tool":""}).to_string()},
        {"type":"ask", "ask":"command_output", "text":"native command output"}
    ]);
    let conversation = scan_rows(&rows, false);
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(tool_count(&conversation), 1);
    assert_eq!(
        conversation.messages[0].invocations[0]
            .arguments
            .as_ref()
            .unwrap()["arguments"],
        "{unfinished"
    );
    assert_eq!(conversation.messages[4].role, "tool");
    assert!(conversation.messages[4].invocations.is_empty());
}

#[test]
fn roo_summary_only_tasks_are_retained_and_ui_reasoning_twins_are_not_duplicated() {
    let summary = json!({"type":"say", "say":"condense_context", "partial":false,
        "contextCondense":{"summary":"The parser must retain all completed tool results.", "cost":0.01,
            "prevContextTokens":40000, "newContextTokens":1800, "condenseId":"compaction-1"}});
    let conversation = scan_rows(&json!([summary]), false);
    assert_eq!(conversation.messages.len(), 1);
    assert_eq!(
        conversation.messages[0].content,
        "The parser must retain all completed tool results."
    );
    assert_eq!(conversation.messages[0].role, "assistant");
    assert_eq!(conversation.messages[0].extra, summary);
    assert_eq!(tool_count(&conversation), 0);

    let conversation = scan_rows(
        &json!([
            {"type":"say", "say":"condense_context", "partial":true},
            {"type":"say", "say":"reasoning", "text":"Inspect tool results first.", "reasoning":"Inspect tool results first."},
            {"type":"say", "say":"reasoning", "reasoning":"A reasoning-only native row."}
        ]),
        false,
    );
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(
        conversation.messages[0].content,
        "Inspect tool results first."
    );
    assert_eq!(
        conversation.messages[1].content,
        "A reasoning-only native row."
    );
}

#[test]
fn api_fallback_keeps_tool_results_call_ids_and_mixed_user_input() {
    let rows = json!([
        {"role":"assistant", "content":[
            {"type":"thinking", "thinking":"Read the implementation before editing.", "signature":"opaque-signature"},
            {"type":"tool_use", "id":"read-1", "name":"read_file", "input":{"path":"src/lib.rs"}},
            {"type":"tool_use", "id":"read-2", "name":"read_file", "input":{"path":"Cargo.toml"}}
        ]},
        {"role":"user", "content":[
            {"type":"tool_result", "tool_use_id":"read-1", "content":[{"type":"text", "text":"pub fn load() {}"}]},
            {"type":"tool_result", "tool_use_id":"read-2", "content":"[package]\nname = \"history\""}
        ]},
        {"role":"user", "content":[
            {"type":"tool_result", "tool_use_id":"read-3", "content":"Earlier result"},
            {"type":"text", "text":"Also inspect the tests."}
        ]},
        {"role":"assistant", "content":[{"type":"tool_use", "id":"inspect-1", "name":"inspect", "input":{"path":"image.png"}}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"inspect-1", "content":[
            {"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"ENCODED_IMAGE_BYTES"}},
            {"type":"text", "text":"Image metadata"}
        ]}]}
    ]);
    let conversation = scan_rows(&rows, true);
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["assistant", "tool", "user", "assistant", "tool"]
    );
    assert!(
        conversation.messages[0]
            .content
            .starts_with("Read the implementation before editing.")
    );
    assert_eq!(
        conversation.messages[0].invocations[0].call_id.as_deref(),
        Some("read-1")
    );
    assert_eq!(
        conversation.messages[0].invocations[1].call_id.as_deref(),
        Some("read-2")
    );
    assert_eq!(
        conversation.messages[1].content,
        "pub fn load() {}\n[package]\nname = \"history\""
    );
    assert_eq!(
        conversation.messages[2].content,
        "Earlier result\nAlso inspect the tests."
    );
    assert_eq!(conversation.messages[4].content, "[Image]\nImage metadata");
    assert_eq!(tool_count(&conversation), 3);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.extra["content"], rows[index]["content"]);
        assert!(!message.content.contains("opaque-signature"));
        assert!(!message.content.contains("ENCODED_IMAGE_BYTES"));
        if [1, 2, 4].contains(&index) {
            assert!(message.invocations.is_empty());
        }
    }
}

#[test]
fn api_reasoning_formats_preserve_readable_text_and_skip_encrypted_payloads() {
    let conversation = scan_rows(
        &json!([
            {"role":"assistant", "content":[{"type":"reasoning", "text":"First consider the stored history.",
                "summary":[{"type":"summary_text", "text":"Preserve every completed turn."}]}, {"type":"text", "text":"I found the issue."}]},
            {"role":"assistant", "content":"The fix is ready.", "reasoning_content":"Check the native producer first."},
            {"role":"assistant", "content":"Updated.", "reasoning_details":[
                {"type":"reasoning.text", "text":"Keep results separate from calls."},
                {"type":"reasoning.summary", "summary":"No duplicated invocations."},
                {"type":"reasoning.encrypted", "data":"SECRET_REASONING", "text":"DO_NOT_RENDER_ENCRYPTED"}
            ]},
            {"type":"reasoning", "summary":[{"type":"summary_text", "text":"A saved reasoning summary."}], "encrypted_content":"SECRET_REASONING"},
            {"role":"assistant", "content":[{"type":"redacted_thinking", "data":"SECRET_REASONING"}, {"type":"thoughtSignature", "thoughtSignature":"SECRET_SIGNATURE"}]},
            {"type":"reasoning", "summary":[], "encrypted_content":"SECRET_REASONING"},
            {"role":"assistant", "content":[{"type":"text", "text":"Repeat"}, {"type":"text", "text":"Repeat"}]}
        ]),
        true,
    );
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(
        conversation.messages[0].content,
        "First consider the stored history.\nPreserve every completed turn.\nI found the issue."
    );
    assert_eq!(
        conversation.messages[1].content,
        "Check the native producer first.\nThe fix is ready."
    );
    assert_eq!(
        conversation.messages[2].content,
        "Keep results separate from calls.\nNo duplicated invocations.\nUpdated."
    );
    assert_eq!(conversation.messages[3].role, "assistant");
    assert_eq!(
        conversation.messages[3].content,
        "A saved reasoning summary."
    );
    assert_eq!(conversation.messages[4].content, "Repeat\nRepeat");
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| !message.content.contains("SECRET")
                && !message.content.contains("DO_NOT_RENDER"))
    );
    assert_eq!(tool_count(&conversation), 0);
}

#[test]
fn api_empty_error_and_scalar_tool_results_remain_visible() {
    let rows = json!([
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"empty", "content":""}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"error", "is_error":true}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"false", "content":false}]},
        {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"zero", "content":0}]}
    ]);
    let conversation = scan_rows(&rows, true);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        ["[Empty tool result]", "[Tool error]", "false", "0"]
    );
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.role, "tool");
        assert_eq!(message.extra, rows[index]);
        assert!(message.invocations.is_empty());
    }
    assert_eq!(tool_count(&conversation), 0);
}

#[test]
fn native_ui_preference_does_not_duplicate_api_sibling_invocations() {
    let temp = TempDir::new().unwrap();
    let file = write_task(
        temp.path(),
        "rooveterinaryinc.roo-cline",
        "ui_messages.json",
        &json!([
            {"type":"ask", "ask":"tool", "text":json!({"tool":"readFile", "path":"src/lib.rs"}).to_string()}
        ]),
    );
    write_task(
        temp.path(),
        "rooveterinaryinc.roo-cline",
        "api_conversation_history.json",
        &json!([
            {"role":"assistant", "content":[{"type":"tool_use", "id":"api-call", "name":"read_file", "input":{"path":"src/lib.rs"}}]},
            {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"api-call", "content":"API sibling output"}]}
        ]),
    );
    let conversation = scan_path(file.parent().unwrap());
    assert_eq!(conversation.source_path, file);
    assert_eq!(conversation.messages.len(), 1);
    assert_eq!(tool_count(&conversation), 1);
    assert_eq!(conversation.messages[0].invocations[0].name, "readFile");
    assert!(conversation.messages[0].invocations[0].call_id.is_none());
}
