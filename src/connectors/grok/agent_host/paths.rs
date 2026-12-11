//! Local selection and discovery for Grok's native agent-host databases.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::super::GrokConnector;
use crate::connectors::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use crate::connectors::sqlite_source::{SqliteSource, sidecar_path};
use crate::connectors::utils::{
    excluded_scan_paths_from_env, path_is_excluded, source_file_modified_since,
};

const DATABASE: &str = "session.sqlite";
const METADATA: &str = "meta.json";

pub(super) struct Session {
    pub(super) root: ScanRoot,
    pub(super) dir: PathBuf,
    pub(super) metadata: DiscoveredSourceFile,
    database: SqliteSource,
    journal: Option<DiscoveredSourceFile>,
}

/// Selection is incomplete when an individual root or session cannot be read.
/// Keep its diagnostic separate so healthy sources can still stream; invalid
/// global policy remains a fatal error before any source is inspected.
pub(super) struct Selection {
    pub(super) sessions: Vec<Session>,
    pub(super) failures: Vec<(PathBuf, anyhow::Error)>,
}

impl Session {
    pub(super) fn discovered(&self) -> Vec<DiscoveredSourceFile> {
        self.database
            .files()
            .cloned()
            .chain(self.journal.iter().cloned())
            .chain(std::iter::once(self.metadata.clone()))
            .collect()
    }

    fn modified_since(&self, ctx: &ScanContext) -> bool {
        // Exact events are handled after admitted-root deduplication below.
        // A skipped remote/excluded event elsewhere in ctx must not refresh a
        // broad local selection. SHM changes do not commit transcript data.
        self.database
            .files()
            .chain(self.journal.iter())
            .filter(|source| source.required_for_reconstruction)
            .any(|source| {
                source_file_modified_since(&source.source_path, ctx.since_ts, &self.root.origin)
            })
            || source_file_modified_since(
                &self.metadata.source_path,
                ctx.since_ts,
                &self.root.origin,
            )
    }
}

fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn uuid_directory(path: &Path) -> bool {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(uuid)
}

fn owned_session_directory(path: &Path) -> bool {
    uuid_directory(path)
        && (path
            .parent()
            .is_some_and(|parent| parent.ends_with("agent-host/sessions"))
            || path.join(METADATA).is_file())
}

fn source_event(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(std::ffi::OsStr::to_str),
        Some(
            DATABASE
                | METADATA
                | "session.sqlite-wal"
                | "session.sqlite-shm"
                | "session.sqlite-journal"
        )
    )
}

fn native_store(path: &Path) -> bool {
    path.ends_with("agent-host") || path.ends_with("agent-host/sessions")
}

/// A selected native directory may disappear, but a failed observation or a
/// different filesystem type must not become a successful empty scan.
fn directory_exists(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Grok source directory {} is not a directory",
                path.display()
            ),
        )
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("inspect Grok source directory {}", path.display()))
        }
    }
}

fn parent_directory(path: &Path) -> Option<&Path> {
    path.parent().map(|parent| {
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        }
    })
}

fn source_event_parent<'a>(path: &'a Path, resolved: &'a Path) -> Option<&'a Path> {
    let canonical = parent_directory(resolved).filter(|_| source_event(resolved));
    let original = parent_directory(path).filter(|_| source_event(path));
    // Native-to-native aliases use the target session. An external sidecar
    // still belongs to its original session, even if its target is malformed.
    canonical
        .filter(|parent| owned_session_directory(&identity(parent)))
        .or_else(|| original.filter(|parent| owned_session_directory(&identity(parent))))
        .or(canonical)
        .or(original)
}

/// Resolve aliases even after an exact sidecar event has removed its leaf.
fn identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        parent_directory(path)
            .and_then(|parent| fs::canonicalize(parent).ok())
            .zip(path.file_name())
            .map_or_else(|| path.to_path_buf(), |(parent, name)| parent.join(name))
    })
}

/// Owned native sessions and events cannot also select legacy transcripts
/// merely because a damaged source has become a directory containing logs.
pub(super) fn is_native_selection(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    let resolved = identity(path);
    source_event_parent(path, &resolved)
        .is_some_and(|parent| owned_session_directory(&identity(parent)))
        || resolved.ancestors().any(owned_session_directory)
}

