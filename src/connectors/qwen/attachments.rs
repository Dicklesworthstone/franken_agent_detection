//! Searchable representations of the media emitted by Qwen's native replay.
use std::fmt::Write as _;

use serde_json::{Value, json};

pub(super) struct Reference {
    pub(super) label: String,
    pub(super) metadata: Value,
}

pub(super) fn inline_image(part: &Value) -> Option<&str> {
    let data = part.get("inlineData")?;
    data.get("data")?.as_str().filter(|data| !data.is_empty())?;
    data.get("mimeType")?
        .as_str()
        .filter(|mime| mime.starts_with("image/"))
}

fn attachment(reference: &Value) -> Option<Reference> {
    let kind = reference.get("type")?.as_str()?;
    let id = reference.get("attachmentId")?.as_str()?;
    let mime = reference.get("mimeType")?.as_str()?;
    let size = reference.get("size")?.as_u64()?;
    let label = match kind {
        "image" => format!("[image: {mime}]"),
        "resource" => format!("[attachment: {id} ({mime})]"),
        _ => return None,
    };
    Some(Reference {
        label,
        metadata: json!({ "type": kind, "attachmentId": id, "mimeType": mime, "size": size }),
    })
}

fn resource_link(link: &Value) -> Option<Reference> {
    if link.get("type")?.as_str()? != "resource_link" {
        return None;
    }
    let uri = link.get("uri")?.as_str().filter(|uri| !uri.is_empty())?;
    let name = link.get("name")?.as_str()?;
    let mut metadata = json!({ "type": "resource_link", "name": name });
    // Data URLs contain the attachment bytes themselves.
    if !uri
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        metadata["uri"] = uri.into();
    }
    if let Some(mime) = link.get("mimeType").and_then(Value::as_str) {
        metadata["mimeType"] = mime.into();
    }
    Some(Reference {
        label: format!("[resource: {name}]"),
        metadata,
    })
}

pub(super) fn references(record: &Value) -> Vec<Reference> {
    let payload = &record["systemPayload"];
    let array = |key: &str| {
        payload
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
    };
    array("attachmentReferences")
        .filter_map(attachment)
        .chain(array("resourceLinks").filter_map(resource_link))
        .collect()
}

pub(super) fn visible_text<'a>(text: &'a str, references: &[Reference]) -> &'a str {
    // The writer appends one encodeURIComponent-escaped token per durable
    // resource. Only remove the exact generated suffix, never inline mentions.
    let mut suffix = String::new();
    for reference in references {
        if reference.metadata["type"] != "resource" {
            continue;
        }
        let Some(id) = reference.metadata["attachmentId"].as_str() else {
            continue;
        };
        if !suffix.is_empty() {
            suffix.push('\n');
        }
        suffix.push_str("@attachment:///");
        for byte in id.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
                suffix.push(char::from(byte));
            } else {
                write!(suffix, "%{byte:02X}").expect("writing to a String");
            }
        }
    }
    if suffix.is_empty() {
        return text;
    }
    if text == suffix {
        return "";
    }
    text.strip_suffix(&suffix)
        .and_then(|prefix| prefix.strip_suffix("\n\n"))
        .unwrap_or(text)
}
