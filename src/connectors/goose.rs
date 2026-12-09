//! Goose connector for SQLite, legacy JSONL and explicitly selected JSON exports.
//!
//! **v1.10+ (SQLite):** Data is stored in `~/.local/share/goose/sessions/sessions.db`
//! with tables: `sessions` and `messages`.
//!
//! **Legacy (JSONL):** Data at `~/.local/share/goose/sessions/` or legacy
//! `~/.goose/sessions/` using `*.jsonl` files — one per session.

#![allow(
    clippy::cast_possible_truncation,
    clippy::doc_markdown,
    clippy::missing_const_for_fn,
    clippy::must_use_candidate,
    clippy::option_if_let_else,
    clippy::single_option_map,
    clippy::too_many_lines,
    clippy::unreadable_literal
)]

mod export;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::{Row, SqliteValue, params};

use super::jsonl::JsonlLines;
use super::sqlite_source::{SqliteSource, database_for_wal};
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use super::token_extraction::extract_tokens_for_agent;
use serde::Deserialize;
use walkdir::WalkDir;

use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::utils::{
    MAX_SCAN_FILE_BYTES, dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env,
    path_is_excluded, source_file_modified_since, unwrap_skill_invocations,
};
use super::{Connector, franken_detection_for_connector};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct GooseConnector;

type SessionIdentity = (String, PathBuf, String);

struct SelectedSources {
    databases: Vec<SqliteSource>,
    transcripts: Vec<DiscoveredSourceFile>,
    exports: Vec<(ScanRoot, DiscoveredSourceFile)>,
}

