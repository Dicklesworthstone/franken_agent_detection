//! Read the session projections in Apache Maka desktop workspace databases.
//! Hosts must exclude the database and its sidecars from raw mirroring because
//! the same container holds operational state and capability grants.

mod records;
mod store;

use std::collections::BTreeMap;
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
    Connector, DiscoveredSourceFile, ScanContext, ScanRoot, franken_detection_for_connector,
};
use crate::{DetectionResult, NormalizedConversation};

const SLUG: &str = "maka";
const DATABASE: &str = "runtime.sqlite";

#[derive(Default)]
pub struct MakaConnector;

impl MakaConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn database_event(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(
            "runtime.sqlite"
                | "runtime.sqlite-wal"
                | "runtime.sqlite-shm"
                | "runtime.sqlite-journal"
        )
    )
}

fn workspace_list(path: &Path) -> bool {
    path.ends_with("Maka/workspaces") || path.ends_with("maka/workspaces")
}

fn selected_paths(root: &Path, excluded: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if database_event(root) {
        return Ok(vec![root.with_file_name(DATABASE)]);
    }
    let list = if workspace_list(root) {
        root.to_owned()
    } else if root.ends_with("Maka") || root.ends_with("maka") {
        root.join("workspaces")
    } else {
        return Ok(vec![root.join(DATABASE)]);
    };
    if path_is_excluded(&list, excluded) {
        return Ok(Vec::new());
    }
    let entries = match std::fs::read_dir(&list) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(e).with_context(|| format!("list Maka workspaces in {}", list.display()));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            paths.push(entry.path().join(DATABASE));
        }
    }
    Ok(paths)
}

fn sources(roots: &[ScanRoot], ctx: Option<&ScanContext>) -> Result<Vec<SqliteSource>> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut sources = BTreeMap::new();
    // Visit narrow selections first so an exact watcher event retains its own
    // provenance and mappings when a broader selection names the same file.
    let mut ordered: Vec<_> = roots.iter().collect();
    ordered.sort_by_key(|root| std::cmp::Reverse(root.path.components().count()));
    for root in ordered {
        if root.origin.is_remote()
            || root.mirrored_source_path.is_some()
            || path_is_excluded(&root.path, &excluded)
        {
            continue;
        }
        for path in selected_paths(&root.path, &excluded)? {
            let Some(source) = SqliteSource::new(SLUG, root.clone(), path.clone(), &excluded)
            else {
                continue;
            };
            let key = std::fs::canonicalize(&path)?;
            if [&path, &key]
                .into_iter()
                .any(|p| path_is_excluded(&sidecar_path(p, "-journal"), &excluded))
                || ctx.is_some_and(|ctx| !source.modified_since(ctx))
            {
                continue;
            }
            sources.entry(key).or_insert(source);
        }
    }
    Ok(sources.into_values().collect())
}

fn open(path: &Path) -> Result<Connection> {
    open_with_flags(
        path.to_str().context("Maka database path is not UTF-8")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("open Maka workspace {}", path.display()))
}

fn owning_database(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Maka container candidate needs a UTF-8 filename")?;
    Ok(["-wal", "-shm", "-journal"]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|name| !name.is_empty())
        .map_or_else(|| path.to_owned(), |name| path.with_file_name(name)))
}

fn native_location(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == DATABASE)
        && path
            .parent()
            .and_then(Path::parent)
            .is_some_and(workspace_list)
}

fn guard_quiescent(path: &Path) -> Result<bool> {
    let length = |suffix| -> Result<Option<u64>> {
        let sidecar = sidecar_path(path, suffix);
        match fs::symlink_metadata(&sidecar) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "unexpected Maka sidecar {}",
                    sidecar.display()
                );
                Ok(Some(metadata.len()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("inspect {}", sidecar.display())),
        }
    };
    ensure!(
        length("-journal")?.unwrap_or(0) == 0,
        "Maka rollback journal needs retry"
    );
    let wal = length("-wal")?.unwrap_or(0);
    let shm = length("-shm")?;
    ensure!(
        wal == 0 || shm.is_some(),
        "Maka WAL is missing its SHM; retry after the writer settles"
    );
    Ok(wal == 0 && shm.is_none())
}

