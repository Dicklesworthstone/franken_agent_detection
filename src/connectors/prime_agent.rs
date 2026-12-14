//! Connector for Prime Agent (<https://github.com/PrimeIntellect-ai/prime-agent>).
//!
//! Prime Agent stores sessions as flat JSONL files under
//! `~/.prime/agent/sessions/<session-id>.jsonl`. Each file starts with a
//! `type: "session"` header (metadata only) followed by tree-linked entries
//! (`id`/`parentId`) that enable in-place branching without new files:
//!
//! - version 1: linear entry sequence (no tree ids; file order is the branch);
//! - version 2: tree structure via `id`/`parentId`;
//! - version 3: renamed the `hookMessage` role to `custom`.
//!
//! Prime shares low-level JSONL habits with the pi-mono family but is NOT a
//! Pi alias: it probes different roots (`~/.prime/agent/sessions`), does not
//! use timestamp-plus-UUID basenames, and has its own entry vocabulary
//! (compaction, branch summaries, bash executions, custom extension
//! messages, RLM child-usage attribution). This connector therefore keeps a
//! separate slug, roots, tree semantics, record policy, and metadata.
//!
//! Every branch remains searchable, in file order, without repeating shared
//! ancestors. Each message retains its native entry and parent IDs and records
//! `extra.cass.on_active_branch` / `in_active_context`. The latter accounts for
//! the latest compaction and context-excluded shell commands. Model fallback
//! follows the entry's own ancestors, never the preceding sibling branch.

mod tree;
mod usage;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{
    dedupe_path_key, excluded_scan_paths_from_env, path_is_excluded, unwrap_skill_invocations,
};
use super::{Connector, franken_detection_for_connector, parse_timestamp};
use crate::expand_leading_tilde;
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
    reindex_messages,
};
use tree::ArchiveProjection;

/// Highest session-format version this connector understands.
const SUPPORTED_MAX_VERSION: i64 = 3;

/// Byte ceiling for any single bounded metadata/argument payload copied into
/// normalized storage. High-volume or unbounded provider fields must never be
/// duplicated into SQLite; CASS's raw mirror retains the source file.
const BOUNDED_FIELD_MAX_BYTES: usize = 2048;

/// Ceiling on retained `child_usage_attributed` records. The count is always
/// exact; only the retained sample is bounded so a deep RLM tree cannot grow
/// conversation metadata without limit.
const MAX_CHILD_USAGE_ENTRIES: usize = 32;

/// `custom_message` extension types Prime itself excludes from useful
/// conversation context (session command plumbing and compaction outcomes).
const EXCLUDED_CUSTOM_MESSAGE_TYPES: &[&str] = &[
    "session-command",
    "session-command-result",
    "session_command",
    "session_command_result",
    "compaction-outcome",
    "compaction_outcome",
];

pub struct PrimeAgentConnector;

impl Default for PrimeAgentConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl PrimeAgentConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Candidate session directories in priority order, resolved from the
    /// live environment.
    fn default_session_dirs() -> Vec<PathBuf> {
        Self::session_dirs_from_overrides(
            dotenvy::var("PRIME_AGENT_SESSION_DIR").ok().as_deref(),
            dotenvy::var("PRIME_AGENT_CODING_AGENT_SESSION_DIR")
                .ok()
                .as_deref(),
            dotenvy::var("PRIME_AGENT_CODING_AGENT_DIR").ok().as_deref(),
            dirs::home_dir().as_deref(),
        )
    }

    /// Pure candidate derivation shared by [`Self::default_session_dirs`],
    /// split out so the env-driven precedence can be unit-tested without
    /// mutating process environment (`std::env::set_var` is `unsafe` and
    /// forbidden at the crate level).
    ///
    /// Precedence mirrors Prime's own config resolution:
    /// - `PRIME_AGENT_SESSION_DIR` names the sessions directory directly and
    ///   wins outright;
    /// - legacy `PRIME_AGENT_CODING_AGENT_SESSION_DIR` is honored next, the
    ///   same way;
    /// - `PRIME_AGENT_CODING_AGENT_DIR` pins the agent home (sessions live
    ///   under `<dir>/sessions`) and suppresses the built-in default;
    /// - otherwise `~/.prime/agent/sessions`.
    ///
    /// Empty values (`FOO=""`) are treated as unset so scans never fall
    /// through to the process working directory. A leading `~` is expanded
    /// against `home`, matching Prime's own override handling.
    fn session_dirs_from_overrides(
        session_dir: Option<&str>,
        legacy_session_dir: Option<&str>,
        agent_dir: Option<&str>,
        home: Option<&Path>,
    ) -> Vec<PathBuf> {
        if let Some(dir) = session_dir.filter(|s| !s.trim().is_empty()) {
            return vec![expand_leading_tilde(dir, home)];
        }
        if let Some(dir) = legacy_session_dir.filter(|s| !s.trim().is_empty()) {
            return vec![expand_leading_tilde(dir, home)];
        }
        if let Some(dir) = agent_dir.filter(|s| !s.trim().is_empty()) {
            return vec![expand_leading_tilde(dir, home).join("sessions")];
        }
        home.map(|home| home.join(".prime").join("agent").join("sessions"))
            .into_iter()
            .collect()
    }

    /// Structural check for a Prime session store handed over as an explicit
    /// path: `<...>/.prime/agent/sessions`, its `.prime/agent` parent form, or
    /// a `.prime` root that contains the store.
    fn looks_like_prime_storage(path: &Path) -> bool {
        let is_sessions = path.file_name().is_some_and(|n| n == "sessions")
            && path
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == "agent"))
            && path
                .parent()
                .and_then(Path::parent)
                .is_some_and(|p| p.file_name().is_some_and(|n| n == ".prime"));
        let is_agent = path.file_name().is_some_and(|n| n == "agent")
            && path
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == ".prime"))
            && path.join("sessions").is_dir();
        let is_prime = path.file_name().is_some_and(|n| n == ".prime")
            && path.join("agent").join("sessions").is_dir();
        is_sessions || is_agent || is_prime
    }

    /// Expand store containers, but retain an owned file or subtree exactly so
    /// explicit watch events never discover or ingest neighboring sessions.
    fn append_explicit_roots(roots: &mut Vec<PathBuf>, base: &Path, session_dirs: &[PathBuf]) {
        let is_session_file = base.is_file()
            && base
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
        if (is_session_file || base.is_dir())
            && let Ok(resolved_base) = fs::canonicalize(base)
        {
            // The wire format is shared with Pi/OMP. Ownership comes from a
            // canonical Prime store or the winning Prime environment override,
            // never merely from a parseable session header. Resolve containment
            // so a `..` path cannot escape a store into another provider's logs.
            let owned = base
                .ancestors()
                .filter(|root| {
                    root.file_name().is_some_and(|name| name == "sessions")
                        && Self::looks_like_prime_storage(root)
                })
                .chain(session_dirs.iter().map(PathBuf::as_path))
                .any(|root| {
                    fs::canonicalize(root)
                        .is_ok_and(|resolved_root| resolved_base.starts_with(resolved_root))
                });
            if owned {
                roots.push(base.to_path_buf());
                return;
            }
        }
        if Self::looks_like_prime_storage(base) {
            if base.file_name().is_some_and(|n| n == "sessions") {
                roots.push(base.to_path_buf());
            } else if base.file_name().is_some_and(|n| n == "agent") {
                roots.push(base.join("sessions"));
            } else {
                roots.push(base.join("agent").join("sessions"));
            }
        }
        let nested = base.join(".prime").join("agent").join("sessions");
        if nested.is_dir() {
            roots.push(nested);
        }
    }

    /// All candidate `.jsonl` session files under a sessions directory, in
    /// deterministic (sorted) order. Current releases keep a flat directory;
    /// older per-project subdirectories (auto-migrated by Prime) are still
    /// walked so an unmigrated store is not silently empty.
    pub(crate) fn session_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if !root.exists() {
            return out;
        }
        for entry in WalkDir::new(root).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let is_jsonl = entry
                .path()
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
            if is_jsonl {
                out.push(entry.path().to_path_buf());
            }
        }
        out.sort();
        out
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        let session_dirs = Self::default_session_dirs();
        if ctx.use_default_detection() {
            if Self::looks_like_prime_storage(&ctx.data_dir) && ctx.data_dir.exists() {
                let mut expanded = Vec::new();
                Self::append_explicit_roots(&mut expanded, &ctx.data_dir, &session_dirs);
                roots.extend(expanded.into_iter().map(ScanRoot::local));
            } else {
                roots.extend(
                    session_dirs
                        .into_iter()
                        .filter(|dir| dir.exists())
                        .map(ScanRoot::local),
                );
            }
        } else {
            for scan_root in &ctx.scan_roots {
                if scan_root.origin.is_remote() && scan_root.mirrored_source_path.is_some() {
                    // Explicit transport identity owns the selection. Probing
                    // the container as a local home would import unrelated
                    // native-looking siblings and lose individually copied
                    // transcripts.
                    if let Some(file) =
                        scan_root.mirrored_file_in_store(&[".prime", "agent", "sessions"])
                        && file
                            .path
                            .extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
                    {
                        roots.push(file);
                    } else if let Some(path) =
                        scan_root.mirrored_store(&[".prime", "agent", "sessions"])
                    {
                        roots.push(scan_root.with_path(path));
                    }
                    continue;
                }
                let mut expanded = Vec::new();
                Self::append_explicit_roots(&mut expanded, &scan_root.path, &session_dirs);
                roots.extend(expanded.into_iter().map(|path| scan_root.with_path(path)));
            }
        }
        roots.sort_by(|a, b| {
            b.path
                .components()
                .count()
                .cmp(&a.path.components().count())
                .then_with(|| a.path.cmp(&b.path))
        });
        roots.dedup_by(|a, b| a.path == b.path);
        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::session_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&file)) {
                    continue;
                }
                if !super::file_modified_since(&file, ctx.since_ts) {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "prime_agent",
                        &root,
                        file,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        Ok(out)
    }
}

