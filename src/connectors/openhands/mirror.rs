//! Preserve the ownership and identity of copied OpenHands conversation fragments.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{ConversationInput, ConversationSelection, OpenHandsConnector, ScanRoot};

/// Some(empty) is an authoritative selection which could not be resolved.
/// Callers must never probe the transport container as another local store.
pub(super) fn selections(root: &ScanRoot) -> Option<Vec<ConversationSelection>> {
    if !root.origin.is_remote() || root.mirrored_source_path.is_none() {
        return None;
    }
    Some(resolve(root))
}

fn fragment(
    root: ScanRoot,
    events: PathBuf,
    exact_event: Option<PathBuf>,
    original_id: &str,
    legacy: bool,
) -> ConversationSelection {
    let directory = if events.file_name().is_some_and(|name| name == "events") {
        events.parent().unwrap_or(&events).to_path_buf()
    } else {
        events.clone()
    };
    ConversationSelection {
        root,
        directory,
        removed_source_event: false,
        original_id: Some(original_id.to_owned()),
        inputs: vec![ConversationInput {
            legacy,
            mirror_boundary: Some(exact_event.clone().unwrap_or_else(|| events.clone())),
            events,
            exact_event,
            base_state: None,
        }],
    }
}

fn resolve(root: &ScanRoot) -> Vec<ConversationSelection> {
    let mut selected = Vec::new();
    for store in [
        &[".openhands", "conversations"][..],
        &[".openhands-state", "conversations"][..],
        &[".openhands", "sessions"][..],
        &[".openhands-state", "sessions"][..],
        &[".openhands", "users"][..],
        &[".openhands-state", "users"][..],
    ] {
        let legacy = store[1] != "conversations";
        let session_depth = if store[1] == "users" { 3 } else { 1 };
        let suffix = root.mirrored_source_suffix(store);
        if let Some(parts) = suffix.as_ref() {
            let count = parts.len();
            if legacy && store[1] == "users" && count >= 2 && parts[1] != "conversations" {
                continue;
            }
            if count >= 3
                && (!legacy || count == session_depth + 2)
                && parts[count - 2] == "events"
                && if legacy {
                    super::v0::event_id(Path::new(parts[count - 1])).is_some()
                } else {
                    OpenHandsConnector::is_event_path(Path::new(parts[count - 1]))
                }
            {
                let Some(file) = root.mirrored_file_in_store(store) else {
                    return Vec::new();
                };
                let Some(events) = file.path.parent().map(Path::to_path_buf) else {
                    return Vec::new();
                };
                let path = file.path.clone();
                return vec![fragment(file, events, Some(path), parts[count - 3], legacy)];
            }
            if count >= 2 && (!legacy || count == session_depth + 1) && parts[count - 1] == "events"
            {
                let Some(events) = root.mirrored_store(store) else {
                    return Vec::new();
                };
                return vec![fragment(
                    root.with_path(events.clone()),
                    events,
                    None,
                    parts[count - 2],
                    legacy,
                )];
            }
            // A metadata file copied alone has no transcript fragments. Its
            // presence cannot authorize a neighboring container conversation.
            if (legacy && count > session_depth)
                || (count >= 2 && parts[count - 1] == "base_state.json")
            {
                return Vec::new();
            }
        }

        let Some(path) = root.mirrored_store(store) else {
            continue;
        };
        selected.extend(
            OpenHandsConnector::conversation_dirs(&path)
                .into_iter()
                .filter(|directory| {
                    if legacy {
                        let mut logical = suffix.clone().unwrap_or_default();
                        let relative = directory.strip_prefix(&path).expect("walked directory");
                        logical.extend(relative.iter().filter_map(|part| part.to_str()));
                        if logical.len() != session_depth
                            || (store[1] == "users" && logical[1] != "conversations")
                        {
                            return false;
                        }
                    }
                    path_without_links(&path, &directory.join("events")).unwrap_or(false)
                })
                .map(|directory| {
                    let original_id = if directory == path {
                        suffix
                            .as_ref()
                            .and_then(|parts| parts.last())
                            .map(|id| (*id).to_owned())
                    } else {
                        None
                    };
                    let mut selection =
                        ConversationSelection::native(root.with_path(path.clone()), directory);
                    selection.original_id = original_id;
                    selection.inputs[0].legacy = legacy;
                    if legacy {
                        selection.inputs[0].base_state =
                            Some(selection.directory.join("metadata.json"));
                    }
                    selection.inputs[0].mirror_boundary = Some(path.clone());
                    selection
                }),
        );
    }
    selected
}

/// A resolved copy must not acquire an inferred symlink below its boundary.
/// Actual filesystem failures remain errors for the selected source.
pub(super) fn path_without_links(boundary: &Path, path: &Path) -> io::Result<bool> {
    let Ok(relative) = path.strip_prefix(boundary) else {
        return Ok(false);
    };
    let mut current = boundary.to_path_buf();
    let mut metadata = fs::symlink_metadata(&current)?;
    if !metadata.is_file() && !metadata.is_dir() {
        return Ok(false);
    }
    for component in relative.components() {
        if !metadata.is_dir() {
            return Ok(false);
        }
        match component {
            Component::Normal(part) => current.push(part),
            Component::CurDir => continue,
            _ => return Ok(false),
        }
        metadata = fs::symlink_metadata(&current)?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Ok(false);
        }
    }
    Ok(true)
}
