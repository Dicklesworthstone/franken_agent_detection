//! Validate the portions of exec items consumed by the shared projector.
//! Native local scans are tolerant; imports must report what was discarded.

use serde_json::{Map, Value};

use super::super::project::Projection;
use super::label;

fn text(item: &Value, key: &str, out: &mut Projection) -> Option<usize> {
    let Some(text) = item.get(key).and_then(Value::as_str) else {
        out.invalid("Codex text item requires its native text field");
        return None;
    };
    Some(usize::from(!text.trim().is_empty()))
}

fn status(item: &Value, complete: bool, declined: bool, out: &mut Projection) -> bool {
    let valid = match item["status"].as_str() {
        Some("in_progress") => !complete,
        Some("completed" | "failed") => true,
        Some("declined") => declined,
        _ => false,
    };
    if !valid {
        out.invalid("Codex tool item has an unknown, missing or nonterminal completion status");
    }
    valid
}

fn mcp(item: &Value, out: &mut Projection) -> bool {
    if label(item, "server").is_none() || label(item, "tool").is_none() {
        out.invalid("Codex MCP item requires bounded nonblank server and tool names");
        return false;
    }
    let error = &item["error"];
    if !error.is_null() && error.get("message").and_then(Value::as_str).is_none() {
        out.invalid("Codex MCP error requires a message");
    }
    let result = &item["result"];
    if result.is_null() {
        return true;
    }
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        out.invalid("Codex MCP result requires a content array");
        return true;
    };
    let mut has_text = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {
                has_text = true;
            }
            Some("text") => out.invalid("Codex MCP text block has no text"),
            Some(_) => out.unknown("Codex MCP non-text result content is not normalized"),
            None => out.invalid("Codex MCP result block has no type"),
        }
    }
    if has_text
        && result
            .get("structured_content")
            .is_some_and(|v| !v.is_null())
    {
        out.unknown("Codex MCP structured content alongside text is not normalized");
    }
    if !error.is_null()
        && (!blocks.is_empty()
            || result
                .get("structured_content")
                .is_some_and(|v| !v.is_null()))
    {
        out.unknown("Codex MCP result content accompanying an error is not normalized");
    }
    true
}

fn changes(item: &Value, out: &mut Projection) -> bool {
    let Some(changes) = item.get("changes").and_then(Value::as_array) else {
        out.invalid("Codex file_change item requires a changes array");
        return false;
    };
    for change in changes {
        if change.get("path").and_then(Value::as_str).is_none()
            || change.get("kind").and_then(Value::as_str).is_none()
        {
            out.invalid("Codex file_change member requires path and kind strings");
        } else if !matches!(change["kind"].as_str(), Some("add" | "delete" | "update")) {
            out.unknown("Unsupported Codex file change kind");
        }
    }
    true
}

fn collaboration(item: &Value, out: &mut Projection) -> bool {
    if !matches!(
        item["tool"].as_str(),
        Some("spawn_agent" | "send_input" | "wait" | "close_agent")
    ) {
        out.unknown("Unsupported Codex collaboration tool");
    }
    if label(item, "tool").is_none()
        || label(item, "sender_thread_id").is_none()
        || item["receiver_thread_ids"].as_array().is_none_or(|ids| {
            ids.iter().any(|id| {
                id.as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.len() > super::MAX_LABEL_BYTES)
            })
        })
        || !matches!(&item["prompt"], Value::Null | Value::String(_))
        || !item["agents_states"].is_object()
    {
        out.invalid("Codex collaboration item has malformed routing, prompt or agent states");
        return false;
    }
    for (id, state) in item["agents_states"]
        .as_object()
        .expect("validated agent states")
    {
        if id.trim().is_empty()
            || id.len() > super::MAX_LABEL_BYTES
            || !matches!(&state["message"], Value::Null | Value::String(_))
            || state.get("status").and_then(Value::as_str).is_none()
        {
            out.invalid("Codex collaboration agent state is malformed");
        } else if !matches!(
            state["status"].as_str(),
            Some(
                "pending_init"
                    | "running"
                    | "interrupted"
                    | "completed"
                    | "errored"
                    | "shutdown"
                    | "not_found"
            )
        ) {
            out.unknown("Unsupported Codex collaboration agent status");
        }
    }
    true
}

pub(super) fn validate(item: &Value, complete: bool, out: &mut Projection) -> Option<usize> {
    let needed = match item["type"].as_str()? {
        "agent_message" | "reasoning" => {
            if item
                .get("phase")
                .is_some_and(|phase| !phase.is_null() && !phase.is_string())
            {
                out.invalid("Codex agent message phase must be a string when present");
            }
            return text(item, "text", out);
        }
        "error" => return text(item, "message", out),
        "todo_list" => {
            let Some(steps) = item.get("items").and_then(Value::as_array) else {
                out.invalid("Codex todo_list item requires an items array");
                return None;
            };
            let mut valid = false;
            for step in steps {
                if step.get("completed").is_some_and(Value::is_boolean)
                    && step.get("text").is_some_and(Value::is_string)
                {
                    valid = true;
                } else {
                    out.invalid("Codex todo member requires text and completed fields");
                }
            }
            usize::from(valid)
        }
        "command_execution" => {
            if !status(item, complete, true, out)
                || !item.get("command").is_some_and(Value::is_string)
                || !item.get("aggregated_output").is_some_and(Value::is_string)
                || (!item["exit_code"].is_null() && item["exit_code"].as_i64().is_none())
            {
                out.invalid(
                    "Codex command item requires command, output and an optional integer exit code",
                );
                return None;
            }
            2
        }
        "mcp_tool_call" => {
            if !status(item, complete, false, out) || !mcp(item, out) {
                return None;
            }
            2
        }
        "file_change" => {
            if !status(item, complete, false, out) || !changes(item, out) {
                return None;
            }
            2
        }
        "web_search" => {
            if label(item, "call_id").is_none()
                || !item.get("query").is_some_and(Value::is_string)
                || !item["action"].is_object()
                || (!item["results"].is_null() && !item["results"].is_array())
            {
                out.invalid(
                    "Codex web_search requires call_id, query, action and optional result array",
                );
                return None;
            }
            if !matches!(
                item["action"]["type"].as_str(),
                Some("search" | "open_page" | "find_in_page")
            ) {
                out.unknown("Unsupported Codex web search action");
            }
            2
        }
        "collab_tool_call" => {
            if !status(item, complete, false, out) || !collaboration(item, out) {
                return None;
            }
            2
        }
        _ => {
            out.unknown("Unsupported Codex exec item type");
            return None;
        }
    };
    Some(needed)
}

pub(super) fn usage(raw: &Value, out: &mut Projection) {
    let Some(fields) = raw.as_object() else {
        out.invalid("Codex completed turn requires a usage object");
        return;
    };
    let mut usage = Map::new();
    for key in [
        "input_tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
    ] {
        match fields.get(key) {
            Some(value) if value.as_i64().is_some_and(|count| count >= 0) => {
                usage.insert(key.into(), value.clone());
            }
            None if matches!(key, "cache_write_input_tokens" | "reasoning_output_tokens") => {}
            _ => out.invalid("Codex thread usage requires nonnegative integer token counts"),
        }
    }
    // These totals include previous turns on resume. They are observations,
    // never attached as additive per-message token accounting.
    out.metadata["thread_token_usage"] = Value::Object(usage);
}
