//! Select only the Hermes SQLite stores owned by a basename-preserving mirror.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::connectors::scan::ScanRoot;
use crate::connectors::sqlite_source::sidecar_path;
use crate::connectors::utils::path_is_excluded;
use crate::hermes_roots::{home_databases, profile_databases};

const HOMES: &[&[&str]] = &[&["AppData", "Local", "hermes"], &[".hermes"]];

pub(super) fn databases(root: &ScanRoot, excluded: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let excluded = |path: &Path| path_is_excluded(path, excluded);
    if excluded(&root.path) {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    // An explicitly selected profile may itself be named AppData. Match the
    // owning store before considering a shorter ancestor from another layout.
    let owned = HOMES
        .iter()
        .copied()
        .find(|layout| root.mirrored_source_suffix(layout).is_some());
    for &layout in HOMES {
        if owned.is_some_and(|explicit| explicit != layout) {
            continue;
        }
        let suffix = root.mirrored_source_suffix(layout);
        match suffix.as_deref() {
            None | Some([]) => {
                if let Some(home) = root.mirrored_store(layout)
                    && !excluded(&home)
                    && let Some(stores) = home_databases(&home, excluded)?
                {
                    paths = stores;
                    break;
                }
            }
            Some(parts @ ["profiles"]) => {
                if let Some(dir) = root.mirrored_store(&[layout, parts].concat())
                    && !excluded(&dir)
                {
                    paths = profile_databases(&dir, excluded)?.unwrap_or_default();
                }
            }
            Some(parts @ ["profiles", _]) => {
                if let Some(dir) = root.mirrored_store(&[layout, parts].concat()) {
                    paths.push(dir.join("state.db"));
                }
            }
            Some(["state.db"] | ["profiles", _, "state.db"]) => paths.extend(root.mirrored_file()),
            Some(["state.db-wal"] | ["profiles", _, "state.db-wal"]) => {
                if let Some(source) = root
                    .mirrored_source_path
                    .as_deref()
                    .and_then(|source| source.strip_suffix("-wal"))
                {
                    paths.extend(
                        root.clone()
                            .with_mirrored_source_path(source)
                            .mirrored_file(),
                    );
                }
            }
            _ => {}
        }
        // An explicitly owned subtree cannot widen to the other installation.
        if suffix.is_some() {
            break;
        }
    }
    let mut selected = Vec::new();
    for path in paths {
        if !excluded(&path) && regular_bundle(&path)? {
            selected.push(path);
        }
    }
    Ok(selected)
}

// SQLite follows links when opening the database or either adjacent sidecar.
fn regular_bundle(db: &Path) -> io::Result<bool> {
    for (path, required) in [
        (db.to_owned(), true),
        (sidecar_path(db, "-wal"), false),
        (sidecar_path(db, "-shm"), false),
    ] {
        match fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_file() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if required {
                    return Ok(false);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

/// A copy of one named profile or its exact database loses its physical
/// 'profiles/<name>' ancestors. The configured source supplies that identity.
pub(super) fn profile_name<'a>(root: &'a ScanRoot, db: &'a Path) -> Option<&'a str> {
    if !root.path.is_dir() || db.file_name()? != "state.db" {
        return None;
    }
    match HOMES
        .iter()
        .find_map(|layout| root.mirrored_source_suffix(layout))?
        .as_slice()
    {
        ["profiles"] => db.parent()?.file_name()?.to_str(),
        ["profiles", name] | ["profiles", name, "state.db" | "state.db-wal"] => Some(name),
        _ => None,
    }
}