/// Recognize native contexts before a legacy/default scan can broaden them.
/// Missing owned files and directories remain scoped selections.
pub(super) fn is_scoped_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    let resolved = identity(path);
    source_event_parent(path, &resolved)
        .is_some_and(|parent| owned_session_directory(&identity(parent)))
        || owned_session_directory(&resolved)
        || path.ends_with("agent-host")
        || resolved.ends_with("agent-host")
        || path
            .ancestors()
            .chain(resolved.ancestors())
            .any(|ancestor| ancestor.ends_with("agent-host/sessions"))
        || path.join("agent-host").is_dir()
        || path.join(".grok/agent-host").is_dir()
}

fn roots(ctx: &ScanContext) -> Vec<ScanRoot> {
    if !ctx.use_default_detection() {
        return ctx.scan_roots.clone();
    }
    if is_scoped_path(&ctx.data_dir) {
        return vec![ScanRoot::local(ctx.data_dir.clone())];
    }
    // Share the legacy context/environment decision. An exact legacy source
    // must not make the native reader fall back to unrelated live histories.
    // source_roots only calls is_scoped_path; it never re-enters roots.
    GrokConnector::source_roots(ctx)
        .into_iter()
        .map(|root| root.root)
        .collect()
}

/// An exact file or UUID directory is terminal, including a missing event.
/// Only provider/home directory selections can enumerate sibling sessions.
fn directories(
    target: &Path,
    excluded: &[PathBuf],
    failures: &mut Vec<(PathBuf, anyhow::Error)>,
) -> Result<(Vec<PathBuf>, bool)> {
    let resolved = identity(target);
    let event_parent = source_event_parent(target, &resolved);
    // Watcher names remain terminal when a database or sidecar is replaced
    // by a directory. Never interpret its children as another provider home.
    if let Some(parent) = event_parent
        && owned_session_directory(&identity(parent))
    {
        return Ok((vec![parent.to_path_buf()], true));
    }
    if uuid_directory(&resolved) {
        return Ok((vec![target.to_path_buf()], false));
    }
    let is_directory = if native_store(target) || native_store(&resolved) {
        directory_exists(target)?
    } else {
        target.is_dir()
    };
    if !is_directory {
        return Ok((
            event_parent.map(Path::to_path_buf).into_iter().collect(),
            event_parent.is_some(),
        ));
    }
    let store =
        if target.ends_with("agent-host/sessions") || resolved.ends_with("agent-host/sessions") {
            target.to_path_buf()
        } else if target.ends_with("agent-host") || resolved.ends_with("agent-host") {
            target.join("sessions")
        } else if target.join("agent-host").is_dir() {
            target.join("agent-host/sessions")
        } else {
            target.join(".grok/agent-host/sessions")
        };
    if path_is_excluded(&store, excluded) {
        return Ok((Vec::new(), false));
    }
    let entries = match fs::read_dir(&store) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Vec::new(), false));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("list Grok agent-host sessions in {}", store.display()));
        }
    };
    let mut directories = Vec::new();
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(error) => {
                failures.push((
                    store.clone(),
                    anyhow::Error::new(error)
                        .context(format!("read Grok session entry in {}", store.display())),
                ));
                continue;
            }
        };
        if !path_is_excluded(&path, excluded) && path.is_dir() {
            directories.push(path);
        }
    }
    directories.sort();
    Ok((directories, false))
}

fn excluded_bundle(directory: &Path, excluded: &[PathBuf]) -> bool {
    let database = directory.join(DATABASE);
    [
        directory.to_path_buf(),
        directory.join(METADATA),
        database.clone(),
    ]
    .into_iter()
    .chain(
        ["-wal", "-shm", "-journal"]
            .into_iter()
            .map(|suffix| sidecar_path(&database, suffix)),
    )
    .any(|path| path_is_excluded(&path, excluded))
}

struct Selected {
    session: Session,
    priority: (bool, usize),
    targeted: bool,
}

