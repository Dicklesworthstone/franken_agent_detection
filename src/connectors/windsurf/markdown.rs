//! Plaintext produced by Cascade's Download Trajectory command. Public examples:
//! https://gist.github.com/mxmilkiib/fbed2ccb58810747c55a81a1646943d0
//! https://gist.github.com/bitkarrot/2b303151ee52b2fb575de21599ebb131
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use anyhow::Result;
use base64::prelude::*;
use serde_json::json;

use super::super::source_read::{BudgetReader, SourceSnapshot};
use super::super::utils::MAX_SCAN_FILE_BYTES;
use super::{DiscoveredSourceFile, ScanContext, ScanRoot};
use crate::types::NormalizedMessage;

const NOTICE: &str = "Note: _This is purely the output of the chat conversation and does not contain any raw data, codebase snippets, etc. used to generate the output._";

pub(super) fn is_export(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

fn role(line: &str) -> Option<&'static str> {
    match line {
        "### User Input" => Some("user"),
        "### Planner Response" => Some("assistant"),
        _ => None,
    }
}

/// Limit signature probing even for an unrelated document whose first line is huge.
/// Leave the reader positioned after the first speaker's heading.
fn prologue(reader: &mut impl BufRead) -> io::Result<Option<&'static str>> {
    let mut prefix = reader.take(4096);
    let mut bytes = Vec::new();
    for field in 0..3 {
        loop {
            bytes.clear();
            if prefix.read_until(b'\n', &mut bytes)? == 0 {
                return Ok(None);
            }
            let Ok(line) = std::str::from_utf8(&bytes) else {
                return Ok(None);
            };
            let line = line.trim_end_matches(['\r', '\n']);
            if field > 0 && line.trim().is_empty() {
                continue;
            }
            match field {
                0 if line.trim_start_matches('\u{feff}') == "# Cascade Chat Conversation" => {}
                1 if line.trim() == NOTICE => {}
                2 => return Ok(role(line)),
                _ => return Ok(None),
            }
            break;
        }
    }
    Ok(None)
}

pub(super) fn admitted(source: &DiscoveredSourceFile) -> Result<bool> {
    if !is_export(&source.source_path) {
        return Ok(true);
    }
    let snapshot = SourceSnapshot::capture(source)?;
    let mut reader = BufReader::new(File::open(&source.source_path)?);
    let accepted = prologue(&mut reader)?.is_some();
    snapshot.check(&source.source_path)?;
    Ok(accepted)
}

pub(super) fn external_id(path: &Path, root: &ScanRoot) -> String {
    // Native hooks carry a trajectory ID in the filename; Markdown filenames
    // are user-editable conversation titles. A remote identity belongs to the
    // source machine and must survive a move of the local transport directory.
    let location = root.mirrored_source_path.as_ref().map_or_else(
        || {
            let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            BASE64_URL_SAFE_NO_PAD.encode(path.as_os_str().as_encoded_bytes())
        },
        |remote| BASE64_URL_SAFE_NO_PAD.encode(remote.as_bytes()),
    );
    let origin = BASE64_URL_SAFE_NO_PAD.encode(root.origin.source_id.as_bytes());
    format!("windsurf-export/{origin}/{location}")
}

fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let value = line.trim_start_matches(' ');
    if line.len() - value.len() > 3 {
        return None;
    }
    let marker = *value.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let n = value.bytes().take_while(|&b| b == marker).count();
    (n >= 3).then(|| (marker, n, &value[n..]))
}

fn is_action(text: &str) -> bool {
    matches!(
        text,
        "Edited relevant file"
            | "Updated todo list"
            | "Checked command status"
            | "Grep searched codebase"
            | "Searched filesystem"
            | "Found code context"
    ) || ((text.starts_with("Viewed [") || text.starts_with("Listed directory ["))
        && text.contains("](")
        && text.trim_end().ends_with(')'))
        || text.starts_with("Read terminal output: ")
}

fn emit(messages: &mut Vec<NormalizedMessage>, role: &str, content: String) {
    if content.trim().is_empty() {
        return;
    }
    let action = role == "tool";
    messages.push(NormalizedMessage {
        idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
        role: role.to_owned(),
        author: action.then(|| "cascade_action".to_owned()),
        created_at: None,
        content,
        extra: if action {
            json!({"cass":{"tool_call_count":0},"step_type":"export_action"})
        } else {
            json!({})
        },
        invocations: Vec::new(),
        snippets: Vec::new(),
    });
}

fn flush(messages: &mut Vec<NormalizedMessage>, role: &str, body: &mut String) {
    body.truncate(body.trim_end_matches('\n').len());
    emit(messages, role, std::mem::take(body));
}

pub(super) fn read(path: &Path, ctx: &ScanContext) -> Result<Vec<NormalizedMessage>> {
    let mut reader = BufReader::new(BudgetReader::new(File::open(path)?, MAX_SCAN_FILE_BYTES));
    let Some(mut speaker) = prologue(&mut reader)? else {
        return Ok(Vec::new());
    };
    let mut messages = Vec::new();
    let mut body = String::new();
    let mut opened_fence = None;
    let mut command: Option<String> = None;
    let mut blank_before = true;
    for (i, line) in reader.lines().enumerate() {
        let line = line?;
        if i > 0 && i % 256 == 0 {
            ctx.tick();
        }
        if let Some(pending) = &mut command {
            pending.push('\n');
            pending.push_str(&line);
            if line.ends_with("`*") {
                pending.pop();
                flush(&mut messages, speaker, &mut body);
                emit(&mut messages, "tool", std::mem::take(pending));
                command = None;
            }
            blank_before = false;
            continue;
        }
        if let Some((c, n, rest)) = fence(&line) {
            match opened_fence {
                Some((mark, width)) if mark == c && n >= width && rest.trim().is_empty() => {
                    opened_fence = None;
                }
                None if c != b'`' || !rest.contains('`') => opened_fence = Some((c, n)),
                _ => {}
            }
        } else if opened_fence.is_none() && blank_before {
            if let Some(next) = role(&line) {
                flush(&mut messages, speaker, &mut body);
                speaker = next;
                blank_before = false;
                continue;
            }
            if let Some(action) = line.strip_prefix("*User accepted the command `") {
                if action.ends_with("`*") {
                    flush(&mut messages, speaker, &mut body);
                    emit(&mut messages, "tool", line[1..line.len() - 1].to_owned());
                } else {
                    command = Some(line[1..].to_owned());
                }
                blank_before = false;
                continue;
            }
            if let Some(action) = line
                .strip_prefix('*')
                .and_then(|s| s.strip_suffix('*'))
                .filter(|s| is_action(s))
            {
                flush(&mut messages, speaker, &mut body);
                emit(&mut messages, "tool", action.trim_end().to_owned());
                blank_before = false;
                continue;
            }
        }
        blank_before = line.trim().is_empty();
        if !body.is_empty() || !blank_before {
            body.push_str(&line);
            body.push('\n');
        }
    }
    if let Some(pending) = command {
        // An unfinished emphasis span is still part of the speaker's prose.
        body.push('*');
        body.push_str(&pending);
    }
    flush(&mut messages, speaker, &mut body);
    Ok(messages)
}
