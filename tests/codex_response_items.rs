//! Raw built-in tool records, pinned to openai/codex
//! c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec:
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/protocol/src/models.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/core/src/event_mapping.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/core/src/tools/context.rs
//! https://github.com/openai/codex/blob/c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec/codex-rs/tools/src/responses_api.rs
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{Read, Write};

use franken_agent_detection::{
    CodexConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, extract_codex_tokens,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const THREAD: &str = "01980000-0000-7000-8000-000000000002";

fn session() -> Value {
    json!({"type":"session_meta","payload":{
        "id":THREAD,"cwd":"/project","model_provider":"openai"
    }})
}

fn turn(id: &str) -> Value {
    json!({"type":"turn_context","payload":{"turn_id":id,"model":"gpt-5.3"}})
}

fn raw(payload: Value) -> Value {
    json!({"type":"response_item","timestamp":"2025-12-18T11:33:22Z","payload":payload})
}

fn completed(turn: &str, item: Value) -> Value {
    json!({"type":"event_msg","timestamp":"2025-12-18T11:33:22Z","payload":{
        "type":"item_completed","thread_id":THREAD,"turn_id":turn,"item":item,
        "completed_at_ms":1_766_057_602_000_i64
    }})
}

fn scan(records: &[Value], compact: bool) -> NormalizedConversation {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-native-tools.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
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

#[test]
fn raw_only_history_keeps_hosted_search_shell_and_discovered_tools() {
    let records = [
        session(),
        turn("turn-a"),
        raw(
            json!({"type":"web_search_call","id":"ws-query","status":"completed",
            "action":{"type":"search","queries":["Rust async APIs","Rust stable releases"]}}),
        ),
        raw(
            json!({"type":"web_search_call","id":"ws-open","status":"completed",
            "action":{"type":"open_page","url":"https://example.com/manual"}}),
        ),
        raw(
            json!({"type":"web_search_call","id":"ws-find","status":"completed",
            "action":{"type":"find_in_page","url":"https://example.com/manual","pattern":"ownership"}}),
        ),
        raw(
            json!({"type":"local_shell_call","id":"legacy-shell","call_id":null,
            "status":"completed","action":{"type":"exec","command":["sh","-c","printf hello"],
            "timeout_ms":1000,"working_directory":"/project","env":{"LANG":"C"},"user":null}}),
        ),
        raw(
            json!({"type":"local_shell_call","id":"shell-item","call_id":"shell-call",
            "status":"completed","action":{"type":"exec","command":["pwd"],
            "timeout_ms":null,"working_directory":"/project","env":null,"user":null}}),
        ),
        raw(
            json!({"type":"tool_search_call","id":"search-item","call_id":"search-call",
            "status":"completed","execution":"client","arguments":{"query":"repository search","limit":2}}),
        ),
        raw(
            json!({"type":"tool_search_output","id":"search-output","call_id":"search-call",
            "status":"completed","execution":"client","tools":[
                {"type":"function","name":"lookup","description":"Look up a repository",
                    "parameters":{"type":"object","description":"OPAQUE_PARAMETER_SCHEMA"}},
                {"type":"namespace","name":"repo","description":"Repository tools","tools":[
                    {"type":"function","name":"read","description":"Read repository content"},
                    {"type":"custom","name":"patch","description":"Apply a text patch",
                        "format":{"type":"text","description":"OPAQUE_TOOL_FORMAT"}}
                ]}
            ]}),
        ),
        raw(json!({"type":"tool_search_call","id":null,"call_id":null,
            "status":"completed","execution":"server","arguments":{"paths":["crm"]}})),
        raw(
            json!({"type":"tool_search_output","id":"unlinked-output","call_id":null,
            "status":"completed","execution":"server","tools":[]}),
        ),
    ];
    for compact in [false, true] {
        let conversation = scan(&records, compact);
        let messages = &conversation.messages;
        assert_eq!(messages.len(), 9);
        assert!(messages[0].content.contains("Rust async APIs"));
        assert!(messages[0].content.contains("Rust stable releases"));
        assert!(messages[1].content.contains("https://example.com/manual"));
        assert!(messages[2].content.contains("ownership"));
        assert_eq!(messages[3].invocations[0].name, "local_shell");
        assert!(messages[3].invocations[0].call_id.is_none());
        assert!(messages[3].extra["cass"].get("call_id").is_none());
        assert_eq!(messages[3].extra["cass"]["item_id"], "legacy-shell");
        assert_eq!(
            messages[3].invocations[0].arguments.as_ref().unwrap()["env"]["LANG"],
            "C"
        );
        assert_eq!(
            messages[4].invocations[0].call_id.as_deref(),
            Some("shell-call")
        );
        assert_eq!(messages[4].extra["cass"]["item_id"], "shell-item");
        assert_eq!(messages[5].invocations[0].name, "tool_search");
        assert_eq!(
            messages[5].invocations[0].arguments.as_ref().unwrap()["limit"],
            2
        );
        assert_eq!(messages[6].role, "tool");
        assert_eq!(messages[6].author.as_deref(), Some("tool_search"));
        assert_eq!(messages[6].extra["cass"]["call_id"], "search-call");
        assert!(messages[6].content.contains("lookup\nLook up a repository"));
        assert!(
            messages[6]
                .content
                .contains("repo.read\nRead repository content")
        );
        assert!(
            messages[6]
                .content
                .contains("repo.patch\nApply a text patch")
        );
        assert!(messages[6].invocations.is_empty());
        assert!(messages[7].invocations[0].call_id.is_none());
        assert!(messages[7].content.contains("crm"));
        assert_eq!(messages[8].role, "tool");
        assert!(messages[8].content.is_empty());
        assert!(messages[8].extra["cass"].get("call_id").is_none());
        assert_eq!(messages[8].extra["cass"]["item_id"], "unlinked-output");
        assert_eq!(
            messages[8].extra["cass"]["response_item"]["returned_items"],
            0
        );
        assert!(
            messages
                .iter()
                .all(|message| !message.content.contains("OPAQUE_"))
        );
        let counts: Vec<_> = messages
            .iter()
            .map(|message| {
                extract_tokens_for_agent("codex", &message.extra, &message.content, &message.role)
                    .tool_call_count
            })
            .collect();
        assert_eq!(counts, [1, 1, 1, 1, 1, 1, 0, 1, 0]);
        if compact {
            assert!(
                messages
                    .iter()
                    .all(|message| message.extra.get("payload").is_none())
            );
            assert!(
                !messages[6]
                    .extra
                    .to_string()
                    .contains("OPAQUE_PARAMETER_SCHEMA")
            );
        }
    }
}

#[test]
fn hosted_web_and_shell_coalesce_with_completed_items_in_both_orders() {
    let raw_web = raw(json!({"type":"web_search_call","id":"shared-web",
        "status":"completed","action":{"type":"search","query":"Rust"}}));
    let web = completed(
        "turn-a",
        json!({"type":"WebSearch","id":"shared-web",
        "query":"Rust","action":{"type":"search","query":"Rust"}}),
    );
    let raw_shell = raw(
        json!({"type":"local_shell_call","id":"shell-item","call_id":"shell-a",
        "status":"completed","action":{"type":"exec","command":["pwd"],
        "working_directory":"/project","timeout_ms":1000,"env":null,"user":null}}),
    );
    let shell = completed(
        "turn-a",
        json!({"type":"CommandExecution","id":"shell-a",
        "command":["pwd"],"cwd":"/project","parsed_cmd":[],"source":"agent",
        "status":"completed","aggregated_output":"/project","exit_code":0}),
    );
    let output = raw(json!({"type":"function_call_output","id":"shell-output",
        "call_id":"shell-a","output":"/project"}));
    for raw_first in [false, true] {
        for compact in [false, true] {
            let mut records = vec![
                session(),
                turn("turn-a"),
                // A hosted web item ID is not this unrelated tool's call ID.
                raw(
                    json!({"type":"function_call","id":"independent-fc","call_id":"shared-web",
                    "name":"independent_tool","arguments":"{}"}),
                ),
            ];
            if raw_first {
                records.extend([
                    raw_web.clone(),
                    web.clone(),
                    raw_shell.clone(),
                    output.clone(),
                    shell.clone(),
                ]);
            } else {
                records.extend([
                    web.clone(),
                    raw_web.clone(),
                    shell.clone(),
                    raw_shell.clone(),
                    output.clone(),
                ]);
            }
            let conversation = scan(&records, compact);
            assert_eq!(conversation.messages.len(), 4);
            let names: Vec<_> = conversation
                .messages
                .iter()
                .flat_map(|message| message.invocations.iter().map(|call| call.name.as_str()))
                .collect();
            assert_eq!(names, ["independent_tool", "web_search", "local_shell"]);
            let shell = conversation
                .messages
                .iter()
                .find(|message| {
                    message
                        .invocations
                        .first()
                        .is_some_and(|call| call.name == "local_shell")
                })
                .unwrap();
            assert_eq!(
                shell.invocations[0].arguments.as_ref().unwrap()["timeout_ms"],
                1000
            );
            let output = conversation
                .messages
                .iter()
                .find(|message| message.role == "tool")
                .unwrap();
            assert_eq!(output.content, "/project");
            assert_eq!(output.extra["cass"]["call_id"], "shell-a");
            assert!(output.invocations.is_empty());
            let count = conversation
                .messages
                .iter()
                .map(|message| {
                    extract_tokens_for_agent(
                        "codex",
                        &message.extra,
                        &message.content,
                        &message.role,
                    )
                    .tool_call_count
                })
                .sum::<u32>();
            assert_eq!(count, 3);
        }
    }
}

#[test]
fn optional_and_unknown_fields_keep_activity_without_blob_text_or_invented_links() {
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            raw(
                json!({"type":"web_search_call","id":null,"status":{"secret":"OPAQUE_STATUS"},
            "action":{"type":"future_action","text":"OPAQUE_ACTION"}}),
            ),
            raw(
                json!({"type":"web_search_call","id":"no-action","status":"in_progress","action":null}),
            ),
            raw(
                json!({"type":"tool_search_output","id":"result-id","call_id":null,
            "status":"completed","execution":"server",
            "tools":[{"type":"future_definition","text":"OPAQUE_DEFINITION"}]}),
            ),
        ],
        true,
    );
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.messages[0].content, "[Tool: web_search]");
    assert!(conversation.messages[0].invocations[0].call_id.is_none());
    assert!(
        conversation.messages[0].extra["cass"]["response_item"]
            .get("status")
            .is_none()
    );
    assert_eq!(conversation.messages[1].content, "[Tool: web_search]");
    assert!(conversation.messages[1].invocations[0].arguments.is_none());
    assert_eq!(conversation.messages[2].role, "tool");
    assert!(conversation.messages[2].content.is_empty());
    assert!(
        conversation.messages[2].extra["cass"]
            .get("call_id")
            .is_none()
    );
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| !message.content.contains("OPAQUE_"))
    );
}

