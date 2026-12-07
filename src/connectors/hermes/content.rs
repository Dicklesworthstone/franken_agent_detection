//! Native content codec in NousResearch/hermes-agent@353b86cc2c9e45fda13f61134f2ad31352186f2f,
//! `persistence/sqlite/conversation/_store/messages.py`
//! (`_encode_content` and `_decode_content`).

use serde_json::Value;

use crate::NormalizedInvocation;
use crate::connectors::utils::{extract_content_part, flatten_content};

/// Only the producer's sentinel marks structured content. Ordinary JSON-shaped
/// prose and escaped literal sentinels retain their original text.
fn decode(raw: &str) -> String {
    let Some(encoded) = raw.strip_prefix("\0json:") else {
        return raw.to_owned();
    };
    let Ok(value) = serde_json::from_str::<Value>(encoded) else {
        return raw.to_owned();
    };
    if value.is_object() {
        extract_content_part(&value).unwrap_or_default()
    } else {
        flatten_content(&value)
    }
}

/// Give tool-only turns searchable text while keeping structured invocations.
pub(super) fn render(raw: &str, reasoning: &str, invocations: &[NormalizedInvocation]) -> String {
    let mut text = decode(raw);
    if !reasoning.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n[reasoning]\n");
        }
        text.push_str(reasoning);
    }
    for invocation in invocations {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(invocation.raw_name.as_deref().unwrap_or(&invocation.name));
        if let Some(arguments) = &invocation.arguments {
            text.push(' ');
            text.push_str(&arguments.to_string());
        }
    }
    text
}
