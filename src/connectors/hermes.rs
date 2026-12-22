//! Hermes Agent connector for SQLite session storage.
//!
//! [Hermes Agent](https://github.com/NousResearch/hermes-agent) is a
//! multi-platform coding agent (CLI, Telegram, Discord, Slack, WhatsApp,
//! Signal, Matrix, etc.) that stores sessions in SQLite.
//!
//! Reads `$HERMES_HOME/state.db` and `$HERMES_HOME/profiles/<name>/state.db`.
//! Windows defaults to `%LOCALAPPDATA%/hermes`; other platforms use `~/.hermes`.
//! `HERMES_DATA_DIR_SUFFIX` selects an alternate native home. `HERMES_SQLITE_DB` selects one database.
//!
//! Schema:
//!   `sessions`:  id (TEXT PK), source, model, title, parent_session_id,
//!                started_at (REAL), ended_at (REAL), end_reason,
//!                message_count, tool_call_count, input_tokens, output_tokens
//!   `messages`:  session_id (FK), role, content, tool_calls (JSON),
//!                tool_name, tool_call_id, reasoning, timestamp (REAL)

#![allow(
    clippy::cast_possible_truncation,
    clippy::doc_markdown,
    clippy::missing_const_for_fn
)]

mod content;
mod mirror;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;

use super::source_read::SourceFailures;
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};

use super::scan::{DiscoveredSourceFile, ScanContext, ScanRoot};
use super::sqlite_source::{SqliteSource, database_for_wal};
use super::utils::{
    dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env, path_is_excluded,
    unwrap_skill_invocations,
};
use super::{Connector, franken_detection_for_connector};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct HermesConnector;

/// Digest of everything one session's conversation is built from. See
/// [`HermesConnector::read_store`].
pub type HermesSessionDigest = [u8; 16];

/// What one read of a Hermes store covered. See [`HermesConnector::read_store`].
#[derive(Debug, Default)]
pub struct HermesStoreRead {
    /// The digest of every session read or reused, sorted, for the host to pass
    /// as `known` on its next read. `None` when this store cannot show that a
    /// message was rewritten in place; every session was then parsed.
    pub digests: Option<Vec<HermesSessionDigest>>,
    /// Sessions left unparsed because their digest was in `known`.
    pub reused: usize,
    /// Set when a session could not be read. Its digest is left out, so the
    /// next read tries it again; the other sessions were delivered.
    pub failure: Option<anyhow::Error>,
}

impl Default for HermesConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl HermesConnector {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    fn default_databases(data_dir: &Path, excluded: &[PathBuf]) -> Result<Vec<PathBuf>> {
        if let Some(db) = database_for_wal(data_dir) {
            return Ok(vec![db]);
        }
        if data_dir.extension().is_some_and(|ext| ext == "db") {
            return Ok(vec![data_dir.to_owned()]);
        }
        let stores = |home: &Path| {
            crate::hermes_roots::home_databases(home, |path| path_is_excluded(path, excluded))
        };
        if let Some(path) = env_path_nonempty("HERMES_SQLITE_DB") {
            if path.is_file() {
                return Ok(vec![path]);
            }
        } else if !data_dir.as_os_str().is_empty()
            && let Some(selected) = stores(data_dir)?
        {
            return Ok(selected);
        }
        if let Some(home) = env_path_nonempty("HERMES_HOME")
            && let Some(selected) = stores(&home)?
        {
            return Ok(selected);
        }
        for home in crate::hermes_roots::default_homes() {
            if let Some(selected) = stores(&home)? {
                return Ok(selected);
            }
        }
        Ok(Vec::new())
    }

