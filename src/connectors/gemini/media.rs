//! Media parts in Gemini's native `PartListUnion` and portable snapshots.
//! Never fetch `fileUri`, decode `inlineData`, or retain the original payload.
use serde_json::{Value, json};

use super::{GeminiConnector, append_gemini_text, gemini_content_parts, gemini_parts};

fn carries_data(part: &Value) -> bool {
    part.get("inlineData").is_some()
        || part.get("fileData").is_some()
        || part.get("__binary_injection__").is_some()
        || part["type"] == "image_url"
}

pub(super) fn has_media(value: &Value) -> bool {
    gemini_parts(Some(value)).iter().any(carries_data)
}

// A response may also bring binary parts in a nested FunctionResponse or
// a scheduler's copy of the result. They warrant elision, never user turns.
fn result_has_media(value: &Value) -> bool {
    match value {
        Value::Array(parts) => parts.iter().any(result_has_media),
        Value::Object(object) => carries_data(value) || object.values().any(result_has_media),
        _ => false,
    }
}

fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.trim().is_empty())
}

fn descriptor(part: &Value) -> Option<(&'static str, Option<&str>)> {
    if part["thought"] == true || part.get("__binary_injection__").is_some() {
        return None;
    }
    let data = if let Some(inline) = part.get("inlineData") {
        nonempty(&inline["data"]).then_some(inline)?
    } else if let Some(file) = part.get("fileData") {
        if !nonempty(&file["fileUri"]) {
            return None;
        }
        if file.get("mimeType").is_none() {
            return Some(("file", None));
        }
        file
    } else if part["type"] == "image_url"
        && (nonempty(&part["url"])
            || nonempty(&part["image_url"])
            || nonempty(&part["image_url"]["url"]))
    {
        return Some(("image", None));
    } else {
        return None;
    };

    // Restrict searchable descriptors to short MIME tokens. Never allow an
    // arbitrary string (including a data URL) through the MIME field.
    let mime = data["mimeType"].as_str()?.trim();
    if mime.len() > 127 {
        return None;
    }
    let (kind, subtype) = mime.split_once('/')?;
    if subtype.is_empty()
        || !subtype
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&c))
    {
        return None;
    }
    let label = if kind.eq_ignore_ascii_case("image") {
        "image"
    } else if kind.eq_ignore_ascii_case("audio") {
        "audio"
    } else if kind.eq_ignore_ascii_case("video") {
        "video"
    } else if mime.eq_ignore_ascii_case("application/pdf") || kind.eq_ignore_ascii_case("text") {
        "document"
    } else {
        return None;
    };
    Some((label, Some(mime)))
}

pub(super) fn label_if_empty(parts: &[Value], content: &mut String) {
    if !content.trim().is_empty() {
        return;
    }
    content.clear();
    for (kind, mime) in parts.iter().filter_map(descriptor) {
        let label = mime.map_or_else(|| format!("[{kind}]"), |mime| format!("[{kind}: {mime}]"));
        append_gemini_text(content, &label);
    }
}

/// Elide raw media on mixed turns too, including malformed descriptors.
/// Keep the authored text unchanged when present. Only media-only turns
/// need a searchable label to survive the empty-message filter.
pub(super) fn project(raw: &Value, role: &str, content: &mut String) -> Option<Value> {
    let parts = gemini_content_parts(raw);
    let display = raw.get("displayContent");
    let display_media = display.is_some_and(has_media);
    if !display_media
        && !parts.iter().any(|part| {
            carries_data(part) || part.get("functionResponse").is_some_and(result_has_media)
        })
        && !["attachment_refs", "attachments"]
            .iter()
            .any(|key| raw.get(*key).is_some_and(result_has_media))
        && !raw
            .get("toolCalls")
            .and_then(Value::as_array)
            .is_some_and(|calls| {
                calls
                    .iter()
                    .any(|call| call.get("result").is_some_and(result_has_media))
            })
    {
        return None;
    }

    let mut extra = GeminiConnector::compact_fields(raw);
    for key in ["id", "type"] {
        if let Some(value) = raw[key].as_str() {
            extra[key] = value.into();
        }
    }
    if !matches!(role, "user" | "assistant") {
        return Some(extra);
    }

    // displayContent is the original prompt. Any media in the expanded
    // request may be unrelated project context or a duplicate attachment.
    let visible = if role == "user"
        && (display_media || display.is_some_and(|v| !super::gemini_part_text(v).trim().is_empty()))
    {
        gemini_parts(display)
    } else {
        parts
    };
    label_if_empty(visible, content);
    let mut attachments = Vec::new();
    for (index, part) in visible.iter().enumerate() {
        let Some((kind, mime)) = descriptor(part) else {
            continue;
        };
        let mut attachment = json!({"type": kind, "content_index": index});
        if let Some(mime) = mime {
            attachment["mimeType"] = mime.into();
        }
        attachments.push(attachment);
    }
    if !attachments.is_empty() {
        extra["cass"]["attachments"] = attachments.into();
    }
    Some(extra)
}
