//! Captured stdout from `codex exec --json`. Wire types and emission semantics:
//! openai/codex@7c52dddf6dd18fe3e7f55c90ec95e436fe183c51, codex-rs/exec/src/
//! exec_events.rs and event_processor_with_jsonl_output.rs.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::Result;
use serde_json::{Value, json};

use super::{NormalizedInvocation, NormalizedMessage, reader::RolloutReader};

pub(super) fn is_candidate(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl") || ext.eq_ignore_ascii_case("ndjson"))
}

pub(super) fn thread_id(header: &Value) -> Option<&str> {
    (header["type"] == "thread.started")
        .then(|| {
            header["thread_id"]
                .as_str()
                .filter(|id| !id.trim().is_empty())
        })
        .flatten()
}

/// Explicit JSONL selections are shared with other providers. Their filename
/// alone cannot establish ownership. The producer's header contains just the
/// event tag and the thread ID; cap the probe independently of transcript size.
pub(super) fn has_header(path: &Path) -> bool {
    const LIMIT: u64 = 4096;
    if !is_candidate(path) {
        return false;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut line = Vec::new();
    if BufReader::new(file.take(LIMIT + 1))
        .read_until(b'\n', &mut line)
        .is_err()
        || line.len() > LIMIT as usize
    {
        return false;
    }
    serde_json::from_slice::<Value>(line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&line))
        .ok()
        .is_some_and(|v| thread_id(&v).is_some())
}

fn message(role: &str, author: Option<&str>, content: String, item: &Value) -> NormalizedMessage {
    let mut cass = json!({});
    for (key, target) in [
        ("id", "item_id"),
        ("type", "exec_item_type"),
        ("phase", "phase"),
        ("status", "status"),
    ] {
        if let Some(value) = item[key].as_str() {
            cass[target] = value.into();
        }
    }
    NormalizedMessage {
        idx: 0,
        role: role.into(),
        author: author.map(str::to_owned),
        created_at: None,
        content,
        extra: json!({"cass":cass}),
        snippets: Vec::new(),
        invocations: Vec::new(),
    }
}

struct Item {
    first: NormalizedMessage,
    result: Option<NormalizedMessage>,
}

impl Item {
    fn text(item: &Value, role: &str, author: Option<&str>, text: &str) -> Option<Self> {
        (!text.trim().is_empty()).then(|| Self {
            first: message(role, author, text.into(), item),
            result: None,
        })
    }

    fn tool(
        item: &Value,
        name: &str,
        arguments: Value,
        detail: &str,
        output: Option<String>,
    ) -> Self {
        let id = item["call_id"].as_str().or_else(|| item["id"].as_str());
        let mut call = message(
            "assistant",
            None,
            if detail.is_empty() {
                format!("Tool: {name}")
            } else {
                format!("Tool: {name}\n{detail}")
            },
            item,
        );
        call.extra["cass"]["tool_call_count"] = 1.into();
        call.invocations.push(NormalizedInvocation {
            kind: "tool".into(),
            name: name.into(),
            raw_name: None,
            call_id: id.map(str::to_owned),
            arguments: (!arguments.is_null()).then_some(arguments),
        });
        let result = output.map(|text| {
            let mut row = message("tool", Some(name), text, item);
            row.extra["cass"]["call_id"] = json!(id);
            row.extra["cass"]["is_error"] = json!(
                matches!(item["status"].as_str(), Some("failed" | "declined"))
                    || item["exit_code"].as_i64().is_some_and(|code| code != 0)
            );
            if let Some(code) = item["exit_code"].as_i64() {
                row.extra["cass"]["exit_code"] = code.into();
            }
            row
        });
        Self {
            first: call,
            result,
        }
    }
}

fn mcp_output(item: &Value) -> Option<String> {
    if let Some(error) = item.pointer("/error/message").and_then(Value::as_str) {
        return Some(error.into());
    }
    let result = item["result"].as_object()?;
    let lines: Vec<_> = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    if lines.is_empty()
        && let Some(structured) = result.get("structured_content").filter(|v| !v.is_null())
    {
        return Some(structured.to_string());
    }
    Some(lines.join("\n"))
}

