//! Local, read-only history projection for Alma desktop (CASS #572).
//! The source database also contains credentials and desktop activity. Only
//! normalized threads may be transported. Discovery is for local watches.

mod projection;

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::{OpenFlags, RowExt};

use super::source_read::{SourceFailures, SourceSnapshot};
use super::sqlite_source::{SqliteSource, sidecar_path};
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use super::utils::{excluded_scan_paths_from_env, path_is_excluded};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot,
    franken_detection_for_connector,
};
use crate::{DetectionResult, NormalizedConversation};

const DB_NAME: &str = "chat_threads.db";
const SLUG: &str = "alma";

#[derive(Default)]
pub struct AlmaConnector;

impl AlmaConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn owning_database(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return path.to_owned();
    };
    ["-wal", "-shm", "-journal"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|base| !base.is_empty())
        .map_or_else(|| path.to_owned(), |base| path.with_file_name(base))
}

fn selection(root: &Path) -> Option<PathBuf> {
    if root.as_os_str().is_empty() {
        return None;
    }
    let db = owning_database(root);
    if db.file_name().is_some_and(|s| s == DB_NAME) {
        return Some(db);
    }
    [root.join(DB_NAME), root.join("alma").join(DB_NAME)]
        .into_iter()
        .find(|db| db.is_file())
}

fn scan_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
    if !ctx.use_default_detection() {
        return ctx.scan_roots.clone();
    }
    if selection(&ctx.data_dir).is_some()
        || ctx.data_dir.ends_with("alma")
        || ctx.data_dir.is_file()
    {
        return vec![ScanRoot::local(ctx.data_dir.clone())];
    }
    crate::alma_database()
        .map(ScanRoot::local)
        .into_iter()
        .collect()
}

fn sources(mut roots: Vec<ScanRoot>, ctx: Option<&ScanContext>) -> Result<Vec<SqliteSource>> {
    let excluded = excluded_scan_paths_from_env()?;
    // When watches overlap, preserve the most specific selected root and its mappings.
    roots.sort_by_key(|root| Reverse(root.path.components().count()));
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for root in roots {
        if root.origin.is_remote()
            || root.mirrored_source_path.is_some()
            || path_is_excluded(&root.path, &excluded)
        {
            continue;
        }
        let Some(db) = selection(&root.path) else {
            continue;
        };
        let Some(source) = SqliteSource::new(SLUG, root, db.clone(), &excluded) else {
            continue;
        };
        let canonical = fs::canonicalize(&db)?;
        if path_is_excluded(&sidecar_path(&db, "-journal"), &excluded)
            || path_is_excluded(&sidecar_path(&canonical, "-journal"), &excluded)
            || ctx.is_some_and(|ctx| !source.modified_since(ctx))
            || !seen.insert(canonical)
        {
            continue;
        }
        sources.push(source);
    }
    Ok(sources)
}

fn sidecar_len(path: &Path, suffix: &str) -> Result<Option<u64>> {
    let sidecar = sidecar_path(path, suffix);
    match fs::symlink_metadata(&sidecar) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "unexpected Alma SQLite sidecar: {}",
                sidecar.display()
            );
            Ok(Some(metadata.len()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspect {}", sidecar.display())),
    }
}

/// A nonempty rollback journal may require recovery. A live WAL must have
/// its own SHM. Never let the reader repair, create or truncate either file.
fn is_quiescent(path: &Path) -> Result<bool> {
    ensure!(
        sidecar_len(path, "-journal")?.unwrap_or(0) == 0,
        "Alma rollback journal needs retry"
    );
    let wal = sidecar_len(path, "-wal")?.unwrap_or(0);
    let shm = sidecar_len(path, "-shm")?;
    ensure!(
        wal == 0 || shm.is_some(),
        "Alma WAL without its SHM; retry after the writer settles"
    );
    Ok(wal == 0 && shm.is_none())
}

