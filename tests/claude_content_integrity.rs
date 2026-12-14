//! Readable Claude content must survive both native envelopes and JSON snapshots.
#![cfg(feature = "connectors")]

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, NormalizedConversation, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const MODEL: &str = "claude-sonnet-4-5";
const COMPACT_BYTES: u64 = 32 * 1024 * 1024;

fn fixture(records: &[Value], jsonl: bool, compact: bool) -> (TempDir, ScanContext) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(if jsonl {
        "session.jsonl"
    } else {
        "session.json"
    });
    let content = if jsonl {
        let mut content = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        content.push('\n');
        content
    } else {
        json!({"messages": records}).to_string()
    };
    fs::write(&path, content).unwrap();
    if compact {
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        let written = file.metadata().unwrap().len();
        std::io::copy(
            &mut std::io::repeat(b' ').take(COMPACT_BYTES - written),
            &mut file,
        )
        .unwrap();
        file.flush().unwrap();
    }
    let ctx = ScanContext::with_roots(dir.path().join("state"), vec![ScanRoot::local(path)], None);
    (dir, ctx)
}

fn one_conversation(ctx: &ScanContext) -> NormalizedConversation {
    let mut conversations = ClaudeCodeConnector::new().scan(ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.remove(0)
}

fn usage() -> Value {
    json!({"input_tokens": 100, "output_tokens": 50,
        "cache_read_input_tokens": 20, "cache_creation_input_tokens": 5,
        "service_tier": "standard"})
}

fn reply(content: Value) -> Value {
    json!({"type": "assistant", "requestId": "req-1", "timestamp": 1_730_000_000_000_i64,
        "message": {"id": "reply-1", "role": "assistant", "model": MODEL,
            "usage": usage(), "content": content}})
}

#[test]
fn thinking_only_reply_keeps_readable_text_identity_and_usage_across_compaction() {
    // Anthropic's typed block exposes readable `thinking` separately from
    // opaque signatures: https://platform.claude.com/docs/en/build-with-claude/thinking
    let raw = reply(
        json!([{"type": "thinking", "thinking": "Check the boundary before reading.",
        "signature": "opaque-signature-must-not-be-indexed"}]),
    );
    for compact in [false, true] {
        let (_dir, ctx) = fixture(std::slice::from_ref(&raw), true, compact);
        let conversation = one_conversation(&ctx);
        assert_eq!(conversation.messages.len(), 1);
        let message = &conversation.messages[0];
        assert_eq!(message.role, "assistant");
        assert_eq!(message.idx, 0);
        assert_eq!(message.author.as_deref(), Some(MODEL));
        assert_eq!(message.created_at, Some(1_730_000_000_000));
        assert_eq!(
            message.content,
            "[Thinking] Check the boundary before reading."
        );
        assert!(message.invocations.is_empty());
        let extra = &message.extra;
        if compact {
            assert_eq!(extra["cass"]["message_id"], "reply-1");
            assert_eq!(extra["cass"]["request_id"], "req-1");
            assert!(!extra.to_string().contains("signature"));
            assert!(!extra.to_string().contains("Check the boundary"));
        } else {
            assert_eq!(extra, &raw);
        }
        let tokens = extract_tokens_for_agent(
            &conversation.agent_slug,
            extra,
            &message.content,
            &message.role,
        );
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.model_name.as_deref(), Some(MODEL));
        assert_eq!(tokens.total_tokens(), Some(175));
    }
}