fn container_schema(path: &Path) -> Result<bool> {
    let source = SqliteSource::new(SLUG, ScanRoot::local(path.to_owned()), path.to_owned(), &[])
        .context("expected a readable regular database file")?;
    let snapshots = source
        .files()
        .map(SourceSnapshot::capture)
        .collect::<Result<Vec<_>>>()?;
    let verify = || -> Result<()> {
        let current =
            SqliteSource::new(SLUG, ScanRoot::local(path.to_owned()), path.to_owned(), &[])
                .context("Maka database disappeared during classification; retry required")?;
        ensure!(
            current
                .files()
                .map(|file| &file.source_path)
                .eq(source.files().map(|file| &file.source_path)),
            "Maka sidecar bundle changed during classification; retry required"
        );
        for (file, snapshot) in source.files().zip(&snapshots) {
            snapshot.check(&file.source_path)?;
        }
        Ok(())
    };
    let mut header = Vec::with_capacity(16);
    fs::File::open(path)?.take(16).read_to_end(&mut header)?;
    verify()?;
    if header != b"SQLite format 3\0" {
        return Ok(false);
    }
    let quiet = guard_quiescent(path)?;
    // As in the Alma reader: this line's engine (fsqlite 0.4) refuses
    // `immutable=1` and ignores `readonly_shm=1`, so open read-only like the
    // line's other SQLite readers; the snapshot checks still refuse changes.
    let db = open_with_flags(
        path.to_str().context("Maka database path is not UTF-8")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    db.execute("PRAGMA query_only=ON")?;
    db.read_transaction(|db| {
        // Classify the container independently of supported transcript columns.
        // Schema names suffice; operational rows and capability grants stay unread.
        let kinds = db.query_map_collect(
            "SELECT type FROM sqlite_master WHERE type IN ('table','view')
             AND lower(name) IN ('session_metadata','session_messages')",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        verify()?;
        ensure!(
            guard_quiescent(path)? == quiet,
            "Maka database activity changed during classification; retry required"
        );
        if kinds.is_empty() {
            return Ok(false);
        }
        ensure!(
            kinds.len() == 2 && kinds.iter().all(|kind| kind == "table"),
            "ambiguous Maka session schema; keep this container out of raw mirroring"
        );
        Ok(true)
    })
}

/// Check a database or `SQLite` sidecar before raw mirroring under any provider.
/// Native `Maka/workspaces/<workspace>/runtime.sqlite` paths remain protected
/// across schema changes. Renamed copies are identified by their session tables.
///
/// Errors indicate that the file could not be classified safely. Callers must
/// withhold that candidate and retry, including incomplete or changing WAL bundles.
pub fn is_maka_container(path: &Path) -> Result<bool> {
    let owner = owning_database(path)?;
    if native_location(&owner) {
        return Ok(true);
    }
    // Resolve the selected leaf first: an alias may point directly at a WAL.
    let resolved = match fs::canonicalize(path) {
        Ok(resolved) => owning_database(&resolved)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A deleted sidecar still belongs to its existing database. A
            // direct dangling alias can retain the sidecar's original name.
            match fs::read_link(path) {
                Ok(target) => {
                    let target = if target.is_absolute() {
                        target
                    } else {
                        path.parent().unwrap_or_else(|| Path::new(".")).join(target)
                    };
                    owning_database(&target)?
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                    ) =>
                {
                    owner
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    if native_location(&resolved) {
        return Ok(true);
    }
    let canonical = fs::canonicalize(resolved)?;
    if native_location(&canonical) {
        return Ok(true);
    }
    container_schema(&canonical)
}

pub(crate) fn detect_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let roots: Vec<_> = roots.iter().cloned().map(ScanRoot::local).collect();
    sources(&roots, None)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|source| {
            let path = source.database.source_path;
            open(&path)
                .and_then(|db| store::schema(&db))
                .ok()
                .flatten()
                .map(|_| path)
        })
        .collect()
}

fn scan_sources(ctx: &ScanContext) -> Result<Vec<SqliteSource>> {
    if !ctx.use_default_detection() {
        return sources(&ctx.scan_roots, Some(ctx));
    }
    let path = &ctx.data_dir;
    let roots = if database_event(path)
        || workspace_list(path)
        || path.parent().is_some_and(workspace_list)
        || path.ends_with("Maka")
        || path.ends_with("maka")
        || path.join(DATABASE).is_file()
    {
        vec![path.clone()]
    } else {
        crate::default_probe_roots(SLUG)
    };
    let roots: Vec<_> = roots.into_iter().map(ScanRoot::local).collect();
    sources(&roots, Some(ctx))
}

impl Connector for MakaConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(SLUG).unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut sessions = Vec::new();
        self.scan_with_callback(ctx, &mut |session| {
            sessions.push(session);
            Ok(())
        })?;
        Ok(sessions)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = SourceFailures::default();
        for source in scan_sources(ctx)? {
            ctx.tick();
            let mut callback_failed = false;
            let result = open(&source.database.source_path).and_then(|db| {
                db.read_transaction(|db| {
                    store::read(db, &source, ctx, &mut |conversation| {
                        let result = emit(conversation);
                        callback_failed = result.is_err();
                        result
                    })
                })
            });
            if let Err(error) = result {
                if callback_failed {
                    return Err(error);
                }
                failures.record(&source.database.source_path, error);
            }
        }
        failures.finish(SLUG)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut files = Vec::new();
        for source in scan_sources(ctx)? {
            if store::schema(&open(&source.database.source_path)?)?.is_some() {
                files.extend(source.files().cloned());
            }
        }
        Ok(files)
    }
}
