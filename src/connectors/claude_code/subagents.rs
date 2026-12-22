//! SDK lineage for native subagent transcripts and their sibling metadata.
//! Upstream: anthropics/claude-agent-sdk-python at 57b4e4b, _internal/sessions.py.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use super::super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext};
use super::super::source_read::{SourceSnapshot, changed_source};
use super::super::utils::{env_var_nonempty, path_is_excluded, source_file_modified_since};
use super::{SessionRoot, local_sources};

struct Child {
    agent: String,
    parent: String,
}

fn child(path: &Path) -> Option<Child> {
    let agent = path
        .file_name()?
        .to_str()?
        .strip_prefix("agent-")?
        .strip_suffix(".jsonl")?;
    if agent.is_empty() {
        return None;
    }
    let subagents = path
        .ancestors()
        .skip(1)
        .find(|dir| dir.ends_with("subagents"))?;
    let parent = subagents.parent()?.file_name()?.to_str()?;
    Some(Child {
        agent: agent.to_owned(),
        parent: parent.to_owned(),
    })
}

pub(super) fn sidecar_transcript(path: &Path) -> Option<PathBuf> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".meta.json")?;
    let transcript = path.with_file_name(format!("{stem}.jsonl"));
    child(&transcript)?;
    Some(transcript)
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(super) fn skip_children() -> bool {
    env_var_nonempty("CASS_SKIP_SUBAGENTS")
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub(super) struct SelectedFile {
    pub(super) primary: DiscoveredSourceFile,
    pub(super) sidecar: Option<DiscoveredSourceFile>,
    child: Option<Child>,
    sidecar_path: Option<PathBuf>,
    pub(super) removed_sidecar: bool,
}

impl SelectedFile {
    /// A sidecar that appeared after source selection invalidates the stored
    /// observation just like a changed or removed sidecar.
    pub(super) fn check(
        &self,
        body: &SourceSnapshot,
        sidecar: Option<&SourceSnapshot>,
    ) -> Result<()> {
        body.check(&self.primary.source_path)?;
        if let Some(path) = &self.sidecar_path {
            if regular_file(path) != sidecar.is_some() {
                return Err(changed_source(
                    "Claude subagent metadata changed during scanning",
                ));
            }
            if let Some(snapshot) = sidecar {
                snapshot.check(path)?;
            }
        }
        Ok(())
    }

    pub(super) fn annotate(&self, metadata: &mut Value, raw: Option<&Value>) {
        metadata["sidechain"] = self.child.is_some().into();
        metadata["parentSessionId"] = self
            .child
            .as_ref()
            .map(|child| child.parent.as_str())
            .into();
        if let Some(child) = &self.child {
            metadata["agentId"] = child.agent.as_str().into();
            for (source, target) in [
                ("toolUseId", "parentToolUseId"),
                ("parentAgentId", "parentAgentId"),
            ] {
                if let Some(id) = raw
                    .and_then(|value| value.get(source))
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                {
                    metadata[target] = id.into();
                }
            }
        }
    }
}

pub(super) fn files<'a>(
    selected: &'a SessionRoot,
    ctx: &'a ScanContext,
    excluded: &'a [PathBuf],
    skip: bool,
) -> impl Iterator<Item = SelectedFile> + 'a {
    let root = &selected.root;
    let logical_root = selected.logical_path(&root.path);
    let exact_sidecar = sidecar_transcript(&logical_root).is_some();
    let paths = if exact_sidecar {
        // An individually transported file authorizes only its own payload.
        if selected.copied || path_is_excluded(&root.path, excluded) {
            Vec::new()
        } else {
            sidecar_transcript(&root.path)
                .into_iter()
                .filter(|p| regular_file(p))
                .collect()
        }
    } else {
        local_sources::session_paths(root)
    };
    paths.into_iter().filter_map(move |path| {
        let logical = selected.logical_path(&path);
        if path_is_excluded(&path, excluded) || sidecar_transcript(&logical).is_some() {
            return None;
        }
        let child = child(&logical);
        if child.is_some() && skip {
            return None;
        }
        let sidecar_path = child
            .as_ref()
            .filter(|_| !(selected.copied && root.path == path))
            .map(|_| path.with_extension("meta.json"))
            .filter(|p| !path_is_excluded(p, excluded));
        let existing = sidecar_path.as_ref().filter(|p| regular_file(p));
        let removed_sidecar = exact_sidecar && existing.is_none();
        let fresh = |p: &Path| source_file_modified_since(p, ctx.since_ts, &root.origin);
        if !removed_sidecar && !fresh(&path) && !existing.is_some_and(|p| fresh(p)) {
            return None;
        }
        let sidecar = existing.map(|p| {
            DiscoveredSourceFile::new(
                "claude_code",
                root,
                p.clone(),
                DiscoveredSourceRole::MetadataSidecar,
                true,
            )
            .with_fs_metadata()
        });
        let role = if selected.is_desktop_sidecar(&path) {
            DiscoveredSourceRole::MetadataSidecar
        } else {
            DiscoveredSourceRole::PrimarySessionLog
        };
        Some(SelectedFile {
            primary: DiscoveredSourceFile::new("claude_code", root, path, role, true)
                .with_fs_metadata(),
            sidecar,
            child,
            sidecar_path,
            removed_sidecar,
        })
    })
}