#[test]
fn mixed_readable_blocks_keep_order_and_opaque_blocks_stay_out_of_search() {
    let raw = reply(json!([
        {"type": "text", "text": "First."},
        {"type": "thinking", "thinking": "Inspect the source.", "signature": "secret-one"},
        {"type": "tool_use", "name": "Read", "id": "call-1", "input": {"file_path": "/project/src/lib.rs"}},
        {"type": "thinking", "thinking": "The boundary is correct.", "signature": "secret-two"},
        {"type": "redacted_thinking", "data": "opaque-data", "thinking": "do not decode", "text": "not plain text"},
        {"type": "image", "text": "not a transcript", "source": {"data": "binary-data"}},
        {"type": "text", "text": "Done."}
    ]));
    let mut omitted = reply(json!([
        {"type": "thinking", "thinking": " ", "signature": "signature-only"},
        {"type": "redacted_thinking", "data": "redacted-only"}
    ]));
    // Opaque content without measured usage remains absent. A billable
    // opaque-only reply is retained separately as an empty accounting row.
    omitted["message"].as_object_mut().unwrap().remove("usage");
    let (_dir, ctx) = fixture(&[raw, omitted], true, false);
    let conversation = one_conversation(&ctx);
    assert_eq!(conversation.messages.len(), 1);
    let message = &conversation.messages[0];
    assert_eq!(
        message.content,
        concat!(
            "First.\n[Thinking] Inspect the source.\n",
            "[Tool: Read - /project/src/lib.rs]\n[Thinking] The boundary is correct.\nDone."
        )
    );
    assert_eq!(message.invocations.len(), 1);
    assert_eq!(message.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        message.invocations[0].arguments,
        Some(json!({"file_path": "/project/src/lib.rs"}))
    );
}

#[test]
fn json_snapshots_keep_tool_results_and_reply_metadata_across_compaction() {
    let rows = [
        json!({"role": "user", "content": "Read both files."}),
        json!({"role": "assistant", "id": "reply-1", "requestId": "req-1", "model": MODEL,
        "timestamp": 1_730_000_000_000_i64, "usage": usage(), "content": [
            {"type": "thinking", "thinking": "Compare both contents.", "signature": "opaque"},
            {"type": "tool_use", "name": "Read", "id": "call-1", "input": {"file_path": "/project/one"}},
            {"type": "tool_use", "name": "Read", "id": "call-2", "input": {"file_path": "/project/two"}}
        ]}),
        json!({"role": "user", "timestamp": 1_730_000_001_000_i64, "content": [
            {"type": "tool_result", "tool_use_id": "call-1", "is_error": false, "content": [
                {"type": "text", "text": "first file"},
                {"type": "image", "source": {"type": "base64", "data": "opaque-image"}}
            ]},
            {"type": "tool_result", "tool_use_id": "call-2", "is_error": true, "content": "file missing"}
        ]}),
    ];
    for compact in [false, true] {
        let (_dir, ctx) = fixture(&rows, false, compact);
        let conversation = one_conversation(&ctx);
        assert_eq!(conversation.messages.len(), 4);
        assert_eq!(conversation.title.as_deref(), Some("Read both files."));
        let assistant = &conversation.messages[1];
        assert_eq!(assistant.role, "assistant");
        assert_eq!(assistant.author.as_deref(), Some(MODEL));
        assert_eq!(assistant.invocations.len(), 2);
        assert!(
            assistant
                .content
                .starts_with("[Thinking] Compare both contents.")
        );
        let tokens = extract_tokens_for_agent(
            &conversation.agent_slug,
            &assistant.extra,
            &assistant.content,
            &assistant.role,
        );
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.model_name.as_deref(), Some(MODEL));
        assert_eq!(tokens.provider.as_deref(), Some("anthropic"));
        assert_eq!(tokens.service_tier.as_deref(), Some("standard"));
        assert_eq!(tokens.tool_call_count, 2);
        assert_eq!(tokens.total_tokens(), Some(175));
        if compact {
            assert_eq!(assistant.extra["cass"]["message_id"], "reply-1");
            assert_eq!(assistant.extra["cass"]["request_id"], "req-1");
            assert!(assistant.extra.to_string().len() < 512);
        } else {
            assert_eq!(assistant.extra, rows[1]);
        }
        for (index, text, id, is_error) in [
            (2, "first file", "call-1", false),
            (3, "file missing", "call-2", true),
        ] {
            let tool = &conversation.messages[index];
            assert_eq!(tool.idx, i64::try_from(index).unwrap());
            assert_eq!(tool.role, "tool");
            assert_eq!(tool.content, text);
            assert_eq!(tool.created_at, Some(1_730_000_001_000));
            assert_eq!(tool.extra["tool_use_id"], id);
            assert_eq!(tool.extra["is_error"], is_error);
            assert_eq!(tool.extra["source"], "tool_result");
            assert!(tool.invocations.is_empty());
            let tokens = extract_tokens_for_agent(
                &conversation.agent_slug,
                &tool.extra,
                &tool.content,
                &tool.role,
            );
            assert_eq!(tokens.tool_call_count, 0);
            assert_eq!(tokens.data_source, TokenDataSource::Estimated);
        }
    }
}

