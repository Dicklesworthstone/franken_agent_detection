//! Descriptors for native Pi image, audio, and video content, without reading bytes.
//!
//! Contracts: earendil-works/pi@c4c99adbc7e6b61546c921d7a2a41b74db125555,
//! packages/ai/src/types.ts; `pi_agent_rust` at e48fb1079fe2bc0d283092f76eac3f657be5a2b4,
//! src/session_sqlite/attachments.rs. SQLite replaces `data` with a bounded
//! `$piBlob` reference; the reference itself is enough to retain the turn.
//! Media and JSONL references: `pi_agent_rust` at
//! b44e22039aeb164cf0da8dabd03d9308544d2d30, src/model.rs (`MediaContent`)
//! and src/session/attachments.rs (`BlobRef`, `is_attachment`). The JSONL
//! producer stores image and media bytes outside the transcript using the same
//! reference shape as SQLite.
//! Neither inline bytes nor external blobs belong in searchable content.

use serde_json::{Map, Value, json};

pub(super) struct Attachment {
    pub label: String,
    pub metadata: Value,
}

/// Match the shared native descriptor contract without opening recorded media.
pub(in crate::connectors) fn supported(block: &Value) -> bool {
    image(block).is_some() || media(block).is_some()
}

fn attachment_mime<'a>(value: &'a Value, kinds: &[&str]) -> Option<&'a str> {
    let mime = value.get("mimeType")?.as_str()?.trim();
    let (kind, subtype) = mime.split_once('/')?;
    // Native MIME labels are short ASCII tokens. Bound both the label
    // and metadata, and reject a data URL or arbitrary text in this field.
    (mime.len() <= 255
        && kinds
            .iter()
            .any(|candidate| kind.eq_ignore_ascii_case(candidate))
        && !subtype.is_empty()
        && subtype.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'!' | b'#' | b'$' | b'&' | b'^' | b'_' | b'.' | b'+' | b'-'
                )
        }))
    .then_some(mime)
}

/// Validate the recorded reference shape, without claiming its blob was read
/// or verified. The archive's established read path does not hydrate media.
fn blob_reference(data: &Value) -> Option<(&str, u64)> {
    let reference = data.as_object()?;
    if reference.len() != 3 {
        return None;
    }
    let digest = reference.get("$piBlob")?.as_str()?;
    let hash = digest.strip_prefix("sha256:")?;
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || !matches!(
            reference.get("encoding")?.as_str()?,
            "base64" | "base64NoPad"
        )
    {
        return None;
    }
    let size = reference.get("sizeBytes")?.as_u64()?;
    (1..=64 * 1024 * 1024)
        .contains(&size)
        .then_some((digest, size))
}

pub(super) fn image(block: &Value) -> Option<Attachment> {
    if block.get("type")?.as_str()? != "image" {
        return None;
    }
    let mime = attachment_mime(block, &["image"])?;
    let data = block.get("data")?;
    let mut metadata = json!({"type": "image", "mimeType": mime});
    if let Some(data) = data.as_str() {
        if data.trim().is_empty() {
            return None;
        }
    } else {
        let (digest, size) = blob_reference(data)?;
        metadata["storage"] = "sqlite_blob".into();
        metadata["digest"] = digest.into();
        metadata["size_bytes"] = size.into();
    }
    Some(Attachment {
        label: format!("[image: {mime}]"),
        metadata,
    })
}

/// Match the producer's bounded, printable media source label. The label is
/// optional and never used as a path or as a reason to read an attachment.
fn media_name(name: &str) -> Option<String> {
    let name: String = name
        .trim()
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(ch, '\u{200e}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(120)
        .collect();
    (!name.is_empty()).then_some(name)
}

pub(super) fn media(block: &Value) -> Option<Attachment> {
    if block.get("type")?.as_str()? != "media" {
        return None;
    }
    let mime = attachment_mime(block, &["audio", "video"])?;
    let name = match block.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => media_name(name),
        _ => return None,
    };
    let mut metadata = json!({"type": "media", "mimeType": mime});
    let data = block.get("data")?;
    if let Some(data) = data.as_str() {
        if data.trim().is_empty() {
            return None;
        }
    } else {
        let (digest, size) = blob_reference(data)?;
        // The same native reference is used by JSONL and SQLite. Projection
        // establishes its recorded shape, without claiming to verify a blob.
        metadata["storage"] = "pi_blob".into();
        metadata["digest"] = digest.into();
        metadata["size_bytes"] = size.into();
    }
    let label = if let Some(name) = name {
        let label = format!("[media: {name} ({mime})]");
        metadata["name"] = name.into();
        label
    } else {
        format!("[media: {mime}]")
    };
    Some(Attachment { label, metadata })
}

pub(in crate::connectors) fn annotate(
    content: Option<&Value>,
    provenance: &mut Map<String, Value>,
) {
    let attachments: Vec<_> = content
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, block)| {
            let mut metadata = image(block).or_else(|| media(block))?.metadata;
            metadata["content_index"] = index.into();
            Some(metadata)
        })
        .collect();
    if !attachments.is_empty() {
        provenance.insert("attachments".into(), attachments.into());
    }
}
