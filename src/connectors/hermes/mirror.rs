//! Select only the Hermes SQLite stores owned by a basename-preserving mirror.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::connectors::scan::ScanRoot;
use crate::connectors::sqlite_source::sidecar_path;
use crate::connectors::utils::path_is_excluded;
use crate::hermes_roots::{home_databases, profile_databases};

pub(super) fn databases(root: &ScanRoot, excluded: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let excluded = |path: &Path| path_is_excluded(path, excluded);
    if excluded(&root.path) {
        return Ok(Vec::new());
    }
    let suffix = root.mirrored_source_suffix(&[".hermes"]);
    let paths = match suffix.as_deref() {
        None | Some([]) => root
            .mirrored_store(&[".hermes"])
            .filter(|home| !excluded(home))
            .map(|home| home_databases(&home, excluded))
            .transpose()?
            .flatten()
            .unwrap_or_default(),
        Some(["profiles"]) => root
            .mirrored_store(&[".hermes", "profiles"])
            .filter(|dir| !excluded(dir))
            .map(|dir| profile_databases(&dir, excluded))
            .transpose()?
            .flatten()
            .unwrap_or_default(),
        Some(["profiles", name]) => root
            .mirrored_store(&[".hermes", "profiles", name])
            .map(|dir| dir.join("state.db"))
            .into_iter()
            .collect(),
        Some(["state.db"] | ["profiles", _, "state.db"]) => {
            root.mirrored_file().into_iter().collect()
        }
        Some(["state.db-wal"] | ["profiles", _, "state.db-wal"]) => root
            .mirrored_source_path
            .as_deref()
            .and_then(|source| source.strip_suffix("-wal"))
            .and_then(|source| {
                root.clone()
                    .with_mirrored_source_path(source)
                    .mirrored_file()
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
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
    match root.mirrored_source_suffix(&[".hermes"])?.as_slice() {
        ["profiles"] => db.parent()?.file_name()?.to_str(),
        ["profiles", name] | ["profiles", name, "state.db" | "state.db-wal"] => Some(name),
        _ => None,
    }
}
