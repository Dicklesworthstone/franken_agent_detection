//! Canonical MiniMax Code JSONL (@minimax-ai/code 0.8.3).
//! The enclosing record can also carry system prompts and artifact references.
//! Build the searchable record from the native message's allowed fields.
use crate::connectors::source_read::BudgetReader;
use crate::connectors::utils::{MAX_SCAN_FILE_BYTES, unwrap_skill_invocations};
use crate::types::{NormalizedInvocation, NormalizedMessage, reindex_messages};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

pub(super) fn read_messages(path: &Path) -> Result<Vec<NormalizedMessage>> {
    let reader = BufReader::new(BudgetReader::new(File::open(path)?, MAX_SCAN_FILE_BYTES));
    let mut messages = Vec::new();
    for (index, line) in reader.lines().enumerate() {
        let line = line?;
        let text = line.trim_start_matches('\u{feff}').trim();
        if text.is_empty() {
            continue;
        }
        // A torn write must remain retryable. Do not return an accepted prefix.
        let record: Value = serde_json::from_str(text)
            .with_context(|| format!("invalid MiniMax transcript at line {}", index + 1))?;
        if let Some(message) = normalize(&record) {
            messages.push(message);
        }
    }
    reindex_messages(&mut messages);
    Ok(messages)
}

fn text_field<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

fn keep_strings(target: &mut Map<String, Value>, source: &Value, keys: &[&str]) {
    for &key in keys {
        if let Some(text) = text_field(source, key) {
            target.insert(key.to_owned(), text.into());
        }
    }
}

fn readable_text(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

// The writer computes offsets using JavaScript String.length (UTF-16).
fn utf16_range<'a>(text: &'a str, range: &Value) -> Option<&'a str> {
    let start = range["startOffset"].as_u64()?;
    let end = range["endOffset"].as_u64()?;
    let mut start_byte = None;
    let mut units = 0;
    for (byte, ch) in text
        .char_indices()
        .chain(std::iter::once((text.len(), '\0')))
    {
        if units == start {
            start_byte = Some(byte);
        }
        if units == end {
            return text.get(start_byte?..byte);
        }
        units += ch.len_utf16() as u64;
    }
    None
}