    fn database_sources(ctx: &ScanContext) -> Result<Vec<SqliteSource>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut candidates: Vec<(ScanRoot, PathBuf)> = Vec::new();
        if ctx.use_default_detection() {
            for db in Self::default_databases(&ctx.data_dir, &excluded_paths)? {
                candidates.push((ScanRoot::local(db.clone()), db));
            }
        } else {
            for scan_root in &ctx.scan_roots {
                if let Some(db) = database_for_wal(&scan_root.path) {
                    candidates.push((scan_root.clone(), db));
                    continue;
                }
                if scan_root.path.extension().is_some_and(|ext| ext == "db") {
                    candidates.push((scan_root.clone(), scan_root.path.clone()));
                    continue;
                }
                if scan_root.origin.is_remote() && scan_root.mirrored_source_path.is_some() {
                    let databases = mirror::databases(scan_root, &excluded_paths)?;
                    candidates.extend(databases.into_iter().map(|db| (scan_root.clone(), db)));
                    continue;
                }
                for home in [&scan_root.path, &scan_root.path.join(".hermes")] {
                    if scan_root.origin.is_remote() {
                        // Remote containers retain their original selected scope.
                        candidates.push((scan_root.clone(), home.join("state.db")));
                    } else if let Some(stores) =
                        crate::hermes_roots::home_databases(home, |path| {
                            path_is_excluded(path, &excluded_paths)
                        })?
                    {
                        for db in stores {
                            candidates.push((scan_root.clone(), db));
                        }
                    }
                }
            }
        }

