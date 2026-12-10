//! Normalize the AI-SDK messages in Grok's active model context.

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

fn user(content: &Value, out: &mut Vec<NormalizedMessage>) -> Result<()> {
    let texts: Vec<&str> = match content {
        Value::String(text) => vec![text],
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                match part["type"].as_str() {
                    Some("text") => texts.push(
                        part["text"]
                            .as_str()
                            .context("invalid Grok user text part")?,
                    ),
                    Some("image" | "file") => {}
                    other => bail!("unsupported Grok user part: {other:?}"),
                }
            }
            texts
        }
        _ => bail!("invalid Grok user content"),
    };
    let has_query = texts.iter().any(|text| prompt::unwrap(text).is_some());
    for text in texts {
        if text.trim().is_empty() || environment(text) {
            continue;
        }
        let unwrapped = prompt::unwrap(text);
        let (text, timestamp) = unwrapped.unwrap_or((text, None));
        if text.trim().is_empty() {
            continue;
        }
        let generated = unwrapped.is_none() && generated_context(text);
        // Harness parts accompanying an authored query are not its content.
        // Standalone notices and compaction summaries remain searchable with
        // their generated role, without becoming titles or user prompts.
        if generated && has_query {
            continue;
        }
        let mut msg = message(if generated { "system" } else { "user" }, text.to_owned());
        msg.created_at = timestamp;
        if generated {
            msg.extra = json!({"is_simulated_msg": true, "grok_role": "user"});
        }
        out.push(msg);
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
    for part in parts {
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
            // Binary attachments are not searchable transcript text.
            Some("image" | "file" | "redacted-reasoning") => {}
            other => bail!("unsupported Grok assistant part: {other:?}"),
        }
    }
    Ok(())
}

fn result_text(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) if parts.iter().any(|part| part.get("type").is_some()) => parts
            .iter()
            .map(result_text)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) if matches!(value["type"].as_str(), Some("image" | "file")) => {
            String::new()
        }
        Value::Object(_)
            if matches!(
                value["type"].as_str(),
                Some("text" | "input_text" | "output_text")
            ) =>
        {
            value["text"]
                .as_str()
                .context("invalid Grok tool result text part")?
                .to_owned()
        }
        other => other.to_string(),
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
    if let Some(id) = raw["id"].as_str() {
        for msg in &mut out[start..] {
            msg.extra["grok_message_id"] = json!(id);
        }
    }
    Ok(())
}
