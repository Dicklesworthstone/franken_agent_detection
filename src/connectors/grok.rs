//! Grok Build (`grok`) connector.
//!
//! Grok Build is xAI's official terminal coding agent (installed from
//! `x.ai/cli` to `~/.grok/bin/grok`). It stores each session in its own
//! directory under `$GROK_HOME/sessions/` (default `~/.grok/sessions/`),
//! grouped by percent-encoded working directory:
//!
//! ```text
//! $GROK_HOME/sessions/<percent-encoded-cwd>/<session-uuid>/
//!   summary.json       ← metadata: id, cwd, title, timestamps, model, counts
//!   updates.jsonl      ← ACP session-update stream (authoritative log)
//!   chat_history.jsonl ← raw chat messages sent to the model
//!   plan.json, events.jsonl, rewind_points.jsonl, …  (ignored)
//! $GROK_HOME/sessions/<percent-encoded-cwd>/prompt_history.jsonl  (ignored)
//! $GROK_HOME/sessions/session_search.sqlite                       (ignored)
//! ```
//!
//! The CLI's bundled docs (`~/.grok/docs/user-guide/17-sessions.md`) state
//! that `updates.jsonl` "is the authoritative conversation log that drives
//! `/resume` and session restore", so it is the primary read path here;
//! `summary.json` supplies metadata. When a session's `updates.jsonl` carries
//! no message-bearing events (e.g. every model call failed), the raw
//! `chat_history.jsonl` is consulted so the user's prompts still index.
//!
//! ## `updates.jsonl` line envelope (empirical, grok 0.2.103)
//!
//! ```json
//! {"timestamp": 1784388059,
//!  "method": "session/update",             // or "_x.ai/session/update"
//!  "params": {
//!    "sessionId": "<uuid>",
//!    "update": {"sessionUpdate": "<kind>", …},
//!    "_meta": {"eventId": "…", "agentTimestampMs": 1784388056266}}}
//! ```
//!
//! Some lines carry `_meta` inside `update` instead (observed:
//! `user_message_chunk` had `update._meta.modelId` / `promptIndex`), so both
//! locations are consulted. `sessionUpdate` kinds are the Agent Client
//! Protocol standard set (`user_message_chunk`, `agent_message_chunk`,
//! `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`) plus x.ai
//! extensions observed empirically (`hook_execution`, `retry_state`). Unknown
//! kinds are skipped tolerantly; consecutive same-kind streaming chunks are
//! coalesced into one message.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use super::flatten_content;
use super::jsonl::JsonlLines;
use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::utils::{
    env_path_nonempty, excluded_scan_paths_from_env, path_is_excluded, read_capped,
    unwrap_skill_invocations,
};
use super::{Connector, file_modified_since, franken_detection_for_connector, parse_timestamp};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
    reindex_messages,
};

/// Normalized agent slug emitted for every Grok Build conversation.
const AGENT_SLUG: &str = "grok";
#[cfg(feature = "grok-sqlite")]
mod agent_host;
const SESSION_STORE: &[&str] = &[".grok", "sessions"];

/// Connector for xAI's Grok Build (`grok`) coding agent.
pub struct GrokConnector;

impl Default for GrokConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl GrokConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Base data directory. Respects the CLI-documented `GROK_HOME` override,
    /// otherwise `~/.grok`.
    fn base_root() -> PathBuf {
        if let Some(explicit) = env_path_nonempty("GROK_HOME") {
            return explicit;
        }
        dirs::home_dir().unwrap_or_default().join(".grok")
    }

    /// The sessions root under a base directory.
    fn sessions_root_of(base: &Path) -> PathBuf {
        base.join("sessions")
    }

    /// A session directory is recognized by its `updates.jsonl` or, for a
    /// degraded/partial session, a `chat_history.jsonl`.
    fn is_session_dir(path: &Path) -> bool {
        path.join("updates.jsonl").is_file() || path.join("chat_history.jsonl").is_file()
    }

    fn source_roots(ctx: &ScanContext) -> Vec<GrokRoot> {
        let mut roots = if ctx.use_default_detection() {
            let path = &ctx.data_dir;
            #[cfg(feature = "grok-sqlite")]
            if agent_host::is_scoped_path(path) {
                return vec![GrokRoot::local(path.clone())];
            }
            let scoped = Self::file_event_scope(path).is_some()
                || Self::is_session_dir(path)
                || path.join("sessions").is_dir()
                || path
                    .file_name()
                    .is_some_and(|name| name == "sessions" || name == ".grok");
            if env_path_nonempty("GROK_HOME").is_none() && scoped {
                vec![GrokRoot::local(path.clone())]
            } else {
                vec![GrokRoot::local(Self::base_root())]
            }
        } else {
            ctx.scan_roots
                .iter()
                .filter_map(GrokRoot::from_scan_root)
                .collect()
        };
        roots.sort_by(|a, b| a.root.path.cmp(&b.root.path));
        roots.dedup_by(|a, b| a.root.path == b.root.path);
        roots
    }

    /// Recognize an exact native source event even after that file was removed.
    /// A group .cwd event refreshes its immediate sessions; other events belong
    /// to one session. Names of unrelated files never broaden the scan.
    fn file_event_scope(path: &Path) -> Option<(&Path, bool)> {
        if path.is_dir() {
            return None;
        }
        match path.file_name()?.to_str()? {
            "updates.jsonl" | "chat_history.jsonl" | "summary.json" => {
                Some((path.parent()?, false))
            }
            ".cwd" => Some((path.parent()?, true)),
            _ => None,
        }
    }

    /// Resolve directories, exact transcript/metadata files, and deletion
    /// events without leaving the supplied provider scope.
    fn session_dirs(scan_target: &Path) -> Vec<PathBuf> {
        if let Some((directory, group_event)) = Self::file_event_scope(scan_target) {
            if !group_event {
                return Self::is_session_dir(directory)
                    .then(|| directory.to_path_buf())
                    .into_iter()
                    .collect();
            }
            let mut sessions: Vec<_> = fs::read_dir(directory)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir() && Self::is_session_dir(path))
                .collect();
            sessions.sort();
            return sessions;
        }
        if Self::is_session_dir(scan_target) {
            return vec![scan_target.to_path_buf()];
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        let sessions_root = Self::sessions_root_of(scan_target);
        let group_root = if sessions_root.is_dir() {
            sessions_root
        } else if scan_target.is_dir() {
            scan_target.to_path_buf()
        } else {
            return candidates;
        };

        for group in fs::read_dir(&group_root).into_iter().flatten().flatten() {
            let group_path = group.path();
            if !group_path.is_dir() {
                continue;
            }
            if Self::is_session_dir(&group_path) {
                candidates.push(group_path);
                continue;
            }
            for session in fs::read_dir(&group_path).into_iter().flatten().flatten() {
                let session_dir = session.path();
                if session_dir.is_dir() && Self::is_session_dir(&session_dir) {
                    candidates.push(session_dir);
                }
            }
        }

        candidates.sort();
        candidates.dedup();
        candidates
    }
}

