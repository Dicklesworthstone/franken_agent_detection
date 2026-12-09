//! Only the native chats/<workspace hash>/<session UUID>/store.db depth.

use super::super::ScanRoot;
use std::path::{Path, PathBuf};

fn name(path: &Path) -> &str {
    path.file_name().and_then(|v| v.to_str()).unwrap_or("")
}
fn hash(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(super) fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub(crate) fn selected(path: &Path) -> bool {
    matches!(name(path), "store.db" | "store.db-wal" | "chats")
        || path
            .ancestors()
            .any(|p| hash(name(p)) && p.parent().is_some_and(|d| name(d) == "chats"))
        || path.ancestors().any(|p| {
            name(p) == "chats"
                && p.parent()
                    .is_some_and(|d| matches!(name(d), ".cursor" | "cursor"))
        })
        || path.join("chats").is_dir()
        || path.join(".cursor/chats").is_dir()
}

fn children(path: &Path, accept: fn(&str) -> bool) -> Vec<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry.file_name().to_str().is_some_and(accept)
        })
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    entries
}

fn from_level(path: &Path, level: usize) -> Vec<PathBuf> {
    match level {
        0 => children(path, hash)
            .into_iter()
            .flat_map(|bucket| from_level(&bucket, 1))
            .collect(),
        1 => children(path, uuid)
            .into_iter()
            .map(|session| session.join("store.db"))
            .collect(),
        2 => vec![path.join("store.db")],
        _ => Vec::new(),
    }
}

pub(crate) fn remote_id(root: &ScanRoot) -> Option<&str> {
    [&[".cursor", "chats"][..], &["cursor", "chats"][..]]
        .into_iter()
        .find_map(|store| {
            let suffix = root.mirrored_source_suffix(store)?;
            let (&bucket, rest) = suffix.split_first()?;
            let &id = rest.first()?;
            (hash(bucket) && uuid(id)).then_some(id)
        })
}

pub(crate) fn candidates(root: &ScanRoot) -> Vec<(PathBuf, bool)> {
    let path = &root.path;
    let marked = root.origin.is_remote() && root.mirrored_source_path.is_some();
    let convert = |path: PathBuf| {
        let wal = name(&path) == "store.db-wal";
        let db = path.with_file_name("store.db");
        (db, wal && !path.is_file())
    };
    if marked {
        let identity = root
            .mirrored_source_path
            .as_deref()
            .unwrap_or("")
            .replace('\\', "/");
        let resolver = root.clone().with_mirrored_source_path(identity.clone());
        for store in [&[".cursor", "chats"][..], &["cursor", "chats"][..]] {
            let suffix = resolver.mirrored_source_suffix(store).unwrap_or_default();
            match suffix.as_slice() {
                [workspace, id, file]
                    if hash(workspace)
                        && uuid(id)
                        && matches!(*file, "store.db" | "store.db-wal") =>
                {
                    if matches!(name(path), "store.db" | "store.db-wal") && name(path) == *file {
                        return vec![convert(path.clone())];
                    }
                    if let Some(found) = resolver.mirrored_file_in_store(store) {
                        return vec![convert(found.path)];
                    }
                    if *file == "store.db-wal" {
                        let db_only = root
                            .clone()
                            .with_mirrored_source_path(identity.trim_end_matches("-wal"));
                        if let Some(found) = db_only.mirrored_file_in_store(store) {
                            return vec![(found.path, true)];
                        }
                    }
                }
                [] | [_] | [_, _] => {
                    if suffix.first().is_some_and(|s| !hash(s))
                        || suffix.get(1).is_some_and(|s| !uuid(s))
                    {
                        continue;
                    }
                    if let Some(copied) = resolver.mirrored_store(store) {
                        return from_level(&copied, suffix.len())
                            .into_iter()
                            .map(|db| (db, false))
                            .collect();
                    }
                }
                _ => {}
            }
        }
        return Vec::new();
    }
    if matches!(name(path), "store.db" | "store.db-wal") {
        return vec![convert(path.clone())];
    }
    let files = if name(path) == "chats" {
        from_level(path, 0)
    } else if hash(name(path)) && path.parent().is_some_and(|p| name(p) == "chats") {
        from_level(path, 1)
    } else if uuid(name(path))
        && path
            .parent()
            .is_some_and(|p| hash(name(p)) && p.parent().is_some_and(|d| name(d) == "chats"))
    {
        from_level(path, 2)
    } else {
        ["chats", ".cursor/chats", ".config/cursor/chats"]
            .iter()
            .flat_map(|segment| from_level(&path.join(segment), 0))
            .collect()
    };
    files.into_iter().map(|db| (db, false)).collect()
}