#[test]
fn equal_hosted_ids_in_different_turns_and_repeated_idless_searches_are_preserved() {
    let web = |turn| {
        completed(
            turn,
            json!({"type":"WebSearch","id":"same-id",
        "query":"same query","action":{"type":"search","query":"same query"}}),
        )
    };
    let raw_web = || {
        raw(json!({"type":"web_search_call","id":"same-id",
        "action":{"type":"search","query":"same query"}}))
    };
    let server = || {
        raw(json!({"type":"tool_search_call","id":null,"call_id":null,
        "execution":"server","arguments":{"paths":["crm"]}}))
    };
    let conversation = scan(
        &[
            session(),
            turn("turn-a"),
            raw_web(),
            web("turn-a"),
            turn("turn-b"),
            web("turn-b"),
            raw_web(),
            server(),
            server(),
        ],
        false,
    );
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(conversation.messages[0].extra["cass"]["turn_id"], "turn-a");
    assert_eq!(conversation.messages[1].extra["cass"]["turn_id"], "turn-b");
    assert!(conversation.messages[2..].iter().all(|message| {
        message.invocations[0].name == "tool_search" && message.invocations[0].call_id.is_none()
    }));
}

#[test]
fn public_raw_token_extraction_counts_native_calls_but_never_search_results() {
    for kind in ["web_search_call", "local_shell_call", "tool_search_call"] {
        let payload = json!({"type":kind,"call_id":null});
        for record in [payload.clone(), raw(payload)] {
            let usage = extract_codex_tokens(&record);
            assert!(usage.has_tool_calls);
            assert_eq!(usage.tool_call_count, 1);
            assert_eq!(usage.input_tokens, None);
            assert_eq!(usage.output_tokens, None);
        }
    }
    let output = json!({"type":"tool_search_output","call_id":null,"tools":[]});
    for record in [output.clone(), raw(output)] {
        let usage = extract_codex_tokens(&record);
        assert!(!usage.has_tool_calls);
        assert_eq!(usage.tool_call_count, 0);
    }
}