fn source_identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Original names supply identity, while the local copy bounds filesystem reads.
struct GrokRoot {
    root: ScanRoot,
    copy_boundary: Option<PathBuf>,
    original_group: Option<String>,
    original_session: Option<String>,
}

impl GrokRoot {
    fn local(path: PathBuf) -> Self {
        Self {
            root: ScanRoot::local(path),
            copy_boundary: None,
            original_group: None,
            original_session: None,
        }
    }

    fn from_scan_root(root: &ScanRoot) -> Option<Self> {
        if root.origin.is_remote() && root.mirrored_source_path.is_some() {
            let suffix = root
                .mirrored_source_suffix(SESSION_STORE)
                .unwrap_or_default();
            let selected = match suffix.as_slice() {
                [_, _, "updates.jsonl" | "chat_history.jsonl"] => {
                    root.mirrored_file_in_store(SESSION_STORE)?
                }
                [] | [_] | [_, _] => root.with_path(root.mirrored_store(SESSION_STORE)?),
                _ => return None,
            };
            return Some(Self {
                copy_boundary: Some(source_identity(&selected.path)),
                root: selected,
                original_group: suffix.first().map(|name| (*name).to_owned()),
                original_session: suffix.get(1).map(|name| (*name).to_owned()),
            });
        }
        Some(Self {
            root: root.clone(),
            copy_boundary: None,
            original_group: None,
            original_session: None,
        })
    }

    fn session_dirs(&self) -> Vec<PathBuf> {
        if self.original_session.is_some() {
            // A copied session (including a contents-only copy) is terminal.
            // For a lone transcript its containing directory is transport only.
            if self.root.mirrored_source_path.is_some() {
                return self
                    .root
                    .path
                    .parent()
                    .map(Path::to_owned)
                    .into_iter()
                    .collect();
            }
            return vec![self.root.path.clone()];
        }
        GrokConnector::session_dirs(&self.root.path)
    }

    fn contains(&self, path: &Path) -> bool {
        self.copy_boundary.as_ref().is_none_or(|boundary| {
            path.starts_with(&self.root.path) && source_identity(path).starts_with(boundary)
        })
    }
}

/// Select allowed files once, before callbacks can change the source directory.
/// Missing optional metadata stays absent until a later scan.
struct SessionFiles {
    updates: Option<PathBuf>,
    history: Option<PathBuf>,
    summary: Option<PathBuf>,
    cwd: Option<PathBuf>,
    original_group: Option<String>,
    original_session: Option<String>,
}

impl SessionFiles {
    fn select(directory: &Path, root: &GrokRoot, excluded: &[PathBuf]) -> Option<Self> {
        let updates = directory.join("updates.jsonl");
        if path_is_excluded(directory, excluded)
            || (root.contains(&updates) && path_is_excluded(&updates, excluded))
        {
            return None;
        }
        let admitted = |path: PathBuf| {
            (root.contains(&path) && path.is_file() && !path_is_excluded(&path, excluded))
                .then_some(path)
        };
        let updates = admitted(updates);
        let history = admitted(directory.join("chat_history.jsonl"));
        if updates.is_none() && history.is_none() {
            return None;
        }
        let cwd = directory
            .parent()
            .and_then(|group| admitted(group.join(".cwd")));
        Some(Self {
            updates,
            history,
            summary: admitted(directory.join("summary.json")),
            cwd,
            original_group: root.original_group.clone(),
            original_session: root.original_session.clone(),
        })
    }

    fn paths(&self) -> impl Iterator<Item = &Path> {
        [
            self.updates.as_deref(),
            self.history.as_deref(),
            self.summary.as_deref(),
            self.cwd.as_deref(),
        ]
        .into_iter()
        .flatten()
    }

    fn modified_since(&self, since_ts: Option<i64>) -> bool {
        since_ts.is_none() || self.paths().any(|path| file_modified_since(path, since_ts))
    }

