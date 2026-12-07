//! Project only documented, user-visible Alma UIMessage parts. Attachment URLs,
//! provider extensions, binary parts and approval payloads do not enter extra.
use crate::{NormalizedInvocation, NormalizedMessage};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct UiMessage<'a> {
    role: String,
    #[serde(default, borrow)]
    parts: Vec<&'a serde_json::value::RawValue>,
}

#[derive(Deserialize)]
struct PartType {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct TextPart {
    text: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilePart {
    filename: Option<String>,
    media_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolPart {
    tool_call_id: Option<String>,
    input: Option<Value>,
    raw_input: Option<Value>,
    output: Option<Value>,
    error_text: Option<String>,
}

fn is_data_uri(text: &str) -> bool {
    text.trim_start()
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("data:"))
}

// Tool arguments and outputs may themselves contain a UI attachment. Keep the
// non-binary structure so a command or filename next to the URI remains usable.
fn scrub_data_uris(value: &mut Value) {
    match value {
        Value::String(text) if is_data_uri(text) => *text = "[attachment]".to_owned(),
        Value::Object(object) => {
            object.retain(|key, _| !is_data_uri(key));
            object.values_mut().for_each(scrub_data_uris);
        }
        Value::Array(items) => items.iter_mut().for_each(scrub_data_uris),
        _ => {}
    }
}

fn render_value(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

fn render_tool(
    name: &str,
    part: ToolPart,
    lines: &mut Vec<String>,
    calls: &mut Vec<NormalizedInvocation>,
) {
    let mut arguments = part.input.or(part.raw_input);
    if let Some(value) = &mut arguments {
        scrub_data_uris(value);
        lines.push(format!("[Tool: {name}] {}", render_value(value)));
    } else {
        lines.push(format!("[Tool: {name}]"));
    }
    calls.push(NormalizedInvocation {
        kind: "tool".into(),
        name: name.to_owned(),
        raw_name: None,
        call_id: part.tool_call_id,
        arguments,
    });
    if let Some(mut output) = part.output {
        scrub_data_uris(&mut output);
        lines.push(format!("[Tool result: {name}] {}", render_value(&output)));
    }
    if let Some(error) = part.error_text.filter(|s| !s.is_empty() && !is_data_uri(s)) {
        lines.push(format!("[Tool error: {name}] {error}"));
    }
}

pub(super) fn render(raw: &str) -> serde_json::Result<Option<NormalizedMessage>> {
    let message: UiMessage = serde_json::from_str(raw)?;
    if !matches!(
        message.role.as_str(),
        "user" | "assistant" | "system" | "tool"
    ) {
        return Ok(None);
    }
    let mut lines = Vec::new();
    let mut calls = Vec::new();
    for raw_part in message.parts {
        // Unknown extension payloads can use arbitrary fields and types.
        // Only decode fields for the part kinds that Alma projects.
        let PartType { kind } = serde_json::from_str(raw_part.get())?;
        match kind.as_str() {
            "text" | "reasoning" => {
                let part: TextPart = serde_json::from_str(raw_part.get())?;
                if let Some(text) = part.text.filter(|s| !s.trim().is_empty()) {
                    lines.push(if kind == "reasoning" {
                        format!("[Thinking] {text}")
                    } else {
                        text
                    });
                }
            }
            "file" => {
                let part: FilePart = serde_json::from_str(raw_part.get())?;
                let name = part
                    .filename
                    .as_deref()
                    .filter(|s| !s.trim().is_empty() && !is_data_uri(s))
                    .unwrap_or("attachment");
                let mime = part
                    .media_type
                    .as_deref()
                    .filter(|s| !s.trim().is_empty() && !is_data_uri(s));
                lines.push(mime.map_or_else(
                    || format!("[file:{name}]"),
                    |m| format!("[file:{name} ({m})]"),
                ));
            }
            kind if message.role == "assistant" && kind.starts_with("tool-") => {
                let name = kind["tool-".len()..].trim();
                if !name.is_empty() {
                    render_tool(
                        name,
                        serde_json::from_str(raw_part.get())?,
                        &mut lines,
                        &mut calls,
                    );
                }
            }
            _ => {}
        }
    }
    if lines.is_empty() {
        return Ok(None);
    }
    let count = calls.len();
    crate::connectors::utils::unwrap_skill_invocations(&mut calls);
    Ok(Some(NormalizedMessage {
        idx: 0,
        role: message.role,
        author: None,
        created_at: None,
        content: lines.join("\n"),
        extra: json!({"cass":{"tool_call_count":count}}),
        invocations: calls,
        snippets: vec![],
    }))
}