/// One parsed non-header entry retained for tree projection.
struct PrimeEntry {
    /// 8-char hex tree id; `None` for v1 entries without tree linking.
    id: Option<String>,
    parent_id: Option<String>,
    value: Value,
}

/// Serialize a JSON value with a hard byte bound; oversized payloads are
/// replaced by a placeholder so unbounded provider fields never reach
/// normalized storage.
fn bounded_json(value: &Value) -> Value {
    let serialized = value.to_string();
    if serialized.len() <= BOUNDED_FIELD_MAX_BYTES {
        value.clone()
    } else {
        json!(format!(
            "[omitted: {} bytes exceeds {}-byte bound]",
            serialized.len(),
            BOUNDED_FIELD_MAX_BYTES
        ))
    }
}

/// Strip `user:password@` credential userinfo from URL-shaped strings.
fn strip_url_credentials(raw: &str) -> String {
    match raw.split_once("://") {
        Some((scheme, rest)) if rest.contains('@') => {
            let host = rest.split_once('@').map_or(rest, |(_, host)| host);
            format!("{scheme}://{host}")
        }
        _ => raw.to_string(),
    }
}

/// Recursively sanitize a metadata value: strip URL credentials from strings
/// and bound the total size.
fn sanitize_metadata_value(value: &Value) -> Value {
    fn sanitize(value: &Value) -> Value {
        match value {
            Value::String(s) => Value::String(strip_url_credentials(s)),
            Value::Array(items) => Value::Array(items.iter().map(sanitize).collect()),
            Value::Object(map) => {
                Value::Object(map.iter().map(|(k, v)| (k.clone(), sanitize(v))).collect())
            }
            other => other.clone(),
        }
    }
    bounded_json(&sanitize(value))
}

/// Flatten Prime content (`string | (text|image|thinking|toolCall)[]`) into
/// searchable text. Image payloads become a bounded MIME placeholder; base64
/// data never reaches normalized content.
fn flatten_prime_content(content: &Value) -> String {
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    let Some(blocks) = content.as_array() else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
            Some("thinking") => {
                if let Some(text) = block.get("thinking").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        parts.push(text.to_string());
                    }
                }
            }
            Some("image") => {
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                parts.push(format!("[image: {mime}]"));
            }
            // toolCall blocks are surfaced as structured invocations, not
            // flattened prose.
            _ => {}
        }
    }
    parts.join("\n")
}

/// Extract Prime `toolCall` content blocks as structured invocations with
/// bounded arguments.
fn prime_invocations(content: &Value) -> Vec<NormalizedInvocation> {
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut invocations = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("toolCall") {
            continue;
        }
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            continue;
        };
        invocations.push(NormalizedInvocation {
            kind: "tool".to_string(),
            name: name.to_string(),
            raw_name: None,
            call_id: block
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            arguments: block.get("arguments").map(bounded_json),
        });
    }
    unwrap_skill_invocations(&mut invocations);
    invocations
}

/// The active branch as file-order indices, walked leaf-to-root and reversed.
///
/// Returns `None` when the tree is broken (missing parent or cycle). The
/// archive still keeps its records in file order, but membership is unknown:
/// a broken tree must not silently emit an apparently complete orphan suffix.
fn active_branch_indices(entries: &[PrimeEntry]) -> Option<Vec<usize>> {
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.id.as_deref() {
            // Last write wins: Prime ids are unique, but a duplicated id in a
            // hand-edited file should not panic the walk.
            by_id.insert(id, idx);
        }
    }
    if by_id.is_empty() {
        // Version 1: linear sequence without tree ids.
        return Some((0..entries.len()).collect());
    }

    let leaf_idx = entries.iter().rposition(|entry| entry.id.is_some())?;
    let mut branch = Vec::new();
    let mut visited: HashSet<usize> = HashSet::new();
    let mut cursor = Some(leaf_idx);
    while let Some(idx) = cursor {
        if !visited.insert(idx) {
            tracing::warn!(
                connector = "prime_agent",
                entry_index = idx,
                reason = "cycle in id/parentId chain",
                "prime_agent: session tree is cyclic; falling back to file order"
            );
            return None;
        }
        branch.push(idx);
        let parent = entries[idx].parent_id.as_deref();
        cursor = match parent {
            None => None,
            Some(parent_id) => {
                if let Some(&parent_idx) = by_id.get(parent_id) {
                    Some(parent_idx)
                } else {
                    tracing::warn!(
                        connector = "prime_agent",
                        parent_id,
                        reason = "parentId not present in file",
                        "prime_agent: session tree has a missing parent; falling back to file order"
                    );
                    return None;
                }
            }
        };
    }
    branch.reverse();
    Some(branch)
}

/// Parse one Prime session file into a normalized conversation.
///
/// Returns `Ok(None)` for files this connector must skip: a non-Prime first
/// record, an unsupported future version (structured diagnostic), or a
/// header-only shell with no searchable content.
fn parse_session_file(path: &Path) -> Result<Option<NormalizedConversation>> {
    let file =
        fs::File::open(path).with_context(|| format!("open Prime session {}", path.display()))?;
    parse_session_reader(path, std::io::BufReader::new(file))
}