        let mut seen = HashSet::new();
        Ok(candidates
            .into_iter()
            .filter_map(|(root, db_path)| {
                let source = SqliteSource::new("hermes", root, db_path, &excluded_paths)?;
                (seen.insert(dedupe_path_key(&source.database.source_path))
                    && source.modified_since(ctx))
                .then_some(source)
            })
            .collect())
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(Self::database_sources(ctx)?
            .iter()
            .flat_map(|source| source.files().cloned())
            .collect())
    }

    /// Recognize the columns this reader consumes before querying histories.
    /// A readable foreign or unsupported schema is a skip; failing to inspect
    /// the schema is a real database error and must reach the scan caller.
    fn schema(conn: &Connection) -> Result<Option<HermesSchema>> {
        const TABLES: &[(&str, &str, &[&str])] = &[
            (
                "sessions",
                "PRAGMA table_info(sessions)",
                &[
                    "id",
                    "source",
                    "model",
                    "title",
                    "parent_session_id",
                    "started_at",
                    "ended_at",
                    "end_reason",
                    "message_count",
                    "tool_call_count",
                    "input_tokens",
                    "output_tokens",
                ],
            ),
            (
                "messages",
                "PRAGMA table_info(messages)",
                &[
                    "session_id",
                    "role",
                    "content",
                    "tool_calls",
                    "tool_name",
                    "tool_call_id",
                    "reasoning",
                    "timestamp",
                ],
            ),
        ];
        let tables: Vec<(String, String)> = conn
            .query_map_collect("SELECT name, type FROM sqlite_master", &[], |row| {
                Ok((row.get_typed(0)?, row.get_typed(1)?))
            })
            .context("failed to inspect Hermes SQLite schema")?;
        let mut schema = HermesSchema::default();
        for &(table, pragma, required_columns) in TABLES {
            if !tables
                .iter()
                .any(|(name, kind)| name.eq_ignore_ascii_case(table) && kind == "table")
            {
                tracing::debug!(table, "hermes sqlite: unsupported table schema");
                return Ok(None);
            }
            let columns: Vec<String> = conn
                .query_map_collect(pragma, &[], |row| row.get_typed(1))
                .with_context(|| format!("failed to inspect Hermes {table} columns"))?;
            let has = |name: &str| {
                columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            };
            for required in required_columns {
                if !has(required) {
                    tracing::debug!(
                        table,
                        column = required,
                        "hermes sqlite: unsupported table schema"
                    );
                    return Ok(None);
                }
            }
            if table == "sessions" {
                let optional = |name| if has(name) { name } else { "NULL" };
                // Only ACP persisted a workspace in model_config. Avoid returning
                // config payloads for the other surfaces.
                let acp_config = if has("model_config") {
                    "CASE WHEN source = 'acp' THEN model_config END"
                } else {
                    "NULL"
                };
                schema.session_columns = [
                    optional("cwd"),
                    acp_config,
                    optional("git_repo_root"),
                    optional("transcript_revision"),
                ]
                .join(", ");
            } else {
                schema.has_id = has("id");
                schema.has_reasoning_content = has("reasoning_content");
                // Match Hermes search's default visibility. A compacted row is
                // still searchable, while an undone turn has both flags clear.
                if has("active") {
                    schema.visibility.push_str(if has("compacted") {
                        " AND (active = 1 OR compacted = 1)"
                    } else {
                        " AND active = 1"
                    });
                }
                if has("display_kind") {
                    schema
                        .visibility
                        .push_str(" AND COALESCE(display_kind, '') <> 'hidden'");
                }
            }
        }
        Ok(Some(schema))
    }

    /// Read one local store, delivering only the sessions whose digest is not in
    /// `known`, as [`Connector::scan`] would deliver them.
    ///
    /// All of it comes from one snapshot of the database, so a digest always
    /// describes the conversation delivered with it. Unlike a scan, a store with
    /// an unsupported schema is an error: a host must not mistake it for an
    /// empty one.
    ///
    /// # Errors
    /// If the database cannot be read, or with the callback's own error. A
    /// session that cannot be read is reported in [`HermesStoreRead::failure`].
    pub fn read_store(
        database: &Path,
        known: &HashSet<HermesSessionDigest>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<HermesStoreRead> {
        Self::read_sessions(
            database,
            profile_of(database),
            Some(known),
            &|| {},
            on_conversation,
        )
    }

    /// Deliver complete sessions from one coherent database snapshot. Only the
    /// current transcript is retained while unrelated sessions are still pending.
    /// Provider activity timestamps are not commit clocks: an active session can
    /// keep its original start time while receiving new messages indefinitely.
    fn read_sessions(
        db_path: &Path,
        profile: Option<&str>,
        known: Option<&HashSet<HermesSessionDigest>>,
        tick: &dyn Fn(),
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<HermesStoreRead> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Hermes db: {}", db_path.display()))?;

        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| "failed to set busy_timeout")?;

        conn.read_transaction(|conn| {
            let Some(schema) = Self::schema(conn)? else {
                anyhow::ensure!(known.is_none(), "unsupported Hermes schema");
                return Ok(HermesStoreRead::default());
            };
            let totals = known.and_then(|_| {
                message_totals(conn, &schema).unwrap_or_else(|error| {
                    tracing::debug!(
                        "hermes sqlite: reading every session in {}: {error:#}",
                        db_path.display()
                    );
                    None
                })
            });
            let sessions: Vec<Result<HermesSession>> = conn
                .query_map_collect(
                    &format!(
                        "SELECT id, source, model, title, parent_session_id, \
                        started_at, ended_at, end_reason, \
                        message_count, tool_call_count, input_tokens, output_tokens, {} \
                     FROM sessions ORDER BY id",
                        schema.session_columns
                    ),
                    params![],
                    |row| {
                        // A bad metadata row belongs to one session, not every
                        // conversation stored in this profile.
                        let id: String = row.get_typed(0).unwrap_or_else(|_| "<invalid id>".into());
                        Ok(Self::decode_session(row)
                            .with_context(|| format!("invalid Hermes session metadata for {id}")))
                    },
                )
                .context("failed to query Hermes sessions")?;

            let mut failures = SourceFailures::default();
            let mut seen_ids = HashSet::new();
            let mut digests = totals.is_some().then(Vec::new);
            let mut reused = 0;
            for row in sessions {
                tick();
                let mut digest = None;
                let projected = row.and_then(|session| {
                    if !seen_ids.insert(session.id.clone()) {
                        return Ok(None);
                    }
                    digest = totals
                        .as_ref()
                        .and_then(|totals| session_digest(db_path, profile, &session, totals));
                    if digest
                        .is_some_and(|digest| known.is_some_and(|known| known.contains(&digest)))
                    {
                        reused += 1;
                        return Ok(None);
                    }
                    let id = session.id.clone();
                    Self::conversation_from_session(conn, db_path, profile, session, &schema)
                        .with_context(|| format!("Hermes session {id}"))
                });
                match projected {
                    // Consumer cancellation is never a source error. Stop before
                    // decoding the next transcript, even after an earlier failure.
                    Ok(Some(conversation)) => emit(conversation)?,
                    Ok(None) => {}
                    Err(error) => {
                        failures.record(db_path, error);
                        continue;
                    }
                }
                if let Some(digests) = &mut digests {
                    digests.extend(digest);
                }
            }
            if let Some(digests) = &mut digests {
                digests.sort_unstable();
            }
            Ok(HermesStoreRead {
                digests,
                reused,
                failure: failures.finish("hermes sessions").err(),
            })
        })
    }

    fn decode_session(row: &frankensqlite::Row) -> Result<HermesSession> {
        Ok(HermesSession {
            id: row.get_typed(0)?,
            source: row.get_typed(1)?,
            model: row.get_typed(2)?,
            title: row.get_typed(3)?,
            parent_session_id: row.get_typed(4)?,
            started_at: row.get_typed(5)?,
            ended_at: row.get_typed(6)?,
            end_reason: row.get_typed(7)?,
            message_count: row.get_typed(8)?,
            tool_call_count: row.get_typed(9)?,
            input_tokens: row.get_typed(10)?,
            output_tokens: row.get_typed(11)?,
            workspace: row
                .get_typed::<Option<String>>(12)?
                .filter(|cwd| !cwd.trim().is_empty())
                .or_else(|| {
                    let config = row.get_typed::<String>(13).ok()?;
                    let json: serde_json::Value = serde_json::from_str(&config).ok()?;
                    Some(json.get("cwd")?.as_str()?.to_owned()).filter(|cwd| !cwd.trim().is_empty())
                })
                .or_else(|| {
                    row.get_typed::<String>(14)
                        .ok()
                        .filter(|root| !root.trim().is_empty())
                })
                .map(PathBuf::from),
            transcript_revision: row.get_typed(15).ok(),
        })
    }

    fn conversation_from_session(
        conn: &Connection,
        db_path: &Path,
        profile: Option<&str>,
        session: HermesSession,
        schema: &HermesSchema,
    ) -> Result<Option<NormalizedConversation>> {
        let started_ms = session.started_at.and_then(real_to_millis);
        let ended_ms = session.ended_at.and_then(real_to_millis);

        let messages = Self::load_messages(conn, &session.id, session.model.as_deref(), schema)?;
        if messages.is_empty() {
            return Ok(None);
        }

        let msg_started = messages.iter().filter_map(|m| m.created_at).min();
        let msg_ended = messages.iter().filter_map(|m| m.created_at).max();

        let started_at = started_ms.or(msg_started);
        let ended_at = ended_ms.or(msg_ended).or(started_at);

        let workspace = session
            .workspace
            .or_else(|| Self::infer_workspace(&messages));

        let title = session.title.or_else(|| {
            messages
                .first()
                .filter(|m| m.role == "user")
                .and_then(|m| m.content.lines().next())
                .map(|s| s.chars().take(100).collect())
        });

        let external_id = profile.map_or_else(
            || session.id.clone(),
            |name| {
                format!(
                    "profile/{}/{}",
                    urlencoding::encode(name),
                    urlencoding::encode(&session.id)
                )
            },
        );
        let mut conversation = NormalizedConversation {
            agent_slug: "hermes".into(),
            external_id: Some(external_id),
            title,
            workspace,
            source_path: db_path.join(urlencoding::encode(&session.id).as_ref()),
            started_at,
            ended_at,
            metadata: serde_json::json!({
                "session_id": session.id,
                "source": session.source,
                "model": session.model,
                "parent_session_id": session.parent_session_id,
                "end_reason": session.end_reason,
                "message_count": session.message_count,
                "tool_call_count": session.tool_call_count,
                "input_tokens": session.input_tokens,
                "output_tokens": session.output_tokens,
            }),
            messages,
        };
        if let Some(profile) = profile {
            conversation.metadata["profile"] = serde_json::json!(profile);
        }
        Ok(Some(conversation))
    }

    /// Load and normalize messages for a session.
    fn load_messages(
        conn: &Connection,
        session_id: &str,
        session_model: Option<&str>,
        schema: &HermesSchema,
    ) -> Result<Vec<NormalizedMessage>> {
        let reasoning_content = if schema.has_reasoning_content {
            "reasoning_content"
        } else {
            "NULL"
        };
        // Native IDs preserve journal order even after clock adjustments or
        // imported timestamps. Older fixture/export schemas lack this key.
        let order = if schema.has_id { "id" } else { "timestamp" };
        let query = format!(
            "SELECT role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp, {reasoning_content} \
             FROM messages WHERE session_id = ?{visibility} ORDER BY {order} ASC",
            visibility = schema.visibility
        );
        let rows: Vec<HermesMessage> =
            conn.query_map_collect(&query, params![session_id], |row| {
                Ok(HermesMessage {
                    role: row.get_typed(0)?,
                    content: row.get_typed(1)?,
                    tool_calls: row.get_typed(2)?,
                    tool_name: row.get_typed(3)?,
                    tool_call_id: row.get_typed(4)?,
                    reasoning: row.get_typed(5)?,
                    timestamp: row.get_typed(6)?,
                    reasoning_content: row.get_typed(7)?,
                })
            })?;

        let mut messages = Vec::new();

        for row in rows {
            let role = row.role.unwrap_or_else(|| "assistant".to_string());

            // Skip session_meta records — they contain metadata, not conversation content
            if role == "session_meta" {
                continue;
            }

            let mut reasoning = row.reasoning.unwrap_or_default();
            if let Some(additional) = row.reasoning_content.filter(|text| !text.trim().is_empty())
                && additional != reasoning
            {
                if !reasoning.trim().is_empty() {
                    reasoning.push('\n');
                }
                reasoning.push_str(&additional);
            }
            let created_at = row.timestamp.and_then(real_to_millis);
            let invocations = parse_tool_calls(row.tool_calls.as_deref());
            let full_content = content::render(
                row.content.as_deref().unwrap_or_default(),
                &reasoning,
                &invocations,
            );
            if full_content.trim().is_empty() {
                continue;
            }

            let author = if role == "assistant" {
                session_model
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else if role == "tool" {
                row.tool_name.clone()
            } else {
                Some(role.clone())
            };

            let mut extra = serde_json::json!({});
            if role == "assistant"
                && let Some(ref model) = author
            {
                extra["model"] = serde_json::json!(model);
            }
            if !invocations.is_empty() {
                extra["cass"] = serde_json::json!({ "tool_call_count": invocations.len() });
            }
            if let Some(ref name) = row.tool_name {
                extra["tool_name"] = serde_json::json!(name);
            }
            if let Some(ref call_id) = row.tool_call_id {
                extra["tool_call_id"] = serde_json::json!(call_id);
            }
            if !reasoning.is_empty() {
                extra["has_reasoning"] = serde_json::json!(true);
            }

            messages.push(NormalizedMessage {
                idx: 0,
                role,
                author,
                created_at,
                content: full_content,
                extra,
                invocations,
                snippets: Vec::new(),
            });
        }

        crate::types::reindex_messages(&mut messages);
        Ok(messages)
    }

    /// Infer workspace directory from tool call content.
    ///
    /// Hermes doesn't store workspace explicitly. We look for:
    /// - `terminal` tool calls with `workdir` parameter
    /// - `read_file` / `write_file` / `patch` tool calls with file paths
    fn infer_workspace(messages: &[NormalizedMessage]) -> Option<PathBuf> {
        for msg in messages {
            for inv in &msg.invocations {
                if let Some(args) = &inv.arguments {
                    // terminal tool: look for workdir
                    if inv.name == "terminal" {
                        if let Some(wd) = args.get("workdir").and_then(|v| v.as_str()) {
                            return Some(PathBuf::from(wd));
                        }
                    }
                    // file tools: extract directory from file path
                    if matches!(inv.name.as_str(), "read_file" | "write_file" | "patch") {
                        if let Some(path) = args
                            .get("path")
                            .or_else(|| args.get("file_path"))
                            .and_then(|v| v.as_str())
                        {
                            let p = Path::new(path);
                            if p.is_absolute() {
                                return p.parent().map(Path::to_path_buf);
                            }
                        }
                    }
                }
            }
        }
        None
    }
}

