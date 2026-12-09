//! Classic CLI store observed in kirodotdev/Kiro#6440 and
//! BlakeASmith/kiro-sessionizer/docs/kiro-cli-session-storage.md.
//! auth_kv, state and shell history share the database. Never offer its raw
//! bytes for collection or issue a query against those tables.

mod files;
pub(super) use files::FileSessions;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;
use serde_json::{Value, json};

use super::{KiroConnector, NormalizedConversation, ScanContext, ScanRoot, SourceFailures};
use crate::connectors::sqlite_source::SqliteSource;
use crate::connectors::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use crate::connectors::utils::{MAX_SCAN_FILE_BYTES, parse_timestamp};

const DB: &str = "data.sqlite3";
const LOCATIONS: &[&str] = &[
    ".local/share/kiro-cli",
    "Library/Application Support/kiro-cli",
    "AppData/Local/Kiro-Cli",
];

fn native_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("kiro-cli"))
}

fn db_name(s: &str) -> bool {
    matches!(s, "data.sqlite3" | "data.sqlite3-wal" | "data.sqlite3-shm")
}

fn native(path: &Path) -> Vec<PathBuf> {
    if native_dir(path) {
        return vec![path.join(DB)];
    }
    if path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(db_name)
    {
        return path
            .parent()
            .filter(|p| native_dir(p))
            .map(|p| p.join(DB))
            .into_iter()
            .collect();
    }
    LOCATIONS
        .iter()
        .map(|dir| path.join(dir).join(DB))
        .filter(|db| db.is_file())
        .collect()
}

pub(super) fn selected(path: &Path) -> bool {
    !native(path).is_empty()
}