fn skip_goose_subagents() -> bool {
    super::utils::env_var_nonempty("CASS_SKIP_SUBAGENTS")
        .is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

// Goose serializes SessionType::SubAgent with strum's snake_case spelling.
// It sets parent_session_id separately and may leave it unset.
fn is_goose_subagent(session_type: Option<&str>) -> bool {
    session_type == Some("sub_agent")
}

fn apply_goose_lineage(
    metadata: &mut serde_json::Value,
    session_type: Option<&str>,
    parent_session_id: Option<&str>,
) {
    if is_goose_subagent(session_type) {
        metadata["is_sidechain"] = true.into();
    }
    if let Some(parent) = parent_session_id.filter(|parent| !parent.trim().is_empty()) {
        metadata["parent_session_id"] = parent.into();
    }
}

impl Default for GooseConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl GooseConnector {
    pub fn new() -> Self {
        Self
    }

    /// Find the Goose sessions directory.
    ///
    /// Returns the first existing sessions directory from:
    /// 1. `GOOSE_PATH_ROOT` env override: `$GOOSE_PATH_ROOT/data/sessions/`
    /// 2. XDG default: `~/.local/share/goose/sessions/`
    /// 3. Legacy: `~/.goose/sessions/`
    fn sessions_dir() -> Option<PathBuf> {
        // Check for env override first
        if let Ok(root) = dotenvy::var("GOOSE_PATH_ROOT") {
            let root = root.trim().to_string();
            if !root.is_empty() {
                let p = PathBuf::from(&root).join("data").join("sessions");
                if p.is_dir() {
                    return Some(p);
                }
            }
        }

        // XDG default: ~/.local/share/goose/sessions/
        if let Some(data) = dirs::data_local_dir() {
            let sessions = data.join("goose").join("sessions");
            if sessions.is_dir() {
                return Some(sessions);
            }
        }

        // Fallback: ~/.local/share/goose/sessions (explicit)
        if let Some(home) = dirs::home_dir() {
            let sessions = home
                .join(".local")
                .join("share")
                .join("goose")
                .join("sessions");
            if sessions.is_dir() {
                return Some(sessions);
            }
        }

        // Legacy: ~/.goose/sessions/
        if let Some(home) = dirs::home_dir() {
            let sessions = home.join(".goose").join("sessions");
            if sessions.is_dir() {
                return Some(sessions);
            }
        }

        None
    }

    /// Find the Goose SQLite database (v1.10+).
    /// Returns the path to `sessions.db` if it exists.
    fn sqlite_db_path() -> Option<PathBuf> {
        // Check for env override first
        if let Some(p) = env_path_nonempty("GOOSE_SQLITE_DB") {
            if p.is_file() {
                return Some(p);
            }
        }

        // Check for GOOSE_PATH_ROOT env
        if let Ok(root) = dotenvy::var("GOOSE_PATH_ROOT") {
            let root = root.trim().to_string();
            if !root.is_empty() {
                let db = PathBuf::from(&root)
                    .join("data")
                    .join("sessions")
                    .join("sessions.db");
                if db.is_file() {
                    return Some(db);
                }
            }
        }

        // XDG default: ~/.local/share/goose/sessions/sessions.db
        if let Some(data) = dirs::data_local_dir() {
            let db = data.join("goose").join("sessions").join("sessions.db");
            if db.is_file() {
                return Some(db);
            }
        }

        // Fallback: ~/.local/share/goose/sessions/sessions.db (explicit)
        if let Some(home) = dirs::home_dir() {
            let db = home
                .join(".local")
                .join("share")
                .join("goose")
                .join("sessions")
                .join("sessions.db");
            if db.is_file() {
                return Some(db);
            }
        }

        // Legacy: ~/.goose/sessions/sessions.db
        if let Some(home) = dirs::home_dir() {
            let db = home.join(".goose").join("sessions").join("sessions.db");
            if db.exists() {
                return Some(db);
            }
        }

        None
    }

    fn append_db_candidates(db_paths: &mut Vec<PathBuf>, base: &Path) {
        if let Some(database) = Self::selected_database(base) {
            db_paths.push(database);
            return;
        }
        if Self::is_history_file(base) {
            return;
        }
        let file_name = base.file_name().and_then(|n| n.to_str());
        let is_local = file_name.is_some_and(|n| n == ".local");
        let is_share = file_name.is_some_and(|n| n == "share")
            && base
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == ".local"));
        let is_goose_root = file_name.is_some_and(|n| n == ".goose");

        db_paths.push(base.join("sessions.db"));
        db_paths.push(base.join("sessions").join("sessions.db"));

        if is_local {
            db_paths.push(base.join("share/goose/sessions/sessions.db"));
        }
        if is_share {
            db_paths.push(base.join("goose/sessions/sessions.db"));
        }
        if is_goose_root {
            db_paths.push(base.join("sessions/sessions.db"));
        }

        if !(is_local || is_share || is_goose_root) {
            db_paths.push(base.join(".local/share/goose/sessions/sessions.db"));
            db_paths.push(base.join(".goose/sessions/sessions.db"));
        }
    }

    fn append_session_roots(session_roots: &mut Vec<PathBuf>, base: &Path) {
        if base.extension().is_some_and(|ext| ext == "jsonl") {
            session_roots.push(base.to_path_buf());
            return;
        }
        if Self::is_history_file(base) {
            return;
        }
        let file_name = base.file_name().and_then(|n| n.to_str());
        let is_local = file_name.is_some_and(|n| n == ".local");
        let is_share = file_name.is_some_and(|n| n == "share")
            && base
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == ".local"));
        let is_goose_root = file_name.is_some_and(|n| n == ".goose");

        if looks_like_goose_sessions(base) {
            session_roots.push(base.to_path_buf());
        }

        let mut candidates = Vec::new();
        candidates.push(base.join("sessions"));

        if is_local {
            candidates.push(base.join("share/goose/sessions"));
        }
        if is_share {
            candidates.push(base.join("goose/sessions"));
        }
        if is_goose_root {
            candidates.push(base.join("sessions"));
        }
        if !(is_local || is_share || is_goose_root) {
            candidates.push(base.join(".local/share/goose/sessions"));
            candidates.push(base.join(".goose/sessions"));
        }

        for candidate in candidates {
            if candidate.exists() && looks_like_goose_sessions(&candidate) {
                session_roots.push(candidate);
            }
        }
    }

    /// Exact history events keep their file boundary even after deletion.
    fn selected_database(path: &Path) -> Option<PathBuf> {
        database_for_wal(path)
            .filter(|database| database.extension().is_some_and(|ext| ext == "db"))
            .or_else(|| {
                path.extension()
                    .is_some_and(|ext| ext == "db")
                    .then(|| path.to_path_buf())
            })
    }

    fn is_history_file(path: &Path) -> bool {
        path.is_file()
            || path.extension().is_some_and(|ext| {
                ext == "db"
                    || ext == "db-wal"
                    || ext == "db-shm"
                    || ext == "jsonl"
                    || (ext == "json" && !path.is_dir())
            })
    }

    fn source_scope(source: &DiscoveredSourceFile) -> (String, PathBuf) {
        let path = dedupe_path_key(&source.source_path);
        (
            source.origin.source_id.clone(),
            path.parent().map_or_else(PathBuf::new, Path::to_path_buf),
        )
    }

    // Native migration owns only colocated histories from the same origin.
    // Different profiles or mirrors can reuse a native session ID.
    fn session_identity(source: &DiscoveredSourceFile, session_id: String) -> SessionIdentity {
        let (origin, directory) = Self::source_scope(source);
        (origin, directory, session_id)
    }

    fn selected_sources(ctx: &ScanContext) -> Result<SelectedSources> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut databases = Self::discover_sqlite_sources(ctx, &excluded_paths);
        let mut transcripts = Vec::new();
        Self::discover_jsonl_sources(ctx, &excluded_paths, &mut transcripts);
        // An unchanged native store still owns its migrated sessions. Read its
        // session IDs when a selected transcript or export shares that origin
        // and store directory.
        let exports = export::selected_files(ctx, &excluded_paths);
        let transcript_scopes: HashSet<_> = transcripts.iter().map(Self::source_scope).collect();
        let mut export_paths = HashMap::<_, Vec<_>>::new();
        for (_, source) in &exports {
            export_paths
                .entry(Self::source_scope(source))
                .or_default()
                .push(&source.source_path);
        }
        databases.retain(|source| {
            if source.modified_since(ctx) {
                return true;
            }
            let scope = Self::source_scope(&source.database);
            transcript_scopes.contains(&scope)
                || export_paths.get(&scope).is_some_and(|paths| {
                    // A foreign JSON file cannot require reopening an unchanged store.
                    // Export read errors are returned when its own source is processed.
                    paths
                        .iter()
                        .any(|path| export::recognizes(path).unwrap_or(false))
                })
        });
        Ok(SelectedSources {
            databases,
            transcripts,
            exports,
        })
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let selected = Self::selected_sources(ctx)?;
        let mut sources: Vec<_> = selected
            .databases
            .iter()
            .flat_map(|source| source.files().cloned())
            .chain(selected.transcripts)
            .collect();
        for (_, source) in selected.exports {
            if export::recognizes(&source.source_path)? {
                sources.push(source);
            }
        }
        Ok(sources)
    }

    fn discover_sqlite_sources(ctx: &ScanContext, excluded_paths: &[PathBuf]) -> Vec<SqliteSource> {
        let mut candidates: Vec<(ScanRoot, PathBuf)> = Vec::new();
        if ctx.use_default_detection() {
            // Mirrors scan(): a sessions.db under data_dir scopes discovery
            // to it; only otherwise probe the system store.
            // GOOSE_SQLITE_DB keeps precedence.
            let candidate = (!ctx.data_dir.as_os_str().is_empty())
                .then(|| ctx.data_dir.join("sessions.db"))
                .filter(|p| p.is_file());
            if let Some(db) = Self::selected_database(&ctx.data_dir) {
                candidates.push((ScanRoot::local(ctx.data_dir.clone()), db));
            } else if Self::is_history_file(&ctx.data_dir) {
                // Selecting a JSONL (or SHM) file never selects a live database.
            } else if let Some(db) =
                candidate.filter(|_| env_path_nonempty("GOOSE_SQLITE_DB").is_none())
            {
                candidates.push((ScanRoot::local(db.clone()), db));
            } else if let Some(db) = Self::sqlite_db_path() {
                let root = ScanRoot::local(db.clone());
                candidates.push((root, db));
            }
        } else {
            for scan_root in &ctx.scan_roots {
                if path_is_excluded(&scan_root.path, excluded_paths) {
                    continue;
                }
                let mut db_paths = Vec::new();
                if let Some(database) = Self::selected_database(&scan_root.path) {
                    candidates.push((scan_root.clone(), database));
                    continue;
                }
                if Self::is_history_file(&scan_root.path) {
                    continue;
                }
                for store in [
                    &[".local", "share", "goose", "sessions"][..],
                    &[".goose", "sessions"][..],
                ] {
                    if let Some(mirrored) = scan_root.mirrored_store(store) {
                        db_paths.push(mirrored.join("sessions.db"));
                    }
                }
                Self::append_db_candidates(&mut db_paths, &scan_root.path);
                candidates.extend(
                    db_paths
                        .into_iter()
                        .map(|db_path| (scan_root.clone(), db_path)),
                );
            }
        }

        let mut seen = HashSet::new();
        candidates
            .into_iter()
            .filter_map(|(root, db_path)| {
                let source = SqliteSource::new("goose", root, db_path, excluded_paths)?;
                seen.insert((
                    source.database.origin.source_id.clone(),
                    dedupe_path_key(&source.database.source_path),
                ))
                .then_some(source)
            })
            .collect()
    }

    fn discover_jsonl_sources(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        sources: &mut Vec<DiscoveredSourceFile>,
    ) {
        let mut session_roots: Vec<(ScanRoot, PathBuf)> = Vec::new();
        if ctx.use_default_detection() {
            if ctx.data_dir.extension().is_some_and(|ext| ext == "jsonl") {
                let root = ScanRoot::local(ctx.data_dir.clone());
                session_roots.push((root, ctx.data_dir.clone()));
            } else if Self::is_history_file(&ctx.data_dir) {
                // Exact database/WAL selections never widen to legacy history.
            } else if ctx.data_dir.exists() && looks_like_goose_sessions(&ctx.data_dir) {
                let root = ScanRoot::local(ctx.data_dir.clone());
                session_roots.push((root, ctx.data_dir.clone()));
            } else if let Some(dir) = Self::sessions_dir() {
                let root = ScanRoot::local(dir.clone());
                session_roots.push((root, dir));
            }
        } else {
            for scan_root in &ctx.scan_roots {
                if path_is_excluded(&scan_root.path, excluded_paths) {
                    continue;
                }
                let mut roots = Vec::new();
                if !Self::is_history_file(&scan_root.path) {
                    for store in [
                        &[".local", "share", "goose", "sessions"][..],
                        &[".goose", "sessions"][..],
                    ] {
                        if let Some(mirrored) = scan_root.mirrored_store(store)
                            && looks_like_goose_sessions(&mirrored)
                        {
                            roots.push(mirrored);
                        }
                    }
                }
                Self::append_session_roots(&mut roots, &scan_root.path);
                session_roots.extend(
                    roots
                        .into_iter()
                        .map(|session_root| (scan_root.clone(), session_root)),
                );
            }
        }

        session_roots.retain(|(root, sessions_dir)| {
            !path_is_excluded(&root.path, excluded_paths)
                && !path_is_excluded(sessions_dir, excluded_paths)
        });
        let mut seen_roots = HashSet::new();
        session_roots.retain(|(root, path)| {
            seen_roots.insert((root.origin.source_id.clone(), dedupe_path_key(path)))
        });

        let mut seen_files = HashSet::new();
        for (root, sessions_dir) in session_roots {
            let mut jsonl_files: Vec<PathBuf> = WalkDir::new(&sessions_dir)
                .max_depth(2)
                .into_iter()
                .filter_entry(|e| !path_is_excluded(e.path(), excluded_paths))
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter(|e| !path_is_excluded(e.path(), excluded_paths))
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
                .map(|e| e.path().to_path_buf())
                .collect();
            jsonl_files.sort();

            for jsonl_file in jsonl_files {
                if !seen_files.insert((root.origin.source_id.clone(), dedupe_path_key(&jsonl_file)))
                {
                    continue;
                }
                if !source_file_modified_since(&jsonl_file, ctx.since_ts, &root.origin) {
                    continue;
                }
                sources.push(
                    DiscoveredSourceFile::new(
                        "goose",
                        &root,
                        jsonl_file,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
        }
    }

    #[cfg(test)]
    fn extract_from_sqlite(db_path: &Path) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        Self::stream_from_sqlite(
            db_path,
            &ScanContext::local_default(db_path.to_path_buf(), None),
            true,
            &mut HashSet::new(),
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )?;
        Ok(conversations)
    }

    /// Read one coherent snapshot. A session's activity time is not a commit
    /// clock: corrections and new messages can retain old saved timestamps.
    /// Unchanged databases are queried only for migration ownership when a
    /// selected legacy transcript must be reconciled with the native store.
    fn stream_from_sqlite(
        db_path: &Path,
        ctx: &ScanContext,
        emit_conversations: bool,
        owned_ids: &mut HashSet<String>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Goose db: {}", db_path.display()))?;

        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| "failed to set busy_timeout")?;

        conn.read_transaction(|conn| {
            let Some(schema) = GooseSqliteSchema::inspect(conn)? else {
                return Ok(());
            };
            if !emit_conversations {
                let ids: Vec<String> = conn
                    .query_map_collect("SELECT id FROM sessions", &[], |row| row.get_typed(0))
                    .context("failed to query Goose session IDs")?;
                owned_ids.extend(ids);
                return Ok(());
            }

            // Enumerate session metadata once, then stream one complete history at a time.
            let sessions: Vec<GooseSqliteSession> = conn
                .query_map_collect(&schema.sessions, params![], |row| {
                    Ok(GooseSqliteSession {
                        id: row.get_typed(0)?,
                        description: row.get_typed(1)?,
                        working_dir: row.get_typed(2)?,
                        created_at: optional_sqlite_value(row, 3),
                        updated_at: optional_sqlite_value(row, 4),
                        provider_name: row.get_typed(5)?,
                        model_config_json: row.get_typed(6)?,
                        session_type: row.get_typed(7)?,
                        parent_session_id: row.get_typed(8)?,
                    })
                })
                .with_context(|| "failed to query Goose sessions")?;

            // A filtered child still owns its migrated JSONL copy.
            owned_ids.extend(sessions.iter().map(|session| session.id.clone()));
            let skip_subagents = skip_goose_subagents();
            let mut seen_in_store = HashSet::new();
            for session in sessions {
                if (skip_subagents && is_goose_subagent(session.session_type.as_deref()))
                    || !seen_in_store.insert(session.id.clone())
                {
                    continue;
                }
                ctx.tick();

                let session_created_ms = session
                    .created_at
                    .as_ref()
                    .and_then(normalize_goose_ts_value);
                let session_updated_ms = session
                    .updated_at
                    .as_ref()
                    .and_then(normalize_goose_ts_value);

                // Parse model info from model_config_json if available
                let model_name = session
                    .model_config_json
                    .as_deref()
                    .and_then(|json_str| serde_json::from_str::<serde_json::Value>(json_str).ok())
                    .and_then(|v| {
                        v.get("model")
                            .or_else(|| v.get("model_name"))
                            .and_then(|m| m.as_str())
                            .map(std::string::ToString::to_string)
                    });

                // Load messages for this session
                let messages = Self::load_messages_sqlite(
                    conn,
                    &session.id,
                    model_name.as_deref(),
                    session.provider_name.as_deref(),
                    &schema,
                )?;
                if messages.is_empty() {
                    continue;
                }

                let msg_started_at = messages.iter().filter_map(|m| m.created_at).min();
                let msg_ended_at = messages.iter().filter_map(|m| m.created_at).max();

                let started_at = session_created_ms.or(msg_started_at);
                let ended_at = session_updated_ms.max(msg_ended_at).or(started_at);

                let workspace = session.working_dir.map(PathBuf::from);
                let title = session
                    .description
                    .filter(|title| !title.is_empty())
                    .or_else(|| {
                        messages
                            .first()
                            .and_then(|m| m.content.lines().next())
                            .map(|s| s.chars().take(100).collect())
                    });

                let mut metadata = serde_json::json!({
                    "session_id": session.id,
                    "provider_name": session.provider_name,
                    "model_name": model_name,
                    "session_type": session.session_type,
                    "source": "sqlite",
                });
                apply_goose_lineage(
                    &mut metadata,
                    session.session_type.as_deref(),
                    session.parent_session_id.as_deref(),
                );
                on_conversation(NormalizedConversation {
                    agent_slug: "goose".into(),
                    external_id: Some(session.id.clone()),
                    title,
                    workspace,
                    source_path: db_path.join(urlencoding::encode(&session.id).as_ref()),
                    started_at,
                    ended_at,
                    metadata,
                    messages,
                })?;
            }

            Ok(())
        })
    }

    /// Load messages for a session from SQLite.
    fn load_messages_sqlite(
        conn: &Connection,
        session_id: &str,
        session_model: Option<&str>,
        session_provider: Option<&str>,
        schema: &GooseSqliteSchema,
    ) -> Result<Vec<NormalizedMessage>> {
        let rows: Vec<GooseSqliteMessage> =
            conn.query_map_collect(&schema.messages, params![session_id], |row| {
                Ok(GooseSqliteMessage {
                    message_id: row.get_typed(0)?,
                    role: row.get_typed(1)?,
                    content_json: row.get_typed(2)?,
                    created_timestamp: optional_sqlite_value(row, 3),
                    tokens: row.get_typed(4)?,
                    metadata_json: row.get_typed(5)?,
                })
            })?;

        let mut messages = Vec::new();

        for row in rows {
            let msg_id = row.message_id.unwrap_or_default();
            if msg_id.is_empty() {
                continue;
            }

            let raw_role = row.role.unwrap_or_else(|| "assistant".to_string());
            let created_at = row
                .created_timestamp
                .as_ref()
                .and_then(normalize_goose_ts_value);

            // Parse content_json to extract text and tool invocations
            let content = parse_goose_content_json(row.content_json.as_deref().unwrap_or("[]"));
            let role = content.normalized_role(&raw_role).to_string();

            // Extract model and provider info from metadata_json or session defaults
            let parsed_meta = row
                .metadata_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .filter(serde_json::Value::is_object);
            let author = if role == "assistant" {
                goose_metadata_label(
                    parsed_meta.as_ref(),
                    &[
                        "/inference/resolvedModel",
                        "/inference/requestedModel",
                        "/model",
                        "/model_name",
                    ],
                    session_model,
                )
            } else if role == "tool" {
                None
            } else {
                Some("user".to_string())
            };
            let provider = if role == "assistant" {
                goose_metadata_label(
                    parsed_meta.as_ref(),
                    &["/inference/provider", "/provider", "/provider_name"],
                    session_provider,
                )
            } else {
                None
            };

            let mut extra = serde_json::json!({
                "message_id": msg_id,
                "session_id": session_id,
            });
            if role == "assistant"
                && let Some(ref model) = author
            {
                extra["model"] = serde_json::json!(model);
            }
            if let Some(ref provider) = provider {
                extra["provider"] = serde_json::json!(provider);
            }
            if let Some(metadata) = parsed_meta {
                extra["metadata"] = metadata;
            }
            content.annotate_extra(&mut extra, &raw_role);
            if let Some(tokens) = row.tokens {
                extra["tokens"] = serde_json::json!(tokens);
            }

            if content.text.trim().is_empty()
                && content.invocations.is_empty()
                && !extract_tokens_for_agent("goose", &extra, "", &role).has_token_data()
            {
                continue;
            }

            messages.push(NormalizedMessage {
                idx: 0,
                role,
                author,
                created_at,
                content: content.text,
                extra,
                invocations: content.invocations,
                snippets: Vec::new(),
            });
        }

        // Native sequence wins timestamp ties. Id-less projected stores keep
        // their existing message-ID tie-break for compatibility.
        messages.sort_by(|left, right| {
            let chronological = left
                .created_at
                .unwrap_or(i64::MAX)
                .cmp(&right.created_at.unwrap_or(i64::MAX));
            if schema.has_message_sequence {
                chronological
            } else {
                chronological.then_with(|| {
                    left.extra["message_id"]
                        .as_str()
                        .cmp(&right.extra["message_id"].as_str())
                })
            }
        });
        crate::types::reindex_messages(&mut messages);

        Ok(messages)
    }
}