    fn discovered(&self, root: &ScanRoot) -> Vec<DiscoveredSourceFile> {
        [
            (
                self.updates.as_ref(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            ),
            (
                self.history.as_ref(),
                DiscoveredSourceRole::PrimarySessionLog,
                false,
            ),
            (
                self.summary.as_ref(),
                DiscoveredSourceRole::MetadataSidecar,
                false,
            ),
            (
                self.cwd.as_ref(),
                DiscoveredSourceRole::MetadataSidecar,
                false,
            ),
        ]
        .into_iter()
        .filter_map(|(path, role, required)| {
            path.map(|path| {
                DiscoveredSourceFile::new(AGENT_SLUG, root, path.clone(), role, required)
                    .with_fs_metadata()
            })
        })
        .collect()
    }
}

struct SelectedSession {
    root: ScanRoot,
    directory: PathBuf,
    files: SessionFiles,
    priority: (usize, bool),
    targeted: bool,
}

/// Choose the most specific owner before freshness filtering. A broad root
/// cannot consume an exact watch event or replace its provenance and mappings.
fn selected_sessions(ctx: &ScanContext) -> Result<Vec<SelectedSession>> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut sessions: HashMap<PathBuf, SelectedSession> = HashMap::new();
    for root in GrokConnector::source_roots(ctx) {
        if path_is_excluded(&root.root.path, &excluded) {
            continue;
        }
        #[cfg(feature = "grok-sqlite")]
        if root.copy_boundary.is_none() && agent_host::is_native_selection(&root.root.path) {
            // Native events and session directories belong only to the native
            // reader. Qualified legacy mirrors use their original store names,
            // so a transport directory's name must not change their format.
            continue;
        }
        let event = GrokConnector::file_event_scope(&root.root.path);
        let scope = event.map_or(root.root.path.as_path(), |(scope, _)| scope);
        let priority = (source_identity(scope).components().count(), event.is_some());
        for directory in root.session_dirs() {
            #[cfg(feature = "grok-sqlite")]
            if root.copy_boundary.is_none() && agent_host::is_native_selection(&directory) {
                continue;
            }
            let Some(files) = SessionFiles::select(&directory, &root, &excluded) else {
                continue;
            };
            let key = source_identity(&directory);
            let selected = SelectedSession {
                root: root.root.clone(),
                directory,
                files,
                priority,
                targeted: event.is_some(),
            };
            match sessions.entry(key) {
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
        .filter(|session| session.targeted || session.files.modified_since(ctx.since_ts))
        .collect();
    sessions.sort_by(|a, b| a.directory.cmp(&b.directory));
    Ok(sessions)
}

/// Decode a percent-encoded cwd group, consulting only an admitted .cwd file.
fn decode_group_cwd(group_dir: &Path, files: &SessionFiles) -> Option<PathBuf> {
    if let Some(path) = files.cwd.as_deref()
        && let Ok(Some(content)) = read_capped(path)
    {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    // A directory alias must not replace the provider's encoded group name
    // with the alias basename. Qualified mirrors keep their original identity.
    let group_identity = source_identity(group_dir);
    let name = files
        .original_group
        .as_deref()
        .or_else(|| group_identity.file_name()?.to_str())?;
    let decoded = percent_decode(name)?;
    if decoded.is_empty() {
        return None;
    }
    Some(PathBuf::from(decoded))
}

/// Minimal RFC 3986 percent-decoding (UTF-8). Returns `None` on malformed
/// escapes or invalid UTF-8 rather than guessing.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).copied()?;
            let lo = bytes.get(i + 2).copied()?;
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            out.push(hex(hi)? * 16 + hex(lo)?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The kind of streaming chunk currently being coalesced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
    User,
    Thought,
    Agent,
}

const fn chunk_kind_label(kind: ChunkKind) -> &'static str {
    match kind {
        ChunkKind::User => "user_message_chunk",
        ChunkKind::Thought => "agent_thought_chunk",
        ChunkKind::Agent => "agent_message_chunk",
    }
}

/// Extract the best-precision timestamp (epoch millis) from an update line:
/// `params._meta.agentTimestampMs`, then `update._meta.agentTimestampMs`,
/// then the envelope's epoch-seconds `timestamp`.
fn line_timestamp(line: &Value, update: &Value) -> Option<i64> {
    line.pointer("/params/_meta/agentTimestampMs")
        .and_then(parse_timestamp)
        .or_else(|| {
            update
                .pointer("/_meta/agentTimestampMs")
                .and_then(parse_timestamp)
        })
        .or_else(|| line.get("timestamp").and_then(parse_timestamp))
}

/// Flatten an ACP `ContentBlock` — a bare object (`{"type":"text","text":…}`),
/// an array of blocks, or a plain string — into display text.
/// [`flatten_content`] only understands strings and arrays, so a single
/// object block (the empirical ACP chunk shape) is wrapped into a one-element
/// array first.
fn acp_content_text(value: &Value) -> String {
    match value {
        Value::Object(_) => flatten_content(&Value::Array(vec![value.clone()])),
        _ => flatten_content(value),
    }
}

/// Flatten an ACP `ToolCallContent` array (`tool_call` / `tool_call_update`
/// `content`) into display text. Variants per the ACP schema:
/// `{"type":"content","content":<ContentBlock>}`, `{"type":"diff",…}`,
/// `{"type":"terminal",…}`.
fn flatten_tool_content(value: &Value) -> String {
    let Some(items) = value.as_array() else {
        return acp_content_text(value);
    };
    let mut parts: Vec<String> = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("content") => {
                if let Some(block) = item.get("content") {
                    let text = acp_content_text(block);
                    if !text.is_empty() {
                        parts.push(text);
                    }
                }
            }
            Some("diff") => {
                let path = item.get("path").and_then(Value::as_str).unwrap_or("file");
                parts.push(format!("[Diff: {path}]"));
            }
            Some("terminal") => parts.push("[Terminal output]".to_string()),
            _ => {
                let text = acp_content_text(item);
                if !text.is_empty() {
                    parts.push(text);
                }
            }
        }
    }
    parts.join("\n")
}

/// Render tool output text from a `tool_call` / `tool_call_update` event:
/// prefer `content`, fall back to `rawOutput`.
fn tool_output_text(update: &Value) -> Option<String> {
    if let Some(content) = update.get("content") {
        let text = flatten_tool_content(content);
        if !text.trim().is_empty() {
            return Some(text);
        }
    }
    match update.get("rawOutput") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(other) => {
            let text = acp_content_text(other);
            if text.trim().is_empty() {
                serde_json::to_string(other).ok()
            } else {
                Some(text)
            }
        }
    }
}

/// Streaming state that folds ACP session-update events into normalized
/// messages, coalescing consecutive same-kind chunks.
#[derive(Default)]
struct MessageBuilder {
    messages: Vec<NormalizedMessage>,
    /// Kind of the chunk message currently being extended (None after a
    /// non-chunk event breaks the run).
    last_kind: Option<ChunkKind>,
    /// `toolCallId` → index into `messages` holding that tool call.
    tool_call_owner: HashMap<String, usize>,
}

impl MessageBuilder {
    fn push_chunk(&mut self, kind: ChunkKind, text: &str, ts: Option<i64>, author: Option<String>) {
        if self.last_kind == Some(kind)
            && let Some(last) = self.messages.last_mut()
        {
            last.content.push_str(text);
            if last.created_at.is_none() {
                last.created_at = ts;
            }
            if last.author.is_none() {
                last.author = author;
            }
            return;
        }
        let role = match kind {
            ChunkKind::User => "user",
            ChunkKind::Thought | ChunkKind::Agent => "assistant",
        };
        let author = match kind {
            ChunkKind::Thought => author.or_else(|| Some("reasoning".to_string())),
            _ => author,
        };
        let mut extra = Map::new();
        extra.insert(
            "sessionUpdate".to_string(),
            Value::String(chunk_kind_label(kind).to_string()),
        );
        self.messages.push(NormalizedMessage {
            idx: 0,
            role: role.to_string(),
            author,
            created_at: ts,
            content: text.to_string(),
            extra: Value::Object(extra),
            invocations: Vec::new(),
            snippets: Vec::new(),
        });
        self.last_kind = Some(kind);
    }

