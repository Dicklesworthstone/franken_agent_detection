//! Resolve provider-owned stores inside basename-preserving SSH containers.

use std::fs;
use std::path::{Component, Path, PathBuf};

fn source_components(source: &str) -> Option<Vec<&str>> {
    if source.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() || parts.iter().any(|part| matches!(*part, "." | "..")) {
        return None;
    }
    Some(parts)
}

/// Classify a source subtree without ever using its identity as a local path.
#[cfg(feature = "dsh")]
pub(super) fn source_suffix<'a>(source: &'a str, store: &[&str]) -> Option<Vec<&'a str>> {
    if store.is_empty() {
        return None;
    }
    let parts = source_components(source)?;
    let position = parts
        .windows(store.len())
        .position(|window| window == store)?;
    Some(parts[position + store.len()..].to_vec())
}

/// An explicitly copied file must occupy the named leaf of the transport.
pub(super) fn resolve_file(container: &Path, source: &str) -> Option<PathBuf> {
    if source.ends_with(['/', '\\']) || !directory_without_links(container, container) {
        return None;
    }
    let parts = source_components(source)?;
    let basename = parts.last()?;
    if basename.contains(':') {
        return None;
    }
    let path = container.join(basename);
    fs::symlink_metadata(&path).ok()?.is_file().then_some(path)
}

/// Resolve one copied file only when its remote parent belongs to the store
/// and the file occupies the named leaf of the transport.
#[cfg(feature = "dsh")]
pub(super) fn resolve_owned_file(
    container: &Path,
    source: &str,
    store: &[&str],
) -> Option<PathBuf> {
    if store.is_empty() {
        return None;
    }
    let parts = source_components(source)?;
    let (_, parents) = parts.split_last()?;
    if !parents.windows(store.len()).any(|window| window == store) {
        return None;
    }
    resolve_file(container, source)
}

/// Map source identity to local paths; never join the remote path itself.
pub(super) fn resolve(container: &Path, source: &str, store: &[&str]) -> Option<PathBuf> {
    if store.is_empty()
        || store.iter().any(|part| {
            part.is_empty() || matches!(*part, "." | ".." | "~") || part.contains(['/', '\\', ':'])
        })
        || source.chars().any(char::is_control)
    {
        return None;
    }
    let components: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if components.iter().any(|part| matches!(*part, "." | "..")) {
        return None;
    }

    // A configured project/session directory below the complete provider
    // store is already scoped correctly. Do not expand it back to siblings.
    // Checking complete components keeps Prime distinct from Pi and OMP.
    // Vibe identities are root-relative, so its single-session subtrees must
    // not be admitted here until that identity can be preserved as well.
    let matched = (1..=store.len())
        .rev()
        .find(|&len| components.ends_with(&store[..len]))
        .or_else(|| {
            // Gemini and Cursor already accept their payload containers by
            // structure. Adding nested roots as well would duplicate their
            // discovery/ingestion. Only strict-layout connectors need this.
            let strict_layout = matches!(
                store,
                [".factory" | ".dsh", "sessions"] | [".prime", "agent", "sessions"]
            );
            (strict_layout
                && components
                    .windows(store.len())
                    .any(|window| window == store))
            .then_some(store.len())
        })?;
    let leaf = container.join(components.last()?);
    let mut candidate = if leaf.is_dir() {
        leaf
    } else if source.ends_with('/') {
        // rsync copies contents for a trailing slash; scp/SFTP can still
        // retain the basename. Prefer that retained leaf when it exists.
        container.to_path_buf()
    } else {
        return None;
    };
    for component in &store[matched..] {
        candidate.push(component);
    }
    if !directory_without_links(container, &candidate) {
        return None;
    }
    let resolved_container = fs::canonicalize(container).ok()?;
    let resolved_candidate = fs::canonicalize(&candidate).ok()?;
    resolved_candidate
        .starts_with(resolved_container)
        .then_some(candidate)
}

