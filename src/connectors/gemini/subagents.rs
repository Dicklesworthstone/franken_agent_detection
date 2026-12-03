//! Native Gemini delegated histories use the same message/replay format as
//! main sessions. Only their paths, identity and workspace metadata differ.
//!
//! Producer: google-gemini/gemini-cli@d2d10b90a3213704c77c31b58cbb5669cfdadecd,
//! chatRecordingService.ts and utils/fileUtils.ts.

use std::fs;
use std::path::Path;

use serde_json::{Map, Value};

pub(super) fn skip_subagents() -> bool {
    std::env::var("CASS_SKIP_SUBAGENTS").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

pub(super) fn path_without_links(path: &Path) -> bool {
    // WalkDir does not follow descendant links, but an exact watcher root
    // could otherwise bypass that rule through a linked file/parent/chats.
    path.ancestors().take(3).all(|component| {
        fs::symlink_metadata(component).is_ok_and(|metadata| !metadata.file_type().is_symlink())
    })
}

#[derive(Debug)]
pub(super) struct Identity {
    session_id: String,
    project_hash: String,
}

impl Identity {
    pub(super) fn from_header(path: &Path, header: &Map<String, Value>) -> Option<Self> {
        let (_, filename_agent) = crate::gemini_subagent_path_identity(path)?;
        if header.get("kind").and_then(Value::as_str) != Some("subagent")
            || ["id", "$set", "$patch", "$rewindTo"]
                .iter()
                .any(|field| header.contains_key(*field))
        {
            return None;
        }
        let session_id = header.get("sessionId")?.as_str()?;
        let project_hash = header.get("projectHash")?.as_str()?;
        if session_id.trim().is_empty() || project_hash.trim().is_empty() {
            return None;
        }
        // JavaScript's /[^a-zA-Z0-9_-]/g operates on UTF-16 code units.
        // Preserve that exact mapping even for supplementary Unicode IDs.
        let sanitized: String = session_id
            .encode_utf16()
            .map(|unit| match u8::try_from(unit) {
                Ok(byte) if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-') => {
                    char::from(byte)
                }
                _ => '_',
            })
            .collect();
        (sanitized == filename_agent).then(|| Self {
            session_id: session_id.to_owned(),
            project_hash: project_hash.to_owned(),
        })
    }

    pub(super) fn accepts_update(&self, fields: &Map<String, Value>) -> bool {
        [
            ("sessionId", self.session_id.as_str()),
            ("projectHash", self.project_hash.as_str()),
            ("kind", "subagent"),
        ]
        .iter()
        .all(|(field, expected)| {
            fields
                .get(*field)
                .is_none_or(|value| value.as_str() == Some(*expected))
        })
    }
}
