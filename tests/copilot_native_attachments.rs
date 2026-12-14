//! Native Copilot user attachments survive flat JSON and append-log replay.
#![cfg(feature = "connectors")]

use std::fs;

use franken_agent_detection::{
    Connector, CopilotConnector, NormalizedConversation, ScanContext, ScanRoot,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const TIMESTAMP: i64 = 1_790_000_000_123;

fn request(id: &str, message: Value, variables: Value) -> Value {
    json!({
        "requestId": id,
        "timestamp": TIMESTAMP,
        "message": message,
        "variableData": {"variables": variables}
    })
}

fn session(requests: Vec<Value>) -> Value {
    json!({
        "version": 3,
        "sessionId": "attachment-history",
        "responderUsername": "GitHub Copilot",
        "requesterUsername": "Ada",
        "requests": requests
    })
}

fn scan_raw(suffix: &str, raw: &str) -> Vec<NormalizedConversation> {
    let directory = TempDir::new().unwrap();
    let store = directory.path().join("chatSessions");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join(format!("attachments.{suffix}")), raw).unwrap();
    let ctx = ScanContext::with_roots(
        directory.path().join("unrelated-data"),
        vec![ScanRoot::local(store)],
        None,
    );
    CopilotConnector::new().scan(&ctx).unwrap()
}

fn scan(suffix: &str, session: &Value) -> NormalizedConversation {
    let stored = if suffix == "jsonl" {
        json!({"kind": 0, "v": session})
    } else {
        session.clone()
    };
    let mut conversations = scan_raw(suffix, &format!("{stored}\n"));
    assert_eq!(conversations.len(), 1);
    conversations.remove(0)
}

#[test]
fn image_only_requests_remain_searchable_without_copying_image_bytes() {
    let input = session(vec![request(
        "image-request",
        json!({"text": ""}),
        json!([{
            "kind": "image",
            "id": "provider-id",
            "name": "failure.png",
            "mimeType": "image/png",
            "value": {"$base64": "BINARY_PAYLOAD_MUST_NOT_BE_COPIED"},
            "references": [{"uri": "https://private.invalid/reference"}],
            "_meta": {"opaque": "provider-metadata"}
        }]),
    )]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        assert_eq!(
            conversation.external_id.as_deref(),
            Some("attachment-history")
        );
        assert_eq!(conversation.messages.len(), 1);
        let row = &conversation.messages[0];
        assert_eq!(row.idx, 0);
        assert_eq!(row.role, "user");
        assert_eq!(row.author.as_deref(), Some("Ada"));
        assert_eq!(row.created_at, Some(TIMESTAMP));
        assert_eq!(row.content, "[image: failure.png (image/png)]");
        assert_eq!(conversation.title.as_deref(), Some(row.content.as_str()));
        assert_eq!(row.extra["request_id"], "image-request");
        assert_eq!(
            row.extra["cass"]["attachments"],
            json!([{
                "type": "image",
                "variable_index": 0,
                "name": "failure.png",
                "mimeType": "image/png"
            }])
        );
        let serialized = serde_json::to_string(&conversation).unwrap();
        for excluded in [
            "BINARY_PAYLOAD",
            "private.invalid",
            "provider-metadata",
            "provider-id",
            "$base64",
        ] {
            assert!(!serialized.contains(excluded), "{excluded}");
        }
    }
}

