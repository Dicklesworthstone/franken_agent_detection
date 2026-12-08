//! Raw-mirror admission for mixed SQLite stores. Classify only stable source
//! bundles, inspecting table names without reading operational rows.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::{OpenFlags, RowExt};

use super::{ScanRoot, SqliteSource, sidecar_path};
use crate::connectors::source_read::SourceSnapshot;
use crate::connectors::sqlite_sync::{Connection, ConnectionExt, open_with_flags};

fn owning_database(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("SQLite container candidate needs a UTF-8 filename")?;
    Ok(["-wal", "-shm", "-journal"]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|name| !name.is_empty())
        .map_or_else(|| path.to_owned(), |name| path.with_file_name(name)))
}

fn guard_quiescent(path: &Path) -> Result<bool> {
    let length = |suffix| -> Result<Option<u64>> {
        let sidecar = sidecar_path(path, suffix);
        match fs::symlink_metadata(&sidecar) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_file(),
                    "unexpected SQLite sidecar {}",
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
        "SQLite rollback journal needs retry"
    );
    let wal = length("-wal")?.unwrap_or(0);
    let shm = length("-shm")?;
    ensure!(
        wal == 0 || shm.is_some(),
        "SQLite WAL is missing its SHM; retry after the writer settles"
    );
    Ok(wal == 0 && shm.is_none())
}

fn container_schema(
    path: &Path,
    slug: &str,
    marker_query: &str,
    marker_count: usize,
) -> Result<bool> {
    let source = SqliteSource::new(slug, ScanRoot::local(path.to_owned()), path.to_owned(), &[])
        .context("expected a readable regular database file")?;
    let snapshots = source
        .files()
        .map(SourceSnapshot::capture)
        .collect::<Result<Vec<_>>>()?;
    let verify = || -> Result<()> {
        let current =
            SqliteSource::new(slug, ScanRoot::local(path.to_owned()), path.to_owned(), &[])
                .context("SQLite database disappeared during classification; retry required")?;
        ensure!(
            current
                .files()
                .map(|file| &file.source_path)
                .eq(source.files().map(|file| &file.source_path)),
            "SQLite sidecar bundle changed during classification; retry required"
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
    let db = open_bundle(path)?;
    db.read_transaction(|db| {
        let kinds = db.query_map_collect(marker_query, &[], |row| row.get_typed::<String>(0))?;
        verify()?;
        ensure!(
            guard_quiescent(path)? == quiet,
            "SQLite database activity changed during classification; retry required"
        );
        if kinds.is_empty() {
            return Ok(false);
        }
        ensure!(
            kinds.len() == marker_count && kinds.iter().all(|kind| kind == "table"),
            "ambiguous {slug} schema; keep this container out of raw mirroring"
        );
        Ok(true)
    })
}

/// Open a local mixed store without creating, checkpointing, or repairing
/// its database, rollback journal, or shared WAL index.
#[cfg(feature = "mcode")]
pub(in crate::connectors) fn open_read_only(path: &Path) -> Result<Connection> {
    let path = fs::canonicalize(path)?;
    guard_quiescent(&path)?;
    open_bundle(&path)
}

fn open_bundle(path: &Path) -> Result<Connection> {
    // This 0.3.10 backport runs on FrankenSQLite 0.4.x, where READ_ONLY
    // already forbids WAL-index recovery and read-mark publication. It
    // reuses an existing safe reader mark or refuses the open; it never
    // repairs or writes SHM. The newer immutable/readonly_shm URI options
    // are unsupported on this line and must not be silently substituted.
    let encoded = urlencoding::encode(path.to_str().context("SQLite database path is not UTF-8")?);
    let db = open_with_flags(
        &format!("file:{encoded}?mode=ro"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.execute("PRAGMA query_only=ON")?;
    Ok(db)
}

pub(in crate::connectors) fn classify(
    path: &Path,
    slug: &str,
    native_location: fn(&Path) -> bool,
    marker_query: &str,
    marker_count: usize,
) -> Result<bool> {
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
    container_schema(&canonical, slug, marker_query, marker_count)
}
