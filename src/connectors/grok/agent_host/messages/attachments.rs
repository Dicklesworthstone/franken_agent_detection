//! Bounded descriptors for native AI-SDK image and file parts.
//!
//! FAD #38 uses the AI-SDK 4 model-message shape (`args` / `result`).
//! Contract: vercel/ai@d383c37072a91dfd0cebac13893dea044d9f88fa,
//! packages/ai/core/prompt/content-part.ts. Images carry `image` and an
//! optional `mimeType`; files carry `data`, `mimeType`, and an optional
//! `filename`. Payloads and provider options are never copied or opened.

use serde_json::{Value, json};

use crate::types::NormalizedMessage;

fn mime_label(raw: &str, image: bool) -> Option<&str> {
    let mime = raw.trim();
    let (kind, subtype) = mime.split_once('/')?;
    let token = |value: &str| {
        !value.is_empty()
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                    )
            })
    };
    (mime.len() <= 255
        && token(kind)
        && token(subtype)
        && (!image || kind.eq_ignore_ascii_case("image")))
    .then_some(mime)
}

fn filename_label(raw: &str) -> Option<String> {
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
        .take(120)
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Preserve the recorded part without interpreting or validating its bytes.
/// The native payload may be a string, serialized byte array, or reference.
/// An empty file still records an attachment even when it has zero bytes.
pub(super) fn project(role: &str, part: &Value, index: usize) -> Option<NormalizedMessage> {
    let (kind, field) = match part["type"].as_str()? {
        "image" => ("image", "image"),
        "file" => ("file", "data"),
        _ => return None,
    };
    match part.get(field)? {
        Value::String(value) if kind == "file" || !value.trim().is_empty() => {}
        Value::Array(value) if kind == "file" || !value.is_empty() => {}
        Value::Object(value) if !value.is_empty() => {}
        _ => return None,
    }
    let mime = part["mimeType"]
        .as_str()
        .and_then(|raw| mime_label(raw, kind == "image"));
    let filename = (kind == "file")
        .then(|| part["filename"].as_str().and_then(filename_label))
        .flatten();
    let mut metadata = json!({"type": kind, "content_index": index});
    if let Some(mime) = mime {
        metadata["mimeType"] = json!(mime);
    }
    if let Some(filename) = &filename {
        metadata["filename"] = json!(filename);
    }
    let label = match (filename.as_deref(), mime) {
        (Some(name), Some(mime)) => format!("[{kind}: {name} ({mime})]"),
        (Some(name), None) => format!("[{kind}: {name}]"),
        (None, Some(mime)) => format!("[{kind}: {mime}]"),
        (None, None) => format!("[{kind}]"),
    };
    let mut message = super::message(role, label);
    message.extra = json!({"cass": {"attachments": [metadata]}});
    Some(message)
}
