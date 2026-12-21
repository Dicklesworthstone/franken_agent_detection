//! Hermes Agent connector for SQLite session storage.
//!
//! [Hermes Agent](https://github.com/NousResearch/hermes-agent) is a
//! multi-platform coding agent (CLI, Telegram, Discord, Slack, WhatsApp,
//! Signal, Matrix, etc.) that stores sessions in SQLite.
//!
//! Database location: `$HERMES_HOME/state.db` (defaults to `~/.hermes/state.db`).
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

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;

use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};

use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::utils::env_path_nonempty;
use super::{Connector, franken_detection_for_connector};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct HermesConnector;

/// Digest of everything one session's conversation is built from. See
/// [`HermesConnector::read_store`].
pub type HermesSessionDigest = [u8; 16];

/// One read of a Hermes store. See [`HermesConnector::read_store`].
#[derive(Debug)]
pub struct HermesStoreRead {
    /// The sessions the host did not already hold, parsed.
    pub conversations: Vec<NormalizedConversation>,
    /// Every session's digest, sorted, for the host to pass as `known` on its
    /// next read. `None` when this store's schema cannot show that a message
    /// was rewritten in place; every session was then parsed.
    pub digests: Option<Vec<HermesSessionDigest>>,
    /// Sessions left unparsed because their digest was in `known`.
    pub reused: usize,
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

    /// Locate the Hermes SQLite database.
    ///
    /// Resolution order:
    /// 1. `HERMES_SQLITE_DB` env — explicit path to the database file
    /// 2. `HERMES_HOME` env — `$HERMES_HOME/state.db`
    /// 3. Default: `~/.hermes/state.db`
    fn sqlite_db_path() -> Option<PathBuf> {
        if let Some(p) = env_path_nonempty("HERMES_SQLITE_DB") {
            if p.is_file() {
                return Some(p);
            }
        }

        if let Ok(home) = dotenvy::var("HERMES_HOME") {
            let home = home.trim().to_string();
            if !home.is_empty() {
                let db = PathBuf::from(&home).join("state.db");
                if db.is_file() {
                    return Some(db);
                }
            }
        }

        if let Some(home) = dirs::home_dir() {
            let db = home.join(".hermes").join("state.db");
            if db.is_file() {
                return Some(db);
            }
        }

        None
    }

    fn discover_sources(ctx: &ScanContext) -> Vec<DiscoveredSourceFile> {
        let mut candidates: Vec<(ScanRoot, PathBuf)> = Vec::new();
        if ctx.data_dir.extension().is_some_and(|ext| ext == "db") {
            let root = ScanRoot::local(ctx.data_dir.clone());
            candidates.push((root, ctx.data_dir.clone()));
        } else if ctx.use_default_detection() {
            // Mirrors scan(): a state.db under data_dir scopes discovery to
            // it; only otherwise probe the system store.
            // HERMES_SQLITE_DB keeps precedence.
            let candidate = (!ctx.data_dir.as_os_str().is_empty())
                .then(|| ctx.data_dir.join("state.db"))
                .filter(|p| p.is_file());
            if let Some(db) = candidate.filter(|_| env_path_nonempty("HERMES_SQLITE_DB").is_none())
            {
                candidates.push((ScanRoot::local(db.clone()), db));
            } else if let Some(db) = Self::sqlite_db_path() {
                let root = ScanRoot::local(db.clone());
                candidates.push((root, db));
            }
        } else {
            if !ctx.data_dir.as_os_str().is_empty() {
                let root = ScanRoot::local(ctx.data_dir.clone());
                let db_path = root.path.join("state.db");
                candidates.push((root, db_path));
            }
            for scan_root in &ctx.scan_roots {
                if scan_root.path.extension().is_some_and(|ext| ext == "db") {
                    candidates.push((scan_root.clone(), scan_root.path.clone()));
                }
                candidates.push((scan_root.clone(), scan_root.path.join("state.db")));
                candidates.push((scan_root.clone(), scan_root.path.join(".hermes/state.db")));
            }
        }

        let mut seen = HashSet::new();
        candidates
            .into_iter()
            .filter(|(_, db_path)| db_path.is_file())
            .filter(|(_, db_path)| seen.insert(db_path.clone()))
            .map(|(root, db_path)| {
                DiscoveredSourceFile::new(
                    "hermes",
                    &root,
                    db_path,
                    DiscoveredSourceRole::SqliteDatabase,
                    true,
                )
                .with_fs_metadata()
            })
            .collect()
    }