fn project(item: &Value, complete: bool) -> Option<Item> {
    let kind = item["type"].as_str()?;
    let status = item["status"].as_str().unwrap_or("");
    match kind {
        "agent_message" => Item::text(item, "assistant", None, item["text"].as_str()?),
        "reasoning" => Item::text(item, "assistant", Some("reasoning"), item["text"].as_str()?),
        "error" => Item::text(item, "system", Some("error"), item["message"].as_str()?),
        "todo_list" => {
            let steps = item["items"]
                .as_array()?
                .iter()
                .filter_map(|step| {
                    let mark = if step["completed"].as_bool()? {
                        "x"
                    } else {
                        " "
                    };
                    Some(format!("[{mark}] {}", step["text"].as_str()?))
                })
                .collect::<Vec<_>>()
                .join("\n");
            Item::text(item, "assistant", Some("plan"), &steps)
        }
        "command_execution" => {
            let command = item["command"].as_str()?;
            Some(Item::tool(
                item,
                "exec_command",
                json!({"cmd":command}),
                command,
                complete.then(|| item["aggregated_output"].as_str().unwrap_or("").to_string()),
            ))
        }
        "mcp_tool_call" => {
            let name = format!(
                "mcp__{}__{}",
                item["server"].as_str()?,
                item["tool"].as_str()?
            );
            Some(Item::tool(
                item,
                &name,
                item["arguments"].clone(),
                "",
                complete.then(|| mcp_output(item).unwrap_or_else(|| status.into())),
            ))
        }
        "file_change" => {
            let changes: Vec<_> = item["changes"]
                .as_array()?
                .iter()
                .filter_map(|change| {
                    Some(json!({"kind":change["kind"].as_str()?,"path":change["path"].as_str()?}))
                })
                .collect();
            let paths = changes
                .iter()
                .map(|c| {
                    format!(
                        "{} {}",
                        c["kind"].as_str().unwrap_or(""),
                        c["path"].as_str().unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(Item::tool(
                item,
                "apply_patch",
                json!({"changes":changes}),
                &paths,
                complete.then(|| status.into()),
            ))
        }
        "web_search" => {
            let query = item["query"].as_str().unwrap_or("");
            let output = complete.then(|| {
                item["results"]
                    .as_array()
                    .map_or_else(String::new, |r| json!(r).to_string())
            });
            Some(Item::tool(
                item,
                "web_search",
                json!({"query":query,"action":item["action"]}),
                query,
                output,
            ))
        }
        "collab_tool_call" => {
            let name = item["tool"].as_str()?;
            Some(Item::tool(
                item,
                name,
                json!({"sender_thread_id":item["sender_thread_id"],
                "receiver_thread_ids":item["receiver_thread_ids"],"prompt":item["prompt"]}),
                item["prompt"].as_str().unwrap_or(""),
                complete.then(|| item["agents_states"].to_string()),
            ))
        }
        _ => None,
    }
}

/// Project a completed stdout item without buffering the capture or assigning
/// source identity. The caller validates the selected wire profile and retains
/// the completion record's exact provenance.
pub(crate) fn project_completed_exec_item(item: &Value) -> Vec<NormalizedMessage> {
    project_exec_snapshot(item, true)
}

/// Project a retained native snapshot without treating a running tool as a
/// completed result. Source identity and snapshot coverage belong to the caller.
pub(crate) fn project_exec_snapshot(item: &Value, complete: bool) -> Vec<NormalizedMessage> {
    project(item, complete).map_or_else(Vec::new, |item| {
        let mut messages = vec![item.first];
        messages.extend(item.result);
        messages
    })
}

struct Position {
    first: usize,
    complete: bool,
}

pub(super) fn read(
    reader: &mut RolloutReader<'_>,
    thread: &str,
) -> Result<(Vec<NormalizedMessage>, Value)> {
    let mut metadata = json!({"thread_id":thread});
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut positions: HashMap<String, Position> = HashMap::new();
    let mut last_fatal: Option<usize> = None;
    while let Some((_, event)) = reader.next_record()? {
        match event["type"].as_str() {
            Some("item.started" | "item.updated" | "item.completed") => {
                let item = &event["item"];
                let Some(id) = item["id"].as_str().filter(|id| !id.is_empty()) else {
                    continue;
                };
                let complete = event["type"] == "item.completed";
                if positions.get(id).is_some_and(|p| p.complete) {
                    continue;
                }
                let Some(projected) = project(item, complete) else {
                    continue;
                };
                let position = positions.entry(id.into()).or_insert_with(|| Position {
                    first: messages.len(),
                    complete: false,
                });
                if position.first == messages.len() {
                    messages.push(projected.first);
                } else {
                    messages[position.first] = projected.first;
                }
                if let Some(result) = projected.result {
                    messages.push(result);
                }
                position.complete = complete;
            }
            Some("turn.started") => {
                positions.clear();
                last_fatal = None;
                metadata["turn_status"] = "in_progress".into();
            }
            Some("turn.completed") => {
                metadata["turn_status"] = "completed".into();
                // The emitter copies ThreadTokenUsage.total, including prior turns
                // on resume. It cannot be attributed to this capture's messages.
                if let Some(counts) =
                    super::super::token_extraction::CodexTokenCounts::from_block(&event["usage"])
                {
                    let mut totals = counts.attachment();
                    totals.as_object_mut().unwrap().remove("data_source");
                    metadata["thread_token_usage"] = totals;
                }
            }
            Some(kind @ ("turn.failed" | "error")) => {
                let failed = kind == "turn.failed";
                if failed {
                    metadata["turn_status"] = "failed".into();
                }
                let source = if failed { &event["error"] } else { &event };
                if let Some(text) = source["message"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                {
                    if failed && last_fatal.is_some_and(|idx| messages[idx].content == text) {
                        continue;
                    }
                    last_fatal = Some(messages.len());
                    messages.push(message("system", Some("error"), text.into(), &Value::Null));
                }
            }
            Some("thread.started") => anyhow::bail!("multiple Codex exec streams in one source"),
            _ => {}
        }
    }
    Ok((messages, metadata))
}
