//! Descriptors for native Pi image content, without reading image bytes.
//!
//! Contracts: earendil-works/pi@c4c99adbc7e6b61546c921d7a2a41b74db125555,
//! packages/ai/src/types.ts; `pi_agent_rust` at e48fb1079fe2bc0d283092f76eac3f657be5a2b4,
//! src/session_sqlite/attachments.rs. SQLite replaces `data` with a bounded
//! `$piBlob` reference; the reference itself is enough to retain the turn.
//! Neither inline bytes nor external blobs belong in searchable content.

use serde_json::{Map, Value, json};

pub(super) struct Image {
    pub label: String,
    pub metadata: Value,
}

fn image_mime(value: &Value) -> Option<&str> {
    let mime = value.get("mimeType")?.as_str()?.trim();
    let (kind, subtype) = mime.split_once('/')?;
    // Native image MIME labels are short ASCII tokens. Bound both the label
    // and metadata, and reject a data URL or arbitrary text in this field.
    (mime.len() <= 255
        && kind.eq_ignore_ascii_case("image")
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

pub(super) fn image(block: &Value) -> Option<Image> {
    if block.get("type")?.as_str()? != "image" {
        return None;
    }
    let mime = image_mime(block)?;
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
    Some(Image {
        label: format!("[image: {mime}]"),
        metadata,
    })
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
            let mut metadata = image(block)?.metadata;
            metadata["content_index"] = index.into();
            Some(metadata)
        })
        .collect();
    if !attachments.is_empty() {
        provenance.insert("attachments".into(), attachments.into());
    }
}