/// Projections for the native schema in this database. Goose added metadata,
/// names, model fields and message IDs in separate migrations (versions 3–7).
struct GooseSqliteSchema {
    sessions: String,
    messages: String,
    has_message_sequence: bool,
}

impl GooseSqliteSchema {
    fn inspect(conn: &Connection) -> Result<Option<Self>> {
        let tables: Vec<String> = conn
            .query_map_collect(
                "SELECT name FROM sqlite_master WHERE type = 'table'",
                &[],
                |row| row.get_typed(0),
            )
            .context("failed to inspect Goose SQLite schema")?;
        if !["sessions", "messages"]
            .iter()
            .all(|table| tables.iter().any(|name| name.eq_ignore_ascii_case(table)))
        {
            return Ok(None);
        }
        let columns = |query: &str| -> Result<HashSet<String>> {
            let names: Vec<String> = conn.query_map_collect(query, &[], |row| row.get_typed(1))?;
            Ok(names
                .into_iter()
                .map(|name| name.to_ascii_lowercase())
                .collect())
        };
        let sessions =
            columns("PRAGMA table_info(sessions)").context("failed to inspect Goose sessions")?;
        let messages =
            columns("PRAGMA table_info(messages)").context("failed to inspect Goose messages")?;
        let session_columns = [
            "id",
            "description",
            "working_dir",
            "created_at",
            "updated_at",
        ];
        let message_columns = [
            "session_id",
            "role",
            "content_json",
            "created_timestamp",
            "tokens",
        ];
        if !session_columns.iter().all(|&name| sessions.contains(name))
            || !message_columns.iter().all(|&name| messages.contains(name))
        {
            return Ok(None);
        }
        let has_message_sequence = messages.contains("id");
        // Migration 7 backfills this exact identity from the native integer
        // primary key. A read-only scan before and after migration must agree.
        let message_id = match (messages.contains("message_id"), has_message_sequence) {
            (true, true) => "COALESCE(NULLIF(message_id, ''), 'msg_' || session_id || '_' || id)",
            (true, false) => "message_id",
            (false, true) => "'msg_' || session_id || '_' || id",
            (false, false) => return Ok(None),
        };
        let title = if sessions.contains("name") {
            "COALESCE(NULLIF(name, ''), description)"
        } else {
            "description"
        };
        // All SQL fragments are fixed literals selected from the verified
        // columns. No names read from the database are interpolated.
        let optional = |name: &'static str| {
            if sessions.contains(name) {
                name
            } else {
                "NULL"
            }
        };
        let provider = optional("provider_name");
        let model = optional("model_config_json");
        let kind = optional("session_type");
        let parent = optional("parent_session_id");
        let metadata = if messages.contains("metadata_json") {
            "metadata_json"
        } else {
            "NULL"
        };
        let sequence = if has_message_sequence { ", id ASC" } else { "" };
        Ok(Some(Self {
            sessions: format!(
                "SELECT id, {title}, working_dir, created_at, updated_at, {provider}, {model}, {kind}, {parent} \
                 FROM sessions"
            ),
            messages: format!(
                "SELECT {message_id}, role, content_json, created_timestamp, tokens, {metadata} \
                 FROM messages WHERE session_id = ? ORDER BY created_timestamp ASC{sequence}"
            ),
            has_message_sequence,
        }))
    }
}

