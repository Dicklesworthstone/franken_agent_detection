//! The original TS CLI saved {session, items}. Rust CLI v0.2–v0.20
//! wrote the session metadata as a bare first record followed by ResponseItems.
//! Producer sources: openai/codex rust-v0.2.0 codex-cli/src/utils/storage/save-rollout.ts
//! and rust-v0.20.0 codex-rs/core/src/{rollout,models}.rs.

use serde_json::{Value, json};

use super::{
    CodexConnector, NormalizedMessage, extract_invocations_from_content_blocks, parse_timestamp,
    response_content, response_items, unwrap_skill_invocations,
};

pub(super) fn is_header(value: &Value) -> bool {
    value.get("type").is_none()
        && value.get("record_type").is_none()
        && value.get("id").and_then(Value::as_str).is_some_and(|id| {
            id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
        && value.get("timestamp").and_then(parse_timestamp).is_some()
}

pub(super) fn is_response(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some(
            "message"
                | "reasoning"
                | "local_shell_call"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
        )
    )
}

pub(super) fn message(item: Value, compact: bool) -> Option<NormalizedMessage> {
    let created_at = item.get("timestamp").and_then(parse_timestamp);
    match item["type"].as_str() {
        Some(
            "function_call"
            | "function_call_output"
            | "custom_tool_call"
            | "custom_tool_call_output"
            | "local_shell_call",
        ) => {
            // Move the payload into the same shape consumed by the Responses parser.
            let mut record = json!({"type":"response_item"});
            record["payload"] = item;
            if record["payload"]["type"] == "local_shell_call" {
                let mut message = response_items::parse(&record, created_at, compact)?;
                // The original Chat Completions backend used id in place of
                // call_id. Modern Responses shell IDs use separate namespaces.
                if let Some(call) = message.invocations.first_mut()
                    && call.call_id.is_none()
                {
                    call.call_id = record["payload"]["id"].as_str().map(str::to_owned);
                }
                Some(message)
            } else {
                let call_id = record["payload"]["call_id"].as_str().map(str::to_owned);
                let mut message = response_items::function(record, created_at, compact)?;
                if message.role == "tool"
                    && let Some(id) = call_id
                {
                    message.extra["cass"]["call_id"] = id.into();
                }
                Some(message)
            }
        }
        Some("reasoning") => {
            // Only displayable text belongs in history. Provider ciphertext
            // and unknown fields can be much larger than the summary itself.
            let text = [("summary", "summary_text"), ("content", "reasoning_text")]
                .into_iter()
                .flat_map(|(field, kind)| {
                    item[field]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(move |block| {
                            (block["type"] == kind)
                                .then(|| block["text"].as_str())
                                .flatten()
                        })
                })
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                return None;
            }
            Some(NormalizedMessage {
                idx: 0,
                role: "assistant".into(),
                author: Some("reasoning".into()),
                created_at,
                content: text,
                extra: json!({"cass":{"item_id":item["id"].as_str()}}),
                invocations: Vec::new(),
                snippets: Vec::new(),
            })
        }
        _ => {
            // Older single-document fixtures also use untagged role/content rows.
            let role = item
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("agent")
                .to_owned();
            let (text, media_only) = response_content(&item["content"]);
            if text.trim().is_empty() {
                return None;
            }
            let mut invocations = extract_invocations_from_content_blocks(&item["content"]);
            unwrap_skill_invocations(&mut invocations);
            Some(NormalizedMessage {
                idx: 0,
                role,
                author: None,
                created_at,
                content: text,
                extra: if compact || media_only {
                    CodexConnector::compact_message_extra(&item)
                } else {
                    item
                },
                invocations,
                snippets: Vec::new(),
            })
        }
    }
}
