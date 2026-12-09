//! Preserve loose imports while scoping copied homes to native Claude history.
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::ScanRoot;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Store {
    Claude,
    Pi,
}

// Resolve the outermost provider first. Names inside Claude's project tree
// (including ".pi/agent") may belong to a project or a copied transcript.
fn store(path: &Path) -> Option<Store> {
    path.ancestors()
        .filter_map(|ancestor| {
            if ancestor.ends_with(".pi/agent") || ancestor.ends_with(".omp/agent") {
                Some(Store::Pi)
            } else if ancestor.ends_with(".claude/projects")
                || ancestor.ends_with(".config/claude/projects")
                || ancestor.ends_with("claude-code/projects")
                || ancestor.ends_with("claude-code-sessions")
                || ancestor.ends_with("local-agent-mode-sessions")
            {
                Some(Store::Claude)
            } else {
                None
            }
        })
        .last()
}

pub(super) fn session_paths(root: &ScanRoot) -> Vec<PathBuf> {
    // A remote transport has already been resolved by its original identity.
    // Its local path components don't identify the copied transcript.
    let local = root.origin.is_local();
    let owner = if local { store(&root.path) } else { None };
    if owner == Some(Store::Pi) {
        return Vec::new();
    }
    if root.path.is_file() {
        return vec![root.path.clone()];
    }

    let unqualified = local && owner.is_none();
    let mut home_stores = Vec::new();
    if unqualified {
        for suffix in [
            ".claude/projects",
            ".config/claude/projects",
            ".config/claude-code/projects",
            "Library/Application Support/Claude/claude-code-sessions",
            "Library/Application Support/Claude/local-agent-mode-sessions",
        ] {
            let path = root.path.join(suffix);
            if path.is_dir() {
                home_stores.push(path);
            }
        }
    }
    let mut files = Vec::new();
    // Walk from the original root so that narrowing a home never follows a
    // symlink to a store or changes relative transcript IDs and source roots.
    for entry in WalkDir::new(&root.path)
        .into_iter()
        .filter_entry(|e| {
            let path = e.path();
            (home_stores.is_empty()
                || home_stores
                    .iter()
                    .any(|s| s.starts_with(path) || path.starts_with(s)))
                && !(unqualified
                    && (path.ends_with(".pi/agent") || path.ends_with(".omp/agent"))
                    && store(path) == Some(Store::Pi))
        })
        .flatten()
    {
        if entry.file_type().is_file()
            && matches!(
                entry.path().extension().and_then(|s| s.to_str()),
                Some("jsonl" | "json" | "claude")
            )
        {
            files.push(entry.into_path());
        }
    }
    files.sort();
    files
}