// Mirror the legacy prompt projection for records without authored-query
// fields. Omit the producer's two inline host tags and scheduled cron reports.
fn legacy_user_text(text: String) -> Option<String> {
    let folded = text.to_ascii_lowercase();
    let mut output = String::new();
    let mut retained = 0;
    let mut cursor = 0;
    while let Some(offset) = folded[cursor..].find('<') {
        let start = cursor + offset;
        cursor = start + 1;
        let rest = &folded[cursor..];
        let Some(tag) = ["system-reminder", "background-task-finished"]
            .into_iter()
            .find(|tag| {
                rest.strip_prefix(*tag)
                    .and_then(|s| s.bytes().next())
                    .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
            })
        else {
            continue;
        };
        let Some(close) = rest.find('>') else { break };
        let end = cursor + close + 1;
        let end = if rest[..close].ends_with('/') {
            end
        } else {
            let closing_tag = format!("</{tag}>");
            let Some(closing) = folded[end..].find(&closing_tag) else {
                break;
            };
            end + closing + closing_tag.len()
        };
        output.push_str(&text[retained..start]);
        retained = end;
        cursor = end;
    }
    let cleaned = if retained == 0 {
        text
    } else {
        output.push_str(&text[retained..]);
        output
    };
    let cleaned = cleaned.trim();
    if let Some((header, _)) = cleaned.split_once(']') {
        let header = header.to_ascii_lowercase();
        if header.starts_with("[system crontask")
            || header
                .strip_prefix("[cron report")
                .is_some_and(|s| !s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        {
            return None;
        }
    }
    Some(cleaned.to_owned())
}

fn user_text(message: &Value) -> Option<String> {
    if message["archonCompaction"].is_object() {
        return None;
    }
    if let Some(genuine) = message.get("genuineUserQueryText") {
        return genuine.as_str().map(str::to_owned);
    }
    let text = readable_text(&message["content"]);
    if let Some(range) = message.get("canonicalTextRange") {
        return utf16_range(&text, range).map(str::to_owned);
    }
    legacy_user_text(text)
}

fn usage_fields(usage: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    for key in [
        "input",
        "output",
        "cacheRead",
        "cacheWrite",
        "totalTokens",
        "reasoning",
    ] {
        if let Some(n) = usage[key].as_i64().filter(|n| *n >= 0) {
            out.insert(key.into(), n.into());
        }
    }
    // MiniMax records scalar cost or Pi's numeric per-bucket breakdown.
    let cost = &usage["cost"];
    if cost.is_number() {
        out.insert("cost".into(), cost.clone());
    } else if cost.is_object() {
        let breakdown: Map<_, _> = ["input", "output", "cacheRead", "cacheWrite", "total"]
            .into_iter()
            .filter(|key| cost[*key].is_number())
            .map(|key| (key.to_owned(), cost[key].clone()))
            .collect();
        if !breakdown.is_empty() {
            out.insert("cost".into(), Value::Object(breakdown));
        }
    }
    out
}

fn assistant_text(message: &Value, invocations: &mut Vec<NormalizedInvocation>) -> String {
    let content = &message["content"];
    let Some(parts) = content.as_array() else {
        return content.as_str().unwrap_or_default().to_owned();
    };
    let mut text = Vec::new();
    for part in parts {
        match part["type"].as_str() {
            Some("text") => {
                if let Some(value) = text_field(part, "text") {
                    text.push(value.to_owned());
                }
            }
            Some("thinking") => {
                if let Some(value) = text_field(part, "thinking") {
                    text.push(format!("[Thinking] {value}"));
                }
            }
            Some("toolCall") => {
                if let Some(name) = text_field(part, "name") {
                    text.push(format!("[Tool: {name}]"));
                    invocations.push(NormalizedInvocation {
                        kind: "tool".into(),
                        name: name.into(),
                        raw_name: None,
                        call_id: text_field(part, "id").map(str::to_owned),
                        arguments: part.get("arguments").filter(|v| v.is_object()).cloned(),
                    });
                }
            }
            _ => {}
        }
    }
    unwrap_skill_invocations(invocations);
    text.join("\n")
}

fn normalize(record: &Value) -> Option<NormalizedMessage> {
    let message = &record["message"];
    let source_role = text_field(message, "role")?;
    let mut native = Map::new();
    native.insert("role".into(), source_role.into());
    let mut invocations = Vec::new();
    let (role, content) = match source_role {
        "user" => ("user", user_text(message)?),
        "assistant" => {
            keep_strings(
                &mut native,
                message,
                &["model", "provider", "api", "responseId", "stopReason"],
            );
            let usage = usage_fields(&message["usage"]);
            let has_counts = usage.keys().any(|k| k != "cost");
            if !usage.is_empty() {
                native.insert("usage".into(), Value::Object(usage));
            }
            let mut content = assistant_text(message, &mut invocations);
            if content.trim().is_empty() {
                content = if let Some(error) = text_field(message, "errorMessage") {
                    format!("[Error] {error}")
                } else if has_counts {
                    "[Usage]".into()
                } else {
                    return None;
                };
            }
            ("assistant", content)
        }
        "toolResult" => {
            keep_strings(&mut native, message, &["toolCallId", "toolName"]);
            if let Some(error) = message["isError"].as_bool() {
                native.insert("isError".into(), error.into());
            }
            let mut content = readable_text(&message["content"]);
            if content.trim().is_empty() && text_field(message, "toolCallId").is_some() {
                let name = text_field(message, "toolName").unwrap_or("tool");
                content = format!("[Tool result: {name}]");
            }
            ("tool", content)
        }
        "compactionSummary" => {
            if let Some(tokens) = message["tokensBefore"].as_i64().filter(|n| *n >= 0) {
                native.insert("tokensBefore".into(), tokens.into());
            }
            keep_strings(&mut native, message, &["tokensBeforeSource"]);
            (
                "system",
                format!("[compaction] {}", text_field(message, "summary")?),
            )
        }
        // Custom records are host-injected reminders; unknown roles are not prompts.
        _ => return None,
    };
    if content.trim().is_empty() {
        return None;
    }
    let mut extra = Map::new();
    keep_strings(&mut extra, record, &["message_id", "turn_id"]);
    extra.insert("message".into(), Value::Object(native));
    if !invocations.is_empty() {
        extra.insert("cass".into(), json!({"tool_call_count": invocations.len()}));
    }
    Some(NormalizedMessage {
        idx: 0,
        role: role.into(),
        author: if role == "tool" {
            text_field(message, "toolName").map(str::to_owned)
        } else {
            None
        },
        created_at: message["timestamp"].as_i64(),
        content,
        extra: Value::Object(extra),
        invocations,
        snippets: Vec::new(),
    })
}
