//! Normalize the AI-SDK messages in Grok's active model context.

mod attachments;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::connectors::cursor::prompt;
use crate::connectors::utils::unwrap_skill_invocations;
use crate::types::{NormalizedInvocation, NormalizedMessage};

fn message(role: &str, content: String) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: None,
        created_at: None,
        content,
        extra: json!({}),
        invocations: Vec::new(),
        snippets: Vec::new(),
    }
}

fn environment(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<user_info>") && text.ends_with("</user_info>")
}

fn generated_context(text: &str) -> bool {
    let text = text.trim();
    [
        "system-reminder",
        "system_reminder",
        "manually_attached_skills",
    ]
    .iter()
    .any(|tag| text.starts_with(&format!("<{tag}>")) && text.ends_with(&format!("</{tag}>")))
        || text.starts_with("Your conversation was summarized due to context constraints.")
}

fn user_text(text: &str, has_query: bool, out: &mut Vec<NormalizedMessage>) {
    if text.trim().is_empty() || environment(text) {
        return;
    }
    let unwrapped = prompt::unwrap(text);
    let (text, timestamp) = unwrapped.unwrap_or((text, None));
    if text.trim().is_empty() {
        return;
    }
    let generated = unwrapped.is_none() && generated_context(text);
    // Harness parts accompanying an authored query are not its content.
    // Standalone notices and compaction summaries remain searchable with
    // their generated role, without becoming titles or user prompts.
    if generated && has_query {
        return;
    }
    let mut msg = message(if generated { "system" } else { "user" }, text.to_owned());
    msg.created_at = timestamp;
    if generated {
        msg.extra = json!({"is_simulated_msg": true, "grok_role": "user"});
    }
    out.push(msg);
}

fn user(content: &Value, out: &mut Vec<NormalizedMessage>) -> Result<()> {
    let parts = match content {
        Value::String(text) => {
            user_text(text, false, out);
            return Ok(());
        }
        Value::Array(parts) => parts,
        _ => bail!("invalid Grok user content"),
    };
    // Validate before emitting and inspect all text parts so a harness notice
    // stays filtered even when an attachment separates it from the query.
    let mut has_query = false;
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                let text = part["text"]
                    .as_str()
                    .context("invalid Grok user text part")?;
                has_query |= prompt::unwrap(text).is_some();
            }
            Some("image" | "file") => {}
            other => bail!("unsupported Grok user part: {other:?}"),
        }
    }
    for (index, part) in parts.iter().enumerate() {
        if part["type"] == "text" {
            let text = part["text"]
                .as_str()
                .context("invalid Grok user text part")?;
            user_text(text, has_query, out);
        } else if let Some(msg) = attachments::project("user", part, index) {
            out.push(msg);
        }
    }
    Ok(())
}

fn arguments(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}

fn assistant(content: &Value, out: &mut Vec<NormalizedMessage>) -> Result<()> {
    let Value::Array(parts) = content else {
        let text = content.as_str().context("invalid Grok assistant content")?;
        if !text.trim().is_empty() {
            out.push(message("assistant", text.to_owned()));
        }
        return Ok(());
    };
    for (index, part) in parts.iter().enumerate() {
        match part["type"].as_str() {
            Some(kind @ ("text" | "reasoning")) => {
                let text = part["text"]
                    .as_str()
                    .context("invalid Grok assistant text part")?;
                if !text.trim().is_empty() {
                    let mut msg = message("assistant", text.to_owned());
                    msg.author = (kind == "reasoning").then(|| "reasoning".to_owned());
                    out.push(msg);
                }
            }
            Some("tool-call") => {
                let name = part["toolName"]
                    .as_str()
                    .filter(|name| !name.trim().is_empty())
                    .context("missing Grok tool name")?;
                let mut msg = message("assistant", format!("[Tool: {name}]"));
                msg.extra = json!({"cass": {"tool_call_count": 1}});
                msg.invocations.push(NormalizedInvocation {
                    name: name.to_owned(),
                    raw_name: None,
                    kind: "tool".to_owned(),
                    call_id: part["toolCallId"].as_str().map(str::to_owned),
                    arguments: part
                        .get("args")
                        .filter(|value| !value.is_null())
                        .map(arguments),
                });
                unwrap_skill_invocations(&mut msg.invocations);
                out.push(msg);
            }
            Some("image" | "file") => {
                if let Some(msg) = attachments::project("assistant", part, index) {
                    out.push(msg);
                }
            }
            Some("redacted-reasoning") => {}
            other => bail!("unsupported Grok assistant part: {other:?}"),
        }
    }
    Ok(())
}