    /// Record a `tool_call` event as a `tool` role message with a structured
    /// invocation. A completed event may already carry output text.
    fn push_tool_call(&mut self, update: &Value, ts: Option<i64>) {
        let call_id = update
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(String::from);
        let name = update
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| update.get("kind").and_then(Value::as_str))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("tool")
            .to_string();
        let invocation = NormalizedInvocation {
            kind: "tool".to_string(),
            name,
            raw_name: None,
            call_id: call_id.clone(),
            arguments: update.get("rawInput").filter(|v| !v.is_null()).cloned(),
        };
        let mut extra = Map::new();
        extra.insert(
            "sessionUpdate".to_string(),
            Value::String("tool_call".to_string()),
        );
        if let Some(status) = update.get("status").and_then(Value::as_str) {
            extra.insert("status".to_string(), Value::String(status.to_string()));
        }
        if let Some(kind) = update.get("kind").and_then(Value::as_str) {
            extra.insert("tool_kind".to_string(), Value::String(kind.to_string()));
        }
        extra.insert(
            "cass".to_string(),
            serde_json::json!({ "tool_call_count": 1 }),
        );
        self.messages.push(NormalizedMessage {
            idx: 0,
            role: "tool".to_string(),
            author: None,
            created_at: ts,
            content: tool_output_text(update).unwrap_or_default(),
            extra: Value::Object(extra),
            invocations: vec![invocation],
            snippets: Vec::new(),
        });
        self.last_kind = None;
        if let Some(id) = call_id {
            self.tool_call_owner.insert(id, self.messages.len() - 1);
        }
    }

    /// Merge a `tool_call_update` into the owning tool message: refresh the
    /// invocation name/arguments and replace the streamed output. Updates for
    /// unknown call ids (e.g. a truncated log) create a fresh tool message so
    /// the activity is not silently dropped.
    fn push_tool_call_update(&mut self, update: &Value, ts: Option<i64>) {
        let call_id = update.get("toolCallId").and_then(Value::as_str);
        let owner = call_id.and_then(|id| self.tool_call_owner.get(id).copied());
        let Some(idx) = owner else {
            self.push_tool_call(update, ts);
            return;
        };
        let msg = &mut self.messages[idx];
        if let Some(invocation) = msg.invocations.first_mut() {
            if let Some(title) = update
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                invocation.name = title.to_string();
            }
            if let Some(raw_input) = update.get("rawInput").filter(|v| !v.is_null()) {
                invocation.arguments = Some(raw_input.clone());
            }
        }
        if let Some(output) = tool_output_text(update) {
            // Streamed tool_call_update events supersede one another.
            msg.content = output;
        }
        if let Some(status) = update.get("status").and_then(Value::as_str)
            && let Value::Object(extra) = &mut msg.extra
        {
            extra.insert("status".to_string(), Value::String(status.to_string()));
        }
        if msg.created_at.is_none() {
            msg.created_at = ts;
        }
    }

    /// Finish: drop messages with no content and no tool activity.
    fn finish(mut self) -> Vec<NormalizedMessage> {
        self.messages
            .retain(|m| !m.content.trim().is_empty() || !m.invocations.is_empty());
        for msg in &mut self.messages {
            unwrap_skill_invocations(&mut msg.invocations);
        }
        reindex_messages(&mut self.messages);
        self.messages
    }
}

/// Extract the inner text of every `<TAG>…</TAG>` block in `content`.
fn extract_tagged_blocks(content: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = content;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else {
            break;
        };
        out.push(after[..end].trim().to_string());
        rest = &after[end + close.len()..];
    }
    out
}

/// Parse `updates.jsonl` into messages plus observed time bounds.
fn parse_updates(
    updates_path: &Path,
    model_name: Option<&str>,
    reader: impl BufRead,
) -> Result<(Vec<NormalizedMessage>, Option<i64>, Option<i64>)> {
    let mut builder = MessageBuilder::default();
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;

    for (lineno, line) in JsonlLines::new(reader).enumerate() {
        let line = line.with_context(|| format!("read Grok updates {}", updates_path.display()))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            tracing::warn!(
                updates = %updates_path.display(),
                line = lineno + 1,
                "grok: skipping malformed updates line"
            );
            continue;
        };
        // Envelope: {"params":{"update":{…}}}; tolerate a bare
        // {"update":{…}} or a naked SessionUpdate object.
        let update = val
            .pointer("/params/update")
            .or_else(|| val.get("update"))
            .unwrap_or(&val);
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            continue;
        };

        let ts = line_timestamp(&val, update);
        if let Some(t) = ts {
            started_at = Some(started_at.map_or(t, |s| s.min(t)));
            ended_at = Some(ended_at.map_or(t, |e| e.max(t)));
        }

        match kind {
            "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" => {
                let chunk_kind = match kind {
                    "user_message_chunk" => ChunkKind::User,
                    "agent_thought_chunk" => ChunkKind::Thought,
                    _ => ChunkKind::Agent,
                };
                let text = update
                    .get("content")
                    .map(acp_content_text)
                    .unwrap_or_default();
                if text.is_empty() {
                    continue;
                }
                // Model id may ride in update-level _meta.
                let author = if chunk_kind == ChunkKind::Agent {
                    update
                        .pointer("/_meta/modelId")
                        .and_then(Value::as_str)
                        .map(String::from)
                        .or_else(|| model_name.map(String::from))
                } else {
                    None
                };
                builder.push_chunk(chunk_kind, &text, ts, author);
            }
            "tool_call" => builder.push_tool_call(update, ts),
            "tool_call_update" => builder.push_tool_call_update(update, ts),
            // Known non-conversation kinds (plan/TODO state, hook runs, retry
            // telemetry) and unknown future kinds are skipped tolerantly.
            _ => {}
        }
    }

    Ok((builder.finish(), started_at, ended_at))
}