#[test]
fn raw_media_only_prompts_and_tool_returns_survive_without_copying_asset_bodies() {
    let records = [
        session(),
        turn("turn-a"),
        raw(
            json!({"type":"message","role":"user","id":"prompt","content":[
                {"type":"input_image","image_url":"data:image/png;base64,OPAQUE_IMAGE"},
                {"type":"input_audio","file_id":"OPAQUE_FILE_ID"}
            ]}),
        ),
        raw(
            json!({"type":"function_call_output","call_id":"preview","output":[
                {"type":"input_image","file_id":"OPAQUE_FILE_ID"},
                {"type":"encrypted_content","encrypted_content":"OPAQUE_ENCRYPTED"}
            ]}),
        ),
        raw(
            json!({"type":"custom_tool_call_output","call_id":"tts","output":{"content":[
                {"type":"input_audio","audio_url":"data:audio/wav;base64,OPAQUE_AUDIO"}
            ]}}),
        ),
        raw(json!({"type":"message","role":"user","content":[
            {"type":"input_text","text":"Compare these images"},
            {"type":"input_image","file_id":"file-1"}
        ]})),
        raw(json!({"type":"message","role":"user","content":[
            {"type":"input_audio","image_url":"malformed"},
            {"type":"encrypted_content","encrypted_content":"opaque"}
        ]})),
    ];
    for compact in [false, true] {
        let conversation = scan(&records, compact);
        let messages = &conversation.messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "[Image]\n[Audio]");
        assert_eq!(messages[0].extra["cass"]["item_id"], "prompt");
        assert_eq!(messages[1].role, "tool");
        assert_eq!(messages[1].content, "[Image]");
        assert_eq!(messages[1].extra["cass"]["call_id"], "preview");
        assert_eq!(messages[2].content, "[Audio]");
        assert_eq!(messages[2].extra["cass"]["call_id"], "tts");
        assert_eq!(messages[3].content, "Compare these images");
        for message in &messages[..3] {
            assert!(message.invocations.is_empty());
            assert!(!serde_json::to_string(message).unwrap().contains("OPAQUE"));
        }
    }
}

