//! Filesystem selection for a read-only SQLite database and its live WAL.

#[cfg(feature = "mcode")]
pub(super) mod mirror_guard;

use std::path::{Path, PathBuf};

#[cfg(any(feature = "mcode", feature = "alma", feature = "maka", test))]
use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanRoot};
#[cfg(any(feature = "mcode", feature = "alma", feature = "maka", test))]
use super::utils::{dedupe_path_key, path_is_excluded};

/// The files one database reader may consult. Keep the WAL with the database:
/// a committed transaction can change only the WAL, leaving the main file's
/// size and mtime untouched. SHM is discoverable but is not a freshness clock.
#[cfg(any(feature = "mcode", feature = "alma", feature = "maka", test))]
pub(super) struct SqliteSource {
    // Metadata-only feature sets need database/sidecars, while SQLite readers
    // also reuse the selected root's provenance and workspace mappings.
    #[allow(dead_code)]
    pub(super) root: ScanRoot,
    pub(super) database: DiscoveredSourceFile,
    sidecars: Vec<DiscoveredSourceFile>,
}

#[cfg(any(feature = "mcode", feature = "alma", feature = "maka", test))]
impl SqliteSource {
    pub(super) fn new(
        provider: &str,
        root: ScanRoot,
        database: PathBuf,
        excluded: &[PathBuf],
    ) -> Option<Self> {
        if !database.is_file()
            || path_is_excluded(&root.path, excluded)
            || path_is_excluded(&database, excluded)
        {
            return None;
        }

        // SQLite locates a symlinked database's sidecars beside its target.
        // Honor exclusions supplied through either spelling, even for a WAL
        // that appears after selection.
        let resolved = dedupe_path_key(&database);
        let wal = sidecar_path(&resolved, "-wal");
        let shm = sidecar_path(&resolved, "-shm");
        if [&wal, &shm]
            .into_iter()
            .any(|path| path_is_excluded(path, excluded))
            || (resolved != database
                && !excluded.is_empty()
                && ["-wal", "-shm"]
                    .into_iter()
                    .any(|suffix| path_is_excluded(&sidecar_path(&database, suffix), excluded)))
        {
            return None;
        }
        let sidecars = [(wal, true), (shm, false)]
            .into_iter()
            .filter(|(path, _)| path.is_file())
            .map(|(path, required)| {
                DiscoveredSourceFile::new(
                    provider,
                    &root,
                    path,
                    DiscoveredSourceRole::MetadataSidecar,
                    required,
                )
                .with_fs_metadata()
            })
            .collect();
        let database = DiscoveredSourceFile::new(
            provider,
            &root,
            database,
            DiscoveredSourceRole::SqliteDatabase,
            true,
        )
        .with_fs_metadata();
        Some(Self {
            root,
            database,
            sidecars,
        })
    }

    pub(super) fn files(&self) -> impl Iterator<Item = &DiscoveredSourceFile> {
        std::iter::once(&self.database).chain(self.sidecars.iter())
    }

    pub(super) fn modified_since(&self, ctx: &super::scan::ScanContext) -> bool {
        use super::utils::file_modified_since;

        if file_modified_since(&self.database.source_path, ctx.since_ts)
            || self.sidecars.iter().any(|source| {
                source.required_for_reconstruction
                    && file_modified_since(&source.source_path, ctx.since_ts)
            })
        {
            return true;
        }
        // A removed WAL has no mtime left. Only an explicitly selected event
        // can identify that deletion; never widen it to another database.
        let is_removed_wal = |path: &Path| {
            !path.exists()
                && database_for_wal(path).is_some_and(|database| {
                    // The selected event can use a different directory alias
                    // from the deduplicated source. Resolve the still-existing
                    // databases here; the WAL itself is already gone.
                    let event_database = std::fs::canonicalize(&database)
                        .unwrap_or_else(|_| dedupe_path_key(&database));
                    let source_database = std::fs::canonicalize(&self.database.source_path)
                        .unwrap_or_else(|_| dedupe_path_key(&self.database.source_path));
                    event_database == source_database
                })
        };
        if ctx.use_default_detection() {
            is_removed_wal(&ctx.data_dir)
        } else {
            ctx.scan_roots.iter().any(|root| is_removed_wal(&root.path))
        }
    }
}

pub(super) fn sidecar_path(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_os_string();
    path.push(suffix);
    PathBuf::from(path)
}