impl Connector for HermesConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("hermes").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        // A WAL can appear after a prior database-only scan. The current
        // receipt format cannot certify its absence, so use the streaming
        // fallback and select complete stores by their DB/WAL freshness.
        let sources = Self::database_sources(ctx)?;
        let mut first_read_error: Option<anyhow::Error> = None;
        let mut read_failure_count = 0usize;
        for source in sources {
            ctx.tick();
            let mut callback_failed = false;
            let db_path = &source.database.source_path;
            let profile =
                profile_of(db_path).or_else(|| mirror::profile_name(&source.root, db_path));
            let result = Self::read_sessions(
                db_path,
                profile,
                None,
                &|| ctx.tick(),
                &mut |mut conversation| {
                    source.root.apply_workspace_rewrite(&mut conversation);
                    let delivered = on_conversation(conversation);
                    callback_failed = delivered.is_err();
                    delivered
                },
            );
            if let Err(error) = result.and_then(|read| read.failure.map_or(Ok(()), Err)) {
                if callback_failed {
                    return Err(error);
                }
                tracing::debug!(
                    "hermes sqlite: failed to read {}: {error}",
                    source.database.source_path.display()
                );
                read_failure_count += 1;
                if first_read_error.is_none() {
                    first_read_error = Some(error.context(format!(
                        "failed to read Hermes SQLite store: {}",
                        source.database.source_path.display()
                    )));
                }
            }
        }

        first_read_error.map_or(Ok(()), |error| {
            Err(error.context(format!(
                "hermes: failed to read {read_failure_count} selected SQLite store(s)"
            )))
        })
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            convs.push(conv);
            Ok(())
        })?;
        Ok(convs)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

