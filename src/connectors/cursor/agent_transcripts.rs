//! Cursor's flat, nested and delegated Agent transcript layouts.
//!
//! Subagents have their own history, not a copy of the parent's messages:
//! https://forum.cursor.com/t/166681
//! The same child can also have a divergent top-level transcript, so its
//! parent-scoped identity must remain distinct: https://forum.cursor.com/t/176569

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

use super::{
    AGENT_TRANSCRIPTS_DIR, CursorConnector, ScanContext, ScanRoot, env_path_nonempty,
    file_modified_since, path_is_excluded, storage_roots,
};

pub(super) struct Source {
    pub root: ScanRoot,
    pub path: PathBuf,
    pub native_session_id: String,
    pub parent_session_id: Option<String>,
    pub project: Option<String>,
    pub workspace_metadata: Option<PathBuf>,
}

struct Layout {
    native_session_id: String,
    parent_session_id: Option<String>,
    project_dir: PathBuf,
}

fn transcript_extension(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("jsonl" | "txt")
    )
}

fn layout(path: &Path) -> Option<Layout> {
    if !transcript_extension(path) {
        return None;
    }
    let id = path.file_stem()?.to_str()?.to_owned();
    if id.is_empty() {
        return None;
    }
    let parent = path.parent()?;
    let (transcripts, parent_session_id) = if parent.file_name()? == AGENT_TRANSCRIPTS_DIR {
        // Legacy flat transcript: agent-transcripts/<id>.txt or .jsonl.
        (parent, None)
    } else if path.extension()? == "txt" {
        return None; // Cursor wrote the plain-text format directly under agent-transcripts.
    } else if parent.file_name()? == "subagents" {
        // Delegated transcript: agent-transcripts/<parent>/subagents/<child>.jsonl.
        let session = parent.parent()?;
        let transcripts = session.parent()?;
        if transcripts.file_name()? != AGENT_TRANSCRIPTS_DIR {
            return None;
        }
        (transcripts, Some(session.file_name()?.to_str()?.to_owned()))
    } else if parent.file_name()?.to_str()? == id
        && parent.parent()?.file_name()? == AGENT_TRANSCRIPTS_DIR
    {
        // Current primary transcript: agent-transcripts/<id>/<id>.jsonl.
        (parent.parent()?, None)
    } else {
        return None;
    };
    Some(Layout {
        native_session_id: id,
        parent_session_id,
        project_dir: transcripts.parent()?.to_path_buf(),
    })
}

#[cfg(test)]
pub(super) fn workspace_metadata_path(path: &Path) -> Option<PathBuf> {
    Some(layout(path)?.project_dir.join(".workspace-trusted"))
}

/// An explicit transcript, project or subtree must stay selected even after
/// deletion; default detection must not replace it with the live installation.
pub(super) fn selected_scope(path: &Path) -> bool {
    transcript_extension(path)
        || path
            .file_name()
            .is_some_and(|name| name == ".workspace-trusted")
        || path
            .components()
            .any(|part| part.as_os_str() == AGENT_TRANSCRIPTS_DIR)
        || path.join(AGENT_TRANSCRIPTS_DIR).is_dir()
        || path.ancestors().any(|ancestor| {
            ancestor.file_name().is_some_and(|name| name == "projects")
                && ancestor
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name == ".cursor")
        })
}

struct Scope {
    root: ScanRoot,
    // A mirror can discard project/parent directory names. Reconstruct only
    // their logical identity, never open the declared remote path locally.
    logical_base: Option<PathBuf>,
    priority: (bool, usize),
    refresh_project: bool,
}

fn scopes(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<Scope> {
    let roots = if ctx.use_default_detection() {
        if selected_scope(&ctx.data_dir)
            || CursorConnector::selected_cli_scope(&ctx.data_dir)
            || CursorConnector::selected_database(&ctx.data_dir).is_some()
            || (CursorConnector::looks_like_base(&ctx.data_dir)
                && env_path_nonempty("CASS_CURSOR_PROJECTS_ROOT").is_none())
        {
            vec![ScanRoot::local(ctx.data_dir.clone())]
        } else {
            CursorConnector::agent_projects_root()
                .into_iter()
                .map(ScanRoot::local)
                .collect()
        }
    } else {
        ctx.scan_roots.clone()
    };
    let mut scopes = Vec::new();
    for root in roots {
        if path_is_excluded(&root.path, excluded) {
            continue;
        }
        let selected_file = root.path.is_file() || transcript_extension(&root.path);
        let resolved = std::fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        let priority = (selected_file, resolved.components().count());
        if root.origin.is_remote()
            && let Some(source) = root.mirrored_source_path.as_deref()
        {
            // The shared transport resolver marks a contents-only copy with
            // '/'. Keep the original source identity on emitted roots while
            // accepting the equivalent native Windows trailing separator.
            let resolver = root
                .clone()
                .with_mirrored_source_path(source.replace('\\', "/"));
            let suffix = root.mirrored_source_suffix(&[".cursor", "projects"]);
            // A watcher may retain a provider-qualified directory identity
            // while pointing at one exact, structurally intact copied file.
            let selected_identity = suffix.as_ref().and_then(|parts| {
                let declared: PathBuf = parts.iter().collect();
                if transcript_extension(&declared) {
                    (layout(&declared).is_some() && declared.file_name() == root.path.file_name())
                        .then_some(declared)
                } else {
                    layout(&root.path).map(|_| root.path.clone())
                }
            });
            if root.path.is_file() && selected_identity.is_some() {
                scopes.push(Scope {
                    logical_base: selected_identity,
                    root,
                    priority,
                    refresh_project: false,
                });
            } else if let Some(file) = resolver.mirrored_file_in_store(&[".cursor", "projects"]) {
                scopes.push(Scope {
                    logical_base: Some(suffix.unwrap_or_default().iter().collect()),
                    root: root.with_path(file.path),
                    priority,
                    refresh_project: false,
                });
            } else if let Some(directory) = resolver.mirrored_store(&[".cursor", "projects"]) {
                scopes.push(Scope {
                    logical_base: Some(suffix.unwrap_or_default().iter().collect()),
                    root: root.with_path(directory),
                    priority,
                    refresh_project: false,
                });
            }
            // An identified but absent/foreign mirror owns this selection.
            continue;
        }
        let refresh_project = root
            .path
            .file_name()
            .is_some_and(|name| name == ".workspace-trusted");
        let root = if refresh_project {
            let Some(project) = root.path.parent() else {
                continue;
            };
            root.with_path(project.join(AGENT_TRANSCRIPTS_DIR))
        } else {
            root
        };
        scopes.push(Scope {
            root,
            logical_base: None,
            priority,
            refresh_project,
        });
    }
    // Exact watcher selections own their metadata/rewrite rules when broader
    // roots cover the same source. Resolve before filtering by freshness.
    scopes.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.root.path.cmp(&b.root.path))
    });
    scopes
}