#[test]
fn mixed_prompts_keep_attachment_order_and_paste_code_exactly_once() {
    let code = "fn answer() -> usize {\n    42\n}";
    let input = session(vec![request(
        "mixed-request",
        json!({"parts": [{"text": "Explain "}, {"text": "these changes."}]}),
        json!([
            {"kind": "implicit", "name": "active editor", "value": "IMPLICIT_CONTEXT"},
            {
                "kind": "paste", "id": "paste-id", "name": "answer.rs",
                "code": code, "value": code, "language": "rust", "pastedLines": "1-3",
                "fileName": "legacy.rs",
                "copiedFrom": {"uri": {"scheme": "file", "path": "/private/source.rs"}},
                "_meta": {"commandId": "untrusted.command"}
            },
            {
                "kind": "image", "name": "diagram", "mimeType": "image/svg+xml",
                "isURL": true, "value": "https://private.invalid/image.svg"
            },
            {
                "kind": "file", "name": "notes.md",
                "value": {"scheme": "file", "path": "/private/content.md"},
                "references": [{"value": "FILE_CONTENT_NOT_AVAILABLE"}]
            },
            {
                "kind": "directory", "name": "src",
                "value": {"scheme": "file", "path": "/private/source"}
            }
        ]),
    )]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        assert_eq!(conversation.messages.len(), 1);
        assert_eq!(
            conversation.title.as_deref(),
            Some("Explain these changes.")
        );
        let row = &conversation.messages[0];
        assert_eq!(
            row.content,
            format!(
                "Explain these changes.\n\n[paste: answer.rs (rust)]\n{code}\n\n\
                 [image: diagram (image/svg+xml)]\n\n[file: notes.md]\n\n[directory: src]"
            )
        );
        assert_eq!(row.content.matches(code).count(), 1);
        let descriptors = row.extra["cass"]["attachments"].as_array().unwrap();
        assert_eq!(
            descriptors
                .iter()
                .map(|entry| entry["variable_index"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(descriptors[0]["language"], "rust");
        assert!(!row.extra.to_string().contains("fn answer"));
        for excluded in [
            "IMPLICIT_CONTEXT",
            "/private",
            "private.invalid",
            "FILE_CONTENT_NOT_AVAILABLE",
            "untrusted.command",
            "paste-id",
            "legacy.rs",
        ] {
            assert!(!row.content.contains(excluded), "{excluded}");
            assert!(!row.extra.to_string().contains(excluded), "{excluded}");
        }
        assert!(row.extra.to_string().len() < 600);
    }
}

#[test]
fn authored_prompt_titles_take_precedence_over_earlier_attachment_only_turns() {
    let input = session(vec![
        request(
            "image-first",
            json!(""),
            json!([{"kind": "image", "name": "before.png", "value": []}]),
        ),
        request(
            "question-later",
            json!("Why does the login fail?\nFollow-up details."),
            json!([]),
        ),
    ]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].content, "[image: before.png]");
        assert_eq!(conversation.messages[1].idx, 1);
        assert_eq!(
            conversation.title.as_deref(),
            Some("Why does the login fail?")
        );
        for field in ["customTitle", "computedTitle"] {
            let mut titled = input.clone();
            titled[field] = json!("Saved session title");
            assert_eq!(
                scan(suffix, &titled).title.as_deref(),
                Some("Saved session title")
            );
        }
    }
}

#[test]
fn visibility_flags_hide_attachments_with_their_owning_prompt() {
    let mut requests = Vec::new();
    for (index, field) in ["hiddenFromTranscript", "isHidden", "shouldBeRemovedOnSend"]
        .into_iter()
        .enumerate()
    {
        let mut row = request(
            &format!("hidden-{index}"),
            json!("HIDDEN_PROMPT"),
            json!([{"kind": "paste", "code": "HIDDEN_ATTACHMENT", "name": "hidden.rs"}]),
        );
        row["response"] = json!([{"value": "HIDDEN_RESPONSE"}]);
        row[field] = if field == "shouldBeRemovedOnSend" {
            json!({})
        } else {
            json!(true)
        };
        requests.push(row);
    }
    let mut prompt_hidden = request(
        "hidden-prompt",
        json!("HIDDEN_PROMPT"),
        json!([{"kind": "image", "name": "HIDDEN_ATTACHMENT", "value": [1, 2]}]),
    );
    prompt_hidden["requestHiddenFromTranscript"] = json!(true);
    prompt_hidden["response"] = json!([{"value": "Visible answer"}]);
    requests.push(prompt_hidden);
    requests.push(request(
        "visible-image",
        Value::Null,
        json!([{"kind": "image", "name": "visible.png", "value": [1, 2]}]),
    ));
    let input = session(requests);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].content, "Visible answer");
        assert_eq!(conversation.messages[1].content, "[image: visible.png]");
        assert_eq!(conversation.messages[1].idx, 1);
        assert_eq!(conversation.title.as_deref(), Some("[image: visible.png]"));
        assert!(
            !serde_json::to_string(&conversation)
                .unwrap()
                .contains("HIDDEN")
        );
    }
}

#[test]
fn omission_states_remain_visible_without_claiming_context_was_processed() {
    let input = session(vec![request(
        "omissions",
        json!(""),
        json!([
            {"kind": "image", "name": "included", "omittedState": 0},
            {"kind": "image", "name": "partial", "omittedState": 1},
            {"kind": "paste", "name": "omitted.rs", "code": "saved_but_omitted();", "omittedState": 2},
            {"kind": "image", "name": "over-limit", "omittedState": 3},
            {"kind": "file", "name": "future-state", "omittedState": 99},
            {"kind": "file", "name": "invalid-state", "omittedState": {"private": "OPAQUE_STATE"}}
        ]),
    )]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        let row = &conversation.messages[0];
        assert!(row.content.contains("[image: included]"));
        assert!(
            row.content
                .contains("[image: partial; partially omitted from model context]")
        );
        assert!(
            row.content
                .contains("[paste: omitted.rs; omitted from model context]\nsaved_but_omitted();")
        );
        assert!(
            row.content
                .contains("[image: over-limit; omitted from model context: image limit]")
        );
        assert_eq!(
            row.content
                .matches("model context inclusion unknown")
                .count(),
            2
        );
        assert_eq!(row.content.matches("saved_but_omitted();").count(), 1);
        let descriptors = row.extra["cass"]["attachments"].as_array().unwrap();
        for (index, expected) in [0, 1, 2, 3, 99].into_iter().enumerate() {
            assert_eq!(descriptors[index]["omitted_state"], json!(expected));
        }
        assert_eq!(descriptors[5]["omitted_state"], "unknown");
        assert!(!row.extra.to_string().contains("OPAQUE_STATE"));
        assert!(!row.extra.to_string().contains("saved_but_omitted"));
    }
}