// ---------------------------------------------------------------------------
// Private types
// ---------------------------------------------------------------------------

struct HermesSession {
    id: String,
    source: Option<String>,
    model: Option<String>,
    title: Option<String>,
    parent_session_id: Option<String>,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    end_reason: Option<String>,
    message_count: Option<i64>,
    tool_call_count: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    workspace: Option<PathBuf>,
    transcript_revision: Option<i64>,
}

#[derive(Default)]
struct HermesSchema {
    /// The optional session columns, `NULL` where this store lacks one.
    session_columns: String,
    has_id: bool,
    has_reasoning_content: bool,
    visibility: String,
}

struct HermesMessage {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<String>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    reasoning: Option<String>,
    timestamp: Option<f64>,
    reasoning_content: Option<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The profile whose own store this is, or `None` for a home's default store.
fn profile_of(db_path: &Path) -> Option<&str> {
    let directory = db_path.parent()?;
    let is_profile =
        db_path.file_name()? == "state.db" && directory.parent()?.file_name()? == "profiles";
    is_profile
        .then(|| directory.file_name()?.to_str())
        .flatten()
}

/// What shows that a session's messages changed, without reading them: totals of
/// the messages a conversation is built from, by session. `None` if this store
/// cannot show that a message was rewritten in place.
///
/// Adding, deleting, hiding or restoring a message moves these totals, and so
/// does a changed timestamp. A rewrite moves none of them. Hermes counts those in
/// `sessions.transcript_revision` through a trigger, which must cover every
/// column read here. It adds the column before the trigger, so the column alone
/// proves nothing.
fn message_totals(
    conn: &Connection,
    schema: &HermesSchema,
) -> Result<Option<HashMap<String, serde_json::Value>>> {
    let triggers: Vec<String> = conn
        .query_map_collect(
            "SELECT sql FROM sqlite_master \
             WHERE type = 'trigger' AND name = 'messages_transcript_revision_update'",
            &[],
            |row| row.get_typed(0),
        )
        .context("failed to query Hermes triggers")?;
    let covered: HashSet<&str> = triggers
        .first()
        .and_then(|sql| sql.split("BEGIN").next())
        .unwrap_or_default()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .collect();
    let rewrites_counted = [
        "role",
        "content",
        "tool_calls",
        "tool_call_id",
        "tool_name",
        "reasoning",
    ]
    .into_iter()
    .chain(schema.has_reasoning_content.then_some("reasoning_content"))
    .all(|column| covered.contains(column));
    if !rewrites_counted || !schema.has_id {
        return Ok(None);
    }
    let totals: Vec<(String, serde_json::Value)> = conn
        .query_map_collect(
            &format!(
                "SELECT session_id, COUNT(*), MAX(id), SUM(id), \
                        MIN(CAST(timestamp AS REAL)), MAX(CAST(timestamp AS REAL)), \
                        SUM(CAST(timestamp AS REAL)) \
                 FROM messages WHERE session_id IS NOT NULL{} GROUP BY session_id",
                schema.visibility
            ),
            &[],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    serde_json::json!([
                        row.get_typed::<i64>(1)?,
                        row.get_typed::<i64>(2)?,
                        row.get_typed::<i64>(3)?,
                        row.get_typed::<Option<f64>>(4)?,
                        row.get_typed::<Option<f64>>(5)?,
                        row.get_typed::<Option<f64>>(6)?,
                    ]),
                ))
            },
        )
        .context("failed to total Hermes messages")?;
    Ok(Some(totals.into_iter().collect()))
}

