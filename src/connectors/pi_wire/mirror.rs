//! Provider-owned Pi-family histories copied into opaque SSH containers.

use std::path::{Component, Path, PathBuf};

use crate::connectors::ScanRoot;

/// Resolve an explicitly selected mirror without falling back to the local
/// container's basename. Source components describe ownership, never paths to
/// open on this machine; `ScanRoot` checks every inferred directory or file.
pub(crate) fn roots(root: &ScanRoot, provider: &str) -> Vec<(ScanRoot, Option<String>)> {
    let Some(source) = root.mirrored_source_path.as_deref() else {
        return Vec::new();
    };
    if !root.origin.is_remote() || source.chars().any(char::is_control) {
        return Vec::new();
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.iter().any(|part| matches!(*part, "." | "..")) {
        return Vec::new();
    }
    if is_home_source(source, &parts) {
        return home_roots(root, source, &parts, provider);
    }

    let mut out = Vec::new();
    if provider == "pi_agent" {
        if let Some(path) = selected_store(root, &parts, &[".pi", "agent", "sessions"]) {
            out.push((root.with_path(path), None));
        }
        return out;
    }

    let layouts = [
        (
            &[".omp"][..],
            &["agent", "sessions"][..],
            &["agent", "sessions"][..],
        ),
        (
            &[".local", "share", "omp"][..],
            &["sessions"][..],
            &["sessions"][..],
        ),
    ];
    // The outer provider store owns the selection. A project's name may
    // contain another layout marker without changing its profile or provider.
    let owner = layouts
        .iter()
        .enumerate()
        .filter_map(|(layout, (base, _, _))| {
            parts
                .windows(base.len())
                .position(|window| window == *base)
                .map(|index| (layout, index))
        })
        .min_by_key(|(_, index)| *index)
        .map(|(layout, _)| layout);
    for (layout, (base, default_tail, profile_tail)) in layouts.into_iter().enumerate() {
        if owner.is_some_and(|owner| owner != layout) {
            continue;
        }
        let owned_suffix = parts
            .windows(base.len())
            .position(|window| window == base)
            .map(|index| &parts[index + base.len()..]);
        if let Some(["profiles", name, ..]) = owned_suffix {
            let Some(profile) =
                crate::omp_roots::normalize_profile_name(name).filter(|profile| profile == name)
            else {
                // Invalid or default-like profile names cannot select another
                // profile, even if the container has a plausible default store.
                continue;
            };
            let store: Vec<_> = base
                .iter()
                .copied()
                .chain(["profiles", *name])
                .chain(profile_tail.iter().copied())
                .collect();
            if let Some(path) = selected_store(root, &parts, &store)
                .or_else(|| root.mirrored_store(&store[..store.len() - 1]))
            {
                out.push((root.with_path(path), Some(profile)));
            }
            continue;
        }

        // A copied application/profile collection owns each profile separately.
        // Add those first so overlapping legacy app-root traversal cannot erase
        // the profile tag through first-wins file deduplication.
        let profiles: Vec<_> = base.iter().copied().chain(["profiles"]).collect();
        if let Some(profiles_dir) = root.mirrored_store(&profiles) {
            for profile in profile_names(&profiles_dir) {
                let store: Vec<_> = profiles
                    .iter()
                    .copied()
                    .chain([profile.as_str()])
                    .chain(profile_tail.iter().copied())
                    .collect();
                if let Some(path) = root
                    .mirrored_store(&store)
                    .or_else(|| root.mirrored_store(&store[..store.len() - 1]))
                {
                    out.push((root.with_path(path), Some(profile)));
                }
            }
        }
        let store: Vec<_> = base
            .iter()
            .copied()
            .chain(default_tail.iter().copied())
            .collect();
        if let Some(path) = selected_store(root, &parts, &store) {
            out.push((root.with_path(path), None));
        } else if owned_suffix.is_none_or(|suffix| !suffix.starts_with(&["profiles"])) {
            // Preserve legacy app/agent homes with direct session files. This
            // fallback only resolves actual ancestors of the default store;
            // a rejected file/subtree never expands back to the application.
            if let Some(path) = root.mirrored_store(&store[..store.len() - 1]) {
                out.push((root.with_path(path), None));
            }
        }
    }
    out
}

fn is_home_source(source: &str, parts: &[&str]) -> bool {
    matches!(parts, ["~"] | ["home" | "Users", _])
        || (source.starts_with('/') && parts == ["root"])
        || matches!(parts, [drive, "Users", _] if drive.len() == 2
            && drive.ends_with(':') && drive.as_bytes()[0].is_ascii_alphabetic())
}

fn home_roots(
    root: &ScanRoot,
    source: &str,
    parts: &[&str],
    provider: &str,
) -> Vec<(ScanRoot, Option<String>)> {
    if root
        .path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        || !std::fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_dir())
    {
        return Vec::new();
    }
    let basename = parts[parts.len() - 1];
    if basename.contains(':') {
        return Vec::new();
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
        _ => return Vec::new(),
    };
    // Retain the one copied home and resolve only its native provider children.
    // Synthetic child identities never leave this private resolution step.
    let child_sources: &[&str] = if provider == "pi_agent" {
        &["~/.pi"]
    } else {
        &["~/.omp", "~/.local"]
    };
    child_sources
        .iter()
        .flat_map(|source| {
            roots(
                &root
                    .with_path(home.clone())
                    .with_mirrored_source_path(*source),
                provider,
            )
        })
        .collect()
}

fn selected_store(root: &ScanRoot, parts: &[&str], store: &[&str]) -> Option<PathBuf> {
    if let Some(index) = parts
        .windows(store.len())
        .position(|window| window == store)
    {
        if parts.len() > index + store.len() {
            if parts.last().is_some_and(|name| {
                Path::new(name)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
            }) {
                // Exact provider-owned files also include named subagents.
                // Their main transcript may be outside the selected copy.
                // A trailing slash, missing leaf, or symlink cannot turn a
                // transcript selection into a contents-only directory scan.
                return root.mirrored_file();
            }
            if root.mirrored_file().is_some() {
                return None;
            }
            // The fully qualified suffix makes profile and project subtrees
            // exact, including project names that resemble application roots.
            return root.mirrored_store(&parts[index..]);
        }
    }
    root.mirrored_store(store)
}

fn profile_names(path: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            crate::omp_roots::normalize_profile_name(&name).filter(|profile| profile == &name)
        })
        .collect();
    names.sort();
    names
}
