//! Workspace metadata dependencies shared by native Copilot sessions.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::super::file_modified_since;
use super::super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanRoot};
use super::super::source_read::GroupSnapshot;
use super::super::utils::{path_is_excluded, read_capped};
use super::{NativeFormat, NativeSource, dir_name, parse_file_uri};

/// Watcher notifications can name an already removed sidecar. Resolve its
/// owning storage directory without requiring the sidecar itself to exist.
pub(super) fn storage_dir_for_event(path: &Path) -> Option<PathBuf> {
    if dir_name(path) != Some("workspace.json") {
        return None;
    }
    let owner = path.parent()?;
    if owner.parent().and_then(dir_name) == Some("workspaceStorage") {
        return Some(owner.to_path_buf());
    }
    // An ancestor alias may hide the workspaceStorage component. Canonicalize
    // the still-present owner rather than the possibly deleted sidecar.
    let resolved = std::fs::canonicalize(owner).ok()?;
    (resolved.parent().and_then(dir_name) == Some("workspaceStorage")).then(|| owner.to_path_buf())
}

/// Keep admission and optional-file membership fixed before callbacks run.
/// An excluded sidecar is neither read nor a source of freshness.
pub(super) struct Dependency {
    candidate: Option<PathBuf>,
    present: bool,
}

impl Dependency {
    pub(super) fn select(source: &NativeSource, excluded_paths: &[PathBuf]) -> Self {
        let candidate = source
            .workspace_dir
            .as_ref()
            .map(|dir| dir.join("workspace.json"))
            .filter(|path| !path_is_excluded(path, excluded_paths));
        let present = candidate.as_ref().is_some_and(|path| path.is_file());
        Self { candidate, present }
    }

    pub(super) fn path(&self) -> Option<&Path> {
        self.candidate.as_deref().filter(|_| self.present)
    }

    pub(super) fn modified_since(&self, since_ts: Option<i64>) -> bool {
        self.path()
            .is_some_and(|path| file_modified_since(path, since_ts))
    }

    pub(super) fn snapshot(&self, root: &ScanRoot, source: &NativeSource) -> Result<Snapshot> {
        let files = if source.format == NativeFormat::StateDb {
            // SQLite is a live transactional source. Fence its workspace
            // dependency, without treating the database as an immutable file.
            let metadata = self.path().map(|path| {
                DiscoveredSourceFile::new(
                    "copilot",
                    root,
                    path.to_path_buf(),
                    DiscoveredSourceRole::MetadataSidecar,
                    false,
                )
                .with_fs_metadata()
            });
            GroupSnapshot::capture(metadata.into_iter().collect())?
        } else {
            GroupSnapshot::transcript("copilot", root, &source.path, self.path())?
        };
        Ok(Snapshot {
            files,
            missing: self.candidate.clone().filter(|_| !self.present),
        })
    }
}

pub(super) struct Snapshot {
    files: GroupSnapshot,
    missing: Option<PathBuf>,
}

impl Snapshot {
    pub(super) fn check(&self) -> Result<()> {
        self.files.check_with_missing(self.missing.as_deref())
    }
}

/// Optional metadata retains its tolerant decoding rules. Callers supply an
/// admitted path, so parsing cannot accidentally read an excluded dependency.
pub(super) fn read(path: &Path) -> Option<PathBuf> {
    let raw = match read_capped(path) {
        Ok(Some(raw)) => raw,
        Ok(None) => {
            tracing::warn!(
                path = %path.display(),
                "copilot: workspace.json sidecar exceeds scan size cap; skipping"
            );
            return None;
        }
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                %err,
                "copilot: unreadable workspace.json sidecar"
            );
            return None;
        }
    };
    let val: Value = match serde_json::from_str(raw.trim_start_matches('\u{feff}')) {
        Ok(val) => val,
        Err(err) => {
            tracing::debug!(
                path = %path.display(),
                %err,
                "copilot: malformed workspace.json sidecar"
            );
            return None;
        }
    };
    let uri = val
        .get("folder")
        .or_else(|| val.get("workspace"))
        .or_else(|| val.get("configuration"))
        // Multi-root workspaces store a folders array; take the first.
        .or_else(|| {
            val.get("folders")
                .and_then(Value::as_array)
                .and_then(|folders| folders.first())
        })
        .and_then(|entry| entry.get("uri").and_then(Value::as_str).or(entry.as_str()))?;
    parse_file_uri(uri)
}