#[test]
fn hosted_image_generation_replays_once_and_keeps_its_item_id_namespace() {
    let image = raw(
        json!({"type":"image_generation_call","id":"ig-one","status":"completed",
        "revised_prompt":"Draw a tower","result":"OPAQUE_IMAGE_DATA"}),
    );
    let projected = completed(
        "turn-a",
        json!({"type":"ImageGeneration","id":"ig-one",
        "status":"completed","revised_prompt":"Draw a tower","result":"OPAQUE_IMAGE_DATA",
        "saved_path":"/history/tower.png"}),
    );
    assert_eq!(extract_codex_tokens(&image).tool_call_count, 1);
    for compact in [false, true] {
        for views in [
            vec![image.clone()],
            vec![image.clone(), projected.clone()],
            vec![projected.clone(), image.clone()],
        ] {
            let mut records = vec![
                session(),
                turn("turn-a"),
                raw(
                    json!({"type":"function_call","call_id":"ig-one","name":"independent",
                    "arguments":"{}"}),
                ),
            ];
            records.extend(views);
            records.push(raw(
                json!({"type":"image_generation_call","id":null,"status":"in_progress",
                "result":"","revised_prompt":null}),
            ));
            let conversation = scan(&records, compact);
            assert_eq!(conversation.messages.len(), 3);
            let generated = &conversation.messages[1];
            assert_eq!(generated.invocations.len(), 1);
            let invocation = &generated.invocations[0];
            assert_eq!(invocation.name, "image_generation");
            assert_eq!(invocation.call_id.as_deref(), Some("ig-one"));
            assert_eq!(
                invocation.arguments.as_ref().unwrap()["revised_prompt"],
                "Draw a tower"
            );
            assert_eq!(
                generated.extra["cass"]["response_item"]["status"],
                "completed"
            );
            assert_eq!(generated.content, "[Tool: image_generation]\nDraw a tower");
            assert!(
                !serde_json::to_string(generated)
                    .unwrap()
                    .contains("OPAQUE_IMAGE_DATA")
            );
            assert_eq!(extract_codex_tokens(&generated.extra).tool_call_count, 1);
            let idless = &conversation.messages[2];
            assert_eq!(idless.content, "[Tool: image_generation]");
            assert_eq!(idless.invocations[0].call_id, None);
        }
    }
}