#[allow(clippy::too_many_lines)]
fn parse_session_reader(
    path: &Path,
    reader: impl BufRead,
) -> Result<Option<NormalizedConversation>> {
    let mut header: Option<Value> = None;
    let mut entries: Vec<PrimeEntry> = Vec::new();
    let mut malformed_interior = 0_usize;
    let mut pending_malformed: Option<usize> = None;
    let mut line_number = 0_usize;

    for line_result in JsonlLines::new(reader) {
        let line = line_result.with_context(|| format!("read Prime session {}", path.display()))?;
        line_number += 1;
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            // Only a malformed FINAL line is forgiven (live write in
            // progress). Interior damage is counted after we know another
            // valid line followed it.
            if let Some(previous) = pending_malformed.take() {
                malformed_interior += 1;
                tracing::warn!(
                    connector = "prime_agent",
                    path = %path.display(),
                    line = previous,
                    "prime_agent: malformed interior JSONL record skipped"
                );
            }
            pending_malformed = Some(line_number);
            continue;
        };
        if let Some(previous) = pending_malformed.take() {
            malformed_interior += 1;
            tracing::warn!(
                connector = "prime_agent",
                path = %path.display(),
                line = previous,
                "prime_agent: malformed interior JSONL record skipped"
            );
        }

        if header.is_none() {
            if value.get("type").and_then(Value::as_str) != Some("session") {
                tracing::debug!(
                    connector = "prime_agent",
                    path = %path.display(),
                    reason = "first record is not a Prime session header",
                    "prime_agent: skipping non-Prime JSONL file"
                );
                return Ok(None);
            }
            let version = value.get("version").and_then(Value::as_i64).unwrap_or(1);
            if version > SUPPORTED_MAX_VERSION {
                tracing::warn!(
                    connector = "prime_agent",
                    path = %path.display(),
                    observed_version = version,
                    supported_max = SUPPORTED_MAX_VERSION,
                    reason = "session format version is newer than this connector supports",
                    "prime_agent: skipping unsupported future session version"
                );
                return Ok(None);
            }
            header = Some(value);
            continue;
        }

        entries.push(PrimeEntry {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(ToString::to_string),
            parent_id: value
                .get("parentId")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            value,
        });
    }

    let Some(header) = header else {
        return Ok(None);
    };

    let total_entry_count = entries.len();
    let tree = ArchiveProjection::new(&entries);
    let tree_integrity = if tree.membership_known {
        "ok"
    } else {
        "broken_fallback_file_order"
    };
    let active_branch_entry_count = tree.active_branch.len();

    // Branch-sensitive metadata trackers.
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    let active_model = tree.active_branch.last().map(|&index| tree.models[index]);
    let mut git_state: Option<Value> = None;
    let mut agent_status: Option<Value> = None;
    let mut session_state: Option<String> = None;
    let mut child_usage_entries: Vec<Value> = Vec::new();
    let mut child_usage_count = 0_usize;

    let mut observe_timestamp = |ts: Option<i64>| {
        if let Some(ts) = ts {
            started_at = Some(started_at.map_or(ts, |current: i64| current.min(ts)));
            ended_at = Some(ended_at.map_or(ts, |current: i64| current.max(ts)));
        }
    };

    for (idx, native_entry) in entries.iter().enumerate() {
        if !tree.retained[idx] {
            continue;
        }
        let message_start = messages.len();
        let model = tree.models[idx];
        let on_active_branch = tree.on_active_branch[idx];
        let entry = &native_entry.value;
        let entry_ts = entry.get("timestamp").and_then(parse_timestamp);
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "message" => {
                let Some(message) = entry.get("message") else {
                    continue;
                };
                let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                let created = message
                    .get("timestamp")
                    .and_then(parse_timestamp)
                    .or(entry_ts);
                observe_timestamp(created);
                match role {
                    "user" => {
                        let content =
                            flatten_prime_content(message.get("content").unwrap_or(&Value::Null));
                        if content.trim().is_empty() {
                            continue;
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "user".to_string(),
                            author: None,
                            created_at: created,
                            content,
                            extra: json!({"prime_entry_type": "message"}),
                            snippets: Vec::new(),
                            invocations: Vec::new(),
                        });
                    }
                    "assistant" => {
                        let content_value = message.get("content").unwrap_or(&Value::Null);
                        let content = flatten_prime_content(content_value);
                        let invocations = prime_invocations(content_value);
                        let recorded_usage = usage::reported(message.get("usage"));
                        let usage_only = content.trim().is_empty() && invocations.is_empty();
                        if usage_only && recorded_usage.is_none() {
                            continue;
                        }
                        let mut extra = serde_json::Map::new();
                        extra.insert("prime_entry_type".into(), json!("message"));
                        for key in ["provider", "model", "api", "stopReason", "errorMessage"] {
                            if let Some(value) = message.get(key) {
                                extra.insert(key.to_string(), bounded_json(value));
                            }
                        }
                        for (key, value) in [("model", model.model), ("provider", model.provider)] {
                            if let Some(value) = value {
                                extra.insert(key.into(), bounded_json(&json!(value)));
                            }
                        }
                        if let Some(usage) = recorded_usage {
                            extra.insert("usage".into(), usage);
                        }
                        if !invocations.is_empty() {
                            extra.insert(
                                "cass".into(),
                                json!({"tool_call_count": invocations.len()}),
                            );
                        }
                        if usage_only {
                            extra.insert("cass".into(), json!({"usage_only": true}));
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "assistant".to_string(),
                            author: model.model.map(String::from),
                            created_at: created,
                            content: if usage_only { String::new() } else { content },
                            extra: Value::Object(extra),
                            snippets: Vec::new(),
                            invocations,
                        });
                    }
                    "toolResult" => {
                        let content =
                            flatten_prime_content(message.get("content").unwrap_or(&Value::Null));
                        let mut extra = serde_json::Map::new();
                        extra.insert("prime_entry_type".into(), json!("message"));
                        for key in ["toolCallId", "toolName", "isError"] {
                            if let Some(value) = message.get(key) {
                                extra.insert(key.to_string(), bounded_json(value));
                            }
                        }
                        if content.trim().is_empty() {
                            continue;
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "tool".to_string(),
                            author: message
                                .get("toolName")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            created_at: created,
                            content,
                            extra: Value::Object(extra),
                            snippets: Vec::new(),
                            invocations: Vec::new(),
                        });
                    }
                    "bashExecution" => {
                        let command = message.get("command").and_then(Value::as_str).unwrap_or("");
                        let output = message.get("output").and_then(Value::as_str).unwrap_or("");
                        let content = format!("$ {command}\n{output}");
                        if content.trim().len() <= 1 {
                            continue;
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "user".to_string(),
                            author: None,
                            created_at: created,
                            content,
                            extra: json!({
                                "prime_entry_type": "message",
                                "source_role": "bashExecution",
                                "exitCode": message.get("exitCode").cloned().unwrap_or(Value::Null),
                                "cancelled": message.get("cancelled").cloned().unwrap_or(Value::Null),
                                "truncated": message.get("truncated").cloned().unwrap_or(Value::Null),
                                "excludeFromContext": message.get("excludeFromContext").cloned().unwrap_or(Value::Null),
                            }),
                            snippets: Vec::new(),
                            invocations: Vec::new(),
                        });
                    }
                    "custom" | "hookMessage" => {
                        // In-message custom roles (v3 `custom`, v2
                        // `hookMessage`) participate in context unless Prime
                        // excludes their type.
                        let custom_type = message
                            .get("customType")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if EXCLUDED_CUSTOM_MESSAGE_TYPES.contains(&custom_type) {
                            continue;
                        }
                        let content =
                            flatten_prime_content(message.get("content").unwrap_or(&Value::Null));
                        if content.trim().is_empty() {
                            continue;
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "user".to_string(),
                            author: None,
                            created_at: created,
                            content,
                            extra: json!({
                                "prime_entry_type": "message",
                                "source_role": "custom",
                                "customType": custom_type,
                                "display": message.get("display").cloned().unwrap_or(Value::Null),
                            }),
                            snippets: Vec::new(),
                            invocations: Vec::new(),
                        });
                    }
                    "branchSummary" | "compactionSummary" => {
                        let summary = message.get("summary").and_then(Value::as_str).unwrap_or("");
                        if summary.trim().is_empty() {
                            continue;
                        }
                        let label = if role == "branchSummary" {
                            "branch summary"
                        } else {
                            "compaction summary"
                        };
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "system".to_string(),
                            author: None,
                            created_at: created,
                            content: format!("[{label}] {summary}"),
                            extra: json!({"prime_entry_type": "message", "source_role": role}),
                            snippets: Vec::new(),
                            invocations: Vec::new(),
                        });
                    }
                    _ => {}
                }
            }
            "custom_message" => {
                let custom_type = entry
                    .get("customType")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if EXCLUDED_CUSTOM_MESSAGE_TYPES.contains(&custom_type) {
                    continue;
                }
                let content = flatten_prime_content(entry.get("content").unwrap_or(&Value::Null));
                if content.trim().is_empty() {
                    continue;
                }
                observe_timestamp(entry_ts);
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: entry_ts,
                    content,
                    extra: json!({
                        "prime_entry_type": "custom_message",
                        "source_role": "custom",
                        "customType": custom_type,
                        "display": entry.get("display").cloned().unwrap_or(Value::Null),
                    }),
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                });
            }
            "compaction" | "branch_summary" => {
                let summary = entry.get("summary").and_then(Value::as_str).unwrap_or("");
                let recorded_usage = usage::reported(entry.get("usage"));
                let usage_only = summary.trim().is_empty();
                if usage_only && recorded_usage.is_none() {
                    continue;
                }
                let mut extra = usage::billed_extra(entry, recorded_usage, entry_type, usage_only);
                extra.insert("prime_entry_type".into(), json!(entry_type));
                let (label, detail) = if entry_type == "compaction" {
                    ("compaction", "tokensBefore")
                } else {
                    ("branch summary", "fromId")
                };
                extra.insert(
                    detail.into(),
                    bounded_json(entry.get(detail).unwrap_or(&Value::Null)),
                );
                observe_timestamp(entry_ts);
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "system".to_string(),
                    author: None,
                    created_at: entry_ts,
                    content: if usage_only {
                        String::new()
                    } else {
                        format!("[{label}] {summary}")
                    },
                    extra: Value::Object(extra),
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                });
            }
            "custom" if entry.get("customType").and_then(Value::as_str) == Some("model_usage") => {
                // These are independent billed operations (for example, side
                // questions and refinement), not snapshots of assistant usage.
                // Other opaque custom data remains outside the transcript.
                let Some(data) = entry.get("data") else {
                    continue;
                };
                // The producer requires both fields to be strings, but
                // accepts blank values as a call with unknown attribution.
                // Do not discard its observed usage or infer a serving model.
                if data.get("provider").and_then(Value::as_str).is_none()
                    || data.get("modelId").and_then(Value::as_str).is_none()
                {
                    continue;
                }
                let Some(recorded_usage) = usage::reported(data.get("usage")) else {
                    continue;
                };
                let mut extra =
                    usage::billed_extra(data, Some(recorded_usage), "model_usage", true);
                extra.insert("prime_entry_type".into(), json!("custom"));
                extra.insert("customType".into(), json!("model_usage"));
                if let Some(source) = data
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|source| !source.trim().is_empty())
                {
                    extra.insert("usage_source".into(), bounded_json(&json!(source)));
                }
                observe_timestamp(entry_ts);
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "system".to_string(),
                    author: None,
                    created_at: entry_ts,
                    content: String::new(),
                    extra: Value::Object(extra),
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                });
            }
            "git_state" if on_active_branch => {
                git_state = Some(sanitize_metadata_value(entry));
            }
            "agent_status" if on_active_branch => {
                agent_status = Some(sanitize_metadata_value(entry));
            }
            "session_state" if on_active_branch => {
                if let Some(state) = entry.get("state").and_then(Value::as_str) {
                    session_state = Some(state.to_string());
                }
            }
            "child_usage_attributed" if on_active_branch => {
                // RLM child sessions report their usage up to the parent.
                // Prime folds it into the parent assistant aggregate on
                // reload, so this is retained as explainable metadata ONLY:
                // it never becomes a message and is never visible to
                // `extract_tokens_for_agent`, which reads message
                // `extra.usage` alone. Summing it would double count a child
                // session that is also indexed from its own file.
                child_usage_count += 1;
                if child_usage_entries.len() < MAX_CHILD_USAGE_ENTRIES {
                    child_usage_entries.push(sanitize_metadata_value(entry));
                }
            }
            // Bookkeeping that never becomes searchable turns:
            // thinking_level_change, service_tier_change, label, custom
            // (extension state), session_info (title, handled below in file
            // order).
            _ => {}
        }
        for message in &mut messages[message_start..] {
            let cass = &mut message.extra["cass"];
            if let Some(id) = native_entry.id.as_deref() {
                cass["entry_id"] = json!(id);
            }
            if let Some(parent) = native_entry.parent_id.as_deref() {
                cass["parent_id"] = json!(parent);
            }
            cass["entry_type"] = json!(entry_type);
            cass["branch_membership_known"] = json!(tree.membership_known);
            cass["on_active_branch"] = json!(on_active_branch);
            let excluded = entry
                .pointer("/message/excludeFromContext")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let usage_only = cass.get("usage_only").and_then(Value::as_bool) == Some(true);
            cass["in_active_context"] =
                json!(tree.in_active_context[idx] && !excluded && !usage_only);
        }
    }

    if messages.is_empty() {
        return Ok(None);
    }
    reindex_messages(&mut messages);

    // Session name follows Prime's reverse-file-order behavior (the LATEST
    // session_info entry in the file wins, branch-independent).
    let session_name = entries
        .iter()
        .rev()
        .find(|entry| entry.value.get("type").and_then(Value::as_str) == Some("session_info"))
        .and_then(|entry| entry.value.get("name").and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
        .map(ToString::to_string);
    let title = session_name.or_else(|| {
        messages
            .iter()
            .find(|m| {
                m.role == "user"
                    && m.extra
                        .pointer("/cass/on_active_branch")
                        .and_then(Value::as_bool)
                        == Some(true)
            })
            .or_else(|| messages.iter().find(|m| m.role == "user"))
            .map(|m| {
                m.content
                    .lines()
                    .next()
                    .unwrap_or(&m.content)
                    .chars()
                    .take(100)
                    .collect::<String>()
            })
    });

    let external_id = header
        .get("id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(ToString::to_string)
        });
    let workspace = header.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    // Fork/clone ancestry: prefer the parent session's basename over its
    // absolute path so provenance survives without leaking directory layout.
    let parent_session = header
        .get("parentSession")
        .and_then(Value::as_str)
        .map(|parent| {
            Path::new(parent)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(parent)
                .to_string()
        });

    let mut metadata = serde_json::Map::new();
    metadata.insert("source".into(), json!("prime_agent"));
    metadata.insert(
        "session_version".into(),
        header.get("version").cloned().unwrap_or_else(|| json!(1)),
    );
    metadata.insert("total_entry_count".into(), json!(total_entry_count));
    metadata.insert(
        "active_branch_entry_count".into(),
        json!(active_branch_entry_count),
    );
    metadata.insert("omitted_branch_entry_count".into(), json!(0));
    metadata.insert(
        "archive_entry_count".into(),
        json!(total_entry_count - tree.duplicate_entry_count),
    );
    metadata.insert(
        "duplicate_entry_count".into(),
        json!(tree.duplicate_entry_count),
    );
    metadata.insert(
        "branch_membership_known".into(),
        json!(tree.membership_known),
    );
    if tree.membership_known {
        metadata.insert(
            "inactive_branch_entry_count".into(),
            json!(total_entry_count - tree.duplicate_entry_count - active_branch_entry_count),
        );
    }
    metadata.insert("tree_integrity".into(), json!(tree_integrity));
    if malformed_interior > 0 {
        metadata.insert(
            "malformed_interior_records".into(),
            json!(malformed_interior),
        );
    }
    if let Some(parent) = parent_session {
        metadata.insert("parent_session".into(), json!(parent));
    }
    if let Some(depth) = header.get("rlmDepth") {
        metadata.insert("rlm_depth".into(), depth.clone());
    }
    if let Some(model) = active_model.and_then(|model| model.model) {
        metadata.insert("model".into(), json!(model));
    }
    if let Some(provider) = active_model.and_then(|model| model.provider) {
        metadata.insert("provider".into(), json!(provider));
    }
    if let Some(state) = session_state {
        metadata.insert("session_state".into(), json!(state));
    }
    if child_usage_count > 0 {
        metadata.insert(
            "child_usage_attributed".into(),
            json!({
                "count": child_usage_count,
                "retained": child_usage_entries.len(),
                "entries": child_usage_entries,
                "double_counting": "excluded from token extraction",
            }),
        );
    }
    if let Some(git) = git_state {
        metadata.insert("git_state".into(), git);
    }
    if let Some(status) = agent_status {
        metadata.insert("agent_status".into(), status);
    }

    Ok(Some(NormalizedConversation {
        agent_slug: "prime_agent".to_string(),
        external_id,
        title,
        workspace,
        source_path: path.to_path_buf(),
        started_at,
        ended_at,
        metadata: Value::Object(metadata),
        messages,
    }))
}