/// Check the transport boundary and every newly inferred directory component.
/// Canonical-prefix checking alone accepts a symlinked container or an internal
/// alias (including a link back to the container), broadening the selected root.
fn directory_without_links(container: &Path, candidate: &Path) -> bool {
    if container
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let Ok(relative) = candidate.strip_prefix(container) else {
        return false;
    };
    let mut current = container.to_path_buf();
    if !fs::symlink_metadata(&current).is_ok_and(|metadata| metadata.is_dir()) {
        return false;
    }
    for component in relative.components() {
        match component {
            Component::Normal(name) => current.push(name),
            Component::CurDir => continue,
            _ => return false,
        }
        if !fs::symlink_metadata(&current).is_ok_and(|metadata| metadata.is_dir()) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_subtrees_remain_narrow_for_strict_layout_providers() {
        for (source, store) in [
            (
                "~/.factory/sessions/project-a",
                &[".factory", "sessions"][..],
            ),
            (
                "~/.prime/agent/sessions/project-a",
                &[".prime", "agent", "sessions"][..],
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let leaf = container.join(source.rsplit('/').next().unwrap());
            fs::create_dir_all(&leaf).unwrap();
            fs::create_dir_all(container.join("unrelated-sibling")).unwrap();
            assert_eq!(resolve(&container, source, store), Some(leaf));
        }
    }

    #[test]
    fn structural_connectors_do_not_acquire_duplicate_nested_roots() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("chats")).unwrap();
        fs::create_dir_all(temp.path().join("globalStorage")).unwrap();
        assert!(resolve(temp.path(), "~/.gemini/tmp/hash/chats", &[".gemini", "tmp"]).is_none());
        assert!(
            resolve(
                temp.path(),
                "~/.config/Cursor/User/globalStorage",
                &["Cursor", "User"]
            )
            .is_none()
        );
        fs::create_dir_all(temp.path().join("run-a")).unwrap();
        assert!(
            resolve(
                temp.path(),
                "~/.vibe/logs/session/run-a",
                &[".vibe", "logs", "session"]
            )
            .is_none()
        );
    }

    #[test]
    fn ancestors_and_contents_copies_keep_the_existing_contract() {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        fs::create_dir_all(container.join("logs/session")).unwrap();
        let store = [".vibe", "logs", "session"];
        assert_eq!(
            resolve(&container, "~/.vibe/logs", &store),
            Some(container.join("logs/session"))
        );
        let contents = temp.path().join("contents_hash");
        fs::create_dir_all(contents.join("session")).unwrap();
        assert_eq!(
            resolve(&contents, "~/.vibe/logs/", &store),
            Some(contents.join("session"))
        );
        assert!(resolve(&contents, "~/.vibe/logs", &store).is_none());
    }

    #[test]
    fn subtree_ownership_requires_whole_components_and_no_traversal() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("project")).unwrap();
        for source in [
            "~/.pi/agent/sessions/project",
            "~/.omp/agent/sessions/project",
            "~/.prime-backup/agent/sessions/project",
            "~/.prime/agent/sessions-extra/project",
            "~/.prime/agent/sessions/../project",
            "~/.prime/agent/sessions/./project",
            "~/.prime/agent/sessions/\nproject",
            "~/sessions/project",
        ] {
            assert!(
                resolve(temp.path(), source, &[".prime", "agent", "sessions"]).is_none(),
                "{source}"
            );
        }
        for store in [&[][..], &[".prime", "../project"][..], &["/project"][..]] {
            assert!(resolve(temp.path(), "~/.prime/project", store).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn inferred_roots_reject_boundary_links_internal_aliases_and_parent_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real");
        fs::create_dir_all(real.join("sessions")).unwrap();
        let linked = temp.path().join("linked");
        symlink(&real, &linked).unwrap();
        let store = [".factory", "sessions"];
        assert!(resolve(&linked, "~/.factory/sessions", &store).is_none());
        assert!(resolve(&linked, "~/.factory/sessions/", &store).is_none());
        let alias = temp.path().join("alias");
        fs::create_dir_all(alias.join("owned")).unwrap();
        symlink(alias.join("owned"), alias.join("sessions")).unwrap();
        assert!(resolve(&alias, "~/.factory/sessions", &store).is_none());
        let parent_path = real.join("sessions/..");
        assert!(resolve(&parent_path, "~/.factory/sessions", &store).is_none());
    }
}
