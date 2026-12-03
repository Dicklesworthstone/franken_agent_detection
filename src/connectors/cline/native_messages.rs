//! Projection of Cline/Roo UI rows and their Anthropic-shaped API history.
//!
//! UI `tool` rows contain serialized ClineSayTool payloads, not API blocks.
//! Their display names and arguments are preserved without pretending to
//! reconstruct an API call ID or reverse the producer's many-to-one mapping.

use serde_json::{Value, json};

use crate::connectors::utils::{
    extract_content_part, extract_invocations_from_content_blocks, unwrap_skill_invocations,
};
use crate::types::NormalizedInvocation;

pub(super) struct Projection<'a> {
    pub role: &'a str,
    pub content: String,
    pub invocations: Vec<NormalizedInvocation>,
}

pub(super) fn project<'a>(item: &Value, original_role: &'a str) -> Projection<'a> {
    let body = item
        .get("content")
        .or_else(|| item.get("text"))
        .or_else(|| item.get("message"));
    let mut content = body.map(render_content).unwrap_or_default();
    let subtype = ui_subtype(item);

    // Current Roo writes completed compaction summaries beside `text`, which
    // is deliberately undefined. Do not treat an in-progress empty row as a
    // summary or recursively harvest unrelated metadata.
    if subtype == Some("condense_context") {
        append_distinct(
            &mut content,
            item.pointer("/contextCondense/summary")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
    }

    // Cline's reasoning UI keeps identical text/reasoning copies. Roo API
    // histories also preserve plain reasoning and OpenRouter detail blocks
    // outside the regular body; encrypted details are never rendered.
    let mut reasoning = String::new();
    for key in ["reasoning", "reasoning_content"] {
        if let Some(text) = item.get(key).and_then(Value::as_str) {
            append_distinct(&mut reasoning, text);
        }
    }
    if let Some(details) = item.get("reasoning_details").and_then(Value::as_array) {
        for detail in details {
            match detail.get("type").and_then(Value::as_str) {
                Some("reasoning.text") => append_distinct(
                    &mut reasoning,
                    detail
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                Some("reasoning.summary") => append_distinct(
                    &mut reasoning,
                    detail
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                ),
                _ => {}
            }
        }
    }
    let is_reasoning = item.get("type").and_then(Value::as_str) == Some("reasoning");
    if is_reasoning {
        append_distinct(
            &mut reasoning,
            &item.get("summary").map(render_content).unwrap_or_default(),
        );
    }
    if !reasoning.trim().is_empty() && reasoning.trim() != content.trim() {
        append_distinct(&mut reasoning, &content);
        content = reasoning;
    }

    // Anthropic transports tool results in user envelopes. A mixed envelope
    // still contains user input, so only wholly tool-result messages change
    // speaker. Keep the original envelope untouched in raw extra.
    let pure_results = body.and_then(Value::as_array).is_some_and(|blocks| {
        !blocks.is_empty()
            && blocks
                .iter()
                .all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    });
    let role = if (original_role == "user" && pure_results)
        || (item.get("role").and_then(Value::as_str).is_none() && subtype == Some("command_output"))
    {
        "tool"
    } else if is_reasoning && item.get("role").and_then(Value::as_str).is_none() {
        "assistant"
    } else {
        original_role
    };

    let mut invocations = body.map_or_else(Vec::new, extract_invocations_from_content_blocks);
    if subtype.is_some() && item.get("partial").and_then(Value::as_bool) == Some(true) {
        // Partial UI rows are unfinished display snapshots. Preserve their
        // text, but wait for the completed native row before reporting a call.
        invocations.clear();
    } else if invocations.is_empty() && role == "assistant" {
        invocations.extend(ui_invocation(item, subtype));
    }
    unwrap_skill_invocations(&mut invocations);

    Projection {
        role,
        content,
        invocations,
    }
}

fn ui_subtype(item: &Value) -> Option<&str> {
    match item.get("type").and_then(Value::as_str) {
        Some("ask") => item.get("ask").and_then(Value::as_str),
        Some("say") => item.get("say").and_then(Value::as_str),
        _ => None,
    }
}

fn ui_invocation(item: &Value, subtype: Option<&str>) -> Option<NormalizedInvocation> {
    let text = item.get("text")?.as_str()?;
    let mut invocation = NormalizedInvocation {
        kind: "tool".to_owned(),
        name: String::new(),
        raw_name: None,
        call_id: None,
        arguments: None,
    };
    match subtype? {
        "tool" => {
            let payload: Value = serde_json::from_str(text).ok()?;
            let name = nonblank(payload.get("tool"))?;
            invocation.name = name.to_owned();
            // Cline explicitly maps skills to {tool:"useSkill",path:name}.
            if name == "useSkill"
                && let Some(skill) = nonblank(payload.get("path"))
            {
                invocation.kind = "skill".to_owned();
                invocation.name = skill.to_owned();
                invocation.raw_name = Some(name.to_owned());
            }
            invocation.arguments = Some(payload);
        }
        "command" => {
            // Completed SDK command rows combine the command and its output
            // with Cline's documented UI delimiter. Output remains searchable
            // in message.content; it must not become part of the command input.
            let command = if item.get("commandCompleted").and_then(Value::as_bool) == Some(true) {
                text.split_once("\nOutput:\n")
                    .map_or(text, |(command, _)| command)
            } else {
                text
            };
            if command.trim().is_empty() {
                return None;
            }
            invocation.name = "command".to_owned();
            invocation.arguments = Some(json!({"command": command}));
        }
        "use_mcp_server" => {
            let mut payload: Value = serde_json::from_str(text).ok()?;
            nonblank(payload.get("serverName"))?;
            match nonblank(payload.get("type"))? {
                "use_mcp_tool" => {
                    invocation.name = nonblank(payload.get("toolName"))?.to_owned();
                    invocation.raw_name = Some("use_mcp_tool".to_owned());
                    if let Some(arguments) = payload.get("arguments").and_then(Value::as_str)
                        && let Ok(parsed) = serde_json::from_str::<Value>(arguments)
                    {
                        payload["arguments"] = parsed;
                    }
                }
                "access_mcp_resource" => {
                    nonblank(payload.get("uri"))?;
                    invocation.name = "access_mcp_resource".to_owned();
                }
                _ => return None,
            }
            invocation.arguments = Some(payload);
        }
        _ => return None,
    }
    Some(invocation)
}

fn nonblank(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

fn append_distinct(content: &mut String, text: &str) {
    if text.trim().is_empty() || content.trim() == text.trim() {
        return;
    }
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(text);
}

fn render_content(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(blocks) = value.as_array() {
        // Preserve block order and intentional repeated text. Deduplication
        // applies only to known duplicate record-level reasoning fields.
        return blocks
            .iter()
            .map(render_content)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(text) = extract_content_part(value) {
        return text;
    }
    match value.get("type").and_then(Value::as_str) {
        Some("thinking") => value
            .get("thinking")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("summary_text") => value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("reasoning") => {
            let mut content = value
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            append_distinct(
                &mut content,
                &value.get("summary").map(render_content).unwrap_or_default(),
            );
            content
        }
        Some("tool_result") => {
            let mut content = value
                .get("content")
                .map(|result| {
                    if result.is_boolean() || result.is_number() {
                        result.to_string()
                    } else {
                        render_content(result)
                    }
                })
                .unwrap_or_default();
            if content.trim().is_empty() && nonblank(value.get("tool_use_id")).is_some() {
                content = if value.get("is_error").and_then(Value::as_bool) == Some(true) {
                    "[Tool error]"
                } else {
                    "[Empty tool result]"
                }
                .to_owned();
            }
            content
        }
        // Keep media-only results visible without indexing encoded bytes,
        // signed thinking, or opaque future provider payloads as readable text.
        Some("image") => "[Image]".to_owned(),
        Some("document") => "[Document]".to_owned(),
        _ => String::new(),
    }
}
