//! MiniMax Code v2 discovery shared by the scanner and detection-only builds.

use std::fs;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

pub(crate) fn data_root() -> Option<PathBuf> {
    ["MINIMAX_DATA_DIR", "MAVIS_DATA_DIR"]
        .into_iter()
        .find_map(|key| {
            let raw = std::env::var(key).ok()?;
            let value = raw.trim();
            (!value.is_empty()).then(|| PathBuf::from(value))
        })
        .or_else(|| dirs::home_dir().map(|home| home.join(".minimax")))
}

#[derive(Debug)]
#[cfg_attr(not(feature = "connectors"), allow(dead_code))]
pub(crate) struct Session {
    pub(crate) manifest: PathBuf,
    pub(crate) messages: PathBuf,
    pub(crate) session_id: String,
    pub(crate) created_at_ms: Option<i64>,
    pub(crate) updated_at_ms: Option<i64>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    layout: String,
    source: String,
    session_id: String,
    schema_version: Option<u64>,
    created_at_ms: Option<i64>,
    updated_at_ms: Option<i64>,
}

fn name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn out_of_scope(path: &Path) -> bool {
    // Protect operational trees at their native location. A configured data
    // home or a standalone export may itself live anywhere (e.g. /backups).
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            return true;
        }
        prefix.push(component.as_os_str());
        if prefix.ends_with("v2/sqlite/backups")
            || prefix.ends_with("v2/observability")
            || prefix.ends_with("v2/mcode/drafts")
        {
            return true;
        }
        let Some(parent) = prefix.parent() else {
            continue;
        };
        match name(&prefix) {
            Some("auth" | "integrations") => {
                if parent.ends_with(".minimax")
                    || data_root().as_deref() == Some(parent)
                    || parent.join("v2/sessions").is_dir()
                    || parent.join("v2/sqlite").is_dir()
                {
                    return true;
                }
            }
            Some("snapshots" | "reports") => {
                // Also recognize the children of a detached session export
                // without opening its manifest or following artifact paths.
                if sessions_ancestor(parent)
                    .is_some_and(|sessions| partition_depth(parent, sessions) == Some(4))
                    || (parent.join("manifest.json").is_file()
                        && parent.join("messages.jsonl").is_file())
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

// Inspect symlinks inside the store, allowing ordinary platform prefixes such
// as macOS /var. Missing components are handled as absent by the caller.
fn plain_path(path: &Path, base: &Path) -> io::Result<bool> {
    for dir in path.ancestors().take_while(|p| p.starts_with(base)) {
        if metadata(dir)?.is_some_and(|m| m.is_symlink()) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_partition(depth: usize, s: &str) -> bool {
    match depth {
        0 => digits(s, 4),
        1 => digits(s, 2) && ("01"..="12").contains(&s),
        2 => digits(s, 2) && ("01"..="31").contains(&s),
        3 => {
            let Some((clock, id)) = s.split_once("-session_") else {
                return false;
            };
            let mut parts = clock.split('-');
            [2, 2, 2, 3]
                .iter()
                .all(|len| parts.next().is_some_and(|v| digits(v, *len)))
                && parts.next().is_none()
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_+=".contains(&b))
        }
        _ => false,
    }
}

fn sessions_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors()
        .take_while(|p| !matches!(name(p), Some(".minimax" | "v2")))
        .find(|p| name(p) == Some("sessions"))
}

fn partition_depth(dir: &Path, sessions: &Path) -> Option<usize> {
    let mut depth = 0;
    for component in dir.strip_prefix(sessions).ok()?.components() {
        if !is_partition(depth, component.as_os_str().to_str()?) {
            return None;
        }
        depth += 1;
    }
    Some(depth)
}

fn store_base(sessions: &Path) -> &Path {
    if sessions.ends_with("v2/sessions") {
        sessions.parent().and_then(Path::parent).unwrap_or(sessions)
    } else {
        sessions
    }
}

fn selected_dir(path: &Path) -> &Path {
    if matches!(name(path), Some("messages.jsonl" | "manifest.json")) {
        path.parent().unwrap_or(path)
    } else {
        path
    }
}

fn selected_db_v2(path: &Path) -> Option<&Path> {
    let sqlite = if path.ends_with("v2/sqlite") {
        path
    } else if matches!(
        name(path),
        Some(
            "runtime-state.sqlite"
                | "runtime-state.sqlite-wal"
                | "runtime-state.sqlite-shm"
                | "runtime-state.sqlite-journal"
        )
    ) {
        path.parent()?
    } else {
        return None;
    };
    sqlite
        .ends_with("v2/sqlite")
        .then(|| sqlite.parent())
        .flatten()
}

fn data_v2(path: &Path) -> PathBuf {
    if name(path) == Some("v2") {
        path.to_owned()
    } else if !path.ends_with(".minimax")
        && !path.join("v2").exists()
        && path.join(".minimax").is_dir()
    {
        path.join(".minimax/v2")
    } else {
        path.join("v2")
    }
}

/// Lexical association only. The scanner must verify DB ownership, exclusions,
/// and schema before opening a live database or any of its sidecars.
pub(crate) fn database_for(selected: &Path) -> Option<PathBuf> {
    if out_of_scope(selected) {
        return None;
    }
    let dir = selected_dir(selected);
    let v2 = if let Some(v2) = selected_db_v2(selected) {
        v2.to_owned()
    } else if let Some(sessions) = sessions_ancestor(dir) {
        let depth = partition_depth(dir, sessions)?;
        if !sessions.ends_with("v2/sessions") || (dir != selected && depth != 4) {
            return None;
        }
        sessions.parent()?.to_owned()
    } else if dir == selected && (selected.is_dir() || selected.ends_with(".minimax")) {
        data_v2(dir)
    } else {
        return None;
    };
    Some(v2.join("sqlite/runtime-state.sqlite"))
}

pub(crate) fn read_session(directory: &Path) -> io::Result<Option<Session>> {
    const MAX_MANIFEST: u64 = 1024 * 1024;
    let base = sessions_ancestor(directory).map_or(directory, store_base);
    if out_of_scope(directory) || !plain_path(directory, base)? {
        return Ok(None);
    }
    let manifest = directory.join("manifest.json");
    let messages = directory.join("messages.jsonl");
    if !metadata(&manifest)?.is_some_and(|m| m.is_file() && m.len() <= MAX_MANIFEST)
        || !metadata(&messages)?.is_some_and(|m| m.is_file())
    {
        return Ok(None);
    }
    let resolved = fs::canonicalize(directory)?;
    let native = |p: &Path| sessions_ancestor(p).is_some_and(|s| s.ends_with("v2/sessions"));
    if out_of_scope(&resolved) || (native(&resolved) && !native(directory)) {
        // A directory alias into a live session must not detach its DB policy.
        return Ok(None);
    }
    let mut bytes = Vec::new();
    fs::File::open(&manifest)?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_MANIFEST {
        return Ok(None);
    }
    let Ok(details) = serde_json::from_slice::<Manifest>(&bytes) else {
        return Ok(None);
    };
    if details.source != "local-runtime"
        || details.layout != "v2-final-dated-session"
        || details.schema_version.is_some_and(|v| v != 1)
        || !details
            .session_id
            .strip_prefix("mvs_")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(None);
    }
    // Only the local sibling is authoritative. Manifest paths may belong to
    // another machine, or refer to unrelated data.
    Ok(Some(Session {
        manifest,
        messages,
        session_id: details.session_id,
        created_at_ms: details.created_at_ms,
        updated_at_ms: details.updated_at_ms,
    }))
}

struct Discovery<'a> {
    excluded: &'a dyn Fn(&Path) -> bool,
    visit: &'a mut dyn FnMut(Session) -> ControlFlow<()>,
    error: &'a mut dyn FnMut(&Path, io::Error),
}

impl Discovery<'_> {
    fn walk(&mut self, path: &Path, depth: usize) -> ControlFlow<()> {
        if (self.excluded)(path) {
            return ControlFlow::Continue(());
        }
        if depth == 4 {
            if !(self.excluded)(&path.join("manifest.json"))
                && !(self.excluded)(&path.join("messages.jsonl"))
            {
                match read_session(path) {
                    Ok(Some(session)) => return (self.visit)(session),
                    Err(err) => (self.error)(path, err),
                    Ok(None) => {}
                }
            }
            return ControlFlow::Continue(());
        }
        let listing = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    (self.error)(path, err);
                }
                return ControlFlow::Continue(());
            }
        };
        let mut dirs = Vec::new();
        for entry in listing {
            match entry {
                Ok(entry)
                    if entry
                        .file_name()
                        .to_str()
                        .is_some_and(|n| is_partition(depth, n)) =>
                {
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
                        Err(err) => (self.error)(&entry.path(), err),
                        _ => {}
                    }
                }
                Ok(_) => {}
                Err(err) => (self.error)(path, err),
            }
        }
        dirs.sort();
        for dir in dirs {
            self.walk(&dir, depth + 1)?;
        }
        ControlFlow::Continue(())
    }

    fn run(&mut self, selected: &Path) {
        if out_of_scope(selected) || (self.excluded)(selected) {
            return;
        }
        let dir = selected_dir(selected);
        let (root, base, depth) = if let Some(v2) = selected_db_v2(selected) {
            (v2.join("sessions"), v2.parent().unwrap_or(v2).to_owned(), 0)
        } else if let Some(sessions) = sessions_ancestor(dir) {
            let Some(depth) = partition_depth(dir, sessions) else {
                return;
            };
            if sessions.ends_with(".minimax/sessions") || (dir != selected && depth != 4) {
                return;
            }
            (dir.to_owned(), store_base(sessions).to_owned(), depth)
        } else if dir != selected {
            (dir.to_owned(), dir.to_owned(), 4)
        } else {
            match metadata(dir) {
                Ok(Some(meta)) if meta.is_dir() => {}
                Err(err) => {
                    (self.error)(dir, err);
                    return;
                }
                _ => return,
            }
            let v2 = data_v2(dir);
            if !v2.exists() && dir.join("messages.jsonl").is_file() {
                (dir.to_owned(), dir.to_owned(), 4)
            } else {
                (
                    v2.join("sessions"),
                    v2.parent().unwrap_or(dir).to_owned(),
                    0,
                )
            }
        };
        match plain_path(&root, &base) {
            Ok(true) => {
                let _ = self.walk(&root, depth);
            }
            Ok(false) => {}
            Err(err) => (self.error)(&root, err),
        }
    }
}

pub(crate) fn has_session(selected: &Path) -> bool {
    let mut found = false;
    Discovery {
        excluded: &|_| false,
        visit: &mut |_| {
            found = true;
            ControlFlow::Break(())
        },
        error: &mut |_, _| {},
    }
    .run(selected);
    found
}

#[cfg(feature = "connectors")]
pub(crate) fn visit_sessions(
    selected: &Path,
    excluded: &dyn Fn(&Path) -> bool,
    visit: &mut dyn FnMut(Session),
    on_error: &mut dyn FnMut(&Path, io::Error),
) {
    Discovery {
        excluded,
        visit: &mut |s| {
            visit(s);
            ControlFlow::Continue(())
        },
        error: on_error,
    }
    .run(selected);
}
