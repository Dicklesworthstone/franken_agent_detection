//! Native V3 scopes and copied stores. Remote names describe identity only.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use walkdir::WalkDir;

use super::super::{KiroConnector, ScanContext, ScanRoot, file_modified_since, path_is_excluded};

const STORE: &[&str] = &[".kiro", "sessions"];
const TRANSCRIPT: &str = "messages.jsonl";
const METADATA: &str = "session.json";

pub(in super::super) struct Source {
    pub root: ScanRoot,
    pub path: PathBuf,
    pub session_id: String,
    pub metadata: Option<PathBuf>,
}

struct Scope {
    root: ScanRoot,
    base: PathBuf,
    prefix: Option<PathBuf>,
    boundary: Option<PathBuf>,
    metadata_event: bool,
}

fn is_session(name: &str) -> bool {
    name.strip_prefix("sess_").is_some_and(|id| !id.is_empty())
}

fn relative_identity(path: &Path) -> Option<String> {
    let parts: Vec<_> = path.components().collect();
    match parts.as_slice() {
        [
            Component::Normal(bucket),
            Component::Normal(session),
            Component::Normal(file),
        ] if *bucket != "cli" && *file == TRANSCRIPT => {
            let session = session.to_str()?;
            is_session(session).then(|| session.to_owned())
        }
        _ => None,
    }
}

fn native_identity(path: &Path) -> Option<String> {
    let session = path.parent()?;
    let bucket = session.parent()?;
    let sessions = bucket.parent()?;
    if sessions.file_name()? != "sessions" {
        return None;
    }
    relative_identity(path.strip_prefix(sessions).ok()?)
}

/// The V2 recursive walker must not claim V3 transcripts or their subexecutions.
pub(in super::super) fn belongs_to_v3(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_session)
            && ancestor
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .is_some_and(|name| name == "sessions")
    })
}

pub(in super::super) fn scoped_root(path: &Path) -> Option<PathBuf> {
    if KiroConnector::looks_like_kiro_storage(path)
        || path
            .ancestors()
            .any(|ancestor| ancestor.file_name().is_some_and(|name| name == "sessions"))
    {
        return Some(path.to_owned());
    }
    [path.join(".kiro/sessions"), path.join("sessions")]
        .into_iter()
        .find(|candidate| candidate.is_dir())
}

fn native_scope(root: ScanRoot) -> Option<Scope> {
    let selected = scoped_root(&root.path)?;
    let metadata_event =
        selected.file_name().is_some_and(|name| name == METADATA) && !selected.is_dir();
    let path = if metadata_event {
        selected.with_file_name(TRANSCRIPT)
    } else {
        selected
    };
    Some(Scope {
        base: path.clone(),
        root: root.with_path(path),
        prefix: None,
        boundary: None,
        metadata_event,
    })
}

fn source_parts(source: &str) -> Option<Vec<&str>> {
    if source.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty() && !parts.iter().any(|part| matches!(*part, "." | ".."))).then_some(parts)
}

fn mirror_scope(root: &ScanRoot) -> Option<Scope> {
    let source = root.mirrored_source_path.as_deref()?;
    let parts = source_parts(source)?;
    let normalized = root
        .clone()
        .with_mirrored_source_path(source.replace('\\', "/"));
    if let Some(position) = parts.windows(STORE.len()).position(|parts| parts == STORE) {
        let suffix = &parts[position + STORE.len()..];
        if suffix
            .last()
            .is_some_and(|name| matches!(*name, TRANSCRIPT | METADATA))
        {
            let logical: PathBuf = suffix.iter().collect();
            let logical_transcript = logical.with_file_name(TRANSCRIPT);
            relative_identity(&logical_transcript)?;
            let filename = *suffix.last()?;
            let direct =
                root.path.file_name().is_some_and(|name| name == filename) && !root.path.is_dir();
            let selected = if direct {
                root.path.clone()
            } else {
                root.path.join(filename)
            };
            let boundary = if direct {
                selected.parent()?.to_owned()
            } else {
                root.path.clone()
            };
            let transcript = selected.with_file_name(TRANSCRIPT);
            if !regular_file(&boundary, &transcript) {
                return None;
            }
            return Some(Scope {
                base: transcript.parent()?.to_owned(),
                root: root.with_path(transcript),
                prefix: logical_transcript.parent().map(Path::to_owned),
                boundary: Some(boundary),
                metadata_event: filename == METADATA,
            });
        }
        // A declared V2 subtree remains owned by V2, and arbitrary descendants
        // cannot turn into another session store through a recursive fallback.
        if suffix.first() == Some(&"cli")
            || suffix.len() > 2
            || (suffix.len() == 2 && !is_session(suffix[1]))
        {
            return None;
        }
        let path = normalized.mirrored_store(&parts[position..])?;
        return Some(Scope {
            root: root.with_path(path.clone()),
            base: path,
            prefix: Some(suffix.iter().collect()),
            boundary: Some(root.path.clone()),
            metadata_event: false,
        });
    }
    let path = normalized.mirrored_store(STORE)?;
    Some(Scope {
        root: root.with_path(path.clone()),
        base: path,
        prefix: Some(PathBuf::new()),
        boundary: Some(root.path.clone()),
        metadata_event: false,
    })
}

