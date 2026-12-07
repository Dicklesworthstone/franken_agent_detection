//! Hermes keeps independent SQLite histories in its home and named profiles.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Enumerate only the root database and direct `profiles/<name>/state.db`
/// stores. Profile discovery must not follow links into unrelated homes.
/// An excluded profile still selects this home, preventing fallback to a
/// different installation. `None` means the home has no store.
pub(crate) fn home_databases(
    home: &Path,
    excluded: impl Fn(&Path) -> bool,
) -> io::Result<Option<Vec<PathBuf>>> {
    let mut databases = Vec::new();
    let root = home.join("state.db");
    if root.is_file() {
        databases.push(root);
    }
    if let Some(profiles) = profile_databases(&home.join("profiles"), excluded)? {
        databases.extend(profiles);
        return Ok(Some(databases));
    }
    Ok((!databases.is_empty()).then_some(databases))
}

/// Enumerate just the named stores in a selected profiles directory.
pub(crate) fn profile_databases(
    profiles: &Path,
    excluded: impl Fn(&Path) -> bool,
) -> io::Result<Option<Vec<PathBuf>>> {
    match fs::symlink_metadata(profiles) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(_) if excluded(profiles) => return Ok(Some(Vec::new())),
        Err(error) => return Err(error),
    }
    if excluded(profiles) {
        return Ok(Some(Vec::new()));
    }

    let mut skipped = false;
    let mut named = Vec::new();
    for entry in fs::read_dir(profiles)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path().join("state.db");
        if excluded(&entry.path()) || excluded(&path) {
            skipped = true;
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => named.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    named.sort();
    Ok((skipped || !named.is_empty()).then_some(named))
}

/// Place the home first for multi-profile installs so a host that scans the
/// first detected root sees the same profiles as the default connector.
pub(crate) fn probe_databases(home: &Path) -> Vec<PathBuf> {
    let mut paths = match home_databases(home, |_| false) {
        Ok(selected) => selected.unwrap_or_default(),
        // The scanner can report a traversal error or apply its exclusions.
        // Keep the configured home ahead of another installation.
        Err(_) => return vec![home.to_owned()],
    };
    if paths.iter().any(|db| db.parent() != Some(home)) {
        paths.insert(0, home.to_path_buf());
    }
    paths
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn enumerating_profiles_ignores_linked_directories_and_databases() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("hermes");
        let outside = temp.path().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("state.db"), []).unwrap();
        let profiles = home.join("profiles");
        let owned = profiles.join("owned");
        let owned_db = owned.join("state.db");
        fs::create_dir_all(&owned).unwrap();
        fs::write(&owned_db, []).unwrap();
        assert_eq!(
            home_databases(&home, |path| path == profiles).unwrap(),
            Some(Vec::new()),
        );
        assert_eq!(
            home_databases(&home, |path| path == owned).unwrap(),
            Some(Vec::new()),
        );
        symlink(&outside, profiles.join("linked")).unwrap();
        fs::create_dir(profiles.join("indirect")).unwrap();
        symlink(outside.join("state.db"), profiles.join("indirect/state.db")).unwrap();
        assert_eq!(
            home_databases(&home, |_| false).unwrap().unwrap(),
            [owned_db]
        );

        let another = temp.path().join("another");
        fs::create_dir(&another).unwrap();
        symlink(profiles, another.join("profiles")).unwrap();
        assert!(home_databases(&another, |_| false).unwrap().is_none());
    }
}