/// Digest the database path, its profile and every session column that reaches
/// the conversation, with the state of the session's messages. `None` for a
/// session whose rewrites are not counted.
fn session_digest(
    db_path: &Path,
    profile: Option<&str>,
    session: &HermesSession,
    totals: &HashMap<String, serde_json::Value>,
) -> Option<HermesSessionDigest> {
    let fields = serde_json::json!([
        profile,
        session.id,
        session.source,
        session.model,
        session.title,
        session.parent_session_id,
        session.started_at,
        session.ended_at,
        session.end_reason,
        session.message_count,
        session.tool_call_count,
        session.input_tokens,
        session.output_tokens,
        session.transcript_revision?,
        totals.get(&session.id),
    ]);
    let mut hasher = blake3::Hasher::new();
    // A path cannot hold a NUL, so the parts cannot run together.
    hasher.update(db_path.as_os_str().as_encoded_bytes());
    hasher.update(&[0]);
    if let Some(workspace) = &session.workspace {
        hasher.update(workspace.as_os_str().as_encoded_bytes());
    }
    hasher.update(&[0]);
    hasher.update(fields.to_string().as_bytes());
    let mut digest = HermesSessionDigest::default();
    hasher.finalize_xof().fill(&mut digest);
    Some(digest)
}

/// Convert a REAL unix timestamp (seconds, possibly fractional) to milliseconds.
fn real_to_millis(val: f64) -> Option<i64> {
    if val.is_nan() || val.is_infinite() || val <= 0.0 {
        return None;
    }
    // Hermes timestamps are REAL unix seconds (e.g. 1700000000.123)
    if (1_000_000_000.0..10_000_000_000.0).contains(&val) {
        Some((val * 1000.0) as i64)
    } else if val >= 10_000_000_000.0 {
        // Already milliseconds
        Some(val as i64)
    } else {
        None
    }
}

