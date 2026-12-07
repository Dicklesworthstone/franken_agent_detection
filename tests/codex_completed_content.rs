//! Native content contracts from openai/codex at
//! c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec:
//! protocol/src/{items,user_input,dynamic_tools,models,mcp}.rs.
//! Media bodies remain opaque; visible native references and outcomes survive
//! both ordinary and compact session ingestion.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{Read, Write};

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, NormalizedMessage, ScanContext, ScanRoot,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const THREAD: &str = "01980000-0000-7000-8000-000000000002";

fn completed(item: Value) -> Value {
    json!({"type":"event_msg","timestamp":"2025-12-18T11:33:22Z","payload":{
        "type":"item_completed","thread_id":THREAD,"turn_id":"turn-content","item":item,
        "started_at_ms":1_766_000_001_000_i64,"completed_at_ms":1_766_000_002_000_i64
    }})
}

fn scan(items: &[Value], compact: bool) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-native-content.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    for row in [
        json!({"type":"session_meta","payload":{
            "id":THREAD,"cwd":"/project","history_mode":"paginated"
        }}),
        json!({"type":"turn_context","payload":{"turn_id":"turn-content","model":"gpt-5.3"}}),
    ] {
        writeln!(file, "{row}").unwrap();
    }
    for item in items {
        writeln!(file, "{}", completed(item.clone())).unwrap();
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
        assert!(!message.content.contains("OPAQUE_"));
        if compact {
            assert!(message.extra.get("payload").is_none());
        }
    }
    conversation
}

fn result<'a>(conversation: &'a NormalizedConversation, id: &str) -> &'a NormalizedMessage {
    conversation
        .messages
        .iter()
        .find(|message| message.role == "tool" && message.extra["cass"]["item_id"] == id)
        .unwrap()
}

fn tool_count(conversation: &NormalizedConversation) -> u32 {
    conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent("codex", &message.extra, &message.content, &message.role)
                .tool_call_count
        })
        .sum()
}

#[test]
fn attachment_only_native_prompts_survive_without_reading_the_media() {
    let items = vec![
        json!({"type":"UserMessage","id":"image","content":[
            {"type":"image","image_url":"data:image/png;base64,OPAQUE_USER_IMAGE"}
        ]}),
        json!({"type":"UserMessage","id":"audio","content":[
            {"type":"audio","file_id":"OPAQUE_UPLOADED_AUDIO"}
        ]}),
        json!({"type":"UserMessage","id":"local","content":[
            {"type":"local_image","path":"/missing/diagram.png"},
            {"type":"local_audio","path":"/missing/meeting.wav"}
        ]}),
        json!({"type":"UserMessage","id":"references","content":[
            {"type":"skill","name":"audit","path":"/missing/SKILL.md"},
            {"type":"mention","name":"Issues","path":"app://issues"}
        ]}),
        json!({"type":"UserMessage","id":"mixed","content":[
            {"type":"text","text":"Describe the diagram","text_elements":[]},
            {"type":"image","image_url":"data:image/png;base64,OPAQUE_MIXED_IMAGE"}
        ]}),
        json!({"type":"UserMessage","id":"unknown","content":[
            {"type":"future_input","data":"OPAQUE_FUTURE_INPUT"}
        ]}),
    ];
    for compact in [false, true] {
        let conversation = scan(&items, compact);
        let messages = &conversation.messages;
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].content, "[Image]");
        assert_eq!(messages[1].content, "[Audio]");
        assert_eq!(
            messages[2].content,
            "[Image: /missing/diagram.png]\n[Audio: /missing/meeting.wav]"
        );
        assert_eq!(messages[3].content, "[Skill: audit]\n[Mention: Issues]");
        assert_eq!(messages[4].content, "Describe the diagram");
        assert!(messages.iter().all(|message| message.role == "user"));
        assert!(
            messages
                .iter()
                .all(|message| message.invocations.is_empty())
        );
        assert_eq!(tool_count(&conversation), 0);
    }
}

