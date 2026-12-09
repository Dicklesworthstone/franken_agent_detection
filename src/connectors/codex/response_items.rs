//! Native Responses tool activity that has no generic content field.
//!
//! Contract: openai/codex c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec,
//! protocol/src/models.rs, core/src/tools/context.rs, and tools/src/responses_api.rs.
//! Hosted web IDs identify response items. Shell item IDs and call IDs are
//! distinct; optional call IDs for shell and tool search must stay absent.

use serde_json::{Map, Value, json};

use crate::types::{NormalizedInvocation, NormalizedMessage};

fn label<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn string_array(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|text| !text.is_empty())
        .collect()
}

fn web_detail(action: &Value) -> String {
    match label(action, "type") {
        Some("search") => label(action, "query")
            .into_iter()
            .chain(string_array(&action["queries"]))
            .collect::<Vec<_>>()
            .join("\n"),
        Some("open_page") => label(action, "url").unwrap_or_default().to_owned(),
        Some("find_in_page") => [label(action, "url"), label(action, "pattern")]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_description(tool: &Value, namespace: Option<&str>) -> Option<String> {
    if !matches!(label(tool, "type"), Some("function" | "custom")) {
        return None;
    }
    let name = label(tool, "name")?;
    let name = namespace.map_or_else(
        || name.to_owned(),
        |namespace| format!("{namespace}.{name}"),
    );
    Some(match label(tool, "description") {
        Some(description) => format!("{name}\n{description}"),
        None => name,
    })
}

/// `LoadableToolSpec` contains function declarations or one namespace layer.
// Nested parameter schemas and unknown future declarations are not prose.
fn search_output(payload: &Value) -> String {
    let mut descriptions = Vec::new();
    for tool in payload["tools"].as_array().into_iter().flatten() {
        if label(tool, "type") == Some("namespace") {
            let Some(namespace) = label(tool, "name") else {
                continue;
            };
            let title = match label(tool, "description") {
                Some(description) => format!("{namespace}\n{description}"),
                None => namespace.to_owned(),
            };
            descriptions.push(title);
            descriptions.extend(
                tool["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|child| tool_description(child, Some(namespace))),
            );
        } else if let Some(description) = tool_description(tool, None) {
            descriptions.push(description);
        } else if let Some(error) = tool
            .as_str()
            .filter(|text| text.starts_with("failed to serialize tool_search output:"))
        {
            // This is the writer's explicit serialization-error representation.
            descriptions.push(error.to_owned());
        }
    }
    descriptions.join("\n\n")
}

fn metadata(record: &Value, compact: bool, tool_count: u32) -> Value {
    let payload = &record["payload"];
    let mut native = Map::new();
    for key in ["type", "id", "call_id", "status", "execution"] {
        if let Some(value) = label(payload, key) {
            native.insert(key.to_owned(), Value::from(value));
        }
    }
    if let Some(action) = label(&payload["action"], "type") {
        native.insert("action_type".to_owned(), Value::from(action));
    }
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        native.insert("returned_items".to_owned(), Value::from(tools.len()));
    }
    let mut extra = if compact {
        super::CodexConnector::compact_message_extra(record)
    } else {
        record.clone()
    };
    if !extra["cass"].is_object() {
        extra["cass"] = json!({});
    }
    extra["cass"]["response_item"] = Value::Object(native);
    extra["cass"]["tool_call_count"] = Value::from(tool_count);
    extra
}

fn invocation(
    record: &Value,
    created_at: Option<i64>,
    compact: bool,
    name: &str,
    call_id: Option<&str>,
    arguments: Option<Value>,
    detail: &str,
) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: "assistant".to_owned(),
        author: None,
        created_at,
        content: if detail.is_empty() {
            format!("[Tool: {name}]")
        } else {
            format!("[Tool: {name}]\n{detail}")
        },
        extra: metadata(record, compact, 1),
        invocations: vec![NormalizedInvocation {
            kind: "tool".to_owned(),
            name: name.to_owned(),
            raw_name: None,
            call_id: call_id.map(str::to_owned),
            arguments,
        }],
        snippets: Vec::new(),
    }
}

/// These are messages delivered by another agent, not sampled output from the
/// active model. Keep the sender/recipient even when raw extras are compacted.
pub(super) fn is_agent_message(message: &NormalizedMessage) -> bool {
    message.extra["cass"]["response_item"]["type"] == "agent_message"
        || message.extra["cass"]["record_type"] == "inter_agent_communication"
}

/// Older histories store an entire delivery in one record. The modern writer
/// emits a trigger flag followed by the addressed agent_message itself.
pub(super) fn standalone_mail(
    payload: &Value,
    created_at: Option<i64>,
) -> Option<NormalizedMessage> {
    let sender = label(payload, "author")?;
    let recipient = label(payload, "recipient")?;
    // Encrypted content takes precedence in the producer's model projection.
    let encrypted = payload["encrypted_content"].is_string();
    let content = if encrypted {
        "[Encrypted agent message content]"
    } else {
        payload["content"]
            .as_str()
            .filter(|s| !s.trim().is_empty())?
    };
    let mut delivery = json!({
        "author": sender, "recipient": recipient, "content_complete": !encrypted,
        "other_recipients": string_array(&payload["other_recipients"]),
    });
    if let Some(flag) = payload["trigger_turn"].as_bool() {
        delivery["trigger_turn"] = Value::Bool(flag);
    }
    Some(NormalizedMessage {
        idx: 0,
        role: "assistant".to_owned(),
        author: Some(sender.to_owned()),
        created_at,
        content: content.to_owned(),
        extra: json!({"cass":{"record_type":"inter_agent_communication",
            "inter_agent_communication": delivery, "tool_call_count": 0}}),
        invocations: Vec::new(),
        snippets: Vec::new(),
    })
}