#[test]
fn source_boundaries_deliver_a_readable_thinking_only_session() {
    let raw = reply(
        json!([{"type": "thinking", "thinking": "A complete saved step.", "signature": "opaque"}]),
    );
    let (_dir, ctx) = fixture(&[raw], true, false);
    let connector = ClaudeCodeConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 1);
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let mut on_complete = |completion: &SourceCompletion| {
        completed.push((
            completion.source.source_path.clone(),
            completion.conversations_emitted,
        ));
        Ok(())
    };
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut on_complete),
            },
            &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(emitted.len(), 1);
    assert_eq!(
        emitted[0].messages[0].content,
        "[Thinking] A complete saved step."
    );
    assert_eq!(completed, [(discovered[0].source_path.clone(), 1)]);
}

#[test]
fn flat_snapshot_message_metadata_cannot_hide_content_or_usage() {
    let rows: Vec<_> = [Value::Null, json!("legacy metadata"), json!([])]
        .into_iter()
        .enumerate()
        .map(|(index, metadata)| {
            json!({"role": "assistant", "id": format!("reply-{index}"),
                "model": MODEL, "usage": usage(), "content": "Preserved flat reply.",
                "message": metadata})
        })
        .collect();
    for compact in [false, true] {
        let (_dir, ctx) = fixture(&rows, false, compact);
        let conversation = one_conversation(&ctx);
        assert_eq!(conversation.messages.len(), rows.len());
        for (index, message) in conversation.messages.iter().enumerate() {
            assert_eq!(message.role, "assistant");
            assert_eq!(message.content, "Preserved flat reply.");
            assert_eq!(message.author.as_deref(), Some(MODEL));
            let tokens = extract_tokens_for_agent(
                &conversation.agent_slug,
                &message.extra,
                &message.content,
                &message.role,
            );
            assert_eq!(tokens.data_source, TokenDataSource::Api);
            assert_eq!(tokens.model_name.as_deref(), Some(MODEL));
            assert_eq!(tokens.total_tokens(), Some(175));
            if compact {
                assert_eq!(
                    message.extra["cass"]["message_id"],
                    format!("reply-{index}")
                );
            } else {
                assert_eq!(message.extra, rows[index]);
            }
        }
    }
}

#[test]
fn outer_envelope_model_fallback_agrees_before_and_after_compaction() {
    let mut raw = reply(json!([{"type": "text", "text": "A wrapped reply."}]));
    raw["message"].as_object_mut().unwrap().remove("model");
    raw["model"] = json!(MODEL);
    for jsonl in [false, true] {
        for compact in [false, true] {
            let (_dir, ctx) = fixture(std::slice::from_ref(&raw), jsonl, compact);
            let conversation = one_conversation(&ctx);
            assert_eq!(conversation.messages.len(), 1);
            let message = &conversation.messages[0];
            assert_eq!(message.role, "assistant");
            assert_eq!(message.content, "A wrapped reply.");
            let tokens = extract_tokens_for_agent(
                &conversation.agent_slug,
                &message.extra,
                &message.content,
                &message.role,
            );
            assert_eq!(tokens.data_source, TokenDataSource::Api);
            assert_eq!(tokens.model_name.as_deref(), Some(MODEL));
            assert_eq!(tokens.provider.as_deref(), Some("anthropic"));
            assert_eq!(tokens.total_tokens(), Some(175));
            if compact {
                assert_eq!(message.extra["cass"]["model"], MODEL);
            } else {
                assert_eq!(message.extra, raw);
            }
        }
    }
}

