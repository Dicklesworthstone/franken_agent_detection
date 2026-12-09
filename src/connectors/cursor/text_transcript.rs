//! Cursor's legacy plain-text Agent transcript. The producer documents role,
//! thinking and tool markers at https://forum.cursor.com/t/145181 and the
//! switch to JSONL at https://forum.cursor.com/t/154777.

use std::io::{self, BufRead};

use serde_json::{Value, json};

use crate::connectors::jsonl::JsonlLines;
use crate::connectors::utils::{MAX_SCAN_FILE_BYTES, unwrap_skill_invocations};
use crate::types::{NormalizedInvocation, NormalizedMessage};

enum Section {
    User,
    Assistant,
    Thinking,
    Call(String),
    Result(String),
}

impl Section {
    fn emit(self, body: &str, messages: &mut Vec<NormalizedMessage>) {
        let text = body.trim_matches('\n');
        let mut invocations = Vec::new();
        let mut extra = json!({});
        let (role, author, content) = match self {
            Self::User => {
                let content = text
                    .trim()
                    .strip_prefix("<user_query>")
                    .and_then(|query| query.strip_suffix("</user_query>"))
                    .map_or(text, str::trim);
                ("user", None, content.to_owned())
            }
            Self::Assistant => ("assistant", None, text.to_owned()),
            Self::Thinking => ("assistant", Some("reasoning".to_owned()), text.to_owned()),
            Self::Call(name) => {
                let arguments = (!text.trim().is_empty()).then(|| {
                    // Labelled lines are the producer's display format, not a
                    // reversible serialization. Preserve them without guessing.
                    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
                });
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_owned(),
                    name: name.clone(),
                    raw_name: None,
                    call_id: None,
                    arguments,
                });
                unwrap_skill_invocations(&mut invocations);
                extra = json!({"cass": {"tool_call_count": 1}});
                let label = format!("[Tool: {name}]");
                let content = if text.is_empty() {
                    label
                } else {
                    format!("{label}\n{text}")
                };
                ("assistant", None, content)
            }
            Self::Result(name) => {
                // Cursor sometimes persisted only the result marker.
                let content = if text.trim().is_empty() {
                    "[Tool result]"
                } else {
                    text
                };
                ("tool", Some(name), content.to_owned())
            }
        };
        if !content.trim().is_empty() {
            messages.push(NormalizedMessage {
                idx: 0,
                role: role.to_owned(),
                author,
                created_at: None,
                content,
                extra,
                invocations,
                snippets: Vec::new(),
            });
        }
    }
}

fn marker(line: &str, section: Option<&Section>) -> Option<(Section, String)> {
    if line == "user:" {
        return Some((Section::User, String::new()));
    }
    if line == "assistant:" {
        return Some((Section::Assistant, String::new()));
    }
    if matches!(section, None | Some(Section::User)) {
        return None;
    }
    if line == "[Thinking]" || line.starts_with("[Thinking] ") {
        return Some((
            Section::Thinking,
            line["[Thinking]".len()..].trim_start().to_owned(),
        ));
    }
    for (prefix, call) in [("[Tool call] ", true), ("[Tool result] ", false)] {
        if let Some(name) = line.strip_prefix(prefix).map(str::trim)
            && !name.is_empty()
            && !name.contains(char::is_whitespace)
        {
            let name = name.to_owned();
            return Some((
                if call {
                    Section::Call(name)
                } else {
                    Section::Result(name)
                },
                String::new(),
            ));
        }
    }
    None
}

pub(super) fn read(reader: impl BufRead) -> io::Result<Vec<NormalizedMessage>> {
    let mut section = None;
    let mut body = String::new();
    let mut messages = Vec::new();
    let mut fence = None;
    let mut in_query = false;
    for (index, line) in JsonlLines::with_byte_limit(reader, MAX_SCAN_FILE_BYTES).enumerate() {
        let line = line?;
        let line = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            &line
        };
        if fence.is_none()
            && !in_query
            && let Some((next, initial)) = marker(line.trim_end(), section.as_ref())
        {
            if let Some(previous) = section.replace(next) {
                previous.emit(&body, &mut messages);
            }
            body = initial;
            if !body.is_empty() {
                body.push('\n');
            }
            continue;
        }
        if section.is_none() {
            if line.trim().is_empty() {
                continue;
            }
            // Unrelated text files in a selected project are not histories.
            return Ok(Vec::new());
        }

        let trimmed = line.trim_start();
        // Preserve literal role and tool markers in fenced examples.
        let delimiter = trimmed
            .bytes()
            .next()
            .filter(|ch| matches!(ch, b'`' | b'~'));
        if let Some(ch) = delimiter {
            let length = trimmed.bytes().take_while(|&byte| byte == ch).count();
            match fence {
                None if length >= 3 => fence = Some((ch, length)),
                Some((open, min))
                    if ch == open && length >= min && trimmed[length..].trim().is_empty() =>
                {
                    fence = None
                }
                _ => {}
            }
        }
        if fence.is_none() && matches!(section, Some(Section::User)) {
            if trimmed.starts_with("<user_query>") {
                in_query = !trimmed.trim_end().ends_with("</user_query>");
            } else if trimmed.trim_end().ends_with("</user_query>") {
                in_query = false;
            }
        }
        body.push_str(line);
        body.push('\n');
    }
    if let Some(previous) = section {
        previous.emit(&body, &mut messages);
    }
    Ok(messages)
}
