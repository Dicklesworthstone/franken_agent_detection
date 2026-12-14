//! Resolve native JSON watch events without expanding unrelated histories.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;

use super::super::{ScanRoot, looks_like_opencode_storage, path_is_excluded, valid_storage_id};
use super::read_required;

pub(in super::super) struct Source {
    pub root: ScanRoot,
    pub storage: PathBuf,
    pub session: PathBuf,
    pub event: bool,
}

enum Event<'a> {
    Session,
    Message(&'a str),
    Part(&'a str),
}

fn event(path: &Path) -> Option<(&Path, Event<'_>)> {
    if path.extension()? != "json" || path.is_dir() {
        return None;
    }
    let owner = path.parent()?;
    let kind = owner.parent()?;
    let storage = kind.parent()?;
    let owner_id = owner.file_name()?.to_str()?;
    if !valid_storage_id(owner_id) {
        return None;
    }
    let event = match kind.file_name()?.to_str()? {
        "session" => Event::Session,
        "message" => Event::Message(owner_id),
        "part" => Event::Part(owner_id),
        _ => return None,
    };
    Some((storage, event))
}

pub(in super::super) fn is_event(root: &ScanRoot) -> bool {
    if root.origin.is_remote() && root.mirrored_source_path.is_some() {
        return [
            &[".local", "share", "opencode", "storage"][..],
            &[".config", "opencode", "storage"][..],
            &["Library", "Application Support", "opencode", "storage"][..],
            &["AppData", "Roaming", "opencode", "storage"][..],
        ].into_iter().any(|store| {
            root.mirrored_source_suffix(store).is_some_and(|suffix| {
                matches!(suffix.as_slice(), ["session" | "message" | "part", _, file] if file.ends_with(".json"))
            })
        });
    }
    event(&root.path).is_some_and(|(storage, _)| looks_like_opencode_storage(storage))
}

fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("inspect OpenCode event {}", path.display()))
        }
    }
}

fn sessions(storage: &Path, session_id: &str, excluded: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let directory = storage.join("session");
    if path_is_excluded(&directory, excluded) {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in WalkDir::new(&directory)
        .min_depth(2)
        .max_depth(2)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !path_is_excluded(entry.path(), excluded))
    {
        let entry = entry.with_context(|| format!("resolve OpenCode session {session_id}"))?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            && entry
                .path()
                .file_stem()
                .is_some_and(|name| name == session_id)
        {
            paths.push(entry.into_path());
        }
    }
    Ok(paths)
}

pub(in super::super) fn resolve(root: &ScanRoot, excluded: &[PathBuf]) -> Result<Vec<Source>> {
    // A copy whose declared scope is only one leaf cannot contain the sibling
    // trees required for a legacy session. Never use its transport neighbors.
    if (root.origin.is_remote() && root.mirrored_source_path.is_some())
        || path_is_excluded(&root.path, excluded)
    {
        return Ok(Vec::new());
    }
    let Some((storage, selected)) = event(&root.path) else {
        return Ok(Vec::new());
    };
    if !looks_like_opencode_storage(storage) || path_is_excluded(storage, excluded) {
        return Ok(Vec::new());
    }
    match fs::symlink_metadata(&root.path) {
        Ok(metadata) if !metadata.is_file() => return Ok(Vec::new()),
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let paths = match selected {
        Event::Session => {
            if regular_file(&root.path)? {
                vec![root.path.clone()]
            } else {
                Vec::new()
            }
        }
        Event::Message(session_id) => sessions(storage, session_id, excluded)?,
        Event::Part(message_id) => {
            let message_root = storage.join("message");
            if path_is_excluded(&message_root, excluded) {
                return Ok(Vec::new());
            }
            let mut sessions_found = Vec::new();
            for entry in fs::read_dir(&message_root).with_context(|| {
                format!("resolve owner of OpenCode part {}", root.path.display())
            })? {
                let entry = entry?;
                let directory = entry.path();
                if !entry.file_type()?.is_dir() || path_is_excluded(&directory, excluded) {
                    continue;
                }
                let message = directory.join(format!("{message_id}.json"));
                if path_is_excluded(&message, excluded) || !regular_file(&message)? {
                    continue;
                }
                let Some(session_id) = directory.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let content = read_required(&message)?;
                let Ok(info) = serde_json::from_str::<super::super::MessageInfo>(
                    content.trim_start_matches('\u{feff}'),
                ) else {
                    continue;
                };
                if info.id == message_id
                    && info
                        .session_id
                        .as_deref()
                        .is_none_or(|owner| owner == session_id)
                {
                    sessions_found.extend(sessions(storage, session_id, excluded)?);
                }
            }
            sessions_found.sort();
            sessions_found.dedup();
            sessions_found
        }
    };
    Ok(paths
        .into_iter()
        .map(|session| Source {
            root: root.clone(),
            storage: storage.to_owned(),
            session,
            event: true,
        })
        .collect())
}