/// Parse the `tool_calls` JSON column into normalized invocations.
///
/// Native calls retain the OpenAI `{id, function: {name, arguments}}`
/// envelope. Older exports also carry flat `{name, arguments}` records.
fn parse_tool_calls(json_str: Option<&str>) -> Vec<NormalizedInvocation> {
    let Some(json_str) = json_str else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) else {
        return Vec::new();
    };

    let mut invocations: Vec<_> = arr
        .into_iter()
        .filter_map(|obj| {
            let function = obj
                .get("function")
                .filter(|value| value.is_object())
                .unwrap_or(&obj);
            let name = function.get("name")?.as_str()?.trim();
            if name.is_empty() {
                return None;
            }
            let arguments = function.get("arguments").map(|value| {
                value
                    .as_str()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or_else(|| value.clone())
            });
            Some(NormalizedInvocation {
                kind: "tool".into(),
                name: name.to_owned(),
                raw_name: None,
                call_id: obj.get("id").and_then(|v| v.as_str()).map(String::from),
                arguments,
            })
        })
        .collect();
    unwrap_skill_invocations(&mut invocations);
    invocations
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::DiscoveredSourceRole;

    #[test]
    fn default_detection_scopes_sqlite_to_data_dir() {
        // A state.db under data_dir must scope the default-detection scan
        // to THIS store; the machine's real Hermes store must not leak
        // additional conversations into the result.
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("state.db");
        let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                source TEXT,
                model TEXT,
                title TEXT,
                parent_session_id TEXT,
                started_at REAL,
                ended_at REAL,
                end_reason TEXT,
                message_count INTEGER,
                tool_call_count INTEGER,
                input_tokens INTEGER,
                output_tokens INTEGER
            );
            CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                content TEXT,
                tool_calls TEXT,
                tool_name TEXT,
                tool_call_id TEXT,
                reasoning TEXT,
                timestamp REAL
            );",
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO sessions (id, source, model, title, parent_session_id, started_at, ended_at, end_reason, message_count, tool_call_count, input_tokens, output_tokens) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                "sess-scope",
                "cli",
                "hermes-model",
                "Scoped session",
                Option::<String>::None,
                1_700_000_000.0_f64,
                1_700_000_100.0_f64,
                "completed",
                1_i64,
                0_i64,
                10_i64,
                5_i64
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                "sess-scope",
                "user",
                "Hello Hermes",
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                1_700_000_010.0_f64
            ],
        )
        .unwrap();
        drop(conn);

        let convs = HermesConnector
            .scan(&ScanContext::local_default(tmp.path().to_path_buf(), None))
            .unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-scope"));
        // Hermes derives per-session source paths as <db>/<external_id>.
        assert_eq!(convs[0].source_path, db_path.join("sess-scope"));
    }

    #[test]
    fn real_to_millis_converts_epoch_seconds() {
        assert_eq!(real_to_millis(1_700_000_000.0), Some(1_700_000_000_000));
        assert_eq!(real_to_millis(1_700_000_000.123), Some(1_700_000_000_123));
    }

    #[test]
    fn real_to_millis_passes_through_epoch_millis() {
        assert_eq!(real_to_millis(1_700_000_000_000.0), Some(1_700_000_000_000));
    }

    #[test]
    fn real_to_millis_rejects_invalid() {
        assert_eq!(real_to_millis(f64::NAN), None);
        assert_eq!(real_to_millis(f64::INFINITY), None);
        assert_eq!(real_to_millis(0.0), None);
        assert_eq!(real_to_millis(-1.0), None);
    }

    #[test]
    fn parse_tool_calls_extracts_invocations() {
        let json = r#"[{"name":"terminal","arguments":{"command":"ls","workdir":"/tmp"}},{"name":"read_file","arguments":{"path":"/etc/hosts"}}]"#;
        let invocations = parse_tool_calls(Some(json));
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[0].name, "terminal");
        assert_eq!(invocations[1].name, "read_file");
    }

    #[test]
    fn parse_tool_calls_handles_empty_and_null() {
        assert!(parse_tool_calls(None).is_empty());
        assert!(parse_tool_calls(Some("[]")).is_empty());
        assert!(parse_tool_calls(Some("not json")).is_empty());
    }

    #[test]
    fn infer_workspace_from_terminal_workdir() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "assistant".into(),
            author: None,
            created_at: None,
            content: String::new(),
            extra: serde_json::json!({}),
            snippets: Vec::new(),
            invocations: vec![NormalizedInvocation {
                kind: "tool".into(),
                name: "terminal".into(),
                raw_name: None,
                call_id: None,
                arguments: Some(
                    serde_json::json!({"command": "ls", "workdir": "/home/user/project"}),
                ),
            }],
        }];
        assert_eq!(
            HermesConnector::infer_workspace(&messages),
            Some(PathBuf::from("/home/user/project"))
        );
    }

    #[test]
    fn infer_workspace_from_file_path() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "assistant".into(),
            author: None,
            created_at: None,
            content: String::new(),
            extra: serde_json::json!({}),
            snippets: Vec::new(),
            invocations: vec![NormalizedInvocation {
                kind: "tool".into(),
                name: "write_file".into(),
                raw_name: None,
                call_id: None,
                arguments: Some(serde_json::json!({"path": "/home/user/project/src/main.rs"})),
            }],
        }];
        assert_eq!(
            HermesConnector::infer_workspace(&messages),
            Some(PathBuf::from("/home/user/project/src"))
        );
    }

    #[test]
    fn discover_source_files_includes_state_db_candidates() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let hermes_root = temp.path().join("hermes-home");
        let nested_root = temp.path().join("nested-home");
        std::fs::create_dir_all(&hermes_root).expect("hermes root");
        std::fs::create_dir_all(nested_root.join(".hermes")).expect("nested hermes root");
        let direct_db = hermes_root.join("state.db");
        let nested_db = nested_root.join(".hermes/state.db");
        std::fs::write(&direct_db, b"not a real sqlite db").expect("direct db");
        std::fs::write(&nested_db, b"not a real sqlite db").expect("nested db");

        let roots = vec![
            ScanRoot::local(hermes_root.clone()),
            ScanRoot::local(nested_root.clone()),
        ];
        let ctx = ScanContext::with_roots(temp.path().to_path_buf(), roots, None);
        let sources = HermesConnector::new()
            .discover_source_files(&ctx)
            .expect("source discovery");
        let mut paths = sources
            .iter()
            .map(|source| source.source_path.clone())
            .collect::<Vec<_>>();
        paths.sort();

        assert_eq!(paths, vec![direct_db, nested_db]);
        assert!(sources.iter().all(|source| {
            source.provider_slug == "hermes"
                && source.role == DiscoveredSourceRole::SqliteDatabase
                && source.required_for_reconstruction
        }));
    }
}
