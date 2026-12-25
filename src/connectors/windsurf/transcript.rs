//! Cascade hook wire format. The public git-ai Windsurf transcript fixture
//! exercises these action payloads as well as the documented dialogue records.
use crate::connectors::{
    ScanContext, jsonl::JsonlLines, parse_timestamp, utils::MAX_SCAN_FILE_BYTES,
};
use crate::types::{NormalizedInvocation, NormalizedMessage};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::rc::Rc;

fn text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

fn read_step(step: &Value, messages: &mut Vec<NormalizedMessage>) {
    let Some(kind) = text(step, "type") else {
        return;
    };
    let mut data = &step[kind];
    if kind == "run_command" && !data.is_object() {
        data = &step["command_execution"];
    }
    if !data.is_object() {
        return;
    }

    let mut extra = json!({"step_type":kind});
    for key in [
        "status",
        "exit_code",
        "user_rejected",
        "acknowledgement_type",
    ] {
        if let Some(v) = data
            .get(key)
            .or_else(|| step.get(key))
            .filter(|v| v.is_string() || v.is_boolean() || v.is_number())
        {
            extra[key] = v.clone();
        }
    }
    let created_at = step.get("timestamp").and_then(parse_timestamp);
    let mut emit = |role: &str,
                    author: Option<&str>,
                    content: String,
                    invocation: Option<NormalizedInvocation>| {
        if content.trim().is_empty() {
            return;
        }
        let mut metadata = extra.clone();
        metadata["cass"] = json!({"tool_call_count": u32::from(invocation.is_some())});
        messages.push(NormalizedMessage {
            idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
            role: role.into(),
            author: author.map(str::to_owned),
            created_at,
            content,
            extra: metadata,
            snippets: Vec::new(),
            invocations: invocation.into_iter().collect(),
        });
    };
    match kind {
        "user_input" | "planner_response" => {
            let (role, key) = if kind == "user_input" {
                ("user", "user_response")
            } else {
                ("assistant", "response")
            };
            if let Some(value) = text(data, key) {
                emit(role, None, value.to_owned(), None);
            }
        }
        "run_command" | "mcp_tool_use" => {
            let (name, detail, args) = if kind == "run_command" {
                let Some(command) = text(data, "command").or_else(|| text(data, "command_line"))
                else {
                    return;
                };
                let mut args = json!({"command":command});
                if let Some(cwd) = text(data, "cwd") {
                    args["cwd"] = json!(cwd);
                }
                (kind.to_owned(), command.to_owned(), Some(args))
            } else {
                let Some(tool) = text(data, "mcp_tool_name") else {
                    return;
                };
                let name = text(data, "mcp_server_name")
                    .map_or_else(|| tool.to_owned(), |s| format!("mcp__{s}__{tool}"));
                (name, String::new(), data.get("mcp_tool_arguments").cloned())
            };
            let label = if detail.is_empty() {
                format!("[Tool: {name}]")
            } else {
                format!("[Tool: {name}]\n{detail}")
            };
            emit(
                "assistant",
                None,
                label,
                Some(NormalizedInvocation {
                    kind: "tool".into(),
                    name: name.clone(),
                    raw_name: None,
                    call_id: None,
                    arguments: args,
                }),
            );
            if let Some(output) = text(data, "output") {
                emit("tool", Some(&name), output.to_owned(), None);
            }
        }
        "code_action" | "view_file" | "list_directory" | "find" | "grep_search"
        | "list_resources" => {
            // These steps describe an observed operation. Keep the searchable
            // result and selected parameters without asserting a second model call.
            let mut attrs = Map::new();
            for key in [
                "path",
                "search_path",
                "search_directory",
                "query",
                "pattern",
                "server_name",
                "total_results",
                "start_line",
                "end_line",
            ] {
                if let Some(value) = data.get(key).filter(|v| v.is_string() || v.is_number()) {
                    attrs.insert(key.to_owned(), value.clone());
                }
            }
            let body = match kind {
                "code_action" => text(data, "new_content"),
                "view_file" => text(data, "content"),
                _ => text(data, "output"),
            };
            if attrs.is_empty() && body.is_none() {
                return;
            }
            let details = attrs
                .iter()
                .map(|(key, v)| {
                    format!(
                        "{key}: {}",
                        v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut content = format!("[{kind}]");
            for part in [Some(details.as_str()), body]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
            {
                content.push('\n');
                content.push_str(part);
            }
            emit("tool", Some(kind), content, None);
        }
        _ => {}
    }
}

/// Counts the bytes its reader hands out.
struct Counted<R> {
    inner: R,
    total: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.total.set(self.total.get().saturating_add(read as u64));
        Ok(read)
    }
}

pub(super) fn read(path: &Path, ctx: &ScanContext) -> Result<Vec<NormalizedMessage>> {
    // `JsonlLines` bounds no source size here. Read at most one byte past the
    // limit, so a file that grows while it is read cannot run on, and refuse a
    // transcript that reaches that byte rather than index part of it.
    let file = File::open(path)?;
    if file
        .metadata()
        .is_ok_and(|metadata| metadata.len() > MAX_SCAN_FILE_BYTES)
    {
        bail!("Cascade transcript is larger than {MAX_SCAN_FILE_BYTES} bytes");
    }
    let total = Rc::new(Cell::new(0));
    let reader = BufReader::new(Counted {
        inner: file.take(MAX_SCAN_FILE_BYTES.saturating_add(1)),
        total: Rc::clone(&total),
    });
    let mut messages = Vec::new();
    for (i, line) in JsonlLines::new(reader).enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if i > 0 && i % 256 == 0 {
            ctx.tick();
        }
        let step: Value = serde_json::from_str(line.trim_start_matches('\u{feff}'))
            .with_context(|| format!("invalid Cascade transcript at line {}", i + 1))?;
        read_step(&step, &mut messages);
    }
    if total.get() > MAX_SCAN_FILE_BYTES {
        bail!("Cascade transcript grew past {MAX_SCAN_FILE_BYTES} bytes while it was read");
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_transcript_over_the_size_limit_is_refused_not_read_in_part() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.jsonl");
        let file = File::create(&path).unwrap();
        file.set_len(MAX_SCAN_FILE_BYTES + 1).unwrap();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let error = read(&path, &ctx).unwrap_err();
        assert!(error.to_string().contains("larger than"), "{error:#}");
    }
}