fn sources(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<SqliteSource> {
    let roots = if !ctx.use_default_detection() {
        ctx.scan_roots.clone()
    } else if selected(&ctx.data_dir) {
        vec![ScanRoot::local(ctx.data_dir.clone())]
    } else if crate::kiro_env_home().is_some()
        || ctx.data_dir.is_file()
        || ctx
            .data_dir
            .extension()
            .is_some_and(|ext| ext == "json" || ext == "jsonl")
        || KiroConnector::scoped_root(&ctx.data_dir).is_some()
        || super::v3::selected_scope(&ctx.data_dir)
    {
        Vec::new()
    } else {
        dirs::data_local_dir()
            .map(|root| {
                ScanRoot::local(root.join(if cfg!(windows) {
                    "Kiro-Cli"
                } else {
                    "kiro-cli"
                }))
            })
            .into_iter()
            .collect()
    };
    let mut candidates = Vec::new();
    for root in roots {
        if root.origin.is_remote() && root.mirrored_source_path.is_some() {
            // Accept only an explicitly transported file with an exact native
            // parent and basename. A remote home/store is not a raw sync target.
            let source = root
                .mirrored_source_path
                .as_deref()
                .unwrap()
                .replace('\\', "/");
            let logical = Path::new(&source);
            if !logical
                .components()
                .any(|p| matches!(p, std::path::Component::ParentDir))
                && logical
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(db_name)
                && logical.parent().is_some_and(native_dir)
            {
                if root.path.is_symlink() {
                    continue;
                }
                let path = if root.path.is_dir() {
                    root.path.join(DB)
                } else if logical.file_name().is_some_and(|s| s == DB) && root.path.is_file() {
                    root.path.clone()
                } else if root.path.file_name() == logical.file_name() {
                    root.path.with_file_name(DB)
                } else {
                    continue;
                };
                let parent = path.parent();
                if parent.is_some_and(|dir| {
                    !dir.is_symlink()
                        && [
                            path.clone(),
                            crate::connectors::sqlite_source::sidecar_path(&path, "-wal"),
                            crate::connectors::sqlite_source::sidecar_path(&path, "-shm"),
                        ]
                        .iter()
                        .all(|p| !p.is_symlink())
                }) {
                    candidates.push((root, path));
                }
            }
        } else {
            for path in native(&root.path) {
                candidates.push((root.clone(), path));
            }
        }
    }
    candidates.sort_by_cached_key(|(root, _)| {
        std::cmp::Reverse(
            KiroConnector::source_identity(&root.path)
                .components()
                .count(),
        )
    });
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter_map(|(root, path)| SqliteSource::new("kiro", root, path, excluded))
        .filter(|source| {
            seen.insert((
                source.root.origin.source_id.clone(),
                KiroConnector::source_identity(&source.database.source_path),
            )) && source.modified_since(ctx)
        })
        .collect()
}

fn schema(db: &Connection, table: &str, required: &[&str]) -> Result<bool> {
    let tables: Vec<String> = db.query_map_collect(
        "SELECT name FROM sqlite_master WHERE name=?1 AND type='table'",
        params![table],
        |row| row.get_typed(0),
    )?;
    if tables.is_empty() {
        return Ok(false);
    }
    let cols: Vec<String> =
        db.query_map_collect(&format!("PRAGMA table_info({table})"), &[], |row| {
            row.get_typed(1)
        })?;
    Ok(required.iter().all(|c| cols.iter().any(|s| s == c)))
}

fn time(text: Option<String>) -> Option<i64> {
    let s = text?;
    s.parse::<i64>()
        .ok()
        .and_then(|n| parse_timestamp(&json!(n)))
        .or_else(|| parse_timestamp(&Value::String(s)))
}

type Key = (String, Option<String>, Option<String>, Option<String>);

fn read_row(
    db: &Connection,
    modern: bool,
    path: &Path,
    key: &Key,
) -> Result<Option<NormalizedConversation>> {
    let limit = i64::try_from(MAX_SCAN_FILE_BYTES)?;
    let (workspace, column_id, created, updated) = key;
    let row: Option<String> = if modern {
        let id = column_id
            .as_deref()
            .context("missing Kiro conversation ID")?;
        db.query_row_map(
            "SELECT CASE WHEN length(CAST(value AS BLOB)) <= ?3 THEN value END
             FROM conversations_v2 WHERE key=?1 AND conversation_id=?2",
            params![workspace.as_str(), id, limit],
            |row| row.get_typed(0),
        )?
    } else {
        db.query_row_map(
            "SELECT CASE WHEN length(CAST(value AS BLOB)) <= ?2 THEN value END
             FROM conversations WHERE key=?1",
            params![workspace.as_str(), limit],
            |row| row.get_typed(0),
        )?
    };
    let raw = row.context("missing or oversized Kiro session value")?;
    let session: super::legacy::Saved =
        serde_json::from_str(&raw).context("invalid Kiro session JSON")?;
    let Some(mut conv) = session.project(path)? else {
        return Ok(None);
    };
    if let Some(column) = column_id {
        ensure!(
            conv.external_id.as_deref() == Some(column.as_str()),
            "Kiro row and payload conversation IDs differ"
        );
    }
    conv.workspace = Some(PathBuf::from(workspace));
    let created = time(created.clone());
    let updated = time(updated.clone());
    conv.started_at = conv.started_at.into_iter().chain(created).min();
    conv.ended_at = conv.ended_at.into_iter().chain(updated).max();
    Ok(Some(conv))
}

// Both generations can coexist during migration. Enumerate column keys
// before loading one conversation payload at a time in the same snapshot.
const TABLES: [(&str, &[&str], &str); 2] = [
    (
        "conversations_v2",
        &[
            "key",
            "conversation_id",
            "value",
            "created_at",
            "updated_at",
        ],
        "SELECT key, conversation_id, CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
         FROM conversations_v2 ORDER BY key, conversation_id",
    ),
    (
        "conversations",
        &["key", "value"],
        "SELECT key, NULL, NULL, NULL FROM conversations ORDER BY key",
    ),
];

pub(super) fn scan(
    ctx: &ScanContext,
    excluded: &[PathBuf],
    files: &mut FileSessions,
    failures: &mut SourceFailures,
    emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let databases = sources(ctx, excluded);
    if !databases.is_empty() && ctx.since_ts.is_some() {
        files.inventory(ctx, excluded);
    }
    for source in databases {
        let path = &source.database.source_path;
        let mut callback_failed = false;
        let result = (|| {
            let db = open_with_flags(
                path.to_str().context("non-UTF-8 Kiro database path")?,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            db.read_transaction(|db| {
                let mut seen = HashSet::new();
                for (table, required, sql) in TABLES {
                    if !schema(db, table, required)? {
                        continue;
                    }
                    let keys: Vec<Key> = db.query_map_collect(sql, &[], |row| {
                        Ok((
                            row.get_typed(0)?,
                            row.get_typed(1)?,
                            row.get_typed(2)?,
                            row.get_typed(3)?,
                        ))
                    })?;
                    for key in keys {
                        ctx.tick();
                        let origin = source.root.origin.source_id.as_str();
                        if key
                            .1
                            .as_deref()
                            .is_some_and(|id| files.contains(origin, id))
                        {
                            continue;
                        }
                        let mut conversation =
                            match read_row(db, table == "conversations_v2", path, &key) {
                                Ok(Some(conversation)) => conversation,
                                Ok(None) => continue,
                                Err(error) => {
                                    failures.record(
                                        path,
                                        error.context(format!("Kiro conversation in {}", key.0)),
                                    );
                                    continue;
                                }
                            };
                        if let Some(id) = &conversation.external_id
                            && (files.contains(origin, id) || !seen.insert((key.0, id.clone())))
                        {
                            continue;
                        }
                        conversation.metadata["origin"] =
                            serde_json::to_value(&source.root.origin)?;
                        conversation.metadata["kiro_format"] = json!(table);
                        source.root.apply_workspace_rewrite(&mut conversation);
                        if let Err(error) = emit(conversation) {
                            callback_failed = true;
                            return Err(error);
                        }
                    }
                }
                Ok(())
            })
        })();
        if let Err(error) = result {
            if callback_failed {
                return Err(error);
            }
            failures.record(path, error);
        }
    }
    Ok(())
}