fn files(target: &Path) -> Vec<PathBuf> {
    if target.is_file() {
        return transcript_extension(target)
            .then(|| vec![target.to_path_buf()])
            .unwrap_or_default();
    }
    let mut files: Vec<_> = WalkDir::new(target)
        .min_depth(1)
        .max_depth(8)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file() && transcript_extension(entry.path()))
        .map(|entry| entry.into_path())
        .collect();
    files.sort();
    files
}

pub(super) fn external_id(id: &str, parent: Option<&str>) -> String {
    parent.map_or_else(
        || id.to_owned(),
        |parent| format!("{parent}/subagents/{id}"),
    )
}

pub(super) fn skip_subagents() -> bool {
    std::env::var("CASS_SKIP_SUBAGENTS").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

pub(super) fn sources(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<Source> {
    let skip_subagents = skip_subagents();
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    let mut legacy_paths = Vec::new();
    for scope in scopes(ctx, excluded) {
        let canonical_root =
            std::fs::canonicalize(&scope.root.path).unwrap_or_else(|_| scope.root.path.clone());
        for path in files(&scope.root.path) {
            if path_is_excluded(&path, excluded) {
                continue;
            }
            let logical = if let Some(base) = &scope.logical_base {
                let Ok(relative) = path.strip_prefix(&scope.root.path) else {
                    continue;
                };
                base.join(relative)
            } else {
                path.clone()
            };
            let Some(layout) = layout(&logical) else {
                continue;
            };
            if scope
                .logical_base
                .as_ref()
                .is_some_and(|base| base.is_relative())
            {
                // Mirror identities are relative to `.cursor/projects`: the
                // project is exactly one level below that store. A contents
                // copy must not discover another embedded home/store inside
                // an unrelated transport sibling. An exact native watcher
                // may instead carry its absolute physical identity above.
                let mut project_parts = layout.project_dir.components();
                if !matches!(project_parts.next(), Some(Component::Normal(_)))
                    || project_parts.next().is_some()
                {
                    continue;
                }
            }
            if skip_subagents && layout.parent_session_id.is_some() {
                continue;
            }
            let boundary = if scope.root.path.is_file() {
                scope.root.path.parent().unwrap_or(&scope.root.path)
            } else {
                &scope.root.path
            };
            if scope.logical_base.is_some() && !storage_roots::regular_mirror_file(boundary, &path)
            {
                continue;
            }
            let workspace_metadata = if let Some(base) = &scope.logical_base {
                layout
                    .project_dir
                    .strip_prefix(base)
                    .ok()
                    .map(|relative| scope.root.path.join(relative).join(".workspace-trusted"))
                    .filter(|metadata| storage_roots::regular_mirror_file(boundary, metadata))
            } else {
                Some(layout.project_dir.join(".workspace-trusted"))
            };
            let key = path
                .strip_prefix(&scope.root.path)
                .map_or_else(|_| path.clone(), |relative| canonical_root.join(relative));
            if path.extension().is_some_and(|ext| ext == "txt") {
                legacy_paths.push((path.clone(), key.clone()));
            }
            if !seen.insert(key) {
                continue;
            }
            let metadata_changed = workspace_metadata.as_ref().is_some_and(|metadata| {
                metadata.is_file()
                    && !path_is_excluded(metadata, excluded)
                    && file_modified_since(metadata, ctx.since_ts)
            });
            if !scope.refresh_project
                && !file_modified_since(&path, ctx.since_ts)
                && !metadata_changed
            {
                continue;
            }
            sources.push(Source {
                root: scope.root.clone(),
                path,
                native_session_id: layout.native_session_id,
                parent_session_id: layout.parent_session_id,
                project: layout
                    .project_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned),
                workspace_metadata,
            });
        }
    }
    // A migrated project can retain both exports for one native ID. Prefer
    // the selected JSONL representation even if it is older than since_ts.
    // An exact text-file selection remains independently importable.
    let shadowed: HashSet<_> = legacy_paths
        .into_iter()
        .filter_map(|(path, key)| {
            let id = key.file_stem()?;
            let flat = key.with_extension("jsonl");
            let nested = key.parent()?.join(id).join(flat.file_name()?);
            (seen.contains(&flat) || seen.contains(&nested)).then_some(path)
        })
        .collect();
    sources.retain(|source| !shadowed.contains(&source.path));
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    sources
}
