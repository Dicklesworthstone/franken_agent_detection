//! Connector for Charm's Crush AI coding agent sessions.
//!
//! Crush stores session data in `SQLite` databases:
//!   - Global:      `~/.crush/crush.db`
//!   - Per-project: `.crush/crush.db` within project directories
//!
//! Schema:
//!   - `sessions` (`id`, `title`, `prompt_tokens`, `completion_tokens`, `cost`)
//!   - `messages` (`session_id` FK, `role`, `parts` JSON, `created_at` seconds, `model`, `provider`)
//!
//! Native `parts` entries wrap their payload in `{"type": ..., "data": {...}}`.
//! Readable text, reasoning and tool activity are retained in their saved order;
//! legacy flat parts remain supported.
//!
//! **NOTE:** This connector uses `frankensqlite`. See AGENTS.md RULE 2.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;

use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use serde_json::Value;

use super::scan::{DiscoveredSourceFile, ScanContext, ScanRoot};
use super::sqlite_source::{SqliteSource, database_for_wal};
use super::utils::{dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env};
use super::{
    Connector, franken_detection_for_connector, parse_timestamp, unwrap_skill_invocations,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct CrushConnector;

impl Default for CrushConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CrushConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Locate the global Crush database at `~/.crush/crush.db`.
    fn global_db_path() -> Option<PathBuf> {
        if let Some(p) = env_path_nonempty("CRUSH_SQLITE_DB") {
            if p.is_file() {
                return Some(p);
            }
        }

        let db = dirs::home_dir()?.join(".crush").join("crush.db");
        if db.is_file() { Some(db) } else { None }
    }

    /// Keep one committed snapshot while delivering each complete session
    /// before loading the next one's messages. Only the session ID inventory
    /// and one history are retained, and consumer cancellation stops reads.
    fn stream_from_sqlite(
        db_path: &Path,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Crush db: {}", db_path.display()))?;
        conn.execute("PRAGMA busy_timeout = 5000;")
            .context("failed to set busy_timeout")?;

        conn.read_transaction(|conn| {
            let Some(message_query) = Self::message_query(conn)? else {
                return Ok(());
            };
            let session_ids: Vec<String> = conn
                .query_map_collect("SELECT id FROM sessions ORDER BY id", &[], |row| {
                    row.get_typed(0)
                })
                .context("failed to query Crush sessions")?;
            let mut seen_ids = HashSet::new();
            for session_id in session_ids {
                if !seen_ids.insert(session_id.clone()) {
                    continue;
                }
                let rows: Vec<CrushRow> = conn
                    .query_map_collect(&message_query, params![session_id.as_str()], |row| {
                        Ok(CrushRow {
                            session_id: row.get_typed(0)?,
                            title: row.get_typed(1)?,
                            prompt_tokens: row.get_typed(2)?,
                            completion_tokens: row.get_typed(3)?,
                            cost: row.get_typed(4)?,
                            role: row.get_typed(5)?,
                            parts_json: row.get_typed(6)?,
                            created_at: row.get_typed(7)?,
                            model: row.get_typed(8)?,
                            provider: row.get_typed(9)?,
                        })
                    })
                    .with_context(|| format!("failed to query Crush session {session_id}"))?;
                let conversations = group_rows_into_conversations(&rows, db_path);
                drop(rows);
                for conversation in conversations {
                    on_conversation(conversation)?;
                }
            }
            Ok(())
        })
    }

    /// Foreign and unsupported schemas are intentional skips; failures to
    /// inspect or read an admitted database must reach the caller.
    fn message_query(conn: &Connection) -> Result<Option<String>> {
        const TABLES: &[(&str, &str, &[&str])] = &[
            (
                "sessions",
                "PRAGMA table_info(sessions)",
                &["id", "title", "prompt_tokens", "completion_tokens", "cost"],
            ),
            (
                "messages",
                "PRAGMA table_info(messages)",
                &["session_id", "role", "parts", "created_at", "model"],
            ),
        ];
        let tables: Vec<(String, String)> = conn
            .query_map_collect("SELECT name, type FROM sqlite_master", &[], |row| {
                Ok((row.get_typed(0)?, row.get_typed(1)?))
            })
            .context("failed to inspect Crush SQLite schema")?;
        // Crush added messages.provider in migration 20250627000000.
        // Select a NULL in its place for the original native schema.
        let mut provider = "NULL";
        for &(table, pragma, required) in TABLES {
            if !tables
                .iter()
                .any(|(name, kind)| name.eq_ignore_ascii_case(table) && kind == "table")
            {
                return Ok(None);
            }
            let columns: Vec<String> = conn
                .query_map_collect(pragma, &[], |row| row.get_typed(1))
                .with_context(|| format!("failed to inspect Crush {table} columns"))?;
            if !required.iter().all(|name| {
                columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            }) {
                return Ok(None);
            }
            if table == "messages"
                && columns
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case("provider"))
            {
                provider = "m.provider";
            }
        }
        Ok(Some(format!(
            "SELECT s.id, s.title, s.prompt_tokens, s.completion_tokens, s.cost, \
             m.role, m.parts, m.created_at, m.model, {provider} \
             FROM sessions s JOIN messages m ON m.session_id = s.id \
             WHERE s.id = ?1 ORDER BY m.created_at"
        )))
    }

    fn database_sources(ctx: &ScanContext) -> Result<Vec<SqliteSource>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut candidates: Vec<(ScanRoot, PathBuf)> = Vec::new();
        if ctx.use_default_detection() {
            // Explicit files always stay scoped, even after deletion. A
            // crush.db under data_dir scopes discovery unless overridden.
            let candidate = ctx.data_dir.join("crush.db");
            let env_override = env_path_nonempty("CRUSH_SQLITE_DB").is_some();
            let explicit = database_for_wal(&ctx.data_dir).or_else(|| {
                ctx.data_dir
                    .extension()
                    .is_some_and(|ext| ext == "db")
                    .then(|| ctx.data_dir.clone())
            });
            if let Some(db) = explicit {
                candidates.push((ScanRoot::local(db.clone()), db));
            } else if !env_override && !ctx.data_dir.as_os_str().is_empty() && candidate.is_file() {
                candidates.push((ScanRoot::local(candidate.clone()), candidate));
            } else {
                if let Some(global) = Self::global_db_path() {
                    candidates.push((ScanRoot::local(global.clone()), global));
                }
                if let Some(project) = crate::crush_project_database() {
                    candidates.push((ScanRoot::local(project.clone()), project));
                }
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
                for store in [&[".local", "share", "crush"][..], &[".crush"][..]] {
                    if let Some(mirrored) = scan_root.mirrored_store(store) {
                        candidates.push((scan_root.clone(), mirrored.join("crush.db")));
                    }
                }
                candidates.push((scan_root.clone(), scan_root.path.join("crush.db")));
                candidates.push((scan_root.clone(), scan_root.path.join(".crush/crush.db")));
            }
        }

        // Select one physical store before freshness filtering. The narrowest
        // supplied root keeps its provenance, including through path aliases.
        let mut positions: HashMap<PathBuf, usize> = HashMap::new();
        let mut sources: Vec<SqliteSource> = Vec::new();
        for (root, path) in candidates {
            let Some(source) = SqliteSource::new("crush", root, path, &excluded_paths) else {
                continue;
            };
            let key = std::fs::canonicalize(&source.database.source_path)
                .unwrap_or_else(|_| dedupe_path_key(&source.database.source_path));
            if let Some(&index) = positions.get(&key) {
                if Self::root_specificity(&source.root)
                    > Self::root_specificity(&sources[index].root)
                {
                    sources[index] = source;
                }
            } else {
                positions.insert(key, sources.len());
                sources.push(source);
            }
        }
        // Keep distinct databases in their established global/project order.
        sources.retain(|source| source.modified_since(ctx));
        Ok(sources)
    }

    fn root_specificity(root: &ScanRoot) -> (bool, usize) {
        let database = database_for_wal(&root.path);
        let exact = database.is_some() || root.path.extension().is_some_and(|ext| ext == "db");
        // Rank physical depth, so a long directory alias cannot steal the
        // provenance of an explicitly selected database or removed WAL event.
        let path = database.as_deref().unwrap_or(&root.path);
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| dedupe_path_key(path));
        (exact, canonical.components().count())
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(Self::database_sources(ctx)?
            .iter()
            .flat_map(|source| source.files().cloned())
            .collect())
    }
}