#[test]
fn screenshot_prompts_and_structured_tool_results_keep_their_owners_without_payloads() {
    // Claude Code saves screenshots both in the Anthropic tool_result block and
    // sometimes in its toolUseResult envelope (anthropics/claude-code#67313).
    // The ToolSearch result follows the client tool_reference shape (#22455).
    let image = json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"binary-never-index"}});
    let reference = json!({"type":"tool_reference","tool_name":"mcp__project__lookup"});
    let rows = [
        json!({"type":"user","uuid":"prompt-uuid","timestamp": 1_730_000_000_000_i64,
            "message":{"role":"user","id":"image-prompt","content":[image, image]},
            "attachments":[{"data":"binary-never-index"}]}),
        reply(
            json!([{"type":"tool_use","id":"shot-1","name":"Screenshot","input":{}},
                     {"type":"tool_use","id":"search-1","name":"ToolSearch","input":{}}]),
        ),
        json!({"type":"user","timestamp":1_730_000_001_000_i64,"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"shot-1","is_error":false,"content":[image]},
            {"type":"tool_result","tool_use_id":"search-1","content":[reference,{"type":"text","text":"loaded"}]}
        ]},"toolUseResult":{"base64":"binary-never-index"}}),
        json!({"type":"user","uuid":"mixed-uuid","message":{"role":"user","content":[
            {"type":"text","text":"Here is the result."},image,
            {"type":"tool_result","tool_use_id":"shot-2","content":[{"type":"text","text":"partial"},image]}
        ]},"toolUseResult":{"again":"binary-never-index"}}),
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"image","source":{"type":"base64","data":""}},
            {"type":"tool_result","tool_use_id":"bad","content":[{"type":"tool_reference","tool_name":""}]}
        ]}}),
    ];

    for (jsonl, compact) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_dir, ctx) = fixture(&rows, jsonl, compact);
        let conversation = one_conversation(&ctx);
        let messages = &conversation.messages;
        let contents: Vec<_> = messages
            .iter()
            .map(|m| (m.role.as_str(), m.content.as_str()))
            .collect();
        assert_eq!(
            contents,
            [
                ("user", "[2 images]"),
                ("assistant", "[Tool: Screenshot]\n[Tool: ToolSearch]"),
                ("tool", "[Image]"),
                ("tool", "[Tool reference: mcp__project__lookup]\nloaded"),
                ("tool", "partial"),
                ("user", "Here is the result."),
            ]
        );
        assert_eq!(messages[0].created_at, Some(1_730_000_000_000));
        assert_eq!(messages[0].extra["image_count"], 2);
        assert_eq!(messages[0].extra["cass"]["message_id"], "image-prompt");
        assert_eq!(messages[0].extra["uuid"], "prompt-uuid");
        assert_eq!(messages[1].invocations.len(), 2);
        assert_eq!(messages[2].extra["tool_use_id"], "shot-1");
        assert_eq!(messages[2].extra["image_count"], 1);
        assert_eq!(messages[2].extra["is_error"], false);
        assert_eq!(messages[2].created_at, Some(1_730_000_001_000));
        assert_eq!(messages[3].extra["tool_use_id"], "search-1");
        assert!(messages[3].invocations.is_empty());
        assert_eq!(messages[4].extra["image_count"], 1);
        assert_eq!(messages[5].extra["image_count"], 1);
        for message in messages {
            assert!(!message.extra.to_string().contains("binary-never-index"));
        }
    }
}

#[test]
fn injected_context_stays_searchable_without_impersonating_a_user_prompt() {
    let turns = [
        json!({"type":"user","isCompactSummary":true,"message":{"role":"user","content":"Prior work summary"}}),
        json!({"type":"user","isMeta":true,"message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"call-1","content":"Tool output"},
            {"type":"text","text":"Injected context"}
        ]}}),
        json!({"type":"user","isMeta":false,"message":{"role":"user","content":"My actual question"}}),
    ];
    for jsonl in [true, false] {
        for compact in [false, true] {
            let (_temp, ctx) = fixture(&turns, jsonl, compact);
            let conversation = one_conversation(&ctx);
            assert_eq!(conversation.title.as_deref(), Some("My actual question"));
            let turns: Vec<_> = conversation
                .messages
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect();
            assert_eq!(
                turns,
                [
                    ("system", "Prior work summary"),
                    ("tool", "Tool output"),
                    ("system", "Injected context"),
                    ("user", "My actual question"),
                ]
            );
            assert_eq!(conversation.messages[1].extra["tool_use_id"], "call-1");
        }
    }
}