#[test]
fn native_media_results_keep_tool_names_and_only_real_call_links() {
    let items = vec![
        json!({"type":"DynamicToolCall","id":"dynamic","namespace":"assets","tool":"render",
        "arguments":{"scene":"diagram"},"status":"completed","success":true,
        "content_items":[
            {"type":"inputImage","imageUrl":"data:image/png;base64,OPAQUE_DYNAMIC_IMAGE"},
            {"type":"inputAudio","audioUrl":"data:audio/wav;base64,OPAQUE_DYNAMIC_AUDIO"}
        ]}),
        json!({"type":"McpToolCall","id":"mcp","server":"assets","tool":"preview",
        "arguments":{},"status":"completed","result":{"content":[
            {"type":"image","data":"OPAQUE_MCP_IMAGE","mimeType":"image/png"},
            {"type":"audio","data":"OPAQUE_MCP_AUDIO","mimeType":"audio/wav"}
        ]}}),
        json!({"type":"FunctionCallOutput","id":"injected","namespace":"hooks","name":"delegate",
        "output":[
            {"type":"input_image","file_id":"OPAQUE_OUTPUT_IMAGE"},
            {"type":"input_audio","audio_url":"data:audio/wav;base64,OPAQUE_OUTPUT_AUDIO"},
            {"type":"encrypted_content","encrypted_content":"OPAQUE_ENCRYPTED_OUTPUT"}
        ]}),
    ];
    for compact in [false, true] {
        let conversation = scan(&items, compact);
        assert_eq!(conversation.messages.len(), 5);
        assert_eq!(
            conversation.messages[0].invocations[0].name,
            "assets.render"
        );
        assert_eq!(
            conversation.messages[2].invocations[0].name,
            "mcp__assets__preview"
        );
        for id in ["dynamic", "mcp", "injected"] {
            let message = result(&conversation, id);
            assert_eq!(message.content, "[Image]\n[Audio]");
            assert!(message.invocations.is_empty());
            assert_eq!(message.extra["cass"]["tool_call_count"], 0);
        }
        assert_eq!(
            result(&conversation, "dynamic").author.as_deref(),
            Some("assets.render")
        );
        assert_eq!(
            result(&conversation, "dynamic").extra["cass"]["call_id"],
            "dynamic"
        );
        assert_eq!(result(&conversation, "mcp").extra["cass"]["call_id"], "mcp");
        let injected = result(&conversation, "injected");
        assert_eq!(injected.author.as_deref(), Some("delegate"));
        assert_eq!(
            injected.extra["cass"]["completed_item"]["namespace"],
            "hooks"
        );
        assert!(injected.extra["cass"].get("call_id").is_none());
        assert_eq!(tool_count(&conversation), 2);
    }
}

#[test]
fn structured_and_resource_mcp_results_remain_searchable_in_compact_sessions() {
    let structured = [
        json!({"matches":[{"path":"src/lib.rs","score":2}],"complete":true}),
        json!(false),
        json!(0),
        json!("A scalar result"),
    ];
    let mut items: Vec<_> = structured
        .iter()
        .enumerate()
        .map(|(index, value)| {
            json!({"type":"McpToolCall","id":format!("structured-{index}"),"server":"search","tool":"find",
                "arguments":{},"status":"completed","result":{"content":[],"structuredContent":value}})
        })
        .collect();
    items.extend([
        json!({"type":"McpToolCall","id":"resources","server":"docs","tool":"read",
            "arguments":{},"status":"completed","result":{"content":[
                {"type":"resource","resource":{"uri":"file:///project/notes.txt","mimeType":"text/plain","text":"The migration is ready"}},
                {"type":"resource_link","uri":"https://example.org/migration","name":"migration","mimeType":"text/html"}
            ]}}),
        json!({"type":"McpToolCall","id":"binary-resource","server":"docs","tool":"download",
            "arguments":{},"status":"completed","result":{"content":[
                {"type":"resource","resource":{"uri":"file:///project/diagram.png","mimeType":"image/png","blob":"OPAQUE_RESOURCE_BODY"}}
            ]}}),
        json!({"type":"McpToolCall","id":"inline-resource","server":"docs","tool":"download",
            "arguments":{},"status":"completed","result":{"content":[
                {"type":"resource_link","uri":"data:image/png;base64,OPAQUE_RESOURCE_URI","name":"diagram"}
            ]}}),
    ]);
    for compact in [false, true] {
        let conversation = scan(&items, compact);
        assert_eq!(conversation.messages.len(), items.len() * 2);
        for (index, expected) in structured.iter().enumerate() {
            let message = result(&conversation, &format!("structured-{index}"));
            if let Some(text) = expected.as_str() {
                assert_eq!(message.content, text);
            } else {
                assert_eq!(
                    serde_json::from_str::<Value>(&message.content).unwrap(),
                    *expected
                );
            }
        }
        assert_eq!(
            result(&conversation, "resources").content,
            "The migration is ready\n[Resource: https://example.org/migration]"
        );
        assert_eq!(
            result(&conversation, "binary-resource").content,
            "[Resource: file:///project/diagram.png]"
        );
        assert_eq!(
            result(&conversation, "inline-resource").content,
            "[Resource]"
        );
        assert_eq!(
            tool_count(&conversation),
            u32::try_from(items.len()).unwrap()
        );
    }
}