impl Connector for CrushConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("crush").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        // A later WAL can invalidate a database-only completion receipt.
        // Use the conservative streaming fallback and DB/WAL commit freshness.
        let sources = Self::database_sources(ctx)?;
        let mut first_read_error: Option<anyhow::Error> = None;
        let mut read_failure_count = 0usize;
        for source in sources {
            ctx.tick();
            let mut callback_failed = false;
            let mut delivered = 0usize;
            let result = Self::stream_from_sqlite(&source.database.source_path, &mut |mut conv| {
                // Native IDs are scoped to their physical store. The selected
                // owner supplies provenance; unrelated databases may reuse IDs.
                conv.metadata["origin"] = serde_json::to_value(&source.root.origin)?;
                source.root.apply_workspace_rewrite(&mut conv);
                let result = on_conversation(conv);
                callback_failed = result.is_err();
                delivered += usize::from(result.is_ok());
                result
            });
            match result {
                Ok(()) => {
                    tracing::debug!(
                        "crush sqlite: found {} sessions in {}",
                        delivered,
                        source.database.source_path.display()
                    );
                }
                Err(error) => {
                    if callback_failed {
                        return Err(error);
                    }
                    tracing::debug!(
                        "crush sqlite: failed to read {}: {error}",
                        source.database.source_path.display()
                    );
                    read_failure_count += 1;
                    if first_read_error.is_none() {
                        first_read_error = Some(error.context(format!(
                            "failed to read Crush SQLite store: {}",
                            source.database.source_path.display()
                        )));
                    }
                }
            }
        }
        first_read_error.map_or(Ok(()), |error| {
            Err(error.context(format!(
                "crush: failed to read {read_failure_count} selected SQLite store(s)"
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

// --- Internal helpers & types ---

struct CrushRow {
    session_id: String,
    title: Option<String>,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    cost: Option<f64>,
    role: Option<String>,
    parts_json: Option<String>,
    created_at: Option<i64>,
    model: Option<String>,
    provider: Option<String>,
}

struct SessionMeta {
    id: String,
    title: Option<String>,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    cost: Option<f64>,
}

/// Group rows into `NormalizedConversation` structs (rows are pre-sorted by `session_id`).
fn group_rows_into_conversations(rows: &[CrushRow], db_path: &Path) -> Vec<NormalizedConversation> {
    let mut convs: Vec<NormalizedConversation> = Vec::new();
    let mut current_session_id: Option<&str> = None;
    let mut current_messages: Vec<NormalizedMessage> = Vec::new();
    let mut current_meta: Option<SessionMeta> = None;

    for row in rows {
        let parts = project_parts(row.parts_json.as_deref());
        let mut invocations = parts.invocations;
        unwrap_skill_invocations(&mut invocations);
        let mut content = parts.content;
        if content.trim().is_empty() && !invocations.is_empty() {
            content = invocations
                .iter()
                .map(|inv| format!("[Tool: {}]", inv.name))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if content.trim().is_empty() {
            continue;
        }

        // Flush previous session when session_id changes.
        let flush = current_session_id.is_some_and(|id| id != row.session_id);
        if flush {
            if let Some(meta) = current_meta.take() {
                flush_session(&mut convs, &mut current_messages, &meta, db_path);
            }
        }

        let native_role = row.role.as_deref().unwrap_or("assistant");
        // Crush delivers job/subagent reports as user-role envelopes, even
        // though their output was not typed by the user. A row containing
        // authored content as well retains its native role.
        let report_only = native_role == "user"
            && !parts.reports.is_empty()
            && !parts.has_nonreport_content
            && invocations.is_empty();
        let role = if report_only { "tool" } else { native_role }.to_string();
        let author = match role.as_str() {
            "tool" if report_only && parts.reports.len() == 1 => Some(
                if parts.reports[0].get("job").is_some() {
                    "background_job"
                } else {
                    "subagent"
                }
                .to_string(),
            ),
            "assistant" => row.model.clone(),
            "tool" if parts.tool_results.len() == 1 => parts.tool_results[0]
                .get("name")
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| Some(role.clone())),
            _ => Some(role.clone()),
        };

        let mut extra = serde_json::json!({
            "model": row.model,
            "provider": row.provider,
        });
        extra["cass"] = serde_json::json!({ "tool_call_count": invocations.len() });
        if !parts.shell_commands.is_empty() {
            extra["cass"]["shell_commands"] = Value::Array(parts.shell_commands);
        }
        if !parts.reports.is_empty() {
            extra["cass"]["subagent_reports"] = Value::Array(parts.reports);
        }
        if report_only {
            extra["cass"]["native_role"] = Value::String(native_role.to_owned());
        }
        if parts.has_reasoning {
            extra["cass"]["has_reasoning"] = Value::Bool(true);
        }
        if !parts.tool_results.is_empty() {
            extra["cass"]["tool_results"] = Value::Array(parts.tool_results);
        }
        if let Some(reason) = parts.finish_reason {
            extra["cass"]["finish_reason"] = Value::String(reason);
        }

        current_messages.push(NormalizedMessage {
            idx: 0,
            role,
            author,
            // Native Crush timestamps are seconds (its initial migration and
            // CreateMessage query use Unix seconds). Keep compatibility with
            // historical exports that already stored milliseconds.
            created_at: row
                .created_at
                .and_then(|value| parse_timestamp(&value.into())),
            content,
            extra,
            invocations,
            snippets: Vec::new(),
        });

        if current_session_id != Some(&row.session_id) {
            current_meta = Some(SessionMeta {
                id: row.session_id.clone(),
                title: row.title.clone(),
                prompt_tokens: row.prompt_tokens,
                completion_tokens: row.completion_tokens,
                cost: row.cost,
            });
        }
        current_session_id = Some(&row.session_id);
    }

    // Flush final session.
    if let Some(meta) = current_meta.take() {
        flush_session(&mut convs, &mut current_messages, &meta, db_path);
    }

    convs
}

const MAX_INVOCATION_ARGUMENT_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct ProjectedParts {
    content: String,
    invocations: Vec<NormalizedInvocation>,
    tool_results: Vec<Value>,
    shell_commands: Vec<Value>,
    reports: Vec<Value>,
    has_nonreport_content: bool,
    has_reasoning: bool,
    finish_reason: Option<String>,
}

impl ProjectedParts {
    /// Store the persisted command and its output in transcript order. The
    /// command was run by the user, so it is not an assistant invocation.
    fn push_shell_command(&mut self, payload: &Value) {
        let command = payload.get("command").and_then(Value::as_str);
        let output = payload.get("output").and_then(Value::as_str);
        if command.is_none_or(|s| s.trim().is_empty()) && output.is_none_or(|s| s.trim().is_empty())
        {
            return;
        }
        if let Some(command) = command.filter(|s| !s.trim().is_empty()) {
            self.push_text(Some(&format!("$ {command}")));
        }
        self.push_text(output);
        let mut metadata = serde_json::Map::new();
        if let Some(code) = payload.get("exit_code").and_then(Value::as_i64) {
            metadata.insert("exit_code".into(), code.into());
        }
        self.shell_commands.push(Value::Object(metadata));
    }

    /// These are reports delivered to the parent conversation. Preserve the
    /// visible result once, with only attribution/status fields in metadata.
    fn push_report(&mut self, payload: &Value) {
        let label = payload
            .get("label")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let job = payload
            .get("job")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let output = payload.get("output").and_then(Value::as_str);
        if label.is_none() && job.is_none() && output.is_none_or(|s| s.trim().is_empty()) {
            return;
        }
        let heading = match (job, label) {
            (Some(job), Some(label)) => format!("[Background job {job}: {label}]"),
            (Some(job), None) => format!("[Background job {job}]"),
            (None, Some(label)) => format!("[Subagent: {label}]"),
            (None, None) => "[Subagent report]".to_string(),
        };
        self.push_text(Some(&heading));
        self.push_text(output);
        let mut metadata = serde_json::Map::new();
        let model = payload
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        for (key, text) in [("label", label), ("job", job), ("model", model)] {
            if let Some(text) = text {
                metadata.insert(key.into(), text.into());
            }
        }
        for key in ["failed", "mid_turn"] {
            if let Some(flag) = payload.get(key).and_then(Value::as_bool) {
                metadata.insert(key.into(), Value::Bool(flag));
            }
        }
        self.reports.push(Value::Object(metadata));
    }

    fn push_text(&mut self, text: Option<&str>) {
        if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
            if !self.content.is_empty() {
                self.content.push('\n');
            }
            self.content.push_str(text);
        }
    }
}

/// Decode the native part wrapper written by Crush while retaining the
/// historical flat-parts compatibility path. See charmbracelet/crush commit
/// 53032942c48d498a3cfd108183b2b47ed3d20092, internal/message/{message,content}.go.
/// Decode once and retain only normalized fields: binary payloads, reasoning
/// signatures and model-only context never become searchable text or a second
/// copy in message metadata.
fn project_parts(parts_json: Option<&str>) -> ProjectedParts {
    let mut out = ProjectedParts::default();
    let Some(json) = parts_json else {
        return out;
    };
    let parts = match serde_json::from_str::<Value>(json) {
        Ok(Value::Array(parts)) => parts,
        Ok(_) => return out,
        Err(_) => {
            // Preserve the legacy plain-text column fallback. Damaged JSON
            // containers must not expose opaque serialized native payloads.
            let trimmed = json.trim_start();
            if !trimmed.starts_with('[') && !trimmed.starts_with('{') {
                out.push_text(Some(json));
            }
            return out;
        }
    };
    for part in parts {
        let Some(object) = part.as_object() else {
            continue;
        };
        // An explicit data field is authoritative, including malformed data.
        // Do not revive conflicting flat content from a broken native wrapper.
        let payload = object.get("data").unwrap_or(&part);
        if !payload.is_object() {
            continue;
        }
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("text");
        let content_before = out.content.len();
        match kind {
            "text" => {
                if payload.get("hidden").and_then(Value::as_bool) != Some(true) {
                    out.push_text(payload.get("text").and_then(Value::as_str));
                }
            }
            "reasoning" => {
                let thinking = payload.get("thinking").and_then(Value::as_str);
                out.has_reasoning |= thinking.is_some_and(|text| !text.trim().is_empty());
                out.push_text(thinking);
            }
            "tool_call" | "tool_use" | "tool" => {
                if let Some(invocation) = invocation_from_part(payload) {
                    out.invocations.push(invocation);
                }
            }
            "tool_result" => {
                let mut result = serde_json::Map::new();
                for key in ["tool_call_id", "name", "mime_type"] {
                    if let Some(text) = payload.get(key).and_then(Value::as_str) {
                        result.insert(key.to_string(), Value::String(text.to_string()));
                    }
                }
                if let Some(error) = payload.get("is_error").and_then(Value::as_bool) {
                    result.insert("is_error".to_string(), Value::Bool(error));
                }
                let content = payload.get("content").and_then(Value::as_str);
                if content.is_some_and(|text| !text.trim().is_empty()) {
                    out.push_text(content);
                } else if !result.is_empty() {
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    out.push_text(Some(&format!("[Tool result: {name}]")));
                }
                out.tool_results.push(Value::Object(result));
            }
            "shell_command" => out.push_shell_command(payload),
            "sub_agent_report" => out.push_report(payload),
            "finish" => {
                out.finish_reason = payload
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(String::from);
                out.push_text(payload.get("message").and_then(Value::as_str));
                out.push_text(payload.get("details").and_then(Value::as_str));
            }
            _ => {}
        }
        if kind != "sub_agent_report" && out.content.len() != content_before {
            out.has_nonreport_content = true;
        }
    }
    out
}

fn invocation_from_part(payload: &Value) -> Option<NormalizedInvocation> {
    let name = payload
        .get("name")
        .or_else(|| payload.get("tool"))
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())?;
    let call_id = payload
        .get("id")
        .or_else(|| payload.get("call_id"))
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(String::from);
    let arguments = payload
        .get("input")
        .or_else(|| payload.get("arguments"))
        .and_then(|argument| match argument {
            Value::String(text) if text.len() > MAX_INVOCATION_ARGUMENT_BYTES => None,
            Value::String(text) => {
                Some(serde_json::from_str(text).unwrap_or_else(|_| argument.clone()))
            }
            _ => {
                // Check legacy structured arguments without allocating their
                // serialized representation or copying an unbounded payload.
                let mut budget = ArgumentBudget(MAX_INVOCATION_ARGUMENT_BYTES);
                serde_json::to_writer(&mut budget, argument).ok()?;
                Some(argument.clone())
            }
        });
    Some(NormalizedInvocation {
        kind: "tool".to_string(),
        name: name.to_string(),
        raw_name: None,
        call_id,
        arguments,
    })
}

struct ArgumentBudget(usize);

impl std::io::Write for ArgumentBudget {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Crush arguments exceed budget",
            )
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
fn extract_text_from_parts(parts_json: Option<&str>) -> String {
    project_parts(parts_json).content
}

/// Flush accumulated messages into a `NormalizedConversation` and push to `convs`.
fn flush_session(
    convs: &mut Vec<NormalizedConversation>,
    messages: &mut Vec<NormalizedMessage>,
    meta: &SessionMeta,
    db_path: &Path,
) {
    if messages.is_empty() {
        return;
    }

    let mut msgs = std::mem::take(messages);
    crate::types::reindex_messages(&mut msgs);

    let started_at = msgs.iter().filter_map(|m| m.created_at).min();
    let ended_at = msgs.iter().filter_map(|m| m.created_at).max();

    let title = meta.title.clone().or_else(|| {
        msgs.first()
            .and_then(|m| m.content.lines().next())
            .map(|s| s.chars().take(100).collect())
    });

    convs.push(NormalizedConversation {
        agent_slug: "crush".into(),
        external_id: Some(meta.id.clone()),
        title,
        workspace: None,
        source_path: db_path.to_path_buf(),
        started_at,
        ended_at,
        metadata: serde_json::json!({
            "session_id": meta.id,
            "prompt_tokens": meta.prompt_tokens,
            "completion_tokens": meta.completion_tokens,
            "cost": meta.cost,
            "source": "sqlite",
        }),
        messages: msgs,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::sqlite_sync::ConnectionExt;
    use frankensqlite::params;

    #[test]
    fn extract_text_from_parts_basic() {
        let json = r#"[{"type":"text","text":"Hello"},{"type":"text","text":"World"}]"#;
        assert_eq!(extract_text_from_parts(Some(json)), "Hello\nWorld");
    }

    #[test]
    fn extract_text_from_parts_skips_non_text() {
        let json = r#"[{"type":"tool_use","text":"ignored"},{"type":"text","text":"kept"}]"#;
        assert_eq!(extract_text_from_parts(Some(json)), "kept");
    }

    #[test]
    fn extract_text_from_parts_none() {
        assert_eq!(extract_text_from_parts(None), "");
    }

    #[test]
    fn extract_text_from_parts_invalid_json_fallback() {
        assert_eq!(
            extract_text_from_parts(Some("plain text content")),
            "plain text content"
        );
    }

    #[test]
    fn extract_text_from_parts_default_type() {
        // When type is omitted, default to "text"
        let json = r#"[{"text":"no type field"}]"#;
        assert_eq!(extract_text_from_parts(Some(json)), "no type field");
    }

    #[test]
    fn scan_discovers_consumed_sqlite_database() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("crush.db");
        let conn =
            crate::connectors::sqlite_sync::Connection::open(db_path.to_string_lossy().as_ref())
                .unwrap();

        conn.execute(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT,
                prompt_tokens INTEGER,
                completion_tokens INTEGER,
                cost REAL
            )",
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                parts TEXT,
                created_at INTEGER,
                model TEXT,
                provider TEXT
            )",
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO sessions (id, title, prompt_tokens, completion_tokens, cost)
             VALUES (?, ?, ?, ?, ?)",
            params!["sess-001", "Crush Test", 1_i64, 2_i64, 0.01_f64],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, parts, created_at, model, provider)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                "sess-001",
                "user",
                r#"[{"type":"text","text":"Hello Crush"}]"#,
                1_733_000_000_000_i64,
                "crush-model",
                "crush"
            ],
        )
        .unwrap();
        drop(conn);

        let connector = CrushConnector::new();
        let ctx = ScanContext::local_default(db_path.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].source_path, db_path);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn default_detection_scopes_sqlite_to_data_dir() {
        // A crush.db under data_dir must scope the default-detection scan
        // to THIS store; the machine's real global/per-project stores must
        // not leak additional conversations into the result.
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("crush.db");
        let conn =
            crate::connectors::sqlite_sync::Connection::open(db_path.to_string_lossy().as_ref())
                .unwrap();
        conn.execute(
            "CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                title TEXT,
                prompt_tokens INTEGER,
                completion_tokens INTEGER,
                cost REAL
            )",
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE messages (
                session_id TEXT,
                role TEXT,
                parts TEXT,
                created_at INTEGER,
                model TEXT,
                provider TEXT
            )",
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO sessions (id, title, prompt_tokens, completion_tokens, cost)
             VALUES (?, ?, ?, ?, ?)",
            params!["sess-scope", "Scoped Crush", 1_i64, 2_i64, 0.01_f64],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO messages (session_id, role, parts, created_at, model, provider)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                "sess-scope",
                "user",
                r#"[{"type":"text","text":"Hello Crush"}]"#,
                1_733_000_000_000_i64,
                "crush-model",
                "crush"
            ],
        )
        .unwrap();
        drop(conn);

        let connector = CrushConnector::new();
        let ctx = ScanContext::local_default(tmp.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-scope"));
        assert_eq!(convs[0].source_path, db_path);
    }

    #[test]
    fn group_rows_extracts_tool_invocations_and_preserves_tool_only_turns() {
        let rows = vec![
            CrushRow {
                session_id: "s-tools".to_string(),
                title: Some("Tool Crush".to_string()),
                prompt_tokens: Some(10),
                completion_tokens: Some(20),
                cost: Some(0.01),
                role: Some("user".to_string()),
                parts_json: Some(r#"[{"type":"text","text":"Run bash"}]"#.to_string()),
                created_at: Some(1_733_000_000_000),
                model: None,
                provider: None,
            },
            CrushRow {
                session_id: "s-tools".to_string(),
                title: Some("Tool Crush".to_string()),
                prompt_tokens: Some(10),
                completion_tokens: Some(20),
                cost: Some(0.01),
                role: Some("assistant".to_string()),
                parts_json: Some(
                    r#"[{"type":"tool_call","id":"call-1","name":"bash","input":"{\"command\":\"cargo check\"}"}]"#
                        .to_string(),
                ),
                created_at: Some(1_733_000_001_000),
                model: Some("claude-sonnet-4".to_string()),
                provider: Some("anthropic".to_string()),
            },
        ];
        let convs = group_rows_into_conversations(&rows, Path::new("/tmp/crush.db"));
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[1].content, "[Tool: bash]");
        assert_eq!(convs[0].messages[1].invocations.len(), 1);
        assert_eq!(convs[0].messages[1].invocations[0].name, "bash");
        assert_eq!(
            convs[0].messages[1].invocations[0].call_id.as_deref(),
            Some("call-1")
        );
        assert_eq!(
            convs[0].messages[1].invocations[0]
                .arguments
                .as_ref()
                .and_then(|v| v.get("command"))
                .and_then(serde_json::Value::as_str),
            Some("cargo check")
        );
    }
}