/// Session row from Goose SQLite.
struct GooseSqliteSession {
    id: String,
    description: Option<String>,
    working_dir: Option<String>,
    created_at: Option<SqliteValue>,
    updated_at: Option<SqliteValue>,
    provider_name: Option<String>,
    model_config_json: Option<String>,
    session_type: Option<String>,
    parent_session_id: Option<String>,
}

/// Message row from Goose SQLite.
struct GooseSqliteMessage {
    message_id: Option<String>,
    role: Option<String>,
    content_json: Option<String>,
    created_timestamp: Option<SqliteValue>,
    tokens: Option<i64>,
    metadata_json: Option<String>,
}

/// JSONL line from legacy Goose session files.
#[derive(Debug, Deserialize)]
struct GooseJsonlLine {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
    #[serde(default)]
    created_at: Option<serde_json::Value>,
    #[serde(default)]
    created: Option<serde_json::Value>,
    #[serde(default, alias = "message_id")]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

impl Connector for GooseConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("goose").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            convs.push(conv);
            Ok(())
        })?;
        Ok(convs)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        // A later WAL and SQLite/JSONL migration ownership cannot be certified
        // by a per-file receipt. The trait's boundary fallback calls this
        // streaming path without applying incomplete skip/completion hooks.
        let SelectedSources {
            databases,
            transcripts,
            exports,
        } = Self::selected_sources(ctx)?;
        let mut owned_sessions = HashSet::new();
        let mut first_read_error: Option<anyhow::Error> = None;
        let mut read_failure_count = 0usize;

        for source in databases {
            let emit_conversations = source.modified_since(ctx);
            ctx.tick();
            let mut callback_failed = false;
            let mut native_ids = HashSet::new();
            let result = Self::stream_from_sqlite(
                &source.database.source_path,
                ctx,
                emit_conversations,
                &mut native_ids,
                &mut |mut conversation| {
                    conversation.metadata["origin"] = serde_json::json!(source.database.origin);
                    source.root.apply_workspace_rewrite(&mut conversation);
                    let delivered = on_conversation(conversation);
                    callback_failed = delivered.is_err();
                    delivered
                },
            );
            if callback_failed {
                return result;
            }
            owned_sessions.extend(
                native_ids
                    .into_iter()
                    .map(|id| Self::session_identity(&source.database, id)),
            );
            if let Err(error) = result {
                read_failure_count += 1;
                tracing::debug!(
                    path = %source.database.source_path.display(),
                    %error,
                    "goose sqlite: failed to read selected store"
                );
                if first_read_error.is_none() {
                    first_read_error = Some(error.context(format!(
                        "failed to read Goose SQLite store: {}",
                        source.database.source_path.display()
                    )));
                }
            }
        }

        for (root, source) in exports {
            ctx.tick();
            match export::read_selected(&source, &mut owned_sessions) {
                Ok(Some(mut conversation)) => {
                    conversation.metadata["origin"] = serde_json::json!(root.origin);
                    root.apply_workspace_rewrite(&mut conversation);
                    on_conversation(conversation)?;
                }
                Ok(None) => {}
                Err(error) => {
                    read_failure_count += 1;
                    first_read_error.get_or_insert_with(|| {
                        error.context(format!(
                            "failed to read Goose JSON export: {}",
                            source.source_path.display()
                        ))
                    });
                }
            }
        }

        for source in transcripts {
            let session_id = source
                .source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            let identity = Self::session_identity(&source, session_id.clone());
            if owned_sessions.contains(&identity) {
                continue;
            }
            ctx.tick();
            match parse_goose_jsonl(&source.source_path, &session_id) {
                Ok(mut conversation) => {
                    if !conversation.messages.is_empty() {
                        conversation.metadata["origin"] = serde_json::json!(source.origin);
                        if let Some(root) = ctx.scan_roots.iter().find(|root| {
                            root.path == source.scan_root && root.origin == source.origin
                        }) {
                            root.apply_workspace_rewrite(&mut conversation);
                        } else {
                            ctx.apply_workspace_rewrite_for_path(
                                &source.scan_root,
                                &mut conversation,
                            );
                        }
                        owned_sessions.insert(identity);
                        on_conversation(conversation)?;
                    }
                }
                Err(error) => {
                    read_failure_count += 1;
                    tracing::debug!(
                        path = %source.source_path.display(),
                        %error,
                        "goose jsonl: failed to read selected history"
                    );
                    if first_read_error.is_none() {
                        first_read_error = Some(error.context(format!(
                            "failed to read Goose JSONL history: {}",
                            source.source_path.display()
                        )));
                    }
                }
            }
        }

        first_read_error.map_or(Ok(()), |error| {
            Err(error.context(format!(
                "goose: failed to read {read_failure_count} selected source(s)"
            )))
        })
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

