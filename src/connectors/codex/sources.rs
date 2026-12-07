//! Keep store-relative rollout identities across home, subtree and file scans.

use std::path::{Path, PathBuf};

use super::{CODEX_SESSION_STORES, CodexConnector, ScanRoot, rollout_session_path};

pub(super) struct RolloutRoot {
    pub(super) root: ScanRoot,
    // Logical path of the copied payload; never used to access the filesystem.
    mirror_prefix: Option<PathBuf>,
    selected_depth: usize,
}

impl RolloutRoot {
    pub(super) const fn native(root: ScanRoot, selected_depth: usize) -> Self {
        Self {
            root,
            mirror_prefix: None,
            selected_depth,
        }
    }

    pub(super) fn mirrored(root: &ScanRoot) -> Vec<Self> {
        let Some(identity) = &root.mirrored_source_path else {
            return Vec::new();
        };
        let normalized = identity.replace('\\', "/");
        let selected_depth = normalized
            .split('/')
            .filter(|part| !part.is_empty())
            .count();
        let source = root.clone().with_mirrored_source_path(normalized);
        let selected = CODEX_SESSION_STORES
            .into_iter()
            .filter_map(|store| {
                source
                    .mirrored_source_suffix(&[".codex", store])
                    .map(|suffix| (store, suffix))
            })
            .max_by_key(|(_, suffix)| suffix.len());
        let prefix = |store: &str, suffix: &[&str]| -> PathBuf {
            let mut path = PathBuf::new();
            if store == "archived_sessions" {
                path.push(store);
            }
            path.extend(suffix);
            path
        };
        if let Some(path) = source
            .mirrored_file()
            .filter(|p| CodexConnector::is_rollout_file(p))
        {
            let identity = selected.as_ref().map_or_else(
                || PathBuf::from(path.file_name().unwrap_or_default()),
                |(store, suffix)| prefix(store, suffix),
            );
            return vec![Self {
                root: root.with_path(path),
                mirror_prefix: Some(identity),
                selected_depth,
            }];
        }
        CODEX_SESSION_STORES
            .into_iter()
            .filter_map(|store| {
                if selected
                    .as_ref()
                    .is_some_and(|(selected, _)| *selected != store)
                {
                    return None;
                }
                let path = source.mirrored_store(&[".codex", store])?;
                let suffix = selected
                    .as_ref()
                    .map_or(&[][..], |(_, suffix)| suffix.as_slice());
                Some(Self {
                    root: root.with_path(path),
                    mirror_prefix: Some(prefix(store, suffix)),
                    selected_depth,
                })
            })
            .collect()
    }

    pub(super) fn rank(&self) -> (usize, usize) {
        (self.root.path.components().count(), self.selected_depth)
    }

    pub(super) fn files(&self) -> Vec<PathBuf> {
        let path = &self.root.path;
        if path.is_file() {
            return if CodexConnector::is_rollout_file(path) {
                vec![path.clone()]
            } else {
                Vec::new()
            };
        }
        if self.mirror_prefix.is_some() {
            CodexConnector::files_in_stores(vec![path.clone()])
        } else {
            CodexConnector::rollout_files(path)
        }
    }

    pub(super) fn external_id(&self, file: &Path) -> Option<String> {
        let logical = if let Some(prefix) = &self.mirror_prefix {
            let relative = file.strip_prefix(&self.root.path).ok()?;
            if relative.as_os_str().is_empty() {
                prefix.clone()
            } else {
                prefix.join(relative)
            }
        } else {
            // A date-directory watch and a full scan must yield the same ID.
            let store = file.ancestors().skip(1).find(|dir| {
                dir.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| CODEX_SESSION_STORES.contains(&s))
            });
            let base = match store {
                Some(dir) if dir.ends_with("archived_sessions") => dir.parent()?,
                Some(dir) => dir,
                None if file == self.root.path => file.parent()?,
                None => &self.root.path,
            };
            file.strip_prefix(base).ok()?.to_owned()
        };
        let id = rollout_session_path(&logical);
        // Keep a usable filename identity for non-UTF-8 ancestor paths.
        id.to_str()
            .or_else(|| id.file_name()?.to_str())
            .map(str::to_owned)
    }
}