#[test]
fn inter_agent_mail_preserves_addressing_and_plaintext_without_model_attribution() {
    let mail = |id, parts| {
        raw(json!({"type":"agent_message","id":id,
        "author":"worker-a","recipient":"coordinator","content":parts}))
    };
    let count = |n| {
        json!({"type":"event_msg","payload":{"type":"token_count",
        "input_tokens":n,"output_tokens":2}})
    };
    let records = [
        session(),
        turn("turn-a"),
        raw(json!({"type":"message","role":"assistant","id":"reply","content":"Local reply"})),
        count(10),
        mail(
            "mail-1",
            json!([{"type":"input_text","text":"Verified the migration."},
                             {"type":"input_text","text":"Two tables changed."}]),
        ),
        count(12),
        mail(
            "mail-2",
            json!([{"type":"input_text","text":"Forwarded job"},
            {"type":"encrypted_content","encrypted_content":"OPAQUE_MAIL_BODY"}]),
        ),
        mail(
            "mail-3",
            json!([{"type":"encrypted_content","encrypted_content":"OPAQUE_MAIL_BODY"}]),
        ),
        mail(
            "mail-4",
            json!([{"type":"future_body","text":"OPAQUE_FUTURE"}]),
        ),
    ];
    for compact in [false, true] {
        let conversation = scan(&records, compact);
        assert_eq!(conversation.messages.len(), 4);
        let reply = &conversation.messages[0];
        assert_eq!(extract_codex_tokens(&reply.extra).input_tokens, Some(12));
        let mail = &conversation.messages[1..];
        assert_eq!(
            mail[0].content,
            "Verified the migration.\nTwo tables changed."
        );
        assert_eq!(
            mail[1].content,
            "Forwarded job\n[Encrypted agent message content]"
        );
        assert_eq!(mail[2].content, "[Encrypted agent message content]");
        for (index, message) in mail.iter().enumerate() {
            let native = &message.extra["cass"]["response_item"];
            assert_eq!(native["recipient"], "coordinator");
            assert_eq!(native["content_complete"], index == 0);
            assert_eq!(message.role, "assistant");
            assert_eq!(message.author.as_deref(), Some("worker-a"));
            assert!(message.invocations.is_empty());
            let usage = extract_codex_tokens(&message.extra);
            assert!(usage.model_name.is_none());
            assert!(usage.provider.is_none());
            assert!(usage.input_tokens.is_none());
            assert!(!serde_json::to_string(message).unwrap().contains("OPAQUE"));
        }
    }
}

#[test]
fn standalone_and_paired_agent_deliveries_keep_the_sender_and_trigger() {
    // openai/codex@464d46e4 history/src/tests.rs and
    // core/src/session/mail_publication_tests.rs (the newer two-record writer).
    let standalone = |id, text| {
        json!({"type":"inter_agent_communication","payload":{
            "id":id, "author":"/root/worker", "recipient":"/root", "other_recipients":["/root/reviewer"],
            "content":text, "trigger_turn":true
        }})
    };
    let flag = |trigger| json!({"type":"inter_agent_communication_metadata","payload":{"trigger_turn":trigger}});
    let paired = |id| {
        raw(
            json!({"type":"agent_message","id":id,"author":"/root/worker","recipient":"/root",
        "content":[{"type":"input_text","text":"Repeat"}]}),
        )
    };
    let mut sealed = standalone("sealed", "UNEXPECTED_PLAINTEXT");
    sealed["payload"]["encrypted_content"] = json!("CIPHERTEXT");
    let records = [
        session(),
        turn("turn-a"),
        raw(json!({"type":"message","role":"assistant","id":"local","content":"Local reply"})),
        standalone("first", "Repeat"),
        sealed,
        flag(false),
        paired("second"),
        flag(true),
        json!({"type":"event_msg","payload":{"type":"unknown"}}),
        paired("third"),
        json!({"type":"event_msg","payload":{"type":"token_count","input_tokens":11,"output_tokens":2}}),
    ];
    for compact in [false, true] {
        let conv = scan(&records, compact);
        assert_eq!(conv.messages.len(), 5);
        assert_eq!(
            extract_codex_tokens(&conv.messages[0].extra).input_tokens,
            Some(11)
        );
        let mail = &conv.messages[1..];
        assert_eq!(mail[0].content, "Repeat");
        let receipt = &mail[0].extra["cass"]["inter_agent_communication"];
        assert_eq!(receipt["trigger_turn"], true);
        assert_eq!(receipt["recipient"], "/root");
        assert_eq!(receipt["other_recipients"], json!(["/root/reviewer"]));
        assert_eq!(mail[0].extra["cass"]["item_id"], "first");
        assert_eq!(mail[0].extra["cass"]["turn_id"], "turn-a");
        assert_eq!(mail[1].content, "[Encrypted agent message content]");
        let normalized = serde_json::to_string(&mail[1]).unwrap();
        assert!(!normalized.contains("CIPHERTEXT"));
        assert!(!normalized.contains("UNEXPECTED_PLAINTEXT"));
        assert_eq!(
            mail[2].extra["cass"]["response_item"]["trigger_turn"],
            false
        );
        assert!(
            mail[3].extra["cass"]["response_item"]
                .get("trigger_turn")
                .is_none()
        );
        for msg in mail {
            assert_eq!(msg.author.as_deref(), Some("/root/worker"));
            assert_eq!(msg.role, "assistant");
            let usage = extract_codex_tokens(&msg.extra);
            assert!(usage.input_tokens.is_none());
            assert!(usage.model_name.is_none());
        }
    }
}