#[test]
fn empty_terminal_tool_outcomes_keep_failure_decline_and_exit_statuses() {
    let items = vec![
        json!({"type":"CommandExecution","id":"success","command":["true"],"cwd":"/project",
            "parsed_cmd":[],"source":"agent","status":"completed","aggregated_output":"","exit_code":0}),
        json!({"type":"CommandExecution","id":"failed","command":["false"],"cwd":"/project",
            "parsed_cmd":[],"source":"agent","status":"failed","aggregated_output":"","exit_code":7}),
        json!({"type":"CommandExecution","id":"declined","command":["deploy"],"cwd":"/project",
            "parsed_cmd":[],"source":"agent","status":"declined"}),
        json!({"type":"DynamicToolCall","id":"dynamic-failed","namespace":"checks","tool":"validate",
            "arguments":{},"status":"completed","content_items":[],"success":false}),
        json!({"type":"McpToolCall","id":"mcp-failed","server":"checks","tool":"validate",
            "arguments":{},"status":"completed","result":{"content":[],"isError":true}}),
        json!({"type":"McpToolCall","id":"mcp-error","server":"checks","tool":"validate",
            "arguments":{},"status":"failed","error":{"message":"Validation service unavailable"}}),
        json!({"type":"FileChange","id":"patch-declined","changes":{
            "/project/settings.txt":{"type":"update","unified_diff":"@@ -1 +1 @@\n-old\n+new"}
        },"status":"declined","stdout":"","stderr":""}),
        json!({"type":"DynamicToolCall","id":"in-progress","tool":"wait",
            "arguments":{},"status":"in_progress","content_items":[]}),
        json!({"type":"McpToolCall","id":"unknown-status","server":"checks","tool":"wait",
            "arguments":{},"status":"future_status","result":{"content":[]}}),
    ];
    for compact in [false, true] {
        let conversation = scan(&items, compact);
        assert_eq!(conversation.messages.len(), items.len() + 7);
        for (id, expected) in [
            ("success", "[Tool execution completed (exit code 0)]"),
            ("failed", "[Tool execution failed (exit code 7)]"),
            ("declined", "[Tool execution declined]"),
            ("dynamic-failed", "[Tool execution failed]"),
            ("mcp-failed", "[Tool execution failed]"),
            ("mcp-error", "Validation service unavailable"),
            ("patch-declined", "[Tool execution declined]"),
        ] {
            let message = result(&conversation, id);
            assert_eq!(message.content, expected);
            assert_eq!(message.extra["cass"]["call_id"], id);
            assert!(message.invocations.is_empty());
        }
        assert_eq!(
            result(&conversation, "failed").extra["cass"]["completed_item"]["exit_code"],
            7
        );
        assert_eq!(
            result(&conversation, "declined").extra["cass"]["completed_item"]["status"],
            "declined"
        );
        assert_eq!(
            tool_count(&conversation),
            u32::try_from(items.len()).unwrap()
        );
    }
}