/// Check if a directory looks like a Goose sessions directory.
fn looks_like_goose_sessions(path: &Path) -> bool {
    // Check for sessions.db or any .jsonl files
    if path.join("sessions.db").exists() {
        return true;
    }

    // Check for at least one .jsonl file
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
                return true;
            }
        }
    }

    false
}

fn optional_sqlite_value(row: &Row, index: usize) -> Option<SqliteValue> {
    row.get(index).and_then(|value| {
        if matches!(value, SqliteValue::Null) {
            None
        } else {
            Some(value.clone())
        }
    })
}

/// Normalize a raw SQLite value to epoch milliseconds.
///
/// Goose may store timestamps as:
///  - TEXT: ISO 8601 strings like `"2024-01-15T14:30:00Z"` or `"2024-01-15 14:30:00"`
///  - INTEGER: epoch seconds or epoch milliseconds
///  - REAL: fractional epoch seconds
fn normalize_goose_ts_value(val: &SqliteValue) -> Option<i64> {
    match val {
        SqliteValue::Integer(i) => normalize_goose_timestamp(Some(*i)),
        SqliteValue::Float(f) => {
            if f.is_nan() || f.is_infinite() {
                return None;
            }
            // Fractional epoch seconds (e.g. 1700000000.123)
            if (1_000_000_000.0..10_000_000_000.0).contains(f) {
                Some((*f * 1000.0) as i64)
            } else {
                normalize_goose_timestamp(Some(*f as i64))
            }
        }
        SqliteValue::Text(s) => {
            // Try common datetime formats
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
            {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
            {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                Some(dt.timestamp_millis())
            } else {
                // Last resort: try parsing as integer string
                s.trim()
                    .parse::<i64>()
                    .ok()
                    .and_then(|i| normalize_goose_timestamp(Some(i)))
            }
        }
        SqliteValue::Null | SqliteValue::Blob(_) => None,
    }
}

fn normalize_goose_timestamp(ts: Option<i64>) -> Option<i64> {
    ts.map(|raw| {
        // Plausible epoch seconds range -> convert to millis
        if (1_000_000_000..10_000_000_000).contains(&raw) {
            raw.saturating_mul(1000)
        } else {
            raw
        }
    })
}

/// Prefer recorded per-message identity while retaining legacy fallbacks.
fn goose_metadata_label(
    metadata: Option<&serde_json::Value>,
    pointers: &[&str],
    fallback: Option<&str>,
) -> Option<String> {
    pointers
        .iter()
        .filter_map(|pointer| metadata?.pointer(pointer)?.as_str())
        .chain(fallback)
        .map(str::trim)
        .find(|label| !label.is_empty())
        .map(str::to_string)
}

#[derive(Default)]
struct GooseContent {
    text: String,
    invocations: Vec<NormalizedInvocation>,
    tool_results: Vec<serde_json::Value>,
    has_non_response_content: bool,
}

impl GooseContent {
    fn normalized_role<'a>(&self, role: &'a str) -> &'a str {
        if !self.tool_results.is_empty() && !self.has_non_response_content {
            "tool"
        } else {
            role
        }
    }

    fn annotate_extra(&self, extra: &mut serde_json::Value, raw_role: &str) {
        let mut cass = serde_json::Map::new();
        if !self.invocations.is_empty() {
            cass.insert("tool_call_count".into(), self.invocations.len().into());
        }
        if !self.tool_results.is_empty() {
            cass.insert("tool_results".into(), self.tool_results.clone().into());
        }
        if self.normalized_role(raw_role) != raw_role {
            cass.insert("original_role".into(), raw_role.into());
        }
        if !cass.is_empty() {
            extra["cass"] = cass.into();
        }
    }
}

/// Native Goose stores `toolResponse` results as tagged success/error values,
/// alongside text, thinking and toolRequest blocks. Older projections also
/// used `toolResult`/`result`; retain that spelling without changing its role.
fn parse_goose_content_json(json_str: &str) -> GooseContent {
    serde_json::from_str(json_str)
        .map(|value| parse_goose_content(&value))
        .unwrap_or_default()
}

fn parse_goose_content(value: &serde_json::Value) -> GooseContent {
    if let Some(text) = value.as_str() {
        return GooseContent {
            text: text.to_string(),
            has_non_response_content: !text.trim().is_empty(),
            ..Default::default()
        };
    }
    let Some(arr) = value.as_array() else {
        return GooseContent::default();
    };

    let mut text_pieces: Vec<String> = Vec::new();
    let mut parsed = GooseContent::default();

    for item in arr {
        let item_type = item.get("type").and_then(|v| v.as_str());

        match item_type {
            Some("text") => {
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    if !text.trim().is_empty() {
                        text_pieces.push(text.to_string());
                        parsed.has_non_response_content = true;
                    }
                }
            }
            Some("thinking") => {
                if let Some(text) = item.get("thinking").and_then(|v| v.as_str())
                    && !text.trim().is_empty()
                {
                    text_pieces.push(format!("[Thinking] {text}"));
                    parsed.has_non_response_content = true;
                }
            }
            Some("toolRequest") => {
                // Extract tool call: {"toolCall": {"value": {"name": "...", "arguments": {...}}}}
                if let Some(tool_call) = item.get("toolCall") {
                    // A failed native request has no executable tool call.
                    // Keep its diagnostic without inventing an invocation.
                    if tool_call.get("status").and_then(|v| v.as_str()) == Some("error") {
                        if let Some(error) = goose_tool_error(tool_call) {
                            text_pieces.push(format!("[Tool Request Error]\n{error}"));
                            parsed.has_non_response_content = true;
                        }
                        continue;
                    }
                    let value = tool_call.get("value").unwrap_or(tool_call);

                    let name = value
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let arguments = value.get("arguments").cloned();
                    let call_id = item
                        .get("id")
                        .or_else(|| tool_call.get("id"))
                        .and_then(|v| v.as_str())
                        .map(std::string::ToString::to_string);

                    parsed.invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: name.to_string(),
                        raw_name: None,
                        call_id,
                        arguments,
                    });
                    parsed.has_non_response_content = true;
                }
            }
            Some("toolResponse") => {
                let Some(result) = item.get("toolResult") else {
                    continue;
                };
                let (text, is_error) = match result.get("status").and_then(|v| v.as_str()) {
                    Some("success") => {
                        let Some(value) = result.get("value") else {
                            continue;
                        };
                        let blocks = value
                            .as_array()
                            .or_else(|| value.get("content").and_then(serde_json::Value::as_array));
                        let Some(blocks) = blocks else {
                            continue;
                        };
                        let text = blocks
                            .iter()
                            .filter_map(goose_result_text)
                            .filter(|text| !text.trim().is_empty())
                            .collect::<Vec<_>>()
                            .join("\n");
                        (
                            text,
                            value.get("isError").and_then(|v| v.as_bool()) == Some(true),
                        )
                    }
                    Some("error") => (
                        goose_tool_error(result).unwrap_or_default().to_string(),
                        true,
                    ),
                    _ => continue,
                };
                let label = if is_error {
                    "[Tool Error]"
                } else {
                    "[Tool Result]"
                };
                text_pieces.push(if text.is_empty() {
                    label.to_string()
                } else {
                    format!("{label}\n{text}")
                });
                let mut result_extra = serde_json::json!({"is_error": is_error});
                if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                    result_extra["tool_call_id"] = id.into();
                }
                parsed.tool_results.push(result_extra);
            }
            Some("toolResult") => {
                // Include tool result text in content for context
                if let Some(result) = item.get("result") {
                    // result may be a string or an array of content blocks
                    match result {
                        serde_json::Value::String(s) if !s.trim().is_empty() => {
                            text_pieces.push(format!("[Tool Result]\n{s}"));
                            parsed.has_non_response_content = true;
                        }
                        serde_json::Value::Array(arr) => {
                            for block in arr {
                                if block.get("type").and_then(|v| v.as_str()) == Some("text") {
                                    if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                                        if !text.trim().is_empty() {
                                            text_pieces.push(format!("[Tool Result]\n{text}"));
                                            parsed.has_non_response_content = true;
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            // These typed blocks carry opaque or binary data, not transcript
            // text. Do not fall through even if an extra text field exists.
            Some("redactedThinking" | "image" | "document") => {}
            _ => {
                // Unknown type — try to extract any text content
                if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                    if !text.trim().is_empty() {
                        text_pieces.push(text.to_string());
                        parsed.has_non_response_content = true;
                    }
                }
            }
        }
    }

    unwrap_skill_invocations(&mut parsed.invocations);
    parsed.text = text_pieces.join("\n\n");
    parsed
}

fn goose_tool_error(result: &serde_json::Value) -> Option<&str> {
    result
        .pointer("/error_data/message")
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| result.get("error").and_then(serde_json::Value::as_str))
}

fn goose_result_text(block: &serde_json::Value) -> Option<&str> {
    match block.get("type").and_then(serde_json::Value::as_str) {
        Some("text") => block.get("text").and_then(serde_json::Value::as_str),
        Some("resource") => block
            .pointer("/resource/text")
            .and_then(serde_json::Value::as_str),
        _ => None,
    }
}

fn normalize_goose_message(
    entry: GooseJsonlLine,
    session_id: &str,
    index: usize,
    session_model: Option<&str>,
    session_provider: Option<&str>,
) -> Option<NormalizedMessage> {
    let msg_id = entry.id.unwrap_or_else(|| format!("{session_id}-{index}"));

    let raw_role = entry.role.unwrap_or_else(|| "assistant".to_string());

    // Parse content — may be a string or an array of content blocks
    let content = entry
        .content
        .as_ref()
        .map(parse_goose_content)
        .unwrap_or_default();
    let role = content.normalized_role(&raw_role).to_string();

    // Goose's native Message uses created. Keep existing projected
    // created_at timestamps, including ISO-8601 and millisecond values.
    let created_at = match entry.created_at.as_ref().or(entry.created.as_ref()) {
        Some(serde_json::Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                normalize_goose_timestamp(Some(i))
            } else if let Some(f) = n.as_f64() {
                if f.is_nan() || f.is_infinite() {
                    None
                } else if (1_000_000_000.0..10_000_000_000.0).contains(&f) {
                    Some((f * 1000.0) as i64)
                } else {
                    normalize_goose_timestamp(Some(f as i64))
                }
            } else {
                None
            }
        }
        Some(serde_json::Value::String(s)) => {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                Some(dt.timestamp_millis())
            } else if let Ok(ts) = s.parse::<i64>() {
                normalize_goose_timestamp(Some(ts))
            } else {
                None
            }
        }
        _ => None,
    };

    let metadata = entry.metadata.filter(serde_json::Value::is_object);
    let author = if role == "assistant" {
        goose_metadata_label(
            metadata.as_ref(),
            &[
                "/inference/resolvedModel",
                "/inference/requestedModel",
                "/model",
                "/model_name",
            ],
            entry.model.as_deref().or(session_model),
        )
    } else if role == "tool" {
        None
    } else {
        Some("user".to_string())
    };
    let provider = (role == "assistant")
        .then(|| {
            goose_metadata_label(
                metadata.as_ref(),
                &["/inference/provider", "/provider", "/provider_name"],
                session_provider,
            )
        })
        .flatten();

    let mut extra = serde_json::json!({
        "message_id": msg_id,
        "session_id": session_id,
    });
    let model = if role == "assistant" {
        author.as_ref()
    } else {
        entry.model.as_ref()
    };
    if let Some(model) = model {
        extra["model"] = serde_json::json!(model);
    }
    if let Some(provider) = provider {
        extra["provider"] = provider.into();
    }
    if let Some(metadata) = metadata {
        extra["metadata"] = metadata;
    }
    content.annotate_extra(&mut extra, &raw_role);

    if content.text.trim().is_empty()
        && content.invocations.is_empty()
        && !extract_tokens_for_agent("goose", &extra, "", &role).has_token_data()
    {
        return None;
    }

    Some(NormalizedMessage {
        idx: 0,
        role,
        author,
        created_at,
        content: content.text,
        extra,
        invocations: content.invocations,
        snippets: Vec::new(),
    })
}