    /// Read one store, parsing only the sessions whose digest is not in `known`.
    ///
    /// Unlike [`Connector::scan`], a store that cannot be read is an error, so
    /// a host never mistakes a failed read for an empty store. The digests are
    /// taken before any message is read: a write during the read leaves the
    /// session it touched looking changed next time, never unchanged.
    ///
    /// # Errors
    /// If the database cannot be opened or a session cannot be read.
    pub fn read_store(
        database: &Path,
        known: &HashSet<HermesSessionDigest>,
    ) -> Result<HermesStoreRead> {
        Self::read_sessions(database, None, Some(known))
    }

    /// Extract sessions from the Hermes SQLite database.
    fn read_sessions(
        db_path: &Path,
        since_ts: Option<i64>,
        known: Option<&HashSet<HermesSessionDigest>>,
    ) -> Result<HermesStoreRead> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Hermes db: {}", db_path.display()))?;

        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| "failed to set busy_timeout")?;

        // Before the sessions and messages themselves; see `read_store`.
        let transcripts = known.and_then(|_| {
            transcript_states(&conn)
                .inspect_err(|error| {
                    tracing::debug!(
                        "hermes sqlite: reading every session in {}: {error:#}",
                        db_path.display()
                    );
                })
                .ok()
        });
        let mut digests = transcripts.is_some().then(Vec::new);
        let mut reused = 0;

        let mut convs = Vec::new();
        let mut seen_ids = HashSet::new();

        for session in Self::load_sessions(&conn)? {
            if !seen_ids.insert(session.id.clone()) {
                continue;
            }

            // A session created since the states were taken has none: parse it,
            // and leave it out of the digests so the next read does too.
            if let (Some(transcripts), Some(digests)) = (&transcripts, &mut digests)
                && let Some(transcript) = transcripts.get(&session.id)
            {
                let digest = session_digest(db_path, &session, transcript);
                digests.push(digest);
                if known.is_some_and(|known| known.contains(&digest)) {
                    reused += 1;
                    continue;
                }
            }

            let started_ms = session.started_at.and_then(real_to_millis);
            let ended_ms = session.ended_at.and_then(real_to_millis);

            if let Some(since) = since_ts {
                let latest = ended_ms.or(started_ms).unwrap_or(0);
                if latest < since {
                    continue;
                }
            }

            let messages = Self::load_messages(&conn, &session.id)?;
            if messages.is_empty() {
                continue;
            }

            let msg_started = messages.iter().filter_map(|m| m.created_at).min();
            let msg_ended = messages.iter().filter_map(|m| m.created_at).max();

            let started_at = started_ms.or(msg_started);
            let ended_at = ended_ms.or(msg_ended).or(started_at);

            // Infer workspace from tool calls (terminal workdir, file paths)
            let workspace = Self::infer_workspace(&messages);

            let title = session.title.or_else(|| {
                messages
                    .first()
                    .filter(|m| m.role == "user")
                    .and_then(|m| m.content.lines().next())
                    .map(|s| s.chars().take(100).collect())
            });

            convs.push(NormalizedConversation {
                agent_slug: "hermes".into(),
                external_id: Some(session.id.clone()),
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
            });
        }

        if let Some(digests) = &mut digests {
            digests.sort_unstable();
        }
        Ok(HermesStoreRead {
            conversations: convs,
            digests,
            reused,
        })
    }

    fn load_sessions(conn: &Connection) -> Result<Vec<HermesSession>> {
        conn.query_map_collect(
            "SELECT id, source, model, title, parent_session_id, \
                    started_at, ended_at, end_reason, \
                    message_count, tool_call_count, input_tokens, output_tokens \
             FROM sessions",
            params![],
            |row| {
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
                })
            },
        )
        .with_context(|| "failed to query Hermes sessions")
    }

    /// Load and normalize messages for a session.
    fn load_messages(conn: &Connection, session_id: &str) -> Result<Vec<NormalizedMessage>> {
        let rows: Vec<HermesMessage> = conn.query_map_collect(
            "SELECT role, content, tool_calls, tool_name, tool_call_id, reasoning, timestamp \
             FROM messages WHERE session_id = ? ORDER BY timestamp ASC",
            params![session_id],
            |row| {
                Ok(HermesMessage {
                    role: row.get_typed(0)?,
                    content: row.get_typed(1)?,
                    tool_calls: row.get_typed(2)?,
                    tool_name: row.get_typed(3)?,
                    tool_call_id: row.get_typed(4)?,
                    reasoning: row.get_typed(5)?,
                    timestamp: row.get_typed(6)?,
                })
            },
        )?;

        let mut messages = Vec::new();

        for row in rows {
            let role = row.role.unwrap_or_else(|| "assistant".to_string());

            // Skip session_meta records — they contain metadata, not conversation content
            if role == "session_meta" {
                continue;
            }

            let content = row.content.unwrap_or_default();
            let reasoning = row.reasoning.unwrap_or_default();

            // Combine content and reasoning if both present
            let full_content = if reasoning.is_empty() {
                content.clone()
            } else if content.is_empty() {
                reasoning.clone()
            } else {
                format!("{content}\n\n[reasoning]\n{reasoning}")
            };

            if full_content.trim().is_empty() && row.tool_calls.is_none() {
                continue;
            }

            let created_at = row.timestamp.and_then(real_to_millis);
            let invocations = parse_tool_calls(row.tool_calls.as_deref());

            let author = if role == "assistant" {
                None // model info is at session level, not message level
            } else if role == "tool" {
                row.tool_name.clone()
            } else {
                Some(role.clone())
            };

            let mut extra = serde_json::json!({});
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

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut db_paths: Vec<PathBuf> = Vec::new();
        if ctx.data_dir.extension().is_some_and(|ext| ext == "db") {
            db_paths.push(ctx.data_dir.clone());
        } else if ctx.use_default_detection() {
            // A state.db under data_dir scopes the scan to it; only
            // otherwise probe the system store. Probing both leaked the
            // machine's real sessions into scoped fixture/mirror scans.
            // HERMES_SQLITE_DB keeps precedence.
            let candidate = (!ctx.data_dir.as_os_str().is_empty())
                .then(|| ctx.data_dir.join("state.db"))
                .filter(|p| p.is_file());
            if let Some(db) = candidate.filter(|_| env_path_nonempty("HERMES_SQLITE_DB").is_none())
            {
                db_paths.push(db);
            } else if let Some(db) = Self::sqlite_db_path() {
                db_paths.push(db);
            }
        } else {
            if !ctx.data_dir.as_os_str().is_empty() {
                db_paths.push(ctx.data_dir.join("state.db"));
            }
            for scan_root in &ctx.scan_roots {
                if scan_root.path.extension().is_some_and(|ext| ext == "db") {
                    db_paths.push(scan_root.path.clone());
                }
                db_paths.push(scan_root.path.join("state.db"));
                db_paths.push(scan_root.path.join(".hermes/state.db"));
            }
        }

        {
            let mut seen = HashSet::new();
            db_paths.retain(|p| seen.insert(p.clone()));
        }

        let mut convs = Vec::new();

        for db in db_paths {
            if !db.exists() {
                continue;
            }
            match Self::read_sessions(&db, ctx.since_ts, None) {
                Ok(read) => {
                    tracing::debug!(
                        "hermes sqlite: found {} sessions in {}",
                        read.conversations.len(),
                        db.display()
                    );
                    convs.extend(read.conversations);
                }
                Err(e) => {
                    tracing::debug!("hermes sqlite: failed to read {}: {e}", db.display());
                }
            }
        }

        Ok(convs)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(Self::discover_sources(ctx))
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
}

struct HermesMessage {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<String>,
    tool_name: Option<String>,
    tool_call_id: Option<String>,
    reasoning: Option<String>,
    timestamp: Option<f64>,
}

/// What shows that a session's messages changed, without reading them.
struct TranscriptState {
    revision: i64,
    /// Absent for a session with no messages.
    messages: Option<MessageTotals>,
}

struct MessageTotals {
    count: i64,
    last_id: i64,
    first_at: Option<f64>,
    last_at: Option<f64>,
    timestamps: Option<f64>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Read every session's [`TranscriptState`], or fail if this store cannot show
/// that a message was rewritten in place.
///
/// An added or deleted message moves its session's row count or highest id
/// (`AUTOINCREMENT` never reuses one). A rewrite moves neither: Hermes counts
/// those in `sessions.transcript_revision`, through a trigger on every message
/// column read here except the timestamp, whose total is taken instead. Hermes
/// adds the column before the trigger, so the column alone proves nothing.
fn transcript_states(conn: &Connection) -> Result<HashMap<String, TranscriptState>> {
    let triggers: Vec<String> = conn
        .query_map_collect(
            "SELECT name FROM sqlite_master \
             WHERE type = 'trigger' AND name = 'messages_transcript_revision_update'",
            params![],
            |row| row.get_typed(0),
        )
        .context("failed to query Hermes triggers")?;
    anyhow::ensure!(
        !triggers.is_empty(),
        "this Hermes schema does not count rewritten messages"
    );
    let revisions: Vec<(String, i64)> = conn
        .query_map_collect(
            "SELECT id, transcript_revision FROM sessions",
            params![],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .context("failed to query Hermes transcript revisions")?;
    let mut totals: HashMap<String, MessageTotals> = conn
        .query_map_collect(
            "SELECT session_id, COUNT(*), MAX(id), \
                    MIN(timestamp), MAX(timestamp), SUM(timestamp) \
             FROM messages GROUP BY session_id",
            params![],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    MessageTotals {
                        count: row.get_typed(1)?,
                        last_id: row.get_typed(2)?,
                        first_at: row.get_typed(3)?,
                        last_at: row.get_typed(4)?,
                        timestamps: row.get_typed(5)?,
                    },
                ))
            },
        )
        .context("failed to query Hermes message totals")?
        .into_iter()
        .collect();
    Ok(revisions
        .into_iter()
        .map(|(id, revision)| {
            let messages = totals.remove(&id);
            (id, TranscriptState { revision, messages })
        })
        .collect())
}