fn read_store<T>(
    source: &DiscoveredSourceFile,
    read: impl FnOnce(&Connection, &dyn Fn() -> Result<()>) -> Result<T>,
) -> Result<T> {
    let path = fs::canonicalize(&source.source_path)?;
    let quiet = is_quiescent(&path)?;
    let snapshot = if quiet {
        Some(SourceSnapshot::capture(source)?)
    } else {
        None
    };
    let verify = || -> Result<()> {
        if let Some(snapshot) = &snapshot {
            snapshot.check(&source.source_path)?;
            ensure!(
                is_quiescent(&path)?,
                "Alma store became active; retry required"
            );
        }
        Ok(())
    };
    // The SQLite engine of this release line (fsqlite 0.4) refuses the
    // `immutable=1` URI option and ignores `readonly_shm=1`; both arrived in
    // 0.5. Open read-only like this line's other SQLite readers. The
    // quiescence and snapshot checks around the read still refuse a store
    // that changes while it is read.
    let db = open_with_flags(
        path.to_str().context("Alma database path is not UTF-8")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("open Alma database {}", path.display()))?;
    db.execute("PRAGMA query_only=ON")?;
    db.read_transaction(|db| {
        verify()?;
        let result = read(db, &verify)?;
        verify()?;
        Ok(result)
    })
}

pub(crate) fn detect_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let roots = roots.iter().cloned().map(ScanRoot::local).collect();
    sources(roots, None)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|source| {
            read_store(&source.database, |db, _| projection::supports_schema(db))
                .ok()
                .filter(|matched| *matched)
                .map(|_| source.database.source_path)
        })
        .collect()
}

fn native_location(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == DB_NAME)
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("alma"))
}

/// Check a database or its sidecar before raw mirroring under any provider.
/// Native Alma containers stay protected across schema revisions. A renamed
/// database is identified by its chat tables, independent of readable columns.
/// An error means the caller could not establish that the file is safe to copy.
pub fn is_alma_container(path: &Path) -> Result<bool> {
    let db = owning_database(path);
    if native_location(&db) {
        return Ok(true);
    }
    // A transport can encounter a symlink with an unrelated basename pointing
    // directly at a WAL. Resolve the selected file before classifying it.
    let resolved = match fs::canonicalize(path) {
        Ok(resolved) => owning_database(&resolved),
        Err(error) if error.kind() == io::ErrorKind::NotFound && db != path => db,
        Err(error) => return Err(error.into()),
    };
    let canonical = fs::canonicalize(resolved)?;
    if native_location(&canonical) {
        return Ok(true);
    }
    ensure!(
        fs::metadata(&canonical)?.is_file(),
        "expected a regular database file"
    );
    let mut header = Vec::with_capacity(16);
    fs::File::open(&canonical)?
        .take(16)
        .read_to_end(&mut header)?;
    if header != b"SQLite format 3\0" {
        return Ok(false);
    }
    let source = DiscoveredSourceFile::new(
        SLUG,
        &ScanRoot::local(canonical.clone()),
        canonical,
        DiscoveredSourceRole::SqliteDatabase,
        true,
    )
    .with_fs_metadata();
    read_store(&source, |db, _| {
        let tables: i64 = db.query_row_map(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('chat_threads','chat_messages')",
            &[], |r| r.get_typed(0),
        )?;
        Ok(tables == 2)
    })
}

impl Connector for AlmaConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(SLUG).unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = SourceFailures::default();
        for source in sources(scan_roots(ctx), Some(ctx))? {
            let path = &source.database.source_path;
            ctx.tick();
            let mut callback_failed = false;
            let result = read_store(&source.database, |db, verify| {
                if !projection::supports_schema(db)? {
                    return Ok(());
                }
                projection::visit_threads(db, path, &mut |mut conversation| {
                    verify()?;
                    source.root.apply_workspace_rewrite(&mut conversation);
                    let result = emit(conversation);
                    callback_failed = result.is_err();
                    result
                })
            });
            if let Err(error) = result {
                if callback_failed {
                    return Err(error);
                }
                failures.record(path, error);
            }
        }
        failures.finish(SLUG)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut files = Vec::new();
        for source in sources(scan_roots(ctx), Some(ctx))? {
            if read_store(&source.database, |db, _| projection::supports_schema(db))? {
                files.extend(source.files().cloned());
            }
        }
        Ok(files)
    }
}
