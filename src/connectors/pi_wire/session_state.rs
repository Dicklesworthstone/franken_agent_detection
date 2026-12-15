//! Persisted pi_agent_rust navigation and workspace state.
//!
//! Workdir bindings are session-wide metadata, independent of the active
//! branch. The immutable header cwd is provenance, not the current binding.
//! Contract: <https://github.com/Dicklesworthstone/pi_agent_rust/blob/57c710c7b52e6e395b9ae9198534cfedce45925a/src/session_workdir.rs>

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use super::WireEntry;

const BINDING_PREFIX: &str = "pi.session.workdir.";
const BINDING_TYPE: &str = "pi.session.workdir.v1";

pub(super) fn is_binding_entry(value: &Value) -> bool {
    value["type"] == "custom"
        && value["customType"]
            .as_str()
            .is_some_and(|kind| kind.starts_with(BINDING_PREFIX))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkdirBinding {
    original_cwd: String,
    previous_cwd: String,
    cwd: String,
}

/// Interpret stored path syntax without consulting the scanning host's disk.
/// A Windows-origin archive remains meaningful when read on a Unix host.
fn absolute_workspace(path: &str) -> bool {
    if path.contains('\0') {
        return false;
    }
    let bytes = path.as_bytes();
    if path.starts_with('/')
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\'))
    {
        return true;
    }
    path.strip_prefix("\\\\").is_some_and(|unc| {
        let mut parts = unc.split(['/', '\\']);
        parts.next().is_some_and(|part| !part.is_empty())
            && parts.next().is_some_and(|part| !part.is_empty())
    })
}

pub(super) fn workspace(
    header: Option<PathBuf>,
    entries: &[WireEntry],
    agent_slug: &str,
) -> (Option<PathBuf>, Option<Value>) {
    if agent_slug != "pi_agent" {
        return (header, None);
    }
    let Some(entry) = entries
        .iter()
        .rev()
        .find(|entry| is_binding_entry(&entry.value))
    else {
        return (header, None);
    };
    let kind = entry.value["customType"].as_str().unwrap_or_default();
    let mut metadata = json!({
        "status": "invalid",
        "custom_type": kind,
        "entry_id": entry.id,
        "source_line": entry.line,
        "original_cwd": header,
    });
    if kind != BINDING_TYPE {
        metadata["status"] = "unsupported".into();
        return (None, Some(metadata));
    }
    let binding = entry
        .value
        .get("data")
        .and_then(|value| WorkdirBinding::deserialize(value).ok());
    let Some(binding) = binding.filter(|binding| {
        header.as_deref().and_then(Path::to_str) == Some(binding.original_cwd.as_str())
            && absolute_workspace(&binding.cwd)
    }) else {
        // Retain searchable history without falsely associating it with a
        // superseded directory. Never revive an older invalidated binding.
        return (None, Some(metadata));
    };
    metadata["status"] = "attached".into();
    metadata["previous_cwd"] = binding.previous_cwd.into();
    metadata["cwd"] = binding.cwd.clone().into();
    (Some(PathBuf::from(binding.cwd)), Some(metadata))
}