fn session_from_directory(
    root: &ScanRoot,
    directory: &Path,
    excluded: &[PathBuf],
) -> Result<Option<Session>> {
    if excluded_bundle(directory, excluded) {
        return Ok(None);
    }
    let canonical = identity(directory);
    // session.sqlite is also used by other agents. Missing metadata is
    // retryable only in Grok's owned layout; standalone copies need a sidecar.
    if !owned_session_directory(&canonical) || excluded_bundle(&canonical, excluded) {
        return Ok(None);
    }
    if !directory_exists(&canonical)? {
        return Ok(None);
    }
    let candidate = canonical.join(DATABASE);
    match fs::metadata(&candidate) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Grok session database {} is not a file",
                    candidate.display()
                ),
            )
            .into());
        }
        // A completely removed session has no history left to read. Retained
        // metadata, however, selects an incomplete source that requires retry.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && !canonical.join(METADATA).exists() =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect Grok session database {}", candidate.display()));
        }
    }
    // A file alias must use the target session's metadata and UUID, never
    // combine one database with a different directory's metadata.
    let database = fs::canonicalize(canonical.join(DATABASE)).with_context(|| {
        format!(
            "resolve Grok session database {}",
            canonical.join(DATABASE).display()
        )
    })?;
    let Some(dir) = database
        .parent()
        .filter(|dir| owned_session_directory(dir))
        .filter(|_| database.file_name().is_some_and(|name| name == DATABASE))
        .map(Path::to_path_buf)
    else {
        return Ok(None);
    };
    if excluded_bundle(&dir, excluded) {
        return Ok(None);
    }
    let journal_path = sidecar_path(&database, "-journal");
    let journal = journal_path.exists().then(|| {
        DiscoveredSourceFile::new(
            "grok",
            root,
            journal_path,
            DiscoveredSourceRole::MetadataSidecar,
            true,
        )
        .with_fs_metadata()
    });
    let Some(source) = SqliteSource::new("grok", root.clone(), database, excluded) else {
        return Ok(None);
    };
    // Missing metadata is an incomplete selected session, not an absent one.
    // The reader reports its retryable source error.
    let metadata = DiscoveredSourceFile::new(
        "grok",
        root,
        dir.join(METADATA),
        DiscoveredSourceRole::MetadataSidecar,
        true,
    )
    .with_fs_metadata();
    Ok(Some(Session {
        root: root.clone(),
        dir,
        metadata,
        database: source,
        journal,
    }))
}

pub(super) fn selected(ctx: &ScanContext) -> Result<Selection> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut sessions = HashMap::<PathBuf, Selected>::new();
    let mut failures = Vec::new();
    for root in roots(ctx) {
        // A live SQLite database and its WAL cannot be copied atomically.
        // Even a direct remote root without transport metadata stays unread.
        if root.origin.is_remote()
            || root.mirrored_source_path.is_some()
            || root.path.as_os_str().is_empty()
            || path_is_excluded(&root.path, &excluded)
        {
            continue;
        }
        let resolved_root = identity(&root.path);
        let (directories, targeted) = match directories(&root.path, &excluded, &mut failures) {
            Ok(selection) => selection,
            Err(error) => {
                failures.push((root.path.clone(), error));
                continue;
            }
        };
        let priority = (targeted, resolved_root.components().count());
        // Preserve exclusions spelled beside a symlink to the database, too.
        if targeted
            && resolved_root
                .file_name()
                .is_some_and(|name| name == DATABASE)
            && ["-wal", "-shm", "-journal"]
                .into_iter()
                .any(|suffix| path_is_excluded(&sidecar_path(&root.path, suffix), &excluded))
        {
            continue;
        }
        for directory in directories {
            let session = match session_from_directory(&root, &directory, &excluded) {
                Ok(Some(session)) => session,
                Ok(None) => continue,
                Err(error) => {
                    failures.push((directory, error));
                    continue;
                }
            };
            let identity = session.dir.clone();
            let selected = Selected {
                session,
                priority,
                targeted,
            };
            match sessions.entry(identity) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(selected);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    let targeted = entry.get().targeted || selected.targeted;
                    if selected.priority > entry.get().priority {
                        entry.insert(selected);
                    }
                    entry.get_mut().targeted = targeted;
                }
            }
        }
    }
    let mut sessions: Vec<_> = sessions
        .into_values()
        .filter(|selected| selected.targeted || selected.session.modified_since(ctx))
        .map(|selected| selected.session)
        .collect();
    sessions.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(Selection { sessions, failures })
}