#[test]
fn malformed_and_unknown_variables_do_not_become_prompt_text() {
    let input = session(vec![request(
        "untrusted-variables",
        json!("Keep the authored question."),
        json!([
            null, 7, {},
            {"kind": "generic", "name": "GENERIC_CONTEXT", "value": "GENERIC_VALUE"},
            {"kind": "implicit", "name": "IMPLICIT_CONTEXT", "value": "IMPLICIT_VALUE"},
            {"kind": "promptFile", "name": "PROMPT_CONTEXT", "value": "PROMPT_VALUE"},
            {"kind": "future", "name": "FUTURE_CONTEXT", "value": "FUTURE_VALUE"},
            {"kind": "paste", "name": "broken", "code": {"private": "OPAQUE_CODE"}, "value": "DO_NOT_FALL_BACK"},
            {"kind": "paste", "fileName": "legacy.txt", "code": "Legacy pasted text", "value": "DO_NOT_COPY_VALUE"},
            {"kind": "image", "name": {"private": "OPAQUE_NAME"}, "mimeType": ["OPAQUE_MIME"], "value": [1, 2]}
        ]),
    )]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        let row = &conversation.messages[0];
        assert_eq!(
            row.content,
            "Keep the authored question.\n\n[paste: broken; text unavailable]\n\n\
             [paste: legacy.txt]\nLegacy pasted text\n\n[image]"
        );
        let descriptors = row.extra["cass"]["attachments"].as_array().unwrap();
        assert_eq!(descriptors.len(), 3);
        assert_eq!(descriptors[0]["variable_index"], 7);
        assert_eq!(descriptors[0]["text_available"], false);
        assert_eq!(descriptors[1]["variable_index"], 8);
        assert_eq!(descriptors[2]["variable_index"], 9);
        let serialized = serde_json::to_string(&conversation).unwrap();
        for excluded in ["_CONTEXT", "_VALUE", "OPAQUE_", "DO_NOT_"] {
            assert!(!serialized.contains(excluded), "{excluded}");
        }

        let missing = session(vec![request(
            "missing",
            json!("Ordinary prompt"),
            Value::Null,
        )]);
        let unchanged = scan(suffix, &missing);
        assert_eq!(unchanged.messages[0].content, "Ordinary prompt");
        assert!(unchanged.messages[0].extra.get("cass").is_none());
    }
}

#[test]
fn attachment_labels_are_bounded_and_payload_references_stay_out_of_extras() {
    let input = session(vec![request(
        "bounded",
        json!("Labels"),
        json!([
            {"kind": "image", "name": format!("\u{202e}{}\n", "界".repeat(4_000)), "mimeType": "image/png\nEVIL"},
            {"kind": "image", "name": "(data:image/png;base64,OPAQUE_BYTES)", "mimeType": "image/png"},
            {"kind": "file", "name": "https://private.invalid/document"},
            {"kind": "directory", "name": "\u{2066}src\u{2069}"},
            {"kind": "paste", "name": "pasted", "code": "", "language": "javascript\nOPAQUE_LANGUAGE", "value": "OPAQUE_VALUE"}
        ]),
    )]);
    for suffix in ["json", "jsonl"] {
        let conversation = scan(suffix, &input);
        let row = &conversation.messages[0];
        let descriptors = row.extra["cass"]["attachments"].as_array().unwrap();
        assert_eq!(
            descriptors[0]["name"].as_str().unwrap().chars().count(),
            120
        );
        assert!(descriptors[0].get("mimeType").is_none());
        assert!(descriptors[1].get("name").is_none());
        assert!(descriptors[2].get("name").is_none());
        assert_eq!(descriptors[3]["name"], "src");
        assert!(descriptors[4].get("language").is_none());
        assert!(row.extra.to_string().len() < 1_000);
        let serialized = serde_json::to_string(&conversation).unwrap();
        for excluded in [
            "OPAQUE_",
            "private.invalid",
            "EVIL",
            "\u{202e}",
            "\u{2066}",
            "\u{2069}",
        ] {
            assert!(!serialized.contains(excluded), "{excluded}");
        }
    }
}

#[test]
fn append_log_variable_updates_are_projected_from_the_final_request_state() {
    let initial = session(vec![request("updated", json!(""), json!([]))]);
    let entries = [
        json!({"kind": 0, "v": initial}),
        json!({
            "kind": 2, "k": ["requests", 0, "variableData", "variables"],
            "v": [{"kind": "image", "name": "late.png", "value": {"$base64": "OPAQUE_IMAGE"}}]
        }),
        json!({
            "kind": 1, "k": ["requests", 0, "variableData", "variables", 0, "omittedState"],
            "v": 3
        }),
    ];
    let raw = entries
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let conversations = scan_raw("jsonl", &raw);
    assert_eq!(conversations.len(), 1);
    let row = &conversations[0].messages[0];
    assert_eq!(
        row.content,
        "[image: late.png; omitted from model context: image limit]"
    );
    assert_eq!(row.extra["cass"]["attachments"][0]["omitted_state"], 3);
    assert!(!row.extra.to_string().contains("OPAQUE_IMAGE"));
}
