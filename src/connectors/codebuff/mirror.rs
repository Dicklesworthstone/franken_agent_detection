//! Resolve a copied Codebuff store without broadening a selected SSH source.

use std::path::{Component, PathBuf};

use super::ScanRoot;

const STORE: &[&str] = &[".config", "manicode", "projects"];

pub(super) fn projects(root: &ScanRoot) -> Option<PathBuf> {
    let source = root.mirrored_source_path.as_deref()?;
    if !root.origin.is_remote() || source.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.iter().any(|part| matches!(*part, "." | "..")) {
        return None;
    }
    if !is_home_source(source, &parts) {
        return root.mirrored_store(STORE);
    }

    let basename = parts.last()?;
    if basename.contains(':')
        || root
            .path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        || !std::fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_dir())
    {
        return None;
    }
    let leaf = root.path.join(basename);
    let home = match std::fs::symlink_metadata(&leaf) {
        Ok(metadata) if metadata.is_dir() => leaf,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && (source.ends_with(['/', '\\']) || parts == ["~"]) =>
        {
            root.path.clone()
        }
        // A file, link, or inaccessible retained basename must never select
        // a different history directly under the transport container.
        _ => return None,
    };

    // This private identity resolves only the selected home's native child.
    // The shared resolver checks .config/manicode/projects for links and
    // containment; callers retain the original root's provenance and mappings.
    root.with_path(home)
        .with_mirrored_source_path("~/.config")
        .mirrored_store(STORE)
}

fn is_home_source(source: &str, parts: &[&str]) -> bool {
    matches!(parts, ["~"] | ["home" | "Users", _])
        || (source.starts_with('/') && parts == ["root"])
        || matches!(parts, [drive, "Users", _] if drive.len() == 2
            && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic())
}
