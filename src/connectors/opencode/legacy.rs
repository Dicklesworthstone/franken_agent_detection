//! Coherent reads of the session, message and part files in legacy stores.
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use walkdir::WalkDir;

use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, MessageInfo, NormalizedMessage, PartInfo,
    ScanContext, ScanRoot, SessionInfo, normalize_v1_message, parse_session_file, path_is_excluded,
    read_capped, sort_parts_for_message, valid_storage_id,
};
use crate::connectors::source_read::{SourceSnapshot, changed_source};

pub(super) mod events;

/// Match the parser's direct children. Missing optional directories are empty;
/// an existing directory that cannot be traversed needs a retry.
pub(super) fn json_files(directory: &Path, excluded: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if path_is_excluded(directory, excluded) {
        return Ok(Vec::new());
    }
    match fs::metadata(directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", directory.display()));
        }
    }
    let mut files = Vec::new();
    for entry in WalkDir::new(directory)
        .min_depth(1)
        .max_depth(1)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| !path_is_excluded(entry.path(), excluded))
    {
        let entry = entry.with_context(|| format!("read directory {}", directory.display()))?;
        if entry.file_type().is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
        {
            files.push(entry.into_path());
        }
    }
    Ok(files)
}

struct Snapshot<'a> {
    root: &'a ScanRoot,
    excluded: &'a [PathBuf],
    files: BTreeMap<PathBuf, SourceSnapshot>,
    directories: BTreeMap<PathBuf, Vec<PathBuf>>,
}

impl<'a> Snapshot<'a> {
    fn new(root: &'a ScanRoot, excluded: &'a [PathBuf]) -> Self {
        Self {
            root,
            excluded,
            files: BTreeMap::new(),
            directories: BTreeMap::new(),
        }
    }

    fn capture_file(&mut self, path: &Path) -> Result<()> {
        if !self.files.contains_key(path) {
            let source = DiscoveredSourceFile::new(
                "opencode",
                self.root,
                path.to_owned(),
                DiscoveredSourceRole::MetadataSidecar,
                true,
            )
            .with_fs_metadata();
            self.files.insert(
                path.to_owned(),
                SourceSnapshot::capture(&source)
                    .with_context(|| format!("snapshot OpenCode source {}", path.display()))?,
            );
        }
        Ok(())
    }

    fn directory(&mut self, path: &Path) -> Result<Vec<PathBuf>> {
        if let Some(files) = self.directories.get(path) {
            return Ok(files.clone());
        }
        let files = json_files(path, self.excluded)?;
        for file in &files {
            self.capture_file(file)?;
        }
        self.directories.insert(path.to_owned(), files.clone());
        Ok(files)
    }

    fn check(&self) -> Result<()> {
        for (path, snapshot) in &self.files {
            snapshot
                .check(path)
                .with_context(|| format!("check OpenCode source {}", path.display()))?;
        }
        for (directory, files) in &self.directories {
            if &json_files(directory, self.excluded)? != files {
                return Err(changed_source(
                    "OpenCode session inputs changed; retry required",
                ))
                .with_context(|| format!("check directory {}", directory.display()));
            }
        }
        Ok(())
    }
}

fn read_required(path: &Path) -> Result<String> {
    read_capped(path)
        .with_context(|| format!("read OpenCode source {}", path.display()))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "OpenCode source exceeds the scan size cap",
            )
            .into()
        })
}

struct Message {
    info: MessageInfo,
    parts: Vec<PathBuf>,
}

pub(super) struct Session<'a> {
    pub(super) info: SessionInfo,
    snapshot: Snapshot<'a>,
    messages: Vec<Message>,
}

impl<'a> Session<'a> {
    pub(super) fn open(
        root: &'a ScanRoot,
        path: &Path,
        excluded: &'a [PathBuf],
    ) -> Result<Option<Self>> {
        let mut snapshot = Snapshot::new(root, excluded);
        snapshot.capture_file(path)?;
        let parsed = parse_session_file(path);
        snapshot.check()?;
        let info = match parsed {
            Ok(info) => info,
            Err(error) if error.downcast_ref::<io::Error>().is_some() => return Err(error),
            Err(error) => {
                tracing::debug!(path = %path.display(), %error, "skip unsupported OpenCode session");
                return Ok(None);
            }
        };
        Ok(Some(Self {
            info,
            snapshot,
            messages: Vec::new(),
        }))
    }

    /// Select and snapshot every dependency before the first progress callback.
    /// Recorded IDs locate the native part directories even in renamed copies.
    pub(super) fn select(&mut self, message_root: &Path, part_root: &Path) -> Result<()> {
        for path in self.snapshot.directory(&message_root.join(&self.info.id))? {
            let content = read_required(&path)?;
            let Ok(info) =
                serde_json::from_str::<MessageInfo>(content.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            if !valid_storage_id(&info.id)
                || info
                    .session_id
                    .as_deref()
                    .is_some_and(|owner| owner != self.info.id)
            {
                continue;
            }
            let parts = self.snapshot.directory(&part_root.join(&info.id))?;
            self.messages.push(Message { info, parts });
        }
        self.check()
    }

    pub(super) fn read_messages(&self, ctx: &ScanContext) -> Result<Vec<NormalizedMessage>> {
        ctx.tick();
        self.check()?;
        let mut pending = Vec::new();
        for (position, selected) in self.messages.iter().enumerate() {
            if position > 0 && position % 256 == 0 {
                ctx.tick();
            }
            let mut parts = Vec::new();
            for path in &selected.parts {
                let content = read_required(path)?;
                if let Ok(part) =
                    serde_json::from_str::<PartInfo>(content.trim_start_matches('\u{feff}'))
                    && part
                        .message_id
                        .as_deref()
                        .is_none_or(|owner| owner == selected.info.id)
                {
                    parts.push(part);
                }
            }
            sort_parts_for_message(&mut parts);
            if let Some(message) = normalize_v1_message(&selected.info, &parts) {
                pending.push((message.created_at, &selected.info.id, message));
            }
        }
        ctx.tick();
        self.check()?;
        pending.sort_by(|a, b| {
            a.0.unwrap_or(i64::MAX)
                .cmp(&b.0.unwrap_or(i64::MAX))
                .then_with(|| a.1.cmp(b.1))
        });
        let mut messages: Vec<_> = pending.into_iter().map(|(_, _, message)| message).collect();
        crate::types::reindex_messages(&mut messages);
        Ok(messages)
    }

    pub(super) fn check(&self) -> Result<()> {
        self.snapshot.check()
    }
}