fn scopes(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<Scope> {
    let roots = if ctx.use_default_detection() {
        if super::super::exports::loose_path(&ctx.data_dir)
            || (KiroConnector::selected_database_scope(&ctx.data_dir)
                && scoped_root(&ctx.data_dir).is_none())
        {
            return Vec::new();
        }
        if scoped_root(&ctx.data_dir).is_some()
            || KiroConnector::scoped_root(&ctx.data_dir).is_some()
        {
            vec![ScanRoot::local(ctx.data_dir.clone())]
        } else {
            crate::kiro_home()
                .map(|home| ScanRoot::local(home.join("sessions")))
                .into_iter()
                .collect()
        }
    } else {
        ctx.scan_roots.clone()
    };
    let mut scopes: Vec<_> = roots
        .into_iter()
        .filter(|root| !path_is_excluded(&root.path, excluded))
        .filter_map(|root| {
            if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                mirror_scope(&root)
            } else {
                native_scope(root)
            }
        })
        .collect();
    scopes.sort_by_cached_key(|scope| {
        let exact = scope
            .root
            .path
            .file_name()
            .is_some_and(|name| name == TRANSCRIPT);
        (
            std::cmp::Reverse(exact),
            std::cmp::Reverse(
                KiroConnector::source_identity(&scope.root.path)
                    .components()
                    .count(),
            ),
            scope.root.path.clone(),
        )
    });
    scopes
}

fn regular_file(boundary: &Path, path: &Path) -> bool {
    if boundary
        .components()
        .any(|part| matches!(part, Component::ParentDir))
        || !fs::symlink_metadata(boundary).is_ok_and(|metadata| metadata.is_dir())
    {
        return false;
    }
    let Ok(relative) = path.strip_prefix(boundary) else {
        return false;
    };
    let mut current = boundary.to_owned();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return false;
        };
        current.push(name);
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            return false;
        };
        if parts.peek().is_none() {
            return metadata.is_file();
        }
        if !metadata.is_dir() {
            return false;
        }
    }
    false
}

pub(in super::super) fn collect(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<Source> {
    let scopes: Vec<_> = scopes(ctx, excluded)
        .into_iter()
        .filter(|scope| {
            !path_is_excluded(&scope.root.path, excluded)
                && (!scope.metadata_event
                    || !path_is_excluded(&scope.root.path.with_file_name(METADATA), excluded))
        })
        .collect();
    let events: HashSet<_> = scopes
        .iter()
        .filter(|scope| scope.metadata_event)
        .filter(|scope| !path_is_excluded(&scope.root.path.with_file_name(METADATA), excluded))
        .map(|scope| KiroConnector::source_identity(&scope.root.path))
        .collect();
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for scope in scopes {
        let mut files = if scope.root.path.is_file() {
            vec![scope.root.path.clone()]
        } else {
            WalkDir::new(&scope.root.path)
                .min_depth(1)
                .max_depth(5)
                .into_iter()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_type().is_file() && entry.file_name() == TRANSCRIPT)
                .map(|entry| entry.into_path())
                .collect()
        };
        files.sort();
        for path in files {
            if path_is_excluded(&path, excluded) {
                continue;
            }
            let identity = if let Some(prefix) = &scope.prefix {
                path.strip_prefix(&scope.base)
                    .ok()
                    .and_then(|relative| relative_identity(&prefix.join(relative)))
            } else {
                native_identity(&path)
            };
            let Some(session_id) = identity else {
                continue;
            };
            if scope
                .boundary
                .as_ref()
                .is_some_and(|boundary| !regular_file(boundary, &path))
            {
                continue;
            }
            let key = KiroConnector::source_identity(&path);
            if !seen.insert(key.clone()) {
                continue;
            }
            let metadata = path.with_file_name(METADATA);
            let metadata = (!path_is_excluded(&metadata, excluded)
                && !scope.boundary.as_ref().is_some_and(|_| {
                    fs::symlink_metadata(&metadata).is_ok_and(|info| info.file_type().is_symlink())
                }))
            .then_some(metadata);
            if !events.contains(&key)
                && !file_modified_since(&path, ctx.since_ts)
                && !metadata
                    .as_ref()
                    .is_some_and(|path| path.is_file() && file_modified_since(path, ctx.since_ts))
            {
                continue;
            }
            sources.push(Source {
                root: scope.root.clone(),
                path,
                session_id,
                metadata,
            });
        }
    }
    sources.sort_by(|a, b| a.path.cmp(&b.path));
    sources
}
