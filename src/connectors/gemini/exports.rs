//! Gemini CLI's /export-session writes the resolved ConversationRecord to a chosen file.
use std::fs::File;
use std::io::BufReader;

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, de::IgnoredAny};

use super::{BudgetReader, DiscoveredSourceFile, MAX_SCAN_FILE_BYTES, json_read_error};

/// Read only the fields that establish ownership, without allocating message
/// bodies or decoding attachments before the host decides to scan the source.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    session_id: String,
    project_hash: String,
    #[serde(rename = "startTime")]
    _start: DateTime<FixedOffset>,
    #[serde(rename = "lastUpdated")]
    _end: DateTime<FixedOffset>,
    kind: Option<String>,
    #[serde(rename = "messages")]
    _messages: Vec<IgnoredAny>,
}

pub(super) fn admitted(source: &DiscoveredSourceFile) -> Result<bool> {
    if source
        .size_bytes
        .is_some_and(|size| size > MAX_SCAN_FILE_BYTES)
    {
        return Ok(false);
    }
    let file = File::open(&source.source_path)?;
    let reader = BufReader::new(BudgetReader::new(file, MAX_SCAN_FILE_BYTES));
    match serde_json::from_reader::<_, Header>(reader) {
        Ok(header) => Ok(!header.session_id.trim().is_empty()
            // CLI getProjectHash hashes the project path with SHA-256.
            && header.project_hash.len() == 64
            && header.project_hash.bytes().all(|b| b.is_ascii_hexdigit())
            && header.kind.as_deref().is_none_or(|kind| kind == "main")),
        Err(error) if error.is_io() => Err(json_read_error(error)),
        Err(_) => Ok(false),
    }
}
