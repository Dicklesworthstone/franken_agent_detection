//! Explicit user attachments in VS Code's persisted request variable data.
//!
//! Contract: microsoft/vscode@8edcafec50cba9ee08c1307957fbbe2e57460909,
//! src/vs/workbench/contrib/chat/common/attachments/chatVariableEntries.ts
//! and common/model/chatModel.ts. Only image, file, directory, and paste
//! entries are user attachment content here. Generic/implicit variables and
//! provider metadata are not prompt text. Binary data and resource values
//! are never copied, decoded, opened, or fetched.

use serde_json::{Value, json};

const MAX_LABEL_CHARS: usize = 120;

/// Keep a short, single-line label, not a URI or a provider payload.
fn label(raw: &str) -> Option<String> {
    let name: String = raw
        .trim()
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        .take(MAX_LABEL_CHARS)
        .collect();
    if name.is_empty()
        || name.split_whitespace().any(|word| {
            let word = word.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric());
            let Some((scheme, _)) = word.split_once(':') else {
                return false;
            };
            scheme.len() > 1
                && scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
                && scheme
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'+' | b'-' | b'.'))
        })
        || name.contains("://")
    {
        None
    } else {
        Some(name)
    }
}

fn image_mime(raw: &str) -> Option<&str> {
    let mime = raw.trim();
    let (kind, subtype) = mime.split_once('/')?;
    (mime.len() <= 255
        && kind.eq_ignore_ascii_case("image")
        && !subtype.is_empty()
        && subtype.bytes().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        }))
    .then_some(mime)
}

fn language(raw: &str) -> Option<&str> {
    let language = raw.trim();
    (!language.is_empty()
        && language.len() <= 32
        && language
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'.' | b'+' | b'#' | b'-')))
    .then_some(language)
}

fn append_block(content: &mut String, block: &str) {
    if content.trim().is_empty() {
        content.clear();
    } else {
        content.push_str("\n\n");
    }
    content.push_str(block);
}

/// Append recorded attachments in native variable order. A paste's code
/// appears only in searchable text, never a second time in its descriptor.
/// Even omitted paste text belongs to the saved user request; the marker
/// explicitly distinguishes it from context actually sent to the model.
pub(super) fn append(request: &Value, content: &mut String) -> Vec<Value> {
    let Some(variables) = request
        .pointer("/variableData/variables")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    for (index, variable) in variables.iter().enumerate() {
        let Some(kind @ ("image" | "file" | "directory" | "paste")) =
            variable.get("kind").and_then(Value::as_str)
        else {
            continue;
        };
        let name = variable
            .get("name")
            .and_then(Value::as_str)
            .and_then(label)
            .or_else(|| {
                (kind == "paste")
                    .then(|| {
                        variable
                            .get("fileName")
                            .and_then(Value::as_str)
                            .and_then(label)
                    })
                    .flatten()
            });
        let detail = match kind {
            "image" => variable
                .get("mimeType")
                .and_then(Value::as_str)
                .and_then(image_mime),
            "paste" => variable
                .get("language")
                .and_then(Value::as_str)
                .and_then(language),
            _ => None,
        };
        let mut descriptor = json!({"type": kind, "variable_index": index});
        if let Some(name) = &name {
            descriptor["name"] = json!(name);
        }
        if let Some(detail) = detail {
            descriptor[if kind == "image" {
                "mimeType"
            } else {
                "language"
            }] = json!(detail);
        }

        // Preserve native OmittedState numbers. Unexpected/malformed values
        // cannot establish inclusion and are represented without copying the
        // original provider object.
        let omission = match variable.get("omittedState") {
            None => None,
            Some(value) => {
                descriptor["omitted_state"] = value
                    .as_u64()
                    .map_or_else(|| json!("unknown"), |state| json!(state));
                match value.as_u64() {
                    Some(0) => None,
                    Some(1) => Some("partially omitted from model context"),
                    Some(2) => Some("omitted from model context"),
                    Some(3) => Some("omitted from model context: image limit"),
                    _ => Some("model context inclusion unknown"),
                }
            }
        };

        let mut heading = format!("[{kind}");
        if let Some(name) = name {
            heading.push_str(": ");
            heading.push_str(&name);
        }
        if let Some(detail) = detail {
            heading.push_str(" (");
            heading.push_str(detail);
            heading.push(')');
        }
        if let Some(omission) = omission {
            heading.push_str("; ");
            heading.push_str(omission);
        }
        let code = (kind == "paste")
            .then(|| variable.get("code").and_then(Value::as_str))
            .flatten();
        if kind == "paste" && code.is_none() {
            heading.push_str("; text unavailable");
            descriptor["text_available"] = json!(false);
        }
        heading.push(']');
        append_block(content, &heading);
        if let Some(code) = code
            && !code.is_empty()
        {
            content.push('\n');
            content.push_str(code);
        }
        attachments.push(descriptor);
    }
    attachments
}
