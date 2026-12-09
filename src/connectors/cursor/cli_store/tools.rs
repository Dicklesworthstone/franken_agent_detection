//! Typed tool calls in the selected ConversationStep projection.
//! Numeric fields come from agent.v1 ToolCall, ShellToolCall, ReadToolCall
//! and EditToolCall in the published Cursor wire schema.

use anyhow::ensure;
use serde_json::Value;

use super::{Fields, NormalizedMessage, Read, Result, json, message};
use crate::types::NormalizedInvocation;

const CASES: &[(u64, &str)] = &[(1, "Shell"), (8, "Read"), (12, "Edit")];

pub(super) fn recognized(fields: &Fields<'_>) -> bool {
    CASES
        .iter()
        .any(|(tag, _)| fields.all(*tag).next().is_some())
}

pub(super) fn append(
    read: &mut Read<'_>,
    envelope: &Fields<'_>,
    messages: &mut Vec<NormalizedMessage>,
) -> Result<()> {
    for &(tag, name) in CASES {
        let Some(data) = envelope.all(tag).next() else {
            continue;
        };
        let call = Fields::parse(data)?;
        let args = call.all(1).next().map(Fields::parse).transpose()?;
        let id = envelope.text(57).or_else(|| {
            if tag == 1 {
                args.as_ref()?.text(4)
            } else {
                None
            }
        });
        let mut invocation = message(
            "assistant",
            None,
            format!("[Tool: {name}]"),
            envelope.timestamp(59),
        );
        invocation.extra = json!({"cass": {"tool_call_count": 1}});
        invocation.invocations.push(NormalizedInvocation {
            name: name.to_owned(),
            raw_name: None,
            kind: "tool".to_owned(),
            call_id: id.map(str::to_owned),
            arguments: args.as_ref().map(|fields| arguments(tag, fields)),
        });
        messages.push(invocation);

        if let Some(bytes) = call.all(2).next() {
            let result = Fields::parse(bytes)?;
            if let Some((status, content, extra)) = outcome(read, tag, &result)? {
                let mut output = message(
                    "tool",
                    Some(name),
                    content.unwrap_or_else(|| format!("{name}: {status}")),
                    envelope.timestamp(60),
                );
                output.extra = extra;
                output.extra["status"] = json!(status);
                if let Some(id) = id {
                    output.extra["tool_call_id"] = json!(id);
                }
                messages.push(output);
            }
        }
        break;
    }
    Ok(())
}

fn arguments(tag: u64, args: &Fields<'_>) -> Value {
    let mut values = json!({});
    if tag == 1 {
        for (field, key) in [(1, "command"), (2, "workingDirectory"), (15, "description")] {
            if let Some(text) = args.text(field) {
                values[key] = json!(text);
            }
        }
    } else {
        if let Some(path) = args.text(1) {
            values["path"] = json!(path);
        }
        if tag == 8 {
            for (field, key) in [(2, "offset"), (3, "limit")] {
                if let Some(n) = args.int(field) {
                    values[key] = json!(n as i32);
                }
            }
        }
    }
    values
}

type Outcome = (&'static str, Option<String>, Value);

fn outcome(read: &mut Read<'_>, tool: u64, result: &Fields<'_>) -> Result<Option<Outcome>> {
    let variants: &[(u64, &str)] = match tool {
        1 => &[
            (1, "success"),
            (2, "failure"),
            (3, "timeout"),
            (4, "rejected"),
            (5, "spawn_error"),
            (7, "permission_denied"),
        ],
        8 => &[(1, "success"), (2, "error")],
        12 => &[
            (1, "success"),
            (2, "file_not_found"),
            (3, "read_permission_denied"),
            (4, "write_permission_denied"),
            (6, "rejected"),
            (7, "error"),
        ],
        _ => return Ok(None),
    };
    for &(case, status) in variants {
        let Some(data) = result.all(case).next() else {
            continue;
        };
        let details = Fields::parse(data)?;
        let mut extra = json!({});
        let content = match (tool, case) {
            (1, 1 | 2) => {
                extra["exit_code"] = json!(details.int(3).unwrap_or_default() as i32);
                let interleaved = if case == 1 { 10 } else { 9 };
                details.text(interleaved).map(str::to_owned).or_else(|| {
                    let streams: Vec<_> = [details.text(5), details.text(6)]
                        .into_iter()
                        .flatten()
                        .collect();
                    (!streams.is_empty()).then(|| streams.join("\n"))
                })
            }
            (1, 3) => {
                if let Some(ms) = details.int(3) {
                    extra["timeout_ms"] = json!(ms as i32);
                }
                None
            }
            (1, _) => details.text(3).map(str::to_owned),
            (8, 1) => read_text(read, &details)?,
            (8, 2) => details.text(1).map(str::to_owned),
            // An EditSuccess can also carry before/after copies of the whole file.
            // Only project the edit's diff or user-facing message.
            (12, 1) => details
                .text(5)
                .or_else(|| details.text(8))
                .map(str::to_owned),
            (12, _) => details
                .text(2)
                .or_else(|| details.text(1))
                .map(str::to_owned),
            _ => None,
        };
        return Ok(Some((status, content, extra)));
    }
    Ok(None)
}

fn read_text(read: &mut Read<'_>, success: &Fields<'_>) -> Result<Option<String>> {
    if let Some(text) = success.text(1) {
        return Ok(Some(text.to_owned()));
    }
    // DataBlobId (9) denotes binary content. Only ContentBlobId (10) is
    // the textual result returned to the agent.
    if let Some(id) = success.all(10).next() {
        ensure!(id.len() == 32, "invalid Cursor read result blob ID");
        let bytes = read.node(id, |_| false)?.into_owned();
        return Ok(String::from_utf8(bytes)
            .ok()
            .filter(|text| !text.contains('\0')));
    }
    Ok(None)
}