#[test]
fn native_renames_take_precedence_over_generated_session_titles() {
    let mut records = vec![
        json!({"type":"user","message":{"role":"user","content":"First prompt"}}),
        json!({"type":"ai-title","aiTitle":"Generated name"}),
    ];
    let title = |records: &[Value]| {
        let (_temp, ctx) = fixture(records, true, false);
        one_conversation(&ctx).title.unwrap()
    };
    assert_eq!(title(&records), "Generated name");
    records.push(json!({"type":"custom-title","customTitle":"First rename"}));
    records.push(json!({"type":"custom-title","customTitle":"My final name"}));
    records.push(json!({"type":"ai-title","aiTitle":"Later generated name"}));
    assert_eq!(title(&records), "My final name");
    records.push(json!({"type":"custom-title","customTitle":""}));
    assert_eq!(title(&records), "Later generated name");
}

#[test]
fn assistant_server_tool_activity_preserves_links_order_and_usage_without_opaque_payloads() {
    // Claude Code #63553 records a call and result in independent assistant rows.
    let search = reply(json!([
        {"type":"text","text":"Look this up."},
        {"type":"tool_use","name":"Read","id":"client-1","input":{"file_path":"notes"}},
        {"type":"server_tool_use","name":"web_search","id":"search-1","input":{"query":"palette"}},
        {"type":"web_search_tool_result","tool_use_id":"search-1","content":[
            {"type":"web_search_result","title":"Color reference","url":"https://example.org/colors","encrypted_content":"opaque-payload"}]},
        {"type":"text","text":"Done."}
    ]));
    let advisor =
        reply(json!([{"type":"server_tool_use","name":"advisor","id":"advisor-1","input":{}}]));
    let advice = reply(
        json!([{"type":"advisor_tool_result","tool_use_id":"advisor-1","content":{"type":"advisor_result","text":"Use the second palette."}}]),
    );
    let private = reply(
        json!([{"type":"advisor_tool_result","tool_use_id":"advisor-2","content":{"type":"advisor_redacted_result","encrypted_content":"opaque-payload"}}]),
    );
    let fetched = reply(
        json!([{"type":"web_fetch_tool_result","tool_use_id":"fetch-1","content":{"type":"web_fetch_result","url":"https://example.org/doc","content":{"type":"document","title":"Reference","source":{"type":"base64","data":"opaque-payload"}}}}]),
    );
    let error = reply(
        json!([{"type":"web_search_tool_result","tool_use_id":"search-2","content":{"type":"web_search_tool_result_error","error_code":"max_uses_exceeded"}}]),
    );
    let rows = [search, advisor, advice, private, fetched, error];
    for (jsonl, compact) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_dir, ctx) = fixture(&rows, jsonl, compact);
        let conv = one_conversation(&ctx);
        assert_eq!(conv.messages.len(), 6);
        let search = &conv.messages[0];
        assert_eq!(
            search.content,
            "Look this up.\n[Tool: Read - notes]\n[Tool: web_search] palette\nColor reference\nhttps://example.org/colors\nDone."
        );
        assert_eq!(search.invocations.len(), 2);
        assert_eq!(search.invocations[1].name, "web_search");
        assert_eq!(search.invocations[1].call_id.as_deref(), Some("search-1"));
        assert_eq!(
            search.invocations[1].arguments.as_ref().unwrap()["query"],
            "palette"
        );
        let usage = extract_tokens_for_agent(
            &conv.agent_slug,
            &search.extra,
            &search.content,
            &search.role,
        );
        assert_eq!(usage.tool_call_count, 2);
        assert_eq!(usage.total_tokens(), Some(175));
        assert_eq!(
            search.extra["cass"]["server_tool_results"][0],
            json!({"type":"web_search_tool_result","block_index":3,"tool_use_id":"search-1"})
        );
        assert_eq!(conv.messages[1].invocations[0].name, "advisor");
        assert_eq!(conv.messages[2].content, "Use the second palette.");
        assert_eq!(
            conv.messages[2].extra["cass"]["server_tool_results"][0]["tool_use_id"],
            "advisor-1"
        );
        assert_eq!(conv.messages[3].content, "[Redacted advisor result]");
        assert_eq!(
            conv.messages[4].content,
            "https://example.org/doc\nReference"
        );
        assert_eq!(conv.messages[5].content, "[Tool error: max_uses_exceeded]");
        for msg in &conv.messages {
            assert!(!msg.content.contains("opaque-payload"));
            assert!(!msg.extra.to_string().contains("opaque-payload"));
            assert_eq!(msg.extra["cass"]["message_id"], "reply-1");
        }
    }
}