/// Fallback: recover user prompts (and any assistant text) from
/// `chat_history.jsonl` when `updates.jsonl` yielded no message-bearing
/// events (e.g. every model call failed). Real user prompts carry a
/// `prompt_index` field and wrap the prompt in `<user_query>…</user_query>`;
/// synthetic context injections carry `synthetic_reason` and are skipped.
fn parse_chat_history_fallback(
    chat_history_path: &Path,
    reader: impl BufRead,
) -> Result<Vec<NormalizedMessage>> {
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    for line in JsonlLines::new(reader) {
        let line = line
            .with_context(|| format!("read Grok chat history {}", chat_history_path.display()))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let msg_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        match msg_type {
            "user" => {
                // Only index real prompts, not synthetic context injections
                // or the environment preamble.
                if val.get("synthetic_reason").is_some() || val.get("prompt_index").is_none() {
                    continue;
                }
                let text = val.get("content").map(acp_content_text).unwrap_or_default();
                let queries = extract_tagged_blocks(&text, "user_query");
                let body = if queries.is_empty() {
                    text.trim().to_string()
                } else {
                    queries.join("\n\n")
                };
                if body.is_empty() {
                    continue;
                }
                let mut extra = Map::new();
                extra.insert("chat_history_fallback".to_string(), Value::Bool(true));
                if let Some(prompt_index) = val.get("prompt_index").cloned() {
                    extra.insert("prompt_index".to_string(), prompt_index);
                }
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: None,
                    content: body,
                    extra: Value::Object(extra),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
            }
            "assistant" => {
                let text = val.get("content").map(acp_content_text).unwrap_or_default();
                if text.trim().is_empty() {
                    continue;
                }
                let mut extra = Map::new();
                extra.insert("chat_history_fallback".to_string(), Value::Bool(true));
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "assistant".to_string(),
                    author: None,
                    created_at: None,
                    content: text,
                    extra: Value::Object(extra),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
            }
            _ => {}
        }
    }
    reindex_messages(&mut messages);
    Ok(messages)
}

#[cfg(test)]
fn parse_session(session_dir: &Path) -> Result<Option<NormalizedConversation>> {
    let root = GrokRoot::local(session_dir.to_path_buf());
    let Some(files) = SessionFiles::select(session_dir, &root, &[]) else {
        return Ok(None);
    };
    parse_session_with_readers(session_dir, &files, &mut |path| {
        fs::File::open(path).map(BufReader::new)
    })
}

fn parse_selected_session(session: &SelectedSession) -> Result<Option<NormalizedConversation>> {
    parse_session_with_readers(&session.directory, &session.files, &mut |path| {
        fs::File::open(path).map(BufReader::new)
    })
}

#[allow(clippy::too_many_lines)]
fn parse_session_with_readers<R: BufRead>(
    session_dir: &Path,
    files: &SessionFiles,
    open_reader: &mut impl FnMut(&Path) -> std::io::Result<R>,
) -> Result<Option<NormalizedConversation>> {
    let summary: Option<Value> = files
        .summary
        .as_deref()
        .and_then(|path| read_capped(path).ok().flatten())
        .and_then(|content| serde_json::from_str(content.trim_start_matches('\u{feff}')).ok());

    let external_id = summary
        .as_ref()
        .and_then(|s| s.pointer("/info/id"))
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| files.original_session.clone())
        .or_else(|| {
            session_dir
                .file_name()
                .and_then(|n| n.to_str())
                .map(String::from)
        });

    let workspace = summary
        .as_ref()
        .and_then(|s| s.pointer("/info/cwd"))
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| {
            session_dir
                .parent()
                .and_then(|group| decode_group_cwd(group, files))
        });

    let model_name = summary
        .as_ref()
        .and_then(|s| s.get("current_model_id"))
        .and_then(Value::as_str)
        .map(String::from);

    let (mut messages, mut started_at, mut ended_at) = if let Some(path) = files.updates.as_deref()
    {
        let reader =
            open_reader(path).with_context(|| format!("open Grok updates {}", path.display()))?;
        parse_updates(path, model_name.as_deref(), reader)?
    } else {
        (Vec::new(), None, None)
    };
    let source_path = if messages.is_empty()
        && let Some(path) = files.history.as_deref()
    {
        let reader = open_reader(path)
            .with_context(|| format!("open Grok chat history {}", path.display()))?;
        messages = parse_chat_history_fallback(path, reader)?;
        path.to_path_buf()
    } else {
        files
            .updates
            .clone()
            .unwrap_or_else(|| session_dir.join("updates.jsonl"))
    };
    if messages.is_empty() {
        // An un-run or content-less session; nothing to index.
        return Ok(None);
    }

    // Summary timestamps take precedence over message-derived bounds.
    if let Some(s) = summary.as_ref() {
        if let Some(t) = s.get("created_at").and_then(parse_timestamp) {
            started_at = Some(t);
        }
        if let Some(t) = s
            .get("last_active_at")
            .and_then(parse_timestamp)
            .or_else(|| s.get("updated_at").and_then(parse_timestamp))
        {
            ended_at = Some(t);
        }
    }

    let title = summary
        .as_ref()
        .and_then(|s| {
            ["generated_title", "session_summary"]
                .into_iter()
                .find_map(|key| {
                    s.get(key)
                        .and_then(Value::as_str)
                        .filter(|t| !t.trim().is_empty())
                        .map(String::from)
                })
        })
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == "user")
                .or_else(|| messages.first())
                .and_then(|m| m.content.lines().find(|l| !l.trim().is_empty()))
                .map(|line| line.chars().take(100).collect::<String>())
        });

    let mut metadata = Map::new();
    metadata.insert("source".to_string(), Value::String(AGENT_SLUG.to_string()));
    if let Some(model) = model_name {
        metadata.insert("model".to_string(), Value::String(model));
    }
    if let Some(s) = summary.as_ref() {
        for key in ["agent_name", "sandbox_profile", "parent_session_id"] {
            if let Some(v) = s.get(key).filter(|v| !v.is_null()) {
                metadata.insert(key.to_string(), v.clone());
            }
        }
    }

    Ok(Some(NormalizedConversation {
        agent_slug: AGENT_SLUG.to_string(),
        external_id,
        title,
        workspace,
        source_path,
        started_at,
        ended_at,
        metadata: Value::Object(metadata),
        messages,
    }))
}

fn scan_grok_with_callback(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    scan_grok_with_parser(ctx, on_conversation, &mut parse_selected_session)
}