fn result_text(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts)
            if !parts.is_empty()
                && parts.iter().all(|part| text_part(part) || media_part(part)) =>
        {
            parts
                .iter()
                .map(result_text)
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        Value::Object(_) if media_part(value) => String::new(),
        Value::Object(_) if text_part(value) => value["text"]
            .as_str()
            .context("invalid Grok tool result text part")?
            .to_owned(),
        // A result can be arbitrary JSON, including arrays of records with
        // their own `type` fields. Preserve that structure while excluding
        // media nested in wrappers such as {"content":[...]}.
        other => without_media(other).map_or_else(String::new, |value| value.to_string()),
    })
}

fn text_part(value: &Value) -> bool {
    let Some(part) = value.as_object() else {
        return false;
    };
    // Ordinary result records can share these type names. Flatten only the
    // native type/text shape so additional record fields remain searchable.
    // Validate text in result_text: malformed native parts must still fail.
    matches!(
        value["type"].as_str(),
        Some("text" | "input_text" | "output_text")
    ) && part
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "text"))
}

fn media_part(value: &Value) -> bool {
    let payload = match value["type"].as_str() {
        Some("image") => "image",
        Some("file") => "file",
        Some("audio") => "audio",
        _ => return false,
    };
    // Recognize the discriminated media payload, not arbitrary `data` keys
    // or ordinary records such as {"type":"file","path":"src/main.rs"}.
    value.get(payload).is_some()
        || value.get("data").is_some()
        || value.get("url").is_some()
        || value
            .get("source")
            .is_some_and(|source| source.get("data").is_some() || source.get("url").is_some())
}

fn without_media(value: &Value) -> Option<Value> {
    if media_part(value) {
        return None;
    }
    Some(match value {
        Value::Array(values) => Value::Array(values.iter().filter_map(without_media).collect()),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .filter_map(|(key, value)| without_media(value).map(|value| (key.clone(), value)))
                .collect(),
        ),
        other => other.clone(),
    })
}

fn tool(content: &Value, out: &mut Vec<NormalizedMessage>) -> Result<()> {
    let parts = content.as_array().context("invalid Grok tool content")?;
    for part in parts {
        ensure!(
            part["type"] == "tool-result",
            "unsupported Grok tool result part"
        );
        let mut text = result_text(&part["result"])?;
        let experimental = result_text(&part["experimental_content"])?;
        if !experimental.is_empty() && experimental != text {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&experimental);
        }
        let mut msg = message("tool", text);
        msg.author = part["toolName"].as_str().map(str::to_owned);
        if let Some(id) = part["toolCallId"].as_str() {
            msg.extra["tool_call_id"] = json!(id);
        }
        if let Some(is_error) = part["isError"].as_bool() {
            msg.extra["is_error"] = json!(is_error);
        }
        out.push(msg);
    }
    Ok(())
}

pub(super) fn append(raw: &Value, out: &mut Vec<NormalizedMessage>) -> Result<()> {
    let start = out.len();
    let content = raw.get("content").context("missing Grok message content")?;
    match raw["role"].as_str() {
        Some("system") => {} // Agent instructions are not conversation history.
        Some("user") => user(content, out)?,
        Some("assistant") => assistant(content, out)?,
        Some("tool") => tool(content, out)?,
        other => bail!("unsupported Grok message role: {other:?}"),
    }
    for msg in &mut out[start..] {
        if let Some(id) = raw["id"].as_str() {
            msg.extra["grok_message_id"] = json!(id);
        }
        // The current session model cannot identify older turns after a
        // model switch. Only copy attribution recorded on this message.
        for key in ["model", "provider"] {
            if let Some(value) = raw[key].as_str().filter(|value| !value.trim().is_empty()) {
                msg.extra[key] = json!(value);
            }
        }
    }
    Ok(())
}