/// Digest the database path and every session column that reaches the
/// conversation, with the state of its messages.
fn session_digest(
    db_path: &Path,
    session: &HermesSession,
    transcript: &TranscriptState,
) -> HermesSessionDigest {
    let messages = transcript.messages.as_ref().map(|totals| {
        serde_json::json!([
            totals.count,
            totals.last_id,
            totals.first_at,
            totals.last_at,
            totals.timestamps,
        ])
    });
    let fields = serde_json::json!([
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
        transcript.revision,
        messages,
    ]);
    let mut hasher = blake3::Hasher::new();
    hasher.update(db_path.as_os_str().as_encoded_bytes());
    // A path cannot hold a NUL, so the two parts cannot run together.
    hasher.update(&[0]);
    hasher.update(fields.to_string().as_bytes());
    let mut digest = HermesSessionDigest::default();
    hasher.finalize_xof().fill(&mut digest);
    digest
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
/// Hermes stores tool calls as a JSON array of `{name, arguments}` objects.
fn parse_tool_calls(json_str: Option<&str>) -> Vec<NormalizedInvocation> {
    let Some(json_str) = json_str else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(json_str) else {
        return Vec::new();
    };

    arr.into_iter()
        .filter_map(|obj| {
            let name = obj.get("name")?.as_str()?.to_string();
            let arguments = obj.get("arguments").cloned();
            Some(NormalizedInvocation {
                kind: "tool".into(),
                name,
                raw_name: None,
                call_id: obj.get("id").and_then(|v| v.as_str()).map(String::from),
                arguments,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// A store as Hermes writes it: `a` holds two messages, `b` one, and
    /// `empty` none.
    fn revisioned_store(path: &Path) -> Connection {
        let conn = Connection::open(path.to_string_lossy().as_ref()).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
                parent_session_id TEXT, started_at REAL, ended_at REAL, end_reason TEXT,
                message_count INTEGER, tool_call_count INTEGER,
                input_tokens INTEGER, output_tokens INTEGER,
                transcript_revision INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, role TEXT,
                content TEXT, tool_calls TEXT, tool_name TEXT, tool_call_id TEXT,
                reasoning TEXT, timestamp REAL
            );
            CREATE TRIGGER messages_transcript_revision_update
            AFTER UPDATE OF role, content, tool_calls, tool_call_id, tool_name, reasoning
            ON messages
            BEGIN
                UPDATE sessions SET transcript_revision = transcript_revision + 1
                WHERE id = new.session_id;
            END;
            INSERT INTO sessions (id, title, started_at) VALUES
                ('a', 'First', 1700000000.0),
                ('b', 'Second', 1700000100.0),
                ('empty', NULL, 1700000200.0);
            INSERT INTO messages (session_id, role, content, timestamp) VALUES
                ('a', 'user', 'alpha one', 1700000001.0),
                ('a', 'assistant', 'alpha two', 1700000002.0),
                ('b', 'user', 'beta one', 1700000101.0);",
        )
        .unwrap();
        conn
    }

    /// The ids parsed, the number reused, and the digests for the next read.
    fn read(
        path: &Path,
        known: &HashSet<HermesSessionDigest>,
    ) -> (Vec<String>, usize, HashSet<HermesSessionDigest>) {
        let read = HermesConnector::read_store(path, known).unwrap();
        let mut parsed: Vec<_> = read
            .conversations
            .into_iter()
            .map(|conversation| conversation.external_id.unwrap())
            .collect();
        parsed.sort();
        let digests = read.digests.expect("this schema supports reuse");
        (parsed, read.reused, digests.into_iter().collect())
    }

    #[test]
    fn read_store_parses_only_the_sessions_that_changed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        let conn = revisioned_store(&path);

        let (parsed, reused, mut known) = read(&path, &HashSet::new());
        assert_eq!((parsed, reused), (vec!["a".to_owned(), "b".to_owned()], 0));
        assert_eq!(known.len(), 3);
        assert_eq!(read(&path, &known), (Vec::new(), 3, known.clone()));

        // Each of these changes session `a`, and the next read must see it.
        for change in [
            "INSERT INTO messages (session_id, role, content, timestamp) \
             VALUES ('a', 'user', 'alpha three', 1700000003.0)",
            "DELETE FROM messages WHERE content = 'alpha two'",
            "UPDATE messages SET content = 'redacted' WHERE content = 'alpha one'",
            "UPDATE messages SET timestamp = 1700000002.5 WHERE content = 'redacted'",
            "UPDATE sessions SET title = 'Renamed' WHERE id = 'a'",
            "UPDATE sessions SET ended_at = 1700000050.0 WHERE id = 'a'",
        ] {
            conn.execute(change).unwrap();
            let (parsed, reused, digests) = read(&path, &known);
            assert_eq!((parsed, reused), (vec!["a".to_owned()], 2), "{change}");
            known = digests;
        }

        // A deleted session is simply gone from the next set of digests.
        conn.execute_batch(
            "DELETE FROM messages WHERE session_id = 'b'; DELETE FROM sessions WHERE id = 'b';",
        )
        .unwrap();
        let (parsed, reused, digests) = read(&path, &known);
        assert_eq!((parsed, reused, digests.len()), (Vec::new(), 2, 2));
        assert!(digests.is_subset(&known));
    }

    /// The column alone does not show that anything maintains it.
    #[test]
    fn read_store_parses_everything_without_the_rewrite_trigger() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        let conn = revisioned_store(&path);
        let (_, _, known) = read(&path, &HashSet::new());
        conn.execute("DROP TRIGGER messages_transcript_revision_update")
            .unwrap();

        let read = HermesConnector::read_store(&path, &known).unwrap();
        assert_eq!(read.conversations.len(), 2);
        assert_eq!(read.reused, 0);
        assert!(read.digests.is_none());
    }

    #[test]
    fn read_store_reports_a_store_it_cannot_read() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("state.db");
        std::fs::write(&path, b"not a real sqlite db").unwrap();
        HermesConnector::read_store(&path, &HashSet::new()).unwrap_err();
        // The plain scan keeps skipping it.
        let ctx = ScanContext::local_default(path, None);
        assert!(HermesConnector.scan(&ctx).unwrap().is_empty());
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