fn scan_grok_with_parser(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    parse: &mut impl FnMut(&SelectedSession) -> Result<Option<NormalizedConversation>>,
) -> Result<()> {
    let mut failures = 0usize;
    let mut first_error = None;
    for session in selected_sessions(ctx)? {
        ctx.tick();
        let conversation = match parse(&session) {
            Ok(conversation) => conversation,
            Err(error) => {
                tracing::warn!(
                    path = %session.directory.display(),
                    error = %format_args!("{error:#}"),
                    "grok: skipping unreadable session"
                );
                failures += 1;
                first_error.get_or_insert(error);
                continue;
            }
        };
        if let Some(mut conversation) = conversation {
            session.root.apply_workspace_rewrite(&mut conversation);
            on_conversation(conversation).with_context(|| {
                format!("emit grok conversation {}", session.directory.display())
            })?;
        }
    }
    #[cfg(feature = "grok-sqlite")]
    agent_host::scan(ctx, &mut failures, &mut first_error, on_conversation)?;
    if let Some(error) = first_error {
        let message = format!("grok: {failures} selected session(s) could not be read");
        return Err(error.context(message));
    }
    Ok(())
}

fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
    let mut sources = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for session in selected_sessions(ctx)? {
        for source in session.files.discovered(&session.root) {
            if seen.insert(source_identity(&source.source_path)) {
                sources.push(source);
            }
        }
    }
    #[cfg(feature = "grok-sqlite")]
    for source in agent_host::discover(ctx)? {
        if seen.insert(source_identity(&source.source_path)) {
            sources.push(source);
        }
    }
    Ok(sources)
}