fn agent_message(
    record: &Value,
    created_at: Option<i64>,
    compact: bool,
) -> Option<NormalizedMessage> {
    let payload = &record["payload"];
    let sender = label(payload, "author")?;
    let recipient = label(payload, "recipient")?;
    let mut parts = Vec::new();
    let mut complete = true;
    for part in payload.get("content")?.as_array()? {
        match (
            label(part, "type"),
            part.get("text").and_then(Value::as_str),
        ) {
            (Some("input_text"), Some(text)) => parts.push(text),
            (Some("encrypted_content"), _) if label(part, "encrypted_content").is_some() => {
                parts.push("[Encrypted agent message content]");
                complete = false;
            }
            _ => complete = false,
        }
    }
    let content = parts.join("\n");
    if content.trim().is_empty() {
        return None;
    }
    let mut extra = metadata(record, compact || !complete, 0);
    let native = &mut extra["cass"]["response_item"];
    native["author"] = Value::from(sender);
    native["recipient"] = Value::from(recipient);
    native["content_complete"] = Value::from(complete);
    Some(NormalizedMessage {
        idx: 0,
        role: "assistant".to_owned(),
        author: Some(sender.to_owned()),
        created_at,
        content,
        extra,
        invocations: Vec::new(),
        snippets: Vec::new(),
    })
}

pub(super) fn parse(
    record: &Value,
    created_at: Option<i64>,
    compact: bool,
) -> Option<NormalizedMessage> {
    let payload = &record["payload"];
    let message = match label(payload, "type") {
        Some("agent_message") => return agent_message(record, created_at, compact),
        Some("web_search_call") => invocation(
            record,
            created_at,
            compact,
            "web_search",
            label(payload, "id"),
            payload
                .get("action")
                .filter(|action| !action.is_null())
                .cloned(),
            &web_detail(&payload["action"]),
        ),
        Some("image_generation_call") => {
            let prompt = label(payload, "revised_prompt");
            // The result is encoded image data. Only retain native identity,
            // status and the readable prompt, including for small rollouts.
            invocation(
                record,
                created_at,
                true,
                "image_generation",
                label(payload, "id"),
                prompt.map(|text| json!({"revised_prompt": text})),
                prompt.unwrap_or_default(),
            )
        }
        Some("local_shell_call") => {
            let action = &payload["action"];
            let detail = if label(action, "type") == Some("exec") {
                string_array(&action["command"]).join(" ")
            } else {
                String::new()
            };
            invocation(
                record,
                created_at,
                compact,
                "local_shell",
                label(payload, "call_id"),
                payload
                    .get("action")
                    .filter(|action| !action.is_null())
                    .cloned(),
                &detail,
            )
        }
        Some("tool_search_call") => {
            let arguments = &payload["arguments"];
            let detail = label(arguments, "query").map_or_else(
                || string_array(&arguments["paths"]).join("\n"),
                str::to_owned,
            );
            invocation(
                record,
                created_at,
                compact,
                "tool_search",
                label(payload, "call_id"),
                payload.get("arguments").cloned(),
                &detail,
            )
        }
        Some("tool_search_output") => NormalizedMessage {
            idx: 0,
            role: "tool".to_owned(),
            author: Some("tool_search".to_owned()),
            created_at,
            // A completed search with no matches is still a real result row.
            content: search_output(payload),
            extra: metadata(record, compact, 0),
            invocations: Vec::new(),
            snippets: Vec::new(),
        },
        _ => return None,
    };
    Some(message)
}

/// Raw Responses function calls and their results are shared by the original
/// rollout writers and the later timestamped response_item envelopes.
pub(super) fn function(
    record: Value,
    created_at: Option<i64>,
    compact: bool,
) -> Option<NormalizedMessage> {
    let payload = &record["payload"];
    let (role, content, invocations, compact) = match label(payload, "type")? {
        "function_call" | "custom_tool_call" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let mut calls = vec![NormalizedInvocation {
                kind: "tool".into(),
                name: name.to_owned(),
                raw_name: None,
                call_id: payload
                    .get("call_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                arguments: super::parse_tool_call_arguments(payload),
            }];
            super::unwrap_skill_invocations(&mut calls);
            ("assistant", format!("[Tool: {name}]"), calls, compact)
        }
        "function_call_output" | "custom_tool_call_output" => {
            let output = &payload["output"];
            let (text, media_only) =
                super::response_content(output.get("content").unwrap_or(output));
            if text.trim().is_empty() {
                return None;
            }
            ("tool", text, Vec::new(), compact || media_only)
        }
        _ => return None,
    };
    Some(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: None,
        created_at,
        content,
        extra: if compact {
            super::CodexConnector::compact_message_extra(&record)
        } else {
            record
        },
        invocations,
        snippets: Vec::new(),
    })
}
