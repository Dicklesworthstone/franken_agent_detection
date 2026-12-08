//! Server-side tool activity appears inside assistant records, sometimes with
//! the call and result in separate records (anthropics/claude-code#63553).
//! Keep each physical reply's usage once and render blocks in recorded order.

use serde_json::{Value, json};

use super::ClaudeCodeConnector;

fn label<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str().filter(|s| !s.trim().is_empty())
}

fn result_kind(block: &Value) -> Option<&str> {
    label(block, "type").filter(|kind| {
        matches!(
            *kind,
            "advisor_tool_result" | "web_search_tool_result" | "web_fetch_tool_result"
        )
    })
}

pub(super) fn text(block: &Value) -> Option<String> {
    let kind = label(block, "type")?;
    let content = &block["content"];
    if kind == "server_tool_use" {
        let name = label(block, "name")?;
        let detail = match name {
            "web_search" => label(&block["input"], "query"),
            "web_fetch" => label(&block["input"], "url"),
            _ => None,
        };
        return Some(detail.map_or_else(
            || format!("[Tool: {name}]"),
            |s| format!("[Tool: {name}] {s}"),
        ));
    }
    result_kind(block)?;
    if label(content, "type").is_some_and(|tag| tag.strip_suffix("_error") == Some(kind)) {
        return label(content, "error_code").map(|code| format!("[Tool error: {code}]"));
    }
    match (kind, label(content, "type")) {
        ("advisor_tool_result", Some("advisor_result")) => {
            label(content, "text").map(str::to_owned)
        }
        ("advisor_tool_result", Some("advisor_redacted_result")) => {
            Some("[Redacted advisor result]".into())
        }
        ("web_search_tool_result", _) => {
            let rows = content.as_array()?;
            if rows.is_empty() {
                return Some("[No web search results]".into());
            }
            let entries = rows
                .iter()
                .filter(|row| label(row, "type") == Some("web_search_result"))
                .flat_map(|row| {
                    [label(row, "title"), label(row, "url")]
                        .into_iter()
                        .flatten()
                })
                .collect::<Vec<_>>();
            (!entries.is_empty()).then(|| entries.join("\n"))
        }
        ("web_fetch_tool_result", Some("web_fetch_result")) => {
            let doc = &content["content"];
            let mut parts = Vec::new();
            parts.extend(label(content, "url"));
            if label(doc, "type") == Some("document") {
                parts.extend(label(doc, "title"));
                if label(&doc["source"], "type") == Some("text") {
                    parts.extend(label(&doc["source"], "data"));
                }
            }
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

pub(super) fn extra(raw: &Value, blocks: &[Value]) -> Option<Value> {
    if !blocks
        .iter()
        .any(|block| block["type"] == "server_tool_use" || result_kind(block).is_some())
    {
        return None;
    }
    // The raw block can carry encrypted search/advisor content or an entire
    // base64 document. Keep the reply identity, model, usage and native links.
    let mut extra = ClaudeCodeConnector::compact_message_extra(raw);
    let count = blocks
        .iter()
        .filter(|b| {
            matches!(label(b, "type"), Some("tool_use" | "server_tool_use"))
                && label(b, "name").is_some()
        })
        .count();
    extra["cass"]["tool_call_count"] = Value::from(count);
    let links: Vec<_> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            let kind = result_kind(b)?;
            let mut entry = json!({"type":kind,"block_index":i});
            if let Some(id) = label(b, "tool_use_id") {
                entry["tool_use_id"] = Value::from(id);
            }
            Some(entry)
        })
        .collect();
    if !links.is_empty() {
        extra["cass"]["server_tool_results"] = Value::Array(links);
    }
    Some(extra)
}
