//! Native Amp content from the vendor-published
//! `@sourcegraph/amp@0.0.1768996903-g592a3a` artifact (`package/dist/main.js`,
//! tarball SHA1 `59600df6309ede2a7c92845e3b19f5d6cc2a8ac4`). Its `gk0`
//! reducer saves `{type: "tool_result", toolUseID, run}` in user turns;
//! `Vh` projects the run statuses and `W86` exposes readable thinking.

use serde_json::{Map, Value};

use super::super::utils::extract_content_part;

pub(super) fn flatten(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    let Some(parts) = value.as_array() else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| match part.get("type").and_then(Value::as_str) {
            Some("thinking") => part
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Thinking]\n{text}")),
            // Signatures and redacted model payloads are not readable text.
            Some("redacted_thinking") => None,
            Some("tool_result") => tool_result(part),
            _ => extract_content_part(part),
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result(block: &Value) -> Option<String> {
    let run = block.get("run")?.as_object()?;
    let status = run
        .get("status")?
        .as_str()
        .filter(|status| !status.trim().is_empty())?;
    let call_id = block
        .get("toolUseID")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty());
    let mut text = match call_id {
        Some(id) => format!("[Tool result: {id} ({status})]"),
        None => format!("[Tool result ({status})]"),
    };
    let body = match status {
        "done" => run.get("result").map(render_result).unwrap_or_default(),
        "error" => run
            .get("error")
            .filter(|error| error.is_string() || error.is_object())
            .map(render_result)
            .filter(|error| !error.trim().is_empty())
            .unwrap_or_else(|| "Tool execution error".to_owned()),
        "cancelled" => format!(
            "Tool execution cancelled: {}",
            reason(run, "Unknown reason")
        ),
        "rejected-by-user" => format!(
            "Tool execution rejected by user: {}",
            reason(run, "User declined permission")
        ),
        // An unfinished run has no final result yet. Preserve its actual
        // status without treating progress or stale result fields as output.
        _ => String::new(),
    };
    if !body.is_empty() {
        text.push('\n');
        text.push_str(&body);
    }
    Some(text)
}

fn reason<'a>(run: &'a Map<String, Value>, default: &'a str) -> &'a str {
    run.get("reason")
        .and_then(Value::as_str)
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or(default)
}

fn render_result(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    // Native Read returns image bytes under `content`, alongside isImage
    // and imageInfo. Keep its path/type/size searchable without indexing the
    // base64 payload; the original object is retained in message.extra.
    if let Some(object) = value.as_object()
        && object.get("isImage").and_then(Value::as_bool) == Some(true)
        && object.get("imageInfo").is_some_and(Value::is_object)
    {
        let metadata: Map<String, Value> = object
            .iter()
            .filter(|(key, _)| key.as_str() != "content")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        return format!("[Image content omitted]\n{}", Value::Object(metadata));
    }
    // Match Amp's stream conversion for successful structured results,
    // including meaningful falsy values such as false, 0, null, and [].
    value.to_string()
}