/// Parse a legacy Goose JSONL session file.
fn parse_goose_jsonl(path: &Path, session_id: &str) -> Result<NormalizedConversation> {
    if let Ok(meta) = fs::metadata(path)
        && meta.len() > MAX_SCAN_FILE_BYTES
    {
        anyhow::bail!(
            "Goose JSONL file exceeds scan size cap ({} bytes): {}",
            meta.len(),
            path.display()
        );
    }
    let file = fs::File::open(path)
        .with_context(|| format!("open Goose JSONL file {}", path.display()))?;
    parse_goose_jsonl_reader(path, session_id, BufReader::new(file))
}

fn parse_goose_jsonl_reader(
    path: &Path,
    session_id: &str,
    reader: impl BufRead,
) -> Result<NormalizedConversation> {
    let mut messages = Vec::new();

    for (line_idx, line_res) in JsonlLines::with_byte_limit(reader, MAX_SCAN_FILE_BYTES).enumerate()
    {
        let line = line_res.with_context(|| format!("read Goose JSONL file {}", path.display()))?;
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            continue;
        }

        let entry: GooseJsonlLine = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(
                    "goose jsonl: failed to parse line {} in {}: {e}",
                    line_idx + 1,
                    path.display()
                );
                continue;
            }
        };

        if let Some(message) = normalize_goose_message(entry, session_id, line_idx, None, None) {
            messages.push(message);
        }
    }

    // A physical log orders tied/missing timestamps. Provider message IDs
    // are identities, not sortable sequence numbers.
    messages.sort_by_key(|message| message.created_at.unwrap_or(i64::MAX));
    crate::types::reindex_messages(&mut messages);

    let started_at = messages.iter().filter_map(|m| m.created_at).min();
    let ended_at = messages.iter().filter_map(|m| m.created_at).max();

    let title = messages
        .first()
        .and_then(|m| m.content.lines().next())
        .map(|s| s.chars().take(100).collect());

    Ok(NormalizedConversation {
        agent_slug: "goose".into(),
        external_id: Some(session_id.to_string()),
        title,
        workspace: None,
        source_path: path.to_path_buf(),
        started_at,
        ended_at,
        metadata: serde_json::json!({
            "session_id": session_id,
            "source": "jsonl",
        }),
        messages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::{ScanContext, ScanRoot};
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn open_test_connection(path: &Path) -> Connection {
        Connection::open(path.to_string_lossy().as_ref()).unwrap()
    }

    // =====================================================
    // Constructor Tests
    // =====================================================

    #[test]
    fn new_creates_connector() {
        let connector = GooseConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = GooseConnector;
        let _ = connector;
    }

    // =====================================================
    // looks_like_goose_sessions() Tests
    // =====================================================

    #[test]
    fn looks_like_goose_sessions_with_db() {
        let dir = TempDir::new().unwrap();
        assert!(!looks_like_goose_sessions(dir.path()));

        fs::write(dir.path().join("sessions.db"), b"sqlite").unwrap();
        assert!(looks_like_goose_sessions(dir.path()));
    }

    #[test]
    fn looks_like_goose_sessions_with_jsonl() {
        let dir = TempDir::new().unwrap();
        assert!(!looks_like_goose_sessions(dir.path()));

        fs::write(dir.path().join("session1.jsonl"), b"{}").unwrap();
        assert!(looks_like_goose_sessions(dir.path()));
    }

    #[test]
    fn looks_like_goose_sessions_empty_dir() {
        let dir = TempDir::new().unwrap();
        assert!(!looks_like_goose_sessions(dir.path()));
    }

    #[test]
    fn scan_with_goose_root_scan_root() {
        let dir = TempDir::new().unwrap();
        let goose_root = dir.path().join(".goose");
        let sessions_dir = goose_root.join("sessions");
        fs::create_dir_all(&sessions_dir).unwrap();
        fs::write(
            sessions_dir.join("session1.jsonl"),
            r#"{"role":"user","content":"hi","created_at":1700000000}"#,
        )
        .unwrap();

        let connector = GooseConnector::new();
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(goose_root)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("session1"));
    }

    #[test]
    fn scan_with_explicit_local_share_root_finds_sqlite_db() {
        let dir = TempDir::new().unwrap();
        let local_share = dir.path().join(".local/share");
        let sessions_dir = local_share.join("goose/sessions");
        fs::create_dir_all(&sessions_dir).unwrap();

        let db_path = sessions_dir.join("sessions.db");
        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO sessions (id, description, working_dir, created_at, updated_at, provider_name) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "sess-share",
                "Share session",
                "/home/user/share",
                1_700_000_000,
                1_700_000_100,
                "openai"
            ],
        )
        .unwrap();

        let content_json = json!([
            {"type": "text", "text": "Hello from share!"}
        ]);
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, tokens, metadata_json, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                "sess-share",
                "assistant",
                content_json.to_string(),
                1_700_000_050,
                7,
                r#"{"model": "gpt-4o"}"#,
                "msg-share"
            ],
        )
        .unwrap();

        let connector = GooseConnector::new();
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(local_share)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-share"));
    }

    // =====================================================
    // parse_goose_content_json() Tests
    // =====================================================

    #[test]
    fn parse_content_json_text_block() {
        let json = r#"[{"type": "text", "text": "Hello, world!"}]"#;
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json(json);
        assert_eq!(text, "Hello, world!");
        assert!(invocations.is_empty());
    }

    #[test]
    fn parse_content_json_tool_request() {
        let json = json!([
            {"type": "text", "text": "Let me read that file."},
            {
                "type": "toolRequest",
                "id": "call_123",
                "toolCall": {
                    "value": {
                        "name": "read_file",
                        "arguments": {"path": "/tmp/test.txt"}
                    }
                }
            }
        ]);
        let json_str = serde_json::to_string(&json).unwrap();
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json(&json_str);
        assert_eq!(text, "Let me read that file.");
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].name, "read_file");
        assert_eq!(invocations[0].kind, "tool");
        assert_eq!(invocations[0].call_id.as_deref(), Some("call_123"));
        assert_eq!(
            invocations[0].arguments,
            Some(json!({"path": "/tmp/test.txt"}))
        );
    }

    #[test]
    fn parse_content_json_multiple_tool_requests() {
        let json = json!([
            {"type": "toolRequest", "toolCall": {"value": {"name": "bash", "arguments": {"cmd": "ls"}}}},
            {"type": "text", "text": "Done."},
            {"type": "toolRequest", "toolCall": {"value": {"name": "write_file", "arguments": {"path": "a.txt"}}}}
        ]);
        let json_str = serde_json::to_string(&json).unwrap();
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json(&json_str);
        assert_eq!(text, "Done.");
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[0].name, "bash");
        assert_eq!(invocations[1].name, "write_file");
    }

    #[test]
    fn parse_content_json_bare_string() {
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json(r#""just a string""#);
        assert_eq!(text, "just a string");
        assert!(invocations.is_empty());
    }

    #[test]
    fn parse_content_json_empty() {
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json("[]");
        assert_eq!(text, "");
        assert!(invocations.is_empty());
    }

    #[test]
    fn parse_content_json_invalid() {
        let GooseContent {
            text, invocations, ..
        } = parse_goose_content_json("not json");
        assert_eq!(text, "");
        assert!(invocations.is_empty());
    }

    #[test]
    fn parse_content_json_tool_result_string() {
        let json = json!([
            {"type": "toolResult", "result": "file contents here"}
        ]);
        let json_str = serde_json::to_string(&json).unwrap();
        let GooseContent { text, .. } = parse_goose_content_json(&json_str);
        assert!(text.contains("file contents here"));
    }

    #[test]
    fn parse_content_json_tool_result_array() {
        let json = json!([
            {"type": "toolResult", "result": [{"type": "text", "text": "output line 1"}]}
        ]);
        let json_str = serde_json::to_string(&json).unwrap();
        let GooseContent { text, .. } = parse_goose_content_json(&json_str);
        assert!(text.contains("output line 1"));
    }

    #[test]
    fn parse_content_json_toolcall_without_value_wrapper() {
        // Some versions may omit the `value` wrapper
        let json = json!([
            {
                "type": "toolRequest",
                "toolCall": {
                    "name": "shell",
                    "arguments": {"command": "pwd"}
                }
            }
        ]);
        let json_str = serde_json::to_string(&json).unwrap();
        let GooseContent { invocations, .. } = parse_goose_content_json(&json_str);
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].name, "shell");
    }

    // =====================================================
    // Timestamp Normalization Tests
    // =====================================================

    #[test]
    fn normalize_epoch_seconds() {
        assert_eq!(
            normalize_goose_timestamp(Some(1_700_000_000)),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn normalize_epoch_millis_passthrough() {
        assert_eq!(
            normalize_goose_timestamp(Some(1_700_000_000_000)),
            Some(1_700_000_000_000)
        );
    }

    #[test]
    fn normalize_sqlite_ts_integer() {
        let val = SqliteValue::Integer(1_700_000_000);
        assert_eq!(normalize_goose_ts_value(&val), Some(1_700_000_000_000));
    }

    #[test]
    fn normalize_sqlite_ts_text_iso() {
        let val = SqliteValue::Text("2024-01-15T14:30:00Z".into());
        assert!(normalize_goose_ts_value(&val).is_some());
    }

    #[test]
    fn normalize_sqlite_ts_text_space() {
        let val = SqliteValue::Text("2024-01-15 14:30:00".into());
        assert!(normalize_goose_ts_value(&val).is_some());
    }

    #[test]
    fn normalize_sqlite_ts_real() {
        let val = SqliteValue::Float(1_700_000_000.5);
        let result = normalize_goose_ts_value(&val);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), 1_700_000_000_500);
    }

    #[test]
    fn normalize_sqlite_ts_null() {
        let val = SqliteValue::Null;
        assert_eq!(normalize_goose_ts_value(&val), None);
    }

    // =====================================================
    // JSONL Parsing Tests
    // =====================================================

    #[test]
    fn parse_jsonl_basic() {
        let dir = TempDir::new().unwrap();
        let jsonl_path = dir.path().join("test-session.jsonl");

        let lines = [
            json!({"role": "user", "content": "Hello", "id": "msg1", "created_at": 1700000000}).to_string(),
            json!({"role": "assistant", "content": "Hi there!", "id": "msg2", "created_at": 1700000001}).to_string(),
        ];
        fs::write(&jsonl_path, lines.join("\n")).unwrap();

        let conv = parse_goose_jsonl(&jsonl_path, "test-session").unwrap();
        assert_eq!(conv.agent_slug, "goose");
        assert_eq!(conv.external_id.as_deref(), Some("test-session"));
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Hello");
        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(conv.messages[1].content, "Hi there!");
    }

    #[test]
    fn parse_jsonl_with_content_blocks() {
        let dir = TempDir::new().unwrap();
        let jsonl_path = dir.path().join("test-session.jsonl");

        let line = json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "Let me help you."},
                {"type": "toolRequest", "toolCall": {"value": {"name": "bash", "arguments": {"cmd": "ls"}}}}
            ],
            "id": "msg1"
        });
        fs::write(&jsonl_path, line.to_string()).unwrap();

        let conv = parse_goose_jsonl(&jsonl_path, "test-session").unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert!(conv.messages[0].content.contains("Let me help you."));
        assert_eq!(conv.messages[0].invocations.len(), 1);
        assert_eq!(conv.messages[0].invocations[0].name, "bash");
    }

    #[test]
    fn parse_jsonl_empty_lines_skipped() {
        let dir = TempDir::new().unwrap();
        let jsonl_path = dir.path().join("test-session.jsonl");

        let content = format!(
            "{}\n\n{}\n",
            json!({"role": "user", "content": "Hi", "id": "m1"}),
            json!({"role": "assistant", "content": "Hey", "id": "m2"})
        );
        fs::write(&jsonl_path, content).unwrap();

        let conv = parse_goose_jsonl(&jsonl_path, "test").unwrap();
        assert_eq!(conv.messages.len(), 2);
    }

    // =====================================================
    // SQLite Tests
    // =====================================================

    #[test]
    fn extract_sqlite_basic() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessions.db");

        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO sessions (id, description, working_dir, created_at, updated_at, provider_name) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "sess1",
                "Test session",
                "/home/user/project",
                1_700_000_000,
                1_700_000_100,
                "openai"
            ],
        )
        .unwrap();

        let content_json = json!([
            {"type": "text", "text": "Hello from Goose!"}
        ]);
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, tokens, metadata_json, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                "sess1",
                "assistant",
                content_json.to_string(),
                1_700_000_050,
                42,
                r#"{"model": "gpt-4o"}"#,
                "msg1"
            ],
        )
        .unwrap();

        drop(conn);

        let convs = GooseConnector::extract_from_sqlite(&db_path).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "goose");
        assert_eq!(convs[0].external_id.as_deref(), Some("sess1"));
        assert_eq!(convs[0].title.as_deref(), Some("Test session"));
        assert_eq!(
            convs[0].workspace.as_deref(),
            Some(std::path::Path::new("/home/user/project"))
        );
        assert_eq!(convs[0].messages.len(), 1);
        assert!(convs[0].messages[0].content.contains("Hello from Goose!"));
        assert_eq!(convs[0].messages[0].author.as_deref(), Some("gpt-4o"));
        assert_eq!(
            convs[0].metadata.get("source").and_then(|v| v.as_str()),
            Some("sqlite")
        );
    }

    #[test]
    fn default_detection_scopes_sqlite_to_data_dir() {
        // A sessions.db under data_dir must scope the default-detection
        // sqlite scan to THIS store; the machine's real ~/.goose store must
        // not leak additional conversations into the result.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessions.db");
        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO sessions (id, description, working_dir, created_at, updated_at, provider_name) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "sess-scope",
                "Scoped session",
                "/data/projects/demo",
                1_700_000_000_i64,
                1_700_000_100_i64,
                "openai"
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, tokens, metadata_json, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                "sess-scope",
                "assistant",
                json!([{"type": "text", "text": "Hello from Goose!"}]).to_string(),
                1_700_000_050_i64,
                42_i64,
                r#"{"model": "gpt-4o"}"#,
                "msg-scope"
            ],
        )
        .unwrap();
        drop(conn);

        let convs = GooseConnector
            .scan(&ScanContext::local_default(dir.path().to_path_buf(), None))
            .unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-scope"));
        // Goose derives per-session source paths as <db>/<external_id>.
        assert_eq!(convs[0].source_path, db_path.join("sess-scope"));
    }

    #[test]
    fn extract_sqlite_with_tool_calls() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessions.db");

        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO sessions (id, description, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4)",
            params!["sess1", "Tools test", 1_700_000_000, 1_700_000_100],
        )
        .unwrap();

        let content_json = json!([
            {"type": "text", "text": "Let me check that file."},
            {
                "type": "toolRequest",
                "id": "tc_1",
                "toolCall": {
                    "value": {
                        "name": "read_file",
                        "arguments": {"path": "/etc/hosts"}
                    }
                }
            }
        ]);
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "sess1",
                "assistant",
                content_json.to_string(),
                1_700_000_050,
                "msg1"
            ],
        )
        .unwrap();

        drop(conn);

        let convs = GooseConnector::extract_from_sqlite(&db_path).unwrap();
        assert_eq!(convs.len(), 1);
        let msg = &convs[0].messages[0];
        assert_eq!(msg.invocations.len(), 1);
        assert_eq!(msg.invocations[0].name, "read_file");
        assert_eq!(msg.invocations[0].call_id.as_deref(), Some("tc_1"));
    }

    #[test]
    fn extract_sqlite_reads_complete_snapshot_including_old_sessions() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessions.db");

        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();

        // Old session
        conn.execute_compat(
            "INSERT INTO sessions (id, description, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params!["old", "Old session", 1_600_000_000, 1_600_000_100],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "old",
                "user",
                r#"[{"type":"text","text":"old"}]"#,
                1_600_000_050,
                "old_msg"
            ],
        )
        .unwrap();

        // New session
        conn.execute_compat(
            "INSERT INTO sessions (id, description, created_at, updated_at) VALUES (?1, ?2, ?3, ?4)",
            params!["new", "New session", 1_700_000_000, 1_700_000_100],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content_json, created_timestamp, message_id) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "new",
                "user",
                r#"[{"type":"text","text":"new"}]"#,
                1_700_000_050,
                "new_msg"
            ],
        )
        .unwrap();

        drop(conn);

        // Filesystem commit freshness selects the store, so old activity
        // timestamps cannot hide a corrected or migrated session within it.
        let mut convs = GooseConnector::extract_from_sqlite(&db_path).unwrap();
        convs.sort_by(|left, right| left.external_id.cmp(&right.external_id));
        assert_eq!(convs.len(), 2);
        assert_eq!(convs[0].external_id.as_deref(), Some("new"));
        assert_eq!(convs[1].external_id.as_deref(), Some("old"));
    }

    #[test]
    fn extract_sqlite_empty_messages_skipped() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("sessions.db");

        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                description TEXT,
                working_dir TEXT,
                created_at INTEGER,
                updated_at INTEGER,
                provider_name TEXT,
                model_config_json TEXT,
                session_type TEXT
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content_json TEXT,
                created_timestamp INTEGER,
                tokens INTEGER,
                metadata_json TEXT,
                message_id TEXT PRIMARY KEY
            );",
        )
        .unwrap();

        // Session with no messages
        conn.execute_compat(
            "INSERT INTO sessions (id, description, created_at) VALUES (?1, ?2, ?3)",
            params!["empty", "Empty session", 1_700_000_000],
        )
        .unwrap();

        drop(conn);

        let convs = GooseConnector::extract_from_sqlite(&db_path).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn discover_source_files_includes_sqlite_and_jsonl_sources() {
        let temp = TempDir::new().unwrap();
        let sessions_root = temp.path().join("goose").join("sessions");
        fs::create_dir_all(&sessions_root).unwrap();
        let db_path = sessions_root.join("sessions.db");
        let jsonl_path = sessions_root.join("legacy.jsonl");
        fs::write(&db_path, b"not a real sqlite db").unwrap();
        fs::write(
            &jsonl_path,
            br#"{"role":"user","content":[{"type":"text","text":"hello"}],"created_at":1700000000}"#,
        )
        .unwrap();

        let root = ScanRoot::local(sessions_root.clone());
        let ctx = ScanContext::with_roots(temp.path().to_path_buf(), vec![root], None);
        let sources = GooseConnector::new()
            .discover_source_files(&ctx)
            .expect("source discovery");

        assert!(sources.iter().any(|source| {
            source.source_path == db_path
                && source.provider_slug == "goose"
                && source.role == DiscoveredSourceRole::SqliteDatabase
                && source.required_for_reconstruction
        }));
        assert!(sources.iter().any(|source| {
            source.source_path == jsonl_path
                && source.provider_slug == "goose"
                && source.role == DiscoveredSourceRole::PrimarySessionLog
                && source.required_for_reconstruction
        }));
    }

    #[test]
    fn goose_jsonl_mid_read_io_error_discards_incomplete_transcript_and_skips_corrupt_utf8() {
        use std::io::{self, BufReader, Cursor, Read};

        struct FailingReader(io::ErrorKind);
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(self.0, "simulated mid-read failure"))
            }
        }

        let prefix =
            "{\"role\":\"user\",\"content\":\"complete prefix\",\"created_at\":1700000000}\n";
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            assert!(
                parse_goose_jsonl_reader(Path::new("sess-1.jsonl"), "sess-1", reader).is_err(),
                "mid-stream {kind:?} must discard incomplete Goose JSONL session"
            );
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"\xef\xbb\xbf{\"role\":\"user\",\"content\":\"first valid\",\"created_at\":1700000000}\n",
        );
        bytes.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"\xffcorrupt\"}\n");
        bytes.extend_from_slice(
            b"{\"role\":\"assistant\",\"content\":\"second valid\",\"model\":\"claude-sonnet-4-5\",\"created_at\":1700000001}\n",
        );
        let conv =
            parse_goose_jsonl_reader(Path::new("sess-1.jsonl"), "sess-1", Cursor::new(bytes))
                .expect("corrupt UTF-8 line should be skipped");
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "first valid");
        assert_eq!(conv.messages[1].content, "second valid");
        assert_eq!(
            conv.messages[1].extra.get("model").and_then(|v| v.as_str()),
            Some("claude-sonnet-4-5")
        );
    }
}
