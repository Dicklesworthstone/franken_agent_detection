//! Resolve copied Claude stores without broadening a transport selection.

use std::path::{Path, PathBuf};

use super::{ClaudeCodeConnector, ScanRoot};

const PROJECTS: &[&str] = &[".claude", "projects"];
const LEGACY_CONFIG_PROJECTS: &[&str] = &[".config", "claude", "projects"];
const XDG_PROJECTS: &[&str] = &["claude-code", "projects"];
const DEFAULT_XDG_PROJECTS: &[&str] = &[".config", "claude-code", "projects"];
const DESKTOP: &[&str] = &[
    "Library",
    "Application Support",
    "Claude",
    "claude-code-sessions",
];
const LOCAL_AGENT: &[&str] = &[
    "Library",
    "Application Support",
    "Claude",
    "local-agent-mode-sessions",
];

pub(super) struct SessionRoot {
    pub(super) root: ScanRoot,
    identity_root: PathBuf,
    identity_prefix: PathBuf,
    copied: bool,
    desktop_sidecar: bool,
}

impl SessionRoot {
    pub(super) fn native(root: ScanRoot, projects: Option<PathBuf>) -> Self {
        let identity_root = if let Some(projects) = projects {
            projects
        } else if root.path.is_file() {
            ClaudeCodeConnector::projects_root_for_explicit_file(&root.path)
                .or_else(|| root.path.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| root.path.clone())
        } else {
            root.path.clone()
        };
        Self {
            root,
            identity_root,
            identity_prefix: PathBuf::new(),
            copied: false,
            desktop_sidecar: false,
        }
    }

    pub(super) fn external_id(&self, path: &Path) -> Option<String> {
        path.strip_prefix(&self.identity_root)
            .ok()
            .and_then(|relative| {
                self.identity_prefix
                    .join(relative)
                    .to_str()
                    .map(str::to_owned)
            })
            .or_else(|| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            })
    }

    /// Transport basenames must not replace the original subagent ancestry.
    pub(super) fn logical_path(&self, path: &Path) -> PathBuf {
        if self.copied {
            path.strip_prefix(&self.identity_root).map_or_else(
                |_| path.to_owned(),
                |relative| self.identity_prefix.join(relative),
            )
        } else {
            path.to_owned()
        }
    }

    pub(super) fn is_desktop_sidecar(&self, path: &Path) -> bool {
        self.desktop_sidecar || (!self.copied && ClaudeCodeConnector::path_is_desktop_sidecar(path))
    }
}

/// A supplied remote identity owns the selection even when its payload is
/// missing or invalid. `Some(empty)` must never fall back to container scans.
pub(super) fn selected(root: &ScanRoot) -> Option<Vec<SessionRoot>> {
    if !root.origin.is_remote() {
        return None;
    }
    let source = root.mirrored_source_path.as_deref()?;
    Some(resolve(root, source))
}

fn resolve(root: &ScanRoot, source: &str) -> Vec<SessionRoot> {
    let Some(parts) = source_components(source) else {
        return Vec::new();
    };
    // The mirror protocol uses either separator for remote identity, including
    // a Windows trailing separator to request a contents-only directory copy.
    let normalized = root
        .clone()
        .with_mirrored_source_path(source.replace('\\', "/"));
    let stores = [
        (PROJECTS, false),
        (LEGACY_CONFIG_PROJECTS, false),
        (XDG_PROJECTS, false),
        (DESKTOP, true),
        (LOCAL_AGENT, true),
    ];

    // A provider-qualified subtree takes precedence over ancestor spellings:
    // a project named `.claude` still belongs to its enclosing projects store.
    if let Some((position, store, desktop)) = stores
        .iter()
        .filter_map(|&(store, desktop)| {
            parts
                .windows(store.len())
                .position(|window| window == store)
                .map(|position| (position, store, desktop))
        })
        .min_by_key(|(position, _, _)| *position)
    {
        let suffix = &parts[position + store.len()..];
        if !source.ends_with(['/', '\\'])
            && suffix
                .last()
                .is_some_and(|name| supported_file(Path::new(name)))
        {
            if let Some(file) = normalized.mirrored_file_in_store(store) {
                let identity_root = file.path.parent().unwrap_or(&file.path).to_owned();
                return vec![SessionRoot {
                    root: file,
                    identity_root,
                    identity_prefix: suffix[..suffix.len() - 1].iter().collect(),
                    copied: true,
                    desktop_sidecar: desktop,
                }];
            }
        }
        // Match the full selected suffix, rather than returning to the store
        // root or to siblings when the requested project/session is absent.
        return normalized
            .mirrored_store(&parts[position..])
            .map_or_else(Vec::new, |path| {
                vec![SessionRoot {
                    root: root.with_path(path.clone()),
                    identity_root: path,
                    identity_prefix: suffix.iter().collect(),
                    copied: true,
                    desktop_sidecar: desktop,
                }]
            });
    }

    // Application, configuration and whole-home copies expand only into these
    // known stores. They never recursively scan an arbitrary transport root.
    let mut roots = Vec::new();
    for (store, desktop) in [
        (PROJECTS, false),
        (LEGACY_CONFIG_PROJECTS, false),
        (DEFAULT_XDG_PROJECTS, false),
        (XDG_PROJECTS, false),
        (DESKTOP, true),
        (LOCAL_AGENT, true),
    ] {
        if let Some(path) = normalized.mirrored_store(store) {
            roots.push(SessionRoot {
                root: root.with_path(path.clone()),
                identity_root: path,
                identity_prefix: PathBuf::new(),
                copied: true,
                desktop_sidecar: desktop,
            });
        }
    }
    roots
}

fn supported_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension, "jsonl" | "json" | "claude"))
}

fn source_components(source: &str) -> Option<Vec<&str>> {
    if source.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty()
        || parts.iter().enumerate().any(|(index, part)| {
            matches!(*part, "." | "..")
                || (part.contains(':')
                    && !(index == 0
                        && part.len() == 2
                        && part.as_bytes()[0].is_ascii_alphabetic()
                        && part.ends_with(':')))
        })
    {
        return None;
    }
    Some(parts)
}