/// Resolve an exact WAL event, including a removed file, to its database.
/// Provider-specific callers still decide whether that database name is owned.
#[cfg(any(feature = "mcode", feature = "alma", feature = "maka", test))]
pub(super) fn database_for_wal(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?.strip_suffix("-wal")?;
    (!name.is_empty()).then(|| path.with_file_name(name))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::connectors::scan::ScanContext;

    fn modified(path: &Path, millis: u64) {
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
            .unwrap();
    }

    #[test]
    fn wal_only_changes_select_the_entire_bundle_and_missing_wals_stay_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("session.db");
        let wal = sidecar_path(&database, "-wal");
        let shm = sidecar_path(&database, "-shm");
        fs::write(&database, b"database").unwrap();
        modified(&database, 1_000);
        let root = ScanRoot::local(database.clone());
        let ctx =
            ScanContext::with_roots(temp.path().to_path_buf(), vec![root.clone()], Some(5_000));
        let source = SqliteSource::new("fixture", root.clone(), database.clone(), &[]).unwrap();
        assert!(!source.modified_since(&ctx));
        assert_eq!(source.files().count(), 1);

        fs::write(&wal, b"committed WAL bytes").unwrap();
        fs::write(&shm, b"shared-memory bytes").unwrap();
        modified(&wal, 10_000);
        modified(&shm, 1_000);
        let source = SqliteSource::new("fixture", root.clone(), database.clone(), &[]).unwrap();
        assert!(source.modified_since(&ctx));
        let files: Vec<_> = source.files().collect();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].source_path, database);
        assert_eq!(files[1].source_path, wal);
        assert!(files[1].required_for_reconstruction);
        assert_eq!(files[2].source_path, shm);
        assert!(!files[2].required_for_reconstruction);

        modified(&wal, 1_000);
        modified(&shm, 10_000);
        let source = SqliteSource::new("fixture", root, database, &[]).unwrap();
        assert!(
            !source.modified_since(&ctx),
            "SHM changes do not commit history"
        );
    }

    #[test]
    fn sidecar_exclusion_rejects_the_database_even_before_the_sidecar_exists() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("session.db");
        fs::write(&database, b"database").unwrap();
        for excluded in [
            &database,
            &sidecar_path(&database, "-wal"),
            &sidecar_path(&database, "-shm"),
        ] {
            assert!(
                SqliteSource::new(
                    "fixture",
                    ScanRoot::local(database.clone()),
                    database.clone(),
                    std::slice::from_ref(excluded),
                )
                .is_none()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_symlink_uses_target_sidecars_and_honors_both_exclusion_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let database = dir.join("store.db");
        let alias = dir.join("alias.db");
        fs::write(&database, []).unwrap();
        std::os::unix::fs::symlink(&database, &alias).unwrap();
        let target_wal = sidecar_path(&database, "-wal");
        fs::write(&target_wal, []).unwrap();
        let root = ScanRoot::local(alias.clone());
        let source = SqliteSource::new("fixture", root.clone(), alias.clone(), &[]).unwrap();
        assert!(
            source
                .files()
                .any(|f| f.source_path == target_wal && f.required_for_reconstruction)
        );
        for blocked in [
            target_wal,
            sidecar_path(&alias, "-wal"),
            sidecar_path(&database, "-shm"),
        ] {
            assert!(
                SqliteSource::new("fixture", root.clone(), alias.clone(), &[blocked]).is_none()
            );
        }
    }

    #[test]
    fn a_removed_wal_event_refreshes_only_its_database() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("session.db");
        fs::write(&database, b"database").unwrap();
        modified(&database, 1_000);
        let root = ScanRoot::local(database.clone());
        let source = SqliteSource::new("fixture", root, database.clone(), &[]).unwrap();
        let mut ctx = ScanContext::with_roots(
            temp.path().to_path_buf(),
            vec![ScanRoot::local(sidecar_path(&database, "-wal"))],
            Some(5_000),
        );
        assert!(source.modified_since(&ctx));
        ctx.scan_roots[0].path = temp.path().join("other.db-wal");
        assert!(!source.modified_since(&ctx));
    }

    #[cfg(unix)]
    #[test]
    fn removed_wal_events_match_database_directory_aliases() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("store");
        fs::create_dir(&directory).unwrap();
        let database = directory.join("session.db");
        fs::write(&database, b"database").unwrap();
        modified(&database, 1_000);
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&directory, &alias).unwrap();
        let source =
            SqliteSource::new("fixture", ScanRoot::local(database.clone()), database, &[]).unwrap();
        let mut ctx = ScanContext::with_roots(
            temp.path().to_path_buf(),
            vec![ScanRoot::local(alias.join("session.db-wal"))],
            Some(5_000),
        );
        assert!(source.modified_since(&ctx));
        ctx.scan_roots[0].path = alias.join("other.db-wal");
        assert!(!source.modified_since(&ctx));
    }
}