impl Connector for PrimeAgentConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("prime_agent").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            convs.push(conversation);
            Ok(())
        })?;
        Ok(convs)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), on_conversation)
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut failures = SourceFailures::default();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::session_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&file)) {
                    continue;
                }
                if !super::file_modified_since(&file, ctx.since_ts) {
                    continue;
                }
                let discovered = DiscoveredSourceFile::new(
                    "prime_agent",
                    &root,
                    file.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                let snapshot = SourceSnapshot::capture(&discovered);
                if !hooks.should_scan(&discovered) {
                    continue;
                }
                ctx.tick();
                let snapshot = match snapshot.and_then(|snapshot| {
                    snapshot.check(&file)?;
                    Ok(snapshot)
                }) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        failures.record(&file, error);
                        continue;
                    }
                };
                match parse_session_file(&file) {
                    Ok(Some(mut conversation)) => {
                        if let Err(error) = snapshot.check(&file) {
                            failures.record(&file, error);
                            continue;
                        }
                        root.apply_workspace_rewrite(&mut conversation);
                        on_conversation(conversation)?;
                        if let Err(error) = snapshot.check(&file) {
                            failures.record(&file, error);
                        } else {
                            hooks.complete(&SourceCompletion {
                                source: discovered,
                                required_sidecars: Vec::new(),
                                conversations_emitted: 1,
                            })?;
                        }
                    }
                    Ok(None) => {
                        if let Err(error) = snapshot.check(&file) {
                            failures.record(&file, error);
                        }
                    }
                    Err(error) => {
                        failures.record(&file, error);
                    }
                }
            }
        }
        failures.finish("prime_agent")
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::ScanRoot;
    use std::io::{self, BufReader, Cursor, Read};
    use tempfile::TempDir;

    fn sessions_dir(tmp: &TempDir) -> PathBuf {
        let dir = tmp.path().join(".prime/agent/sessions");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_session(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, lines.join("\n")).unwrap();
        path
    }

    const HEADER: &str = r#"{"type":"session","version":3,"id":"0192aa11-0000-7000-8000-000000000001","timestamp":"2026-01-05T10:00:00.000Z","cwd":"/work/project"}"#;

    fn msg(id: &str, parent: Option<&str>, message: &str) -> String {
        let parent = parent.map_or_else(|| "null".to_string(), |p| format!("\"{p}\""));
        format!(
            r#"{{"type":"message","id":"{id}","parentId":{parent},"timestamp":"2026-01-05T10:00:01.000Z","message":{message}}}"#
        )
    }

    struct FailingReader(io::ErrorKind);

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated Prime source failure"))
        }
    }

    #[test]
    fn read_failure_discards_a_complete_session_prefix() {
        let path = Path::new("prime-session.jsonl");
        let prefix = format!(
            "{HEADER}\n{}\n",
            msg("aaaa0001", None, r#"{"role":"user","content":"prefix"}"#)
        );
        let complete = parse_session_reader(path, Cursor::new(&prefix))
            .unwrap()
            .unwrap();
        assert_eq!(complete.messages.len(), 1);
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            let error = parse_session_reader(path, reader).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("prime-session.jsonl"));
        }
    }

    #[test]
    fn invalid_utf8_record_does_not_hide_the_active_branch_suffix() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        let path = dir.join("damaged-utf8.jsonl");
        let mut bytes = format!(
            "{HEADER}\n{}\n",
            msg("aaaa0001", None, r#"{"role":"user","content":"before"}"#)
        )
        .into_bytes();
        bytes.extend_from_slice(b"\xff\xfe damaged record\n");
        bytes.extend_from_slice(
            msg(
                "aaaa0002",
                Some("aaaa0001"),
                r#"{"role":"assistant","content":"after"}"#,
            )
            .as_bytes(),
        );
        fs::write(&path, &bytes).unwrap();

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::with_roots(
            tmp.path().join("cass-data"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, path);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, path);
        assert_eq!(conversations[0].metadata["tree_integrity"], "ok");
        assert_eq!(conversations[0].metadata["total_entry_count"], 2);
        assert_eq!(
            conversations[0]
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            ["before", "after"]
        );
        assert_eq!(fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn scan_keeps_sibling_branches_with_active_membership() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "s1.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"first question","timestamp":1767607201000}"#,
                ),
                &msg(
                    "aaaa0002",
                    Some("aaaa0001"),
                    r#"{"role":"assistant","content":[{"type":"text","text":"abandoned answer"}],"provider":"openai","model":"gpt-4o","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15},"stopReason":"stop","timestamp":1767607202000}"#,
                ),
                // Branch: a second child of aaaa0001 becomes the active leaf
                // chain; aaaa0002 is the abandoned sibling.
                &msg(
                    "aaaa0003",
                    Some("aaaa0001"),
                    r#"{"role":"assistant","content":[{"type":"text","text":"kept answer"},{"type":"thinking","thinking":"quiet plan"}],"provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":12,"output":7,"cacheRead":1,"cacheWrite":2,"totalTokens":22},"stopReason":"stop","timestamp":1767607203000}"#,
                ),
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "prime_agent");
        assert_eq!(
            conv.external_id.as_deref(),
            Some("0192aa11-0000-7000-8000-000000000001")
        );
        assert_eq!(conv.workspace.as_deref(), Some(Path::new("/work/project")));
        // The shared user entry occurs once. Both replies remain searchable,
        // with the sibling excluded only from active branch/context selection.
        assert_eq!(conv.messages.len(), 3);
        assert!(conv.messages[1].content.contains("abandoned answer"));
        assert_eq!(conv.messages[1].extra["cass"]["on_active_branch"], false);
        assert_eq!(conv.messages[1].extra["cass"]["in_active_context"], false);
        assert!(conv.messages[2].content.contains("kept answer"));
        assert!(conv.messages[2].content.contains("quiet plan"));
        assert_eq!(conv.messages[2].extra["cass"]["on_active_branch"], true);
        assert_eq!(conv.metadata["total_entry_count"], 3);
        assert_eq!(conv.metadata["active_branch_entry_count"], 2);
        assert_eq!(conv.metadata["omitted_branch_entry_count"], 0);
        assert_eq!(conv.metadata["inactive_branch_entry_count"], 1);
        assert_eq!(conv.metadata["tree_integrity"], "ok");
        assert_eq!(conv.metadata["model"], "claude-sonnet-4-5");
        assert_eq!(conv.messages[2].extra["usage"]["totalTokens"], 22);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn header_validation_rejects_future_versions_and_foreign_files() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "future.jsonl",
            &[
                r#"{"type":"session","version":4,"id":"u1","timestamp":"2026-01-05T10:00:00.000Z","cwd":"/w"}"#,
                &msg("aaaa0001", None, r#"{"role":"user","content":"hi"}"#),
            ],
        );
        write_session(
            &dir,
            "foreign.jsonl",
            &[r#"{"role":"user","content":"a pi-style record, no header"}"#],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn message_policy_covers_tools_bash_custom_and_images() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "policy.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":[{"type":"text","text":"look at this"},{"type":"image","data":"aGVsbG8=","mimeType":"image/png"}],"timestamp":1767607201000}"#,
                ),
                &msg(
                    "aaaa0002",
                    Some("aaaa0001"),
                    r#"{"role":"assistant","content":[{"type":"toolCall","id":"call_1","name":"bash","arguments":{"command":"ls"}}],"provider":"openai","model":"gpt-4o","stopReason":"toolUse","timestamp":1767607202000}"#,
                ),
                &msg(
                    "aaaa0003",
                    Some("aaaa0002"),
                    r#"{"role":"toolResult","toolCallId":"call_1","toolName":"bash","content":[{"type":"text","text":"README.md"}],"isError":false,"timestamp":1767607203000}"#,
                ),
                &msg(
                    "aaaa0004",
                    Some("aaaa0003"),
                    r#"{"role":"bashExecution","command":"echo hidden","output":"hidden","excludeFromContext":true,"timestamp":1767607204000}"#,
                ),
                &msg(
                    "aaaa0005",
                    Some("aaaa0004"),
                    r#"{"role":"bashExecution","command":"echo visible","output":"visible-output","exitCode":0,"cancelled":false,"truncated":false,"timestamp":1767607205000}"#,
                ),
                r#"{"type":"custom_message","id":"aaaa0006","parentId":"aaaa0005","timestamp":"2026-01-05T10:00:06.000Z","customType":"my-ext","content":"injected context","display":true}"#,
                r#"{"type":"custom_message","id":"aaaa0007","parentId":"aaaa0006","timestamp":"2026-01-05T10:00:07.000Z","customType":"session-command","content":"/resume plumbing","display":false}"#,
                r#"{"type":"custom","id":"aaaa0008","parentId":"aaaa0007","timestamp":"2026-01-05T10:00:08.000Z","customType":"my-ext","data":{"count":42}}"#,
                r#"{"type":"compaction","id":"aaaa0009","parentId":"aaaa0008","timestamp":"2026-01-05T10:00:09.000Z","summary":"earlier work summarized","firstKeptEntryId":"aaaa0003","tokensBefore":50000}"#,
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        let contents: Vec<&str> = conv.messages.iter().map(|m| m.content.as_str()).collect();

        // Image became a bounded placeholder; no base64 anywhere.
        assert!(contents[0].contains("[image: image/png]"));
        assert!(!conv.messages[0].extra.to_string().contains("aGVsbG8="));
        // Assistant toolCall became a structured invocation.
        let invocation = &conv.messages[1].invocations[0];
        assert_eq!(invocation.name, "bash");
        assert_eq!(invocation.call_id.as_deref(), Some("call_1"));
        // toolResult projected to role "tool" with join metadata.
        assert_eq!(conv.messages[2].role, "tool");
        assert_eq!(conv.messages[2].extra["toolCallId"], "call_1");
        // Context-excluded shell runs are part of the archive but stay out of
        // the active model context.
        let excluded = conv
            .messages
            .iter()
            .find(|m| m.content.contains("echo hidden"))
            .unwrap();
        assert_eq!(excluded.extra["cass"]["in_active_context"], false);
        assert!(contents.iter().any(|c| c.contains("visible-output")));
        // Extension message kept, session-command plumbing excluded, custom
        // extension STATE never becomes a message.
        assert!(contents.iter().any(|c| c.contains("injected context")));
        assert!(!contents.iter().any(|c| c.contains("/resume plumbing")));
        assert!(!conv.messages.iter().any(|m| m.content.contains("42")));
        // Compaction summary is a labeled system turn.
        let compaction = conv
            .messages
            .iter()
            .find(|m| m.content.contains("earlier work summarized"))
            .unwrap();
        assert_eq!(compaction.role, "system");
    }

    #[test]
    fn env_override_precedence_is_pure_and_empty_safe() {
        let home = Path::new("/home/u");
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                Some("/direct/sessions"),
                Some("/legacy"),
                Some("/agent-home"),
                Some(home)
            ),
            vec![PathBuf::from("/direct/sessions")]
        );
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                None,
                Some("/legacy/sessions"),
                Some("/agent-home"),
                Some(home)
            ),
            vec![PathBuf::from("/legacy/sessions")]
        );
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                Some(""),
                None,
                Some("/agent-home"),
                Some(home)
            ),
            vec![PathBuf::from("/agent-home/sessions")]
        );
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(None, None, Some(""), Some(home)),
            vec![PathBuf::from("/home/u/.prime/agent/sessions")]
        );
    }

    #[test]
    fn malformed_final_line_is_forgiven_interior_damage_is_counted() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "damaged.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"kept early"}"#,
                ),
                r#"{"type":"message","id":"aaaa0002","broken"#,
                &msg(
                    "aaaa0003",
                    Some("aaaa0001"),
                    r#"{"role":"assistant","content":[{"type":"text","text":"kept late"}],"timestamp":1767607203000}"#,
                ),
                r#"{"type":"message","truncated-live-write"#,
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.messages.len(), 2);
        assert!(conv.messages[0].content.contains("kept early"));
        assert!(conv.messages[1].content.contains("kept late"));
        assert_eq!(conv.metadata["malformed_interior_records"], 1);
    }

    #[test]
    fn broken_tree_falls_back_to_file_order_with_integrity_flag() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "orphan.jsonl",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"first"}"#),
                // Missing parent: bbbb9999 never appears.
                &msg(
                    "aaaa0002",
                    Some("bbbb9999"),
                    r#"{"role":"assistant","content":[{"type":"text","text":"suffix"}]}"#,
                ),
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(
            conv.metadata["tree_integrity"],
            "broken_fallback_file_order"
        );
        assert_eq!(conv.messages.len(), 2);
    }

    #[test]
    fn session_info_name_wins_over_first_user_line() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "named.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"raw first line"}"#,
                ),
                r#"{"type":"session_info","id":"aaaa0002","parentId":"aaaa0001","timestamp":"2026-01-05T10:00:05.000Z","name":"Refactor auth module"}"#,
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs[0].title.as_deref(), Some("Refactor auth module"));
    }

    #[test]
    fn header_only_shell_produces_no_conversation() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(&dir, "shell.jsonl", &[HEADER]);

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }

    #[test]
    fn explicit_scan_roots_expand_prime_layouts() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "s1.jsonl",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"via root"}"#),
            ],
        );

        let connector = PrimeAgentConnector::new();
        // The copied-home form: root points at the home containing `.prime/`.
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(tmp.path().to_path_buf())],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("via root"));
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn explicit_session_file_preserves_target_and_remote_provenance() {
        use crate::types::{Origin, Platform};

        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp).join("older-project");
        fs::create_dir_all(&dir).unwrap();
        let target = write_session(
            &dir,
            "custom-target.JSONL",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"target"}"#),
            ],
        );
        write_session(
            &dir,
            "unindexed-sibling.jsonl",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"sibling"}"#),
            ],
        );
        let before = fs::read(&target).unwrap();
        let origin = Origin::remote_with_host("prime-mirror", "workstation");
        let root = ScanRoot::remote(target.clone(), origin.clone(), Some(Platform::Macos))
            .with_rewrite("/work", "/mirrored-work");
        let ctx = ScanContext::with_roots(tmp.path().join("cass-data"), vec![root], None);
        let connector = PrimeAgentConnector::new();

        let roots = PrimeAgentConnector::source_roots(&ctx);
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].path, target);
        assert_eq!(roots[0].origin, origin);
        assert_eq!(roots[0].platform, Some(Platform::Macos));
        assert_eq!(
            roots[0].rewrite_workspace("/work/project", Some("prime_agent")),
            "/mirrored-work/project"
        );
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1, "must not capture the sibling");
        assert_eq!(discovered[0].source_path, target);
        assert_eq!(discovered[0].scan_root, target);
        assert_eq!(discovered[0].provider_slug, "prime_agent");
        assert_eq!(discovered[0].origin, origin);
        assert_eq!(discovered[0].platform, Some(Platform::Macos));
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1, "must not ingest the sibling");
        assert_eq!(convs[0].source_path, target);
        assert_eq!(convs[0].agent_slug, "prime_agent");
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "target");
        assert_eq!(fs::read(&target).unwrap(), before);
    }

    #[test]
    fn explicit_session_roots_reject_foreign_files_and_store_escape() {
        let tmp = TempDir::new().unwrap();
        let prime = sessions_dir(&tmp);
        let connector = PrimeAgentConnector::new();
        for relative in [".pi/agent/sessions", ".omp/agent/sessions", "generic-logs"] {
            let dir = tmp.path().join(relative);
            fs::create_dir_all(&dir).unwrap();
            let file = write_session(
                &dir,
                "foreign.jsonl",
                &[
                    HEADER,
                    &msg("aaaa0001", None, r#"{"role":"user","content":"foreign"}"#),
                ],
            );
            // This is a valid shared wire-format session. Its provider path,
            // not header parse failure, must prevent Prime from claiming it.
            assert!(parse_session_file(&file).unwrap().is_some());
            let escaped = prime.join("../../..").join(relative).join("foreign.jsonl");
            for path in [dir, file, escaped] {
                let ctx = ScanContext::with_roots(
                    tmp.path().join("cass-data"),
                    vec![ScanRoot::local(path.clone())],
                    None,
                );
                assert!(
                    connector.discover_source_files(&ctx).unwrap().is_empty(),
                    "must not capture {}",
                    path.display()
                );
                assert!(
                    connector.scan(&ctx).unwrap().is_empty(),
                    "must not claim {}",
                    path.display()
                );
            }
        }
    }

    #[test]
    fn explicit_configured_roots_honor_environment_precedence() {
        const CHILD_HOME: &str = "FAD_PRIME_EXPLICIT_ROOT_TEST_HOME";
        const WINNER: &str = "FAD_PRIME_EXPLICIT_ROOT_TEST_WINNER";
        if let Ok(home) = dotenvy::var(CHILD_HOME) {
            let home = PathBuf::from(home);
            let winner = home.join(dotenvy::var(WINNER).unwrap());
            let target = winner.join("target.jsonl");
            let sibling = winner.join("sibling.jsonl");
            let connector = PrimeAgentConnector::new();
            // Ordinary default detection and explicit watch roots must resolve
            // the same winning override, including tilde expansion.
            let default_ctx = ScanContext::local_default(home.join("cass-data"), None);
            let default_convs = connector.scan(&default_ctx).unwrap();
            assert_eq!(default_convs.len(), 2);
            assert!(
                default_convs
                    .iter()
                    .all(|conv| conv.source_path == target || conv.source_path == sibling)
            );
            for path in [&winner, &target] {
                let ctx = ScanContext::with_roots(
                    home.join("cass-data"),
                    vec![ScanRoot::local(path.clone())],
                    None,
                );
                let mut expected = if path == &target {
                    vec![target.clone()]
                } else {
                    vec![target.clone(), sibling.clone()]
                };
                expected.sort();
                let mut discovered: Vec<_> = connector
                    .discover_source_files(&ctx)
                    .unwrap()
                    .into_iter()
                    .map(|source| source.source_path)
                    .collect();
                discovered.sort();
                assert_eq!(discovered, expected, "discovery must retain exact scope");
                let convs = connector.scan(&ctx).unwrap();
                assert!(convs.iter().all(|conv| conv.agent_slug == "prime_agent"));
                let mut scanned: Vec<_> = convs.into_iter().map(|conv| conv.source_path).collect();
                scanned.sort();
                assert_eq!(scanned, expected, "scan must retain exact scope");
            }
            for relative in ["selected", "legacy", "agent-home/sessions"] {
                let root = home.join(relative);
                if root == winner {
                    continue;
                }
                for path in [root.clone(), root.join("target.jsonl")] {
                    let ctx = ScanContext::with_roots(
                        home.join("cass-data"),
                        vec![ScanRoot::local(path.clone())],
                        None,
                    );
                    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
                    assert!(
                        connector.scan(&ctx).unwrap().is_empty(),
                        "lower-priority override must not admit {}",
                        path.display()
                    );
                }
            }
            return;
        }

        launch_configured_root_override_cases(CHILD_HOME, WINNER);
    }

    fn launch_configured_root_override_cases(child_home: &str, winner_key: &str) {
        let tmp = TempDir::new().unwrap();
        for relative in ["selected", "legacy", "agent-home/sessions"] {
            let dir = tmp.path().join(relative);
            fs::create_dir_all(&dir).unwrap();
            for name in ["target.jsonl", "sibling.jsonl"] {
                write_session(
                    &dir,
                    name,
                    &[
                        HEADER,
                        &msg(
                            "aaaa0001",
                            None,
                            r#"{"role":"user","content":"configured"}"#,
                        ),
                    ],
                );
            }
        }
        for (session, legacy, agent, winner) in [
            ("~/selected", "~/legacy", "~/agent-home", "selected"),
            ("", "~/legacy", "~/agent-home", "legacy"),
            (" ", "", "~/agent-home", "agent-home/sessions"),
        ] {
            // A child test process exercises the actual environment-based
            // public scan/discovery path without unsafe process-env mutation.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "connectors::prime_agent::tests::explicit_configured_roots_honor_environment_precedence",
                    "--nocapture",
                ])
                .current_dir(tmp.path())
                .env("HOME", tmp.path())
                .env("USERPROFILE", tmp.path())
                .env(child_home, tmp.path())
                .env(winner_key, winner)
                .env("PRIME_AGENT_SESSION_DIR", session)
                .env("PRIME_AGENT_CODING_AGENT_SESSION_DIR", legacy)
                .env("PRIME_AGENT_CODING_AGENT_DIR", agent)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "override case {winner}:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn credential_bearing_git_urls_are_stripped_from_metadata() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "git.jsonl",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"work"}"#),
                r#"{"type":"git_state","id":"aaaa0002","parentId":"aaaa0001","timestamp":"2026-01-05T10:00:05.000Z","branch":"main","remote":"https://user:hunter2token@github.com/org/repo.git"}"#,
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        let git = convs[0].metadata["git_state"].to_string();
        assert!(!git.contains("hunter2token"));
        assert!(git.contains("github.com/org/repo.git"));
    }

    #[test]
    fn env_overrides_expand_a_leading_tilde() {
        let home = Path::new("/home/u");
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                Some("~/custom/sessions"),
                None,
                None,
                Some(home)
            ),
            vec![PathBuf::from("/home/u/custom/sessions")]
        );
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                None,
                Some("~/legacy/sessions"),
                None,
                Some(home)
            ),
            vec![PathBuf::from("/home/u/legacy/sessions")]
        );
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(None, None, Some("~"), Some(home)),
            vec![PathBuf::from("/home/u/sessions")]
        );
        // `~user` is not a tilde Prime expands; keep it verbatim.
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(
                Some("~other/sessions"),
                None,
                None,
                Some(home)
            ),
            vec![PathBuf::from("~other/sessions")]
        );
        // Without a known home the raw value survives rather than being
        // silently rooted at the process working directory.
        assert_eq!(
            PrimeAgentConnector::session_dirs_from_overrides(Some("~/sessions"), None, None, None),
            vec![PathBuf::from("~/sessions")]
        );
    }

    #[test]
    fn version_one_is_linear_and_v2_hook_messages_are_migrated() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        // v1: no `version`, no tree ids — file order is the branch.
        write_session(
            &dir,
            "v1.jsonl",
            &[
                r#"{"type":"session","id":"v1-session","timestamp":"2026-01-05T10:00:00.000Z","cwd":"/w"}"#,
                r#"{"type":"message","timestamp":"2026-01-05T10:00:01.000Z","message":{"role":"user","content":"v1 first"}}"#,
                r#"{"type":"message","timestamp":"2026-01-05T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"v1 second"}],"model":"gpt-4o"}}"#,
            ],
        );
        // v2: `hookMessage` is the pre-v3 spelling of the `custom` role.
        write_session(
            &dir,
            "v2.jsonl",
            &[
                r#"{"type":"session","version":2,"id":"v2-session","timestamp":"2026-01-05T10:00:00.000Z","cwd":"/w"}"#,
                &msg("bbbb0001", None, r#"{"role":"user","content":"v2 first"}"#),
                &msg(
                    "bbbb0002",
                    Some("bbbb0001"),
                    r#"{"role":"hookMessage","customType":"my-hook","content":"hook context","display":false}"#,
                ),
                &msg(
                    "bbbb0003",
                    Some("bbbb0002"),
                    r#"{"role":"hookMessage","customType":"session-command","content":"hidden plumbing"}"#,
                ),
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let mut convs = connector.scan(&ctx).unwrap();
        convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));
        assert_eq!(convs.len(), 2);

        let v1 = &convs[0];
        assert_eq!(v1.external_id.as_deref(), Some("v1-session"));
        assert_eq!(v1.metadata["session_version"], 1);
        assert_eq!(v1.metadata["tree_integrity"], "ok");
        assert_eq!(v1.metadata["omitted_branch_entry_count"], 0);
        assert_eq!(v1.messages.len(), 2);
        assert!(v1.messages[0].content.contains("v1 first"));
        assert!(v1.messages[1].content.contains("v1 second"));

        let v2 = &convs[1];
        assert_eq!(v2.metadata["session_version"], 2);
        let hook = v2
            .messages
            .iter()
            .find(|m| m.content.contains("hook context"))
            .expect("v2 hookMessage should be migrated to the custom role");
        assert_eq!(hook.extra["source_role"], "custom");
        assert_eq!(hook.extra["customType"], "my-hook");
        assert!(
            !v2.messages
                .iter()
                .any(|m| m.content.contains("hidden plumbing")),
            "excluded custom types stay excluded under the v2 spelling"
        );
    }

    #[test]
    fn child_usage_attribution_is_metadata_only_and_never_double_counted() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "rlm.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"delegate this"}"#,
                ),
                &msg(
                    "aaaa0002",
                    Some("aaaa0001"),
                    r#"{"role":"assistant","content":[{"type":"text","text":"delegated"}],"provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":100,"output":40,"cacheRead":7,"cacheWrite":3},"timestamp":1767607202000}"#,
                ),
                r#"{"type":"child_usage_attributed","id":"aaaa0003","parentId":"aaaa0002","timestamp":"2026-01-05T10:00:03.000Z","childSessionId":"child-1","usage":{"input":9000,"output":8000}}"#,
            ],
        );

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir, None);
        let convs = connector.scan(&ctx).unwrap();
        let conv = &convs[0];

        // Structured metadata only: never a searchable turn.
        assert_eq!(conv.metadata["child_usage_attributed"]["count"], 1);
        assert_eq!(
            conv.metadata["child_usage_attributed"]["entries"][0]["childSessionId"],
            "child-1"
        );
        assert!(!conv.messages.iter().any(|m| m.content.contains("child-1")));

        // Token extraction sees the assistant's DIRECT usage only; the
        // child's 9000/8000 is not added, so a separately indexed child file
        // cannot be counted twice.
        let assistant = conv
            .messages
            .iter()
            .find(|m| m.role == "assistant")
            .unwrap();
        let usage = crate::connectors::extract_tokens_for_agent(
            "prime_agent",
            &assistant.extra,
            &assistant.content,
            &assistant.role,
        );
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(40));
        assert_eq!(usage.cache_read_tokens, Some(7));
        assert_eq!(usage.cache_creation_tokens, Some(3));
        assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
    }

    #[test]
    fn discovery_surfaces_candidates_that_parsing_rejects() {
        let tmp = TempDir::new().unwrap();
        let dir = sessions_dir(&tmp);
        write_session(
            &dir,
            "good.jsonl",
            &[
                HEADER,
                &msg("aaaa0001", None, r#"{"role":"user","content":"kept"}"#),
            ],
        );
        write_session(
            &dir,
            "future.jsonl",
            &[
                r#"{"type":"session","version":99,"id":"future","timestamp":"2026-01-05T10:00:00.000Z","cwd":"/w"}"#,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"unreadable"}"#,
                ),
            ],
        );
        write_session(&dir, "torn.jsonl", &["{ not json at all"]);

        let connector = PrimeAgentConnector::new();
        let ctx = ScanContext::local_default(dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1, "only the valid session parses");

        // Discovery is pre-parse: CASS must still be able to raw-mirror the
        // files this connector refuses to normalize.
        let discovered: Vec<PathBuf> = connector
            .discover_source_files(&ctx)
            .unwrap()
            .into_iter()
            .map(|source| source.source_path)
            .collect();
        for name in ["good.jsonl", "future.jsonl", "torn.jsonl"] {
            assert!(
                discovered.contains(&dir.join(name)),
                "discovery should surface {name}"
            );
        }
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn prime_and_pi_stores_do_not_cross_identify() {
        use crate::connectors::pi_agent::PiAgentConnector;

        let tmp = TempDir::new().unwrap();
        let prime_sessions = sessions_dir(&tmp);
        write_session(
            &prime_sessions,
            "0192aa11-0000-7000-8000-000000000001.jsonl",
            &[
                HEADER,
                &msg(
                    "aaaa0001",
                    None,
                    r#"{"role":"user","content":"prime work"}"#,
                ),
            ],
        );

        let pi_sessions = tmp.path().join(".pi/agent/sessions");
        fs::create_dir_all(&pi_sessions).unwrap();
        fs::write(
            pi_sessions.join("2026-01-05T10-00-00_uuid1.jsonl"),
            [
                r#"{"type":"session","id":"pi-sess-1","timestamp":"2026-01-05T10:00:00Z","cwd":"/w","provider":"anthropic","modelId":"claude-3-opus"}"#,
                r#"{"type":"message","timestamp":"2026-01-05T10:00:01Z","message":{"role":"user","content":"pi work"}}"#,
            ]
            .join("\n"),
        )
        .unwrap();

        // A neutral data_dir: neither connector may fall back to real
        // home-directory stores during the test.
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();

        // Prime, pointed at the Pi store, claims nothing.
        let prime = PrimeAgentConnector::new();
        let prime_on_pi = ScanContext::with_roots(
            data_dir.clone(),
            vec![ScanRoot::local(tmp.path().join(".pi"))],
            None,
        );
        assert!(prime.scan(&prime_on_pi).unwrap().is_empty());
        assert!(
            prime
                .discover_source_files(&prime_on_pi)
                .unwrap()
                .is_empty()
        );

        // Pi, pointed at the Prime store, claims nothing.
        let pi = PiAgentConnector::new();
        let pi_on_prime = ScanContext::with_roots(
            data_dir.clone(),
            vec![ScanRoot::local(tmp.path().join(".prime"))],
            None,
        );
        assert!(
            pi.scan(&pi_on_prime).unwrap().is_empty(),
            "pi_agent must not relabel Prime sessions as pi_agent"
        );

        // Each still finds its own store, with its own slug.
        let prime_convs = prime
            .scan(&ScanContext::with_roots(
                data_dir.clone(),
                vec![ScanRoot::local(tmp.path().join(".prime"))],
                None,
            ))
            .unwrap();
        assert_eq!(prime_convs.len(), 1);
        assert_eq!(prime_convs[0].agent_slug, "prime_agent");

        let pi_convs = pi
            .scan(&ScanContext::with_roots(
                data_dir.clone(),
                vec![ScanRoot::local(tmp.path().join(".pi"))],
                None,
            ))
            .unwrap();
        assert_eq!(pi_convs.len(), 1);
        assert_eq!(pi_convs[0].agent_slug, "pi_agent");
    }
}