impl Connector for GrokConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(AGENT_SLUG).unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        scan_grok_with_callback(ctx, &mut |conv| {
            convs.push(conv);
            Ok(())
        })?;
        Ok(convs)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        discover_sources(ctx)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        scan_grok_with_callback(ctx, on_conversation)
    }

    // A summary, fallback history or group .cwd may appear after indexing.
    // Existing receipts cannot fingerprint an absent file, so use the trait's
    // streaming fallback without accepting incomplete source receipts.
    fn supports_source_boundaries(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::assert_discovery_covers_scan_sources;
    use crate::connectors::scan::{SourceCompletion, SourceScanHooks};
    use serde_json::json;
    use std::io::{self, Cursor, Read};
    use tempfile::TempDir;

    const SESSION_ID: &str = "019f75d0-ebe1-7db0-a59a-60af9ffa9e71";
    const ENCODED_CWD: &str = "%2Fdata%2Fprojects%2Fdemo";

    /// Wrap a `SessionUpdate` object in the empirical grok-0.2.103 envelope.
    fn envelope(update: &Value, ts_secs: i64) -> String {
        serde_json::to_string(&json!({
            "timestamp": ts_secs,
            "method": "_x.ai/session/update",
            "params": {
                "sessionId": SESSION_ID,
                "update": update,
                "_meta": {
                    "eventId": format!("{SESSION_ID}-1"),
                    "agentTimestampMs": ts_secs * 1000
                }
            }
        }))
        .expect("serialize envelope")
    }

    fn text_chunk(kind: &str, text: &str) -> Value {
        json!({
            "sessionUpdate": kind,
            "content": {"type": "text", "text": text}
        })
    }

    fn write_session(root: &Path, updates_lines: &[String]) -> PathBuf {
        let session_dir = root.join("sessions").join(ENCODED_CWD).join(SESSION_ID);
        std::fs::create_dir_all(&session_dir).expect("mkdir session");
        std::fs::write(
            session_dir.join("updates.jsonl"),
            updates_lines.join("\n") + "\n",
        )
        .expect("write updates");
        std::fs::write(
            session_dir.join("summary.json"),
            serde_json::to_string_pretty(&json!({
                "info": {"id": SESSION_ID, "cwd": "/data/projects/demo"},
                "session_summary": "Fix the flaky test",
                "created_at": "2026-07-18T15:20:54.103795421Z",
                "updated_at": "2026-07-18T15:20:59.770364197Z",
                "last_active_at": "2026-07-18T15:20:59.770364197Z",
                "num_messages": 4,
                "current_model_id": "grok-build",
                "generated_title": "Fix the flaky test",
                "agent_name": "grok-build-plan",
                "sandbox_profile": "off"
            }))
            .expect("serialize summary"),
        )
        .expect("write summary");
        session_dir
    }

    fn ctx_for(root: &Path) -> ScanContext {
        ScanContext {
            data_dir: root.join("cass-data"),
            scan_roots: vec![ScanRoot::local(root.to_path_buf())],
            since_ts: None,
            progress_tick: None,
        }
    }

    struct FailingReader(io::ErrorKind);

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated Grok source failure"))
        }
    }

    fn chat_record(role: &str, text: &str) -> String {
        json!({"type": role, "prompt_index": 0, "content": text}).to_string()
    }

    #[test]
    fn invalid_utf8_records_preserve_later_history_without_incomplete_receipts() {
        for fallback in [false, true] {
            let tmp = TempDir::new().unwrap();
            let session_dir = write_session(tmp.path(), &[]);
            let (path, before, after) = if fallback {
                (
                    session_dir.join("chat_history.jsonl"),
                    chat_record("user", "before"),
                    chat_record("assistant", "after"),
                )
            } else {
                (
                    session_dir.join("updates.jsonl"),
                    envelope(&text_chunk("user_message_chunk", "before"), 1_800_000_000),
                    envelope(&text_chunk("agent_message_chunk", "after"), 1_800_000_001),
                )
            };
            let mut bytes = format!("{before}\n").into_bytes();
            bytes.extend_from_slice(b"\xff\xfe corrupt record\n");
            bytes.extend_from_slice(after.as_bytes());
            fs::write(&path, &bytes).unwrap();

            let connector = GrokConnector::new();
            let ctx = ctx_for(tmp.path());
            let discovered = connector.discover_source_files(&ctx).unwrap();
            let mut conversations = Vec::new();
            let mut completions = Vec::new();
            let mut complete = |completion: &SourceCompletion| {
                completions.push(completion.clone());
                Ok(())
            };
            let mut hooks = SourceScanHooks {
                on_source_complete: Some(&mut complete),
                ..SourceScanHooks::default()
            };
            connector
                .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
                    conversations.push(conversation);
                    Ok(())
                })
                .unwrap();

            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, path);
            assert_eq!(
                conversations[0]
                    .messages
                    .iter()
                    .map(|message| message.content.as_str())
                    .collect::<Vec<_>>(),
                ["before", "after"]
            );
            assert!(completions.is_empty());
            assert!(discovered.iter().any(|source| source.source_path == path));
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn reader_failures_discard_both_update_and_fallback_prefixes() {
        let updates_path = Path::new("updates.jsonl");
        let history_path = Path::new("chat_history.jsonl");
        let update = format!(
            "{}\n",
            envelope(&text_chunk("user_message_chunk", "prefix"), 1_800_000_000)
        );
        let history = format!("{}\n", chat_record("user", "prefix"));
        assert_eq!(
            parse_updates(updates_path, None, Cursor::new(&update))
                .unwrap()
                .0
                .len(),
            1
        );
        assert_eq!(
            parse_chat_history_fallback(history_path, Cursor::new(&history))
                .unwrap()
                .len(),
            1
        );
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(update.as_bytes().chain(FailingReader(kind)));
            let error = parse_updates(updates_path, None, reader).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("updates.jsonl"));

            let reader = BufReader::new(history.as_bytes().chain(FailingReader(kind)));
            let error = parse_chat_history_fallback(history_path, reader).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("chat_history.jsonl"));
        }
    }

    #[test]
    fn failed_transcript_never_emits_or_completes_and_healthy_sessions_continue() {
        for fallback in [false, true] {
            let tmp = TempDir::new().unwrap();
            let failed_root = tmp.path().join("a-failed");
            let healthy_root = tmp.path().join("b-healthy");
            let update = envelope(&text_chunk("user_message_chunk", "prefix"), 1_800_000_000);
            let failed_session = write_session(
                &failed_root,
                if fallback {
                    &[]
                } else {
                    std::slice::from_ref(&update)
                },
            );
            let history = format!("{}\n", chat_record("user", "fallback prefix"));
            fs::write(failed_session.join("chat_history.jsonl"), &history).unwrap();
            let healthy_session = write_session(
                &healthy_root,
                &[envelope(
                    &text_chunk("user_message_chunk", "healthy"),
                    1_800_000_001,
                )],
            );
            let failed_path = failed_session.join(if fallback {
                "chat_history.jsonl"
            } else {
                "updates.jsonl"
            });
            let prefix = if fallback {
                history
            } else {
                format!("{update}\n")
            };
            let ctx = ScanContext::with_roots(
                tmp.path().join("cass-data"),
                vec![ScanRoot::local(failed_root), ScanRoot::local(healthy_root)],
                None,
            );
            let mut opened = Vec::new();
            let mut parse = |session: &SelectedSession| {
                parse_session_with_readers(
                    &session.directory,
                    &session.files,
                    &mut |path| -> io::Result<Box<dyn BufRead>> {
                        opened.push(path.to_path_buf());
                        if path == failed_path {
                            Ok(Box::new(BufReader::new(
                                Cursor::new(prefix.as_bytes().to_vec())
                                    .chain(FailingReader(io::ErrorKind::Other)),
                            )))
                        } else {
                            Ok(Box::new(BufReader::new(fs::File::open(path)?)))
                        }
                    },
                )
            };
            let mut delivered = Vec::new();
            let error = scan_grok_with_parser(
                &ctx,
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
                &mut parse,
            )
            .unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::Other
            );
            assert!(error.to_string().contains("1 selected session"));
            let healthy_path = healthy_session.join("updates.jsonl");
            assert_eq!(delivered.as_slice(), std::slice::from_ref(&healthy_path));
            assert!(opened.contains(&failed_path));
            if !fallback {
                assert!(!opened.contains(&failed_session.join("chat_history.jsonl")));
            }
        }
    }

    #[test]
    fn default_detection_scopes_to_grok_base_data_dir() {
        let tmp = TempDir::new().expect("tempdir");
        write_session(
            tmp.path(),
            &[
                envelope(&text_chunk("user_message_chunk", "hello"), 1_784_388_056),
                envelope(
                    &text_chunk("agent_message_chunk", "hi there"),
                    1_784_388_057,
                ),
            ],
        );
        let convs = GrokConnector
            .scan(&ScanContext::local_default(tmp.path().to_path_buf(), None))
            .expect("scan");
        assert_eq!(
            convs.len(),
            1,
            "default detection with a Grok-base data_dir must scan that base, not ~/.grok"
        );
        assert_eq!(convs[0].external_id.as_deref(), Some(SESSION_ID));
    }
    #[test]

    fn parses_chunked_conversation_with_tool_calls() {
        let tmp = TempDir::new().expect("tempdir");
        let lines = vec![
            envelope(
                &json!({
                    "sessionUpdate": "hook_execution",
                    "event_name": "user_prompt_submit",
                    "runs": []
                }),
                1_784_388_056,
            ),
            envelope(
                &text_chunk("user_message_chunk", "Fix the flaky "),
                1_784_388_057,
            ),
            envelope(&text_chunk("user_message_chunk", "test"), 1_784_388_057),
            envelope(
                &text_chunk("agent_thought_chunk", "The test is timing-sensitive."),
                1_784_388_058,
            ),
            envelope(
                &text_chunk("agent_message_chunk", "Looking at the "),
                1_784_388_058,
            ),
            envelope(
                &text_chunk("agent_message_chunk", "test now."),
                1_784_388_058,
            ),
            envelope(
                &json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "run_shell",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {"command": "cargo test flaky -- --nocapture"}
                }),
                1_784_388_059,
            ),
            envelope(
                &json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-1",
                    "status": "completed",
                    "content": [
                        {"type": "content", "content": {"type": "text", "text": "test flaky ... ok"}}
                    ]
                }),
                1_784_388_060,
            ),
            envelope(&text_chunk("agent_message_chunk", "Fixed."), 1_784_388_061),
        ];
        let session_dir = write_session(tmp.path(), &lines);

        let conv = parse_session(&session_dir)
            .unwrap()
            .expect("session parses");
        assert_eq!(conv.agent_slug, "grok");
        assert_eq!(conv.external_id.as_deref(), Some(SESSION_ID));
        assert_eq!(conv.title.as_deref(), Some("Fix the flaky test"));
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/data/projects/demo"))
        );
        assert_eq!(
            conv.metadata.get("model").and_then(Value::as_str),
            Some("grok-build")
        );

        let roles: Vec<&str> = conv.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            vec!["user", "assistant", "assistant", "tool", "assistant"]
        );
        // Chunks coalesced.
        assert_eq!(conv.messages[0].content, "Fix the flaky test");
        assert_eq!(conv.messages[1].author.as_deref(), Some("reasoning"));
        assert_eq!(conv.messages[2].content, "Looking at the test now.");
        // Tool call has invocation + streamed output.
        let tool = &conv.messages[3];
        assert_eq!(tool.invocations.len(), 1);
        assert_eq!(tool.invocations[0].name, "run_shell");
        assert_eq!(tool.invocations[0].call_id.as_deref(), Some("call-1"));
        assert_eq!(tool.content, "test flaky ... ok");
        assert_eq!(
            tool.extra.get("status").and_then(Value::as_str),
            Some("completed")
        );
        assert_eq!(conv.messages[4].content, "Fixed.");
        // Summary timestamps take precedence.
        assert_eq!(
            conv.started_at,
            parse_timestamp(&json!("2026-07-18T15:20:54.103795421Z"))
        );
        assert_eq!(
            conv.ended_at,
            parse_timestamp(&json!("2026-07-18T15:20:59.770364197Z"))
        );
    }

    #[test]
    fn falls_back_to_chat_history_when_updates_carry_no_messages() {
        let tmp = TempDir::new().expect("tempdir");
        // updates.jsonl holds only hook/retry telemetry (e.g. every model
        // call failed) — the empirical shape from a real broken session.
        let lines = vec![envelope(
            &json!({
                "sessionUpdate": "retry_state",
                "type": "failed",
                "error_type": "api",
                "message": "API error (status 404 Not Found)"
            }),
            1_784_388_058,
        )];
        let session_dir = write_session(tmp.path(), &lines);
        std::fs::write(
            session_dir.join("chat_history.jsonl"),
            [
                json!({"type": "system", "content": "You are Grok."}).to_string(),
                json!({"type": "user", "content": [{"type": "text", "text": "<user_info>\nOS: linux\n</user_info>"}]})
                    .to_string(),
                json!({"type": "user", "synthetic_reason": "skills", "content": [{"type": "text", "text": "<system-reminder>skills</system-reminder>"}]})
                    .to_string(),
                json!({"type": "user", "prompt_index": 0, "content": [{"type": "text", "text": "<user_query>\nRun the tests\n</user_query>"}]})
                    .to_string(),
            ]
            .join("\n"),
        )
        .expect("write chat history");

        let conv = parse_session(&session_dir)
            .unwrap()
            .expect("fallback parses");
        assert_eq!(conv.source_path, session_dir.join("chat_history.jsonl"));
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Run the tests");
        assert_eq!(
            conv.messages[0]
                .extra
                .get("chat_history_fallback")
                .and_then(Value::as_bool),
            Some(true)
        );
    }

    #[test]
    fn unrun_session_yields_no_conversation() {
        let tmp = TempDir::new().expect("tempdir");
        let session_dir = write_session(tmp.path(), &[]);
        assert!(parse_session(&session_dir).unwrap().is_none());
    }

    #[test]
    fn scan_discovers_sessions_from_base_root() {
        let tmp = TempDir::new().expect("tempdir");
        let lines = vec![
            envelope(&text_chunk("user_message_chunk", "hello"), 1_784_388_057),
            envelope(&text_chunk("agent_message_chunk", "hi"), 1_784_388_058),
        ];
        write_session(tmp.path(), &lines);
        // Root-level noise the walker must ignore.
        std::fs::write(
            tmp.path().join("sessions").join("session_search.sqlite"),
            b"x",
        )
        .expect("write sqlite noise");
        std::fs::write(
            tmp.path()
                .join("sessions")
                .join(ENCODED_CWD)
                .join("prompt_history.jsonl"),
            b"{}\n",
        )
        .expect("write prompt history noise");

        let ctx = ctx_for(tmp.path());
        let connector = GrokConnector::new();
        let convs = connector.scan(&ctx).expect("scan");
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "grok");
        assert_eq!(convs[0].messages.len(), 2);

        // The sessions/ root and the session dir itself also work as targets.
        let sessions_root_ctx = ctx_for(&tmp.path().join("sessions"));
        assert_eq!(connector.scan(&sessions_root_ctx).expect("scan").len(), 1);

        assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn workspace_falls_back_to_percent_decoded_group_name() {
        let tmp = TempDir::new().expect("tempdir");
        let session_dir = tmp
            .path()
            .join("sessions")
            .join(ENCODED_CWD)
            .join(SESSION_ID);
        std::fs::create_dir_all(&session_dir).expect("mkdir");
        std::fs::write(
            session_dir.join("updates.jsonl"),
            envelope(&text_chunk("user_message_chunk", "hi"), 1_784_388_057) + "\n",
        )
        .expect("write updates");
        // No summary.json → workspace comes from the group directory name.
        let conv = parse_session(&session_dir).unwrap().expect("parses");
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/data/projects/demo"))
        );
        assert_eq!(conv.external_id.as_deref(), Some(SESSION_ID));
    }

    #[test]
    fn cwd_file_overrides_group_name_decoding() {
        let tmp = TempDir::new().expect("tempdir");
        let group = tmp.path().join("sessions").join("very-long-slug-abc123");
        let session_dir = group.join(SESSION_ID);
        std::fs::create_dir_all(&session_dir).expect("mkdir");
        std::fs::write(group.join(".cwd"), "/real/workspace/path\n").expect("write .cwd");
        std::fs::write(
            session_dir.join("updates.jsonl"),
            envelope(&text_chunk("user_message_chunk", "hi"), 1_784_388_057) + "\n",
        )
        .expect("write updates");
        let conv = parse_session(&session_dir).unwrap().expect("parses");
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/real/workspace/path"))
        );
    }

    #[test]
    fn percent_decode_rejects_malformed_escapes() {
        assert_eq!(percent_decode("%2Fa%2Fb"), Some("/a/b".to_string()));
        assert_eq!(percent_decode("plain"), Some("plain".to_string()));
        assert_eq!(percent_decode("%2"), None);
        assert_eq!(percent_decode("%zz"), None);
    }
}
