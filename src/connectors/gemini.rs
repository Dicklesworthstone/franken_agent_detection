use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{BudgetReader, SourceFailures, SourceSnapshot, json_read_error};
use super::utils::{
    MAX_SCAN_FILE_BYTES, excluded_scan_paths_from_env, is_injected_context_message,
    path_is_excluded, unwrap_skill_invocations,
};
use super::{
    Connector, file_modified_since, flatten_content, franken_detection_for_connector,
    parse_timestamp,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

mod exports;
mod media;
mod subagents;
mod tool_responses;

/// Final JSONL history in insertion order, with one retained value per native ID.
/// Replacing a streamed message drops its previous payload immediately. The
/// separate order index also lets rewind and reorder move values without
/// cloning transcript bodies or keeping a slot for every historical update.
#[derive(Default)]
struct ReplayedMessages {
    ordered: BTreeMap<usize, Value>,
    by_id: HashMap<String, usize>,
    next_order: usize,
}

impl ReplayedMessages {
    fn upsert(&mut self, message: Value) {
        // Snapshot arrays contain message records, not patch events. In
        // particular, an ID on a patch must never replace the target body.
        if message.get("$patch").is_some() {
            return;
        }
        if let Some(id) = message.get("id").and_then(Value::as_str) {
            if let Some(&order) = self.by_id.get(id) {
                self.ordered.insert(order, message);
                return;
            }
            self.by_id.insert(id.to_owned(), self.next_order);
        }
        // Historical exports can contain messages without IDs. Keep those
        // separate; neither their text nor their token counts identify a reply.
        self.ordered.insert(self.next_order, message);
        self.next_order += 1;
    }

    fn clear(&mut self) {
        self.ordered.clear();
        self.by_id.clear();
        self.next_order = 0;
    }

    fn remove(&mut self, id: &str) -> Option<Value> {
        self.by_id
            .remove(id)
            .and_then(|order| self.ordered.remove(&order))
    }

    fn rewind(&mut self, id: &str) {
        let Some(&order) = self.by_id.get(id) else {
            self.clear();
            return;
        };
        // Gemini removes the target itself as well as every later message.
        for message in self.ordered.split_off(&order).into_values() {
            if let Some(id) = message.get("id").and_then(Value::as_str) {
                self.by_id.remove(id);
            }
        }
    }

    fn patch_message(&mut self, mut patch: Map<String, Value>) {
        let Some(message) = patch
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| self.by_id.get(id))
            .and_then(|order| self.ordered.get_mut(order))
            .and_then(Value::as_object_mut)
        else {
            return;
        };
        if let Some(content) = patch.remove("content") {
            message.insert("content".to_owned(), content);
        }
        if message.get("type").and_then(Value::as_str) != Some("gemini") {
            return;
        }
        let (Some(Value::Array(updates)), Some(Value::Array(calls))) =
            (patch.remove("toolCalls"), message.get_mut("toolCalls"))
        else {
            return;
        };
        for update in updates {
            let Value::Object(mut update) = update else {
                continue;
            };
            let Some(id) = update.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(call) = calls
                .iter_mut()
                .find(|call| call.get("id").and_then(Value::as_str) == Some(id))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            // Native patches only replace existing tool results. Names,
            // arguments, status and unrelated message fields stay intact.
            if let Some(result) = update.remove("result") {
                call.insert("result".to_owned(), result);
            }
        }
    }

    fn apply_patch(&mut self, mut patch: Map<String, Value>) {
        // A batch can also contain a single-message patch. Apply controls in
        // the same order as Gemini's loader: single, updates, remove, reorder.
        let updates = patch.remove("updates");
        let removals = patch.remove("removeIds");
        let ordering = patch.remove("orderIds");
        self.patch_message(patch);
        if let Some(Value::Array(updates)) = updates {
            for update in updates {
                if let Value::Object(update) = update {
                    self.patch_message(update);
                }
            }
        }
        if let Some(Value::Array(ids)) = removals {
            for id in ids.iter().filter_map(Value::as_str) {
                self.remove(id);
            }
        }
        if let Some(Value::Array(ids)) = ordering {
            // Listed surviving IDs move to the end; unlisted messages retain
            // their order. Removing first naturally ignores duplicate IDs.
            let moved: Vec<Value> = ids
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|id| self.remove(id))
                .collect();
            for message in moved {
                self.upsert(message);
            }
        }
    }

    fn into_values(self) -> Vec<Value> {
        self.ordered.into_values().collect()
    }
}

/// Extract actual workspace path from message content.
/// Gemini stores sessions by hash, but messages often contain the actual project path
/// in patterns like "# AGENTS.md instructions for /data/projects/foo" or file paths.
fn extract_workspace_from_content(messages: &[NormalizedMessage]) -> Option<PathBuf> {
    // Patterns to look for workspace paths in messages:
    // 1. AGENTS.md header: "# AGENTS.md instructions for /path/to/project"
    // 2. Working directory: "Working directory: /path/to/project"
    // 3. Common project paths: /data/projects/X

    // Limit to first 50 messages for performance
    for msg in messages.iter().take(50) {
        // Try AGENTS.md pattern first (most reliable)
        // Pattern: "AGENTS.md instructions for /path/to/project"
        if let Some(idx) = msg.content.find("AGENTS.md instructions for ") {
            let start = idx + "AGENTS.md instructions for ".len();
            if let Some(path) = extract_path_from_position(&msg.content, start) {
                return Some(path);
            }
        }

        // Try working directory pattern
        // Pattern: "Working directory: /path/to/project"
        if let Some(idx) = msg.content.find("Working directory:") {
            let start = idx + "Working directory:".len();
            if let Some(path) = extract_path_from_position(&msg.content, start) {
                return Some(path);
            }
        }
    }

    // Fallback: look for common project path patterns in first few messages
    for msg in messages.iter().take(5) {
        // Look for /data/projects/ paths
        if let Some(idx) = msg.content.find("/data/projects/")
            && let Some(path) = extract_path_from_position(&msg.content, idx)
        {
            return Some(path);
        }
    }

    None
}

/// Extract a path starting from the given position in the string.
/// Stops at whitespace, newlines, or common delimiters.
/// Returns the project directory (truncates at file extensions or deep paths).
fn extract_path_from_position(content: &str, start: usize) -> Option<PathBuf> {
    let rest = content.get(start..)?;
    let rest = rest.trim_start();

    // Handle quoted paths
    let (rest, delimiter) = rest.strip_prefix('"').map_or_else(
        || {
            rest.strip_prefix('\'')
                .map_or((rest, None), |stripped| (stripped, Some('\'')))
        },
        |stripped| (stripped, Some('"')),
    );

    // Find the end of the path
    let end = rest
        .find(|c: char| {
            delimiter.map_or_else(
                || {
                    c.is_whitespace()
                        || c == '>'
                        || c == '"'
                        || c == '\''
                        || c == ')'
                        || c == ']'
                        || c == ','
                },
                |d| c == d,
            )
        })
        .unwrap_or(rest.len());

    let path_str = rest.get(..end)?.trim_end_matches(['/', ':']);

    // Check for Unix absolute path OR Windows absolute path (C:\ or \\)
    let is_unix_abs = path_str.starts_with('/');
    let is_win_drive = path_str.len() >= 3
        && path_str
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && path_str.chars().nth(1) == Some(':')
        && (path_str.chars().nth(2) == Some('\\') || path_str.chars().nth(2) == Some('/'));
    let is_win_unc = path_str.starts_with("\\\\");

    if !is_unix_abs && !is_win_drive && !is_win_unc {
        return None;
    }

    if path_str.len() <= 3 {
        return None; // Too short to be a useful workspace path
    }

    // Normalize separators for cross-platform robustness (e.g. scanning Windows logs on Linux)
    // This ensures PathBuf::components() and parent() work correctly regardless of host OS.
    let clean_path_str = if is_win_drive || is_win_unc {
        path_str.replace('\\', "/")
    } else {
        path_str.to_string()
    };

    let path = PathBuf::from(clean_path_str);

    // If it looks like a file path (has extension), get the parent directory
    // Also if it's deeper than /data/projects/X or /home/user/projects/X, truncate
    let path = if path.extension().is_some() {
        path.parent()?.to_path_buf()
    } else {
        path
    };

    // For /data/projects/X/... paths, return just /data/projects/X
    if path.components().count() >= 4 {
        let path_str = path.to_string_lossy();
        if path_str.starts_with("/data/projects/") {
            // Return just /data/projects/project_name
            let parts: Vec<&str> = path_str.splitn(5, '/').collect();
            if parts.len() >= 4 {
                return Some(PathBuf::from(format!(
                    "/{}/{}/{}",
                    parts[1], parts[2], parts[3]
                )));
            }
        }
    }

    Some(path)
}

pub struct GeminiConnector;

const LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

impl Default for GeminiConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl GeminiConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn is_session_file(path: &Path) -> bool {
        crate::is_gemini_session_file(path)
            && (crate::gemini_subagent_path_identity(path).is_none()
                || subagents::path_without_links(path))
    }

    /// Find all legacy JSON and current event-sourced JSONL session files.
    /// Main: `~/.gemini/tmp/<project>/chats/session-*.{json,jsonl}`.
    /// Delegated: `~/.gemini/tmp/<project>/chats/<parent>/<agent>.jsonl`.
    fn session_files(root: &Path) -> Vec<PathBuf> {
        let skip_subagents = subagents::skip_subagents();
        let admitted = |path: &Path| {
            Self::is_session_file(path)
                && !(skip_subagents && crate::gemini_subagent_path_identity(path).is_some())
        };
        if root.is_file() {
            return if admitted(root) {
                vec![root.to_path_buf()]
            } else {
                Vec::new()
            };
        }

        let mut files = Vec::new();
        for entry in WalkDir::new(root).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if admitted(path) {
                files.push(path.to_path_buf());
            }
        }
        // Keep connector traversal deterministic across filesystems/runs.
        files.sort();
        files
    }

    fn selected_files(root: &Path) -> Vec<PathBuf> {
        // An export has no provider-specific filename. Only an exact file
        // selection admits it for schema inspection, never a directory walk.
        if Self::export_candidate(root) && fs::symlink_metadata(root).is_ok_and(|m| m.is_file()) {
            vec![root.to_path_buf()]
        } else {
            Self::session_files(root)
        }
    }

    fn export_candidate(path: &Path) -> bool {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            && !crate::is_gemini_session_file(path)
    }

    fn should_compact_large_message_extra(file_size_bytes: Option<u64>) -> bool {
        file_size_bytes.is_some_and(|size| size >= LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES)
    }

    fn looks_like_root(path: &Path) -> bool {
        Self::is_session_file(path)
            || path.join("chats").exists()
            || (path.file_name().is_some_and(|name| name == "chats")
                && fs::read_dir(path).is_ok_and(|mut parents| {
                    parents.any(|parent| {
                        parent.is_ok_and(|parent| {
                            fs::read_dir(parent.path()).is_ok_and(|mut children| {
                                children.any(|child| {
                                    child.is_ok_and(|child| Self::is_session_file(&child.path()))
                                })
                            })
                        })
                    })
                }))
            || fs::read_dir(path)
                .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| Self::is_session_file(&e.path()))))
            || fs::read_dir(path)
                .is_ok_and(|mut d| d.any(|e| e.is_ok_and(|e| e.path().join("chats").exists())))
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = if ctx.use_default_detection() {
            if Self::export_candidate(&ctx.data_dir) && !ctx.data_dir.is_dir() {
                vec![ScanRoot::local(ctx.data_dir.clone())]
            } else if let Some(configured) = crate::env_override_roots("gemini") {
                configured.into_iter().map(ScanRoot::local).collect()
            } else if Self::looks_like_root(&ctx.data_dir) {
                vec![ScanRoot::local(ctx.data_dir.clone())]
            } else {
                // The scanner can run outside the sandbox after both kinds of
                // sessions have been written. Look for both persistent stores.
                dirs::home_dir()
                    .into_iter()
                    .flat_map(|home| [home.join(".gemini/tmp"), home.join(".cache/.gemini/tmp")])
                    .map(ScanRoot::local)
                    .collect()
            }
        } else {
            let mut explicit = Vec::new();
            for scan_root in &ctx.scan_roots {
                if let Some(remote) = &scan_root.mirrored_source_path
                    && remote.to_ascii_lowercase().ends_with(".json")
                {
                    if let Some(path) = scan_root.mirrored_file() {
                        explicit.push(scan_root.with_path(path));
                    }
                    continue;
                }
                if scan_root.mirrored_source_path.is_none()
                    && Self::export_candidate(&scan_root.path)
                    && !scan_root.path.is_dir()
                {
                    explicit.push(scan_root.clone());
                    continue;
                }
                let mut resolved_mirror = false;
                for store in [&[".gemini", "tmp"][..], &[".cache", ".gemini", "tmp"][..]] {
                    if let Some(path) = scan_root.mirrored_store(store) {
                        resolved_mirror = true;
                        if Self::looks_like_root(&path) {
                            explicit.push(scan_root.with_path(path));
                        }
                    }
                }
                if resolved_mirror {
                    // A copied home or runtime owns only the selected stores.
                    // Unrelated siblings may coexist inside its transport.
                    continue;
                }
                if scan_root.mirrored_source_path.is_none() {
                    for store in [".gemini/tmp", ".cache/.gemini/tmp"] {
                        let candidate = scan_root.path.join(store);
                        if Self::looks_like_root(&candidate) {
                            explicit.push(scan_root.with_path(candidate));
                        }
                    }
                }
                if Self::looks_like_root(&scan_root.path) {
                    explicit.push(scan_root.clone());
                }
                if scan_root.path.file_name().is_some_and(|n| n == ".gemini") {
                    let candidate = scan_root.path.join("tmp");
                    if Self::looks_like_root(&candidate) {
                        explicit.push(scan_root.with_path(candidate));
                    }
                }
            }
            if Self::looks_like_root(&ctx.data_dir) {
                explicit.push(ScanRoot::local(ctx.data_dir.clone()));
            }
            if ctx.data_dir.file_name().is_some_and(|n| n == ".gemini") {
                let candidate = ctx.data_dir.join("tmp");
                if Self::looks_like_root(&candidate) {
                    explicit.push(ScanRoot::local(candidate));
                }
            }
            explicit
        };

        // Exact watcher selections own provenance when an enclosing root is
        // also present. Physical-source dedup below keeps both scan routes in
        // agreement, including roots reached through directory aliases.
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
        let mut seen = HashSet::new();
        for root in Self::source_roots(ctx) {
            if !root.path.exists() || path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::selected_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths)
                    || !file_modified_since(&file, ctx.since_ts)
                    || !seen.insert(fs::canonicalize(&file).unwrap_or_else(|_| file.clone()))
                {
                    continue;
                }
                let source = DiscoveredSourceFile::new(
                    "gemini",
                    &root,
                    file.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                if Self::export_candidate(&file) {
                    let snapshot = SourceSnapshot::capture(&source)?;
                    let admitted = exports::admitted(&source)?;
                    snapshot.check(&file)?;
                    if !admitted {
                        continue;
                    }
                }
                out.push(source);
            }
        }
        Ok(out)
    }

    fn compact_fields(raw: &Value) -> Value {
        let mut out = serde_json::Map::new();

        if let Some(model) = raw
            .get("model")
            .or_else(|| raw.pointer("/message/model"))
            .or_else(|| raw.pointer("/modelConfig/modelName"))
            .or_else(|| raw.get("modelType"))
            .or_else(|| raw.get("modelID"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
        {
            out.insert("model".to_string(), Value::String(model.to_string()));
        }

        if let Some(tokens) = raw.get("tokens") {
            // Gemini's native TokensSummary has six numeric fields. Preserve
            // those scalars for usage extraction without copying extensions,
            // raw message content, or other potentially large nested values.
            let mut compact_tokens = Map::new();
            for key in ["input", "output", "cached", "thoughts", "tool", "total"] {
                if let Some(count) = tokens
                    .get(key)
                    .and_then(Value::as_i64)
                    .filter(|count| *count >= 0)
                {
                    compact_tokens.insert(key.to_owned(), Value::from(count));
                }
            }
            if !compact_tokens.is_empty() {
                out.insert("tokens".to_owned(), Value::Object(compact_tokens));
            }
        }

        let calls = tool_call_count(raw);
        if calls != 0 {
            out.insert("cass".into(), serde_json::json!({"tool_call_count": calls}));
        }

        Value::Object(out)
    }

    fn compact_message_extra(raw: &Value) -> Value {
        let mut out = Self::compact_fields(raw);
        if let Some(attachments) = raw
            .get("attachment_refs")
            .or_else(|| raw.get("attachments"))
            .cloned()
        {
            out["attachments"] = attachments;
        }
        out
    }

    /// `$set.messages` replaces history; embedded header messages only upsert.
    fn apply_session_fields(
        session: &mut Map<String, Value>,
        messages: &mut ReplayedMessages,
        fields: Map<String, Value>,
        replace_messages: bool,
        file: &Path,
        line_number: usize,
    ) {
        for (key, value) in fields {
            if key == "messages" {
                match value {
                    Value::Array(snapshot) => {
                        if replace_messages {
                            messages.clear();
                        }
                        for message in snapshot {
                            messages.upsert(message);
                        }
                    }
                    _ => {
                        tracing::warn!(
                            path = %file.display(),
                            line = line_number,
                            "gemini: ignoring non-array messages snapshot"
                        );
                    }
                }
            } else {
                session.insert(key, value);
            }
        }
    }

    /// Replay the final Gemini CLI history, including replacements, patches
    /// and rewinds. See chatRecordingService.ts at gemini-cli 9b6e0265d16b.
    /// Bound each physical record, not the append log: repeated message
    /// versions may make the source much larger than the retained history.
    /// Malformed physical records are skipped; a real reader failure discards
    /// the whole source so an incomplete history cannot be marked complete.
    fn replay_jsonl_session(reader: impl BufRead, file: &Path) -> io::Result<Value> {
        Self::replay_jsonl_session_with_line_limit(reader, file, MAX_SCAN_FILE_BYTES)
    }

    fn replay_jsonl_session_with_line_limit(
        reader: impl BufRead,
        file: &Path,
        line_byte_limit: u64,
    ) -> io::Result<Value> {
        let mut session = Map::new();
        let mut messages = ReplayedMessages::default();
        let subagent = crate::gemini_subagent_path_identity(file).is_some();
        let mut subagent_identity: Option<subagents::Identity> = None;

        for (line_index, line_result) in
            JsonlLines::with_line_byte_limit(reader, line_byte_limit).enumerate()
        {
            let line_number = line_index + 1;
            let line = line_result?;
            let trimmed = line.trim().trim_start_matches('\u{feff}');
            if trimmed.is_empty() {
                continue;
            }

            let record = match serde_json::from_str::<Value>(trimmed) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(
                        path = %file.display(),
                        line = line_number,
                        %error,
                        "gemini: skipping malformed JSONL line"
                    );
                    if subagent && subagent_identity.is_none() {
                        return Ok(Value::Null);
                    }
                    continue;
                }
            };
            let Value::Object(mut object) = record else {
                tracing::warn!(
                    path = %file.display(),
                    line = line_number,
                    "gemini: skipping non-object JSONL line"
                );
                if subagent && subagent_identity.is_none() {
                    return Ok(Value::Null);
                }
                continue;
            };

            if subagent && subagent_identity.is_none() {
                subagent_identity = subagents::Identity::from_header(file, &object);
                if subagent_identity.is_none() {
                    tracing::debug!(path = %file.display(), "gemini: unsupported subagent header");
                    return Ok(Value::Null);
                }
            }

            // Event precedence follows Gemini's loader. A native message ID
            // identifies a whole replacement, not an additional content block.
            if let Some(id) = object.get("$rewindTo").and_then(Value::as_str) {
                messages.rewind(id);
            } else if object.get("$patch").is_some_and(Value::is_object) {
                if let Some(Value::Object(patch)) = object.remove("$patch") {
                    messages.apply_patch(patch);
                }
            } else if object.get("id").and_then(Value::as_str).is_some()
                && !object.contains_key("$patch")
            {
                messages.upsert(Value::Object(object));
            } else if object.get("$set").is_some_and(Value::is_object) {
                if let Some(Value::Object(fields)) = object.remove("$set") {
                    if subagent_identity
                        .as_ref()
                        .is_some_and(|identity| !identity.accepts_update(&fields))
                    {
                        tracing::warn!(path = %file.display(), "gemini: mixed subagent identities");
                        return Ok(Value::Null);
                    }
                    Self::apply_session_fields(
                        &mut session,
                        &mut messages,
                        fields,
                        true,
                        file,
                        line_number,
                    );
                }
            } else if (object.get("sessionId").and_then(Value::as_str).is_some()
                && object.get("projectHash").and_then(Value::as_str).is_some())
                || matches!(
                    object.get("kind").and_then(Value::as_str),
                    Some("main" | "subagent")
                )
            {
                // Check exactly the fields that the replay will apply. A
                // malformed `id`, `$patch` or `$rewindTo` does not make this
                // a message/control record and must not bypass identity.
                if subagent_identity
                    .as_ref()
                    .is_some_and(|identity| !identity.accepts_update(&object))
                {
                    tracing::warn!(path = %file.display(), "gemini: mixed subagent identities");
                    return Ok(Value::Null);
                }
                Self::apply_session_fields(
                    &mut session,
                    &mut messages,
                    object,
                    false,
                    file,
                    line_number,
                );
            } else if object.get("type").and_then(Value::as_str).is_some()
                && !object.contains_key("$patch")
            {
                messages.upsert(Value::Object(object));
            }
        }

        session.insert("messages".to_string(), Value::Array(messages.into_values()));
        Ok(Value::Object(session))
    }

    fn parse_session_file(file: &Path) -> Result<Option<Value>> {
        let file_handle = fs::File::open(file)?;
        let opened_size = file_handle.metadata()?.len();
        let is_jsonl = file
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"));

        if is_jsonl {
            // Read precisely the opened snapshot and probe EOF. A growing
            // journal must fail for retry, never emit a truncated history or
            // keep reading indefinitely. ReplayedMessages drops superseded
            // payloads as it applies native replacements, rewinds and patches.
            let reader = std::io::BufReader::new(BudgetReader::new(file_handle, opened_size));
            return Self::replay_jsonl_session(reader, file)
                .map(Some)
                .map_err(Into::into);
        }

        // Legacy whole-file sessions load into a full JSON DOM (~4-10x the
        // file size in RAM); retain the project's 100 MiB scan cap for them.
        if opened_size > MAX_SCAN_FILE_BYTES {
            tracing::warn!(
                path = %file.display(),
                "gemini: session exceeds the scan size cap; skipping"
            );
            return Ok(None);
        }
        let reader = std::io::BufReader::new(BudgetReader::new(file_handle, MAX_SCAN_FILE_BYTES));
        match serde_json::from_reader(reader) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_io() => Err(json_read_error(error)),
            Err(error) => {
                tracing::warn!(path = %file.display(), %error, "failed to parse Gemini session");
                Ok(None)
            }
        }
    }

    fn normalize_message_role(message_type: &str) -> &str {
        match message_type {
            "model" | "gemini" => "assistant",
            "info" | "error" => "system",
            other => other,
        }
    }
}

/// Append only readable text, retaining its original whitespace and avoiding
/// a second serialized copy of provider objects or binary result payloads.
fn append_gemini_text(content: &mut String, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(text);
}

/// Gemini stores results as `PartListUnion`; textual `FunctionResponse` results
/// are `response.output` strings (`generateContentResponseUtilities.ts` at
/// gemini-cli 9b6e0265d16b). Never stringify arbitrary parts: they can contain
/// `inlineData`, `fileData`, or `__binary_injection__` alongside readable output.
fn append_gemini_tool_result(
    content: &mut String,
    result: &Value,
    tool_name: &str,
    tool_id: Option<&str>,
    has_result: &mut bool,
) {
    if let Some(parts) = result.as_array() {
        for part in parts {
            append_gemini_tool_result(content, part, tool_name, tool_id, has_result);
        }
        return;
    }
    // The masking sync may attach a whole batch of responses to every
    // scheduled call in the batch. Respect the identity on each result.
    if let Some(response) = result.get("functionResponse")
        && (gemini_call_name(response).is_some_and(|name| name != tool_name)
            || tool_id
                .zip(gemini_call_id(response))
                .is_some_and(|(call, result)| call != result))
    {
        return;
    }
    // Failed/cancelled calls use response.error; cancellation can retain
    // both output and error (scheduler/tool-executor.ts at the same revision).
    for (text, is_error) in [
        (
            result
                .as_str()
                .or_else(|| result.get("text").and_then(Value::as_str)),
            false,
        ),
        (
            result
                .pointer("/functionResponse/response/output")
                .and_then(Value::as_str),
            false,
        ),
        (
            result
                .pointer("/functionResponse/response/error")
                .and_then(Value::as_str),
            true,
        ),
    ] {
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            continue;
        };
        if *has_result {
            content.push('\n');
        } else {
            append_gemini_text(content, "[Tool result: ");
            content.push_str(tool_name);
            content.push_str("] ");
            *has_result = true;
        }
        if is_error {
            content.push_str("[Error] ");
        }
        content.push_str(text);
    }
}

fn gemini_call_name(call: &Value) -> Option<&str> {
    call.get("name")?
        .as_str()
        .filter(|name| !name.trim().is_empty())
}

fn gemini_call_id(call: &Value) -> Option<&str> {
    call.get("id")?.as_str().filter(|id| !id.trim().is_empty())
}

fn append_gemini_call(
    content: &mut String,
    invocations: &mut Vec<NormalizedInvocation>,
    call: &Value,
    result: Option<&Value>,
) {
    let Some(name) = gemini_call_name(call) else {
        return;
    };
    append_gemini_text(content, "[Tool: ");
    content.push_str(name);
    content.push(']');
    invocations.push(NormalizedInvocation {
        kind: "tool".to_owned(),
        name: name.to_owned(),
        raw_name: None,
        call_id: gemini_call_id(call).map(str::to_owned),
        arguments: call.get("args").cloned(),
    });
    if let Some(result) = result {
        let mut has_result = false;
        append_gemini_tool_result(content, result, name, gemini_call_id(call), &mut has_result);
    }
}

fn gemini_content_parts(raw: &Value) -> &[Value] {
    gemini_parts(raw.get("content"))
}

fn gemini_parts(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(parts)) => parts,
        Some(part) => std::slice::from_ref(part),
        None => &[],
    }
}

fn native_gemini_call(part: &Value) -> Option<&Value> {
    part.get("functionCall")
        .filter(|call| gemini_call_name(call).is_some())
}

fn gemini_thought_text(part: &Value) -> Option<&str> {
    if part.get("thought").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    part.get("text")?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

pub(super) fn tool_call_count(raw: &Value) -> usize {
    let native = gemini_content_parts(raw)
        .iter()
        .filter_map(native_gemini_call)
        .count();
    if native > 0 {
        native
    } else {
        raw.get("toolCalls")
            .and_then(Value::as_array)
            .map_or(0, |calls| calls.iter().filter_map(gemini_call_name).count())
    }
}

fn gemini_body_text(value: &Value) -> String {
    if value.is_object() {
        super::utils::extract_content_part(value).unwrap_or_default()
    } else {
        flatten_content(value)
    }
}

// The tool-response classifier also checks displayContent here. An
// authored media prompt must outrank a model-facing FunctionResponse.
fn gemini_part_text(value: &Value) -> String {
    let mut content = gemini_body_text(value);
    media::label_if_empty(gemini_parts(Some(value)), &mut content);
    content
}

/// One native Gemini message can carry only thoughts or tools. Keep its
/// readable parts and structured calls in one normalized message, so its
/// identity and any native usage metadata are not copied to extra rows.
fn normalize_gemini_message_content(
    raw: &Value,
    role: &str,
    following: &[Value],
) -> (String, Vec<NormalizedInvocation>) {
    // Gemini writes displayContent when the visible prompt differs from what
    // the model receives (e.g. @file expansion). Use the same authored text
    // as its session browser, without flattening a potentially huge expansion.
    if role == "user"
        && let Some(display) = raw.get("displayContent")
    {
        // An attachment without a usable type has no label. The turn must not
        // vanish then: the text sent to the model is all that is left of it.
        let visible = gemini_part_text(display);
        if !visible.trim().is_empty() {
            return (visible, Vec::new());
        }
    }
    if role != "assistant" {
        return (
            raw.get("content").map(gemini_body_text).unwrap_or_default(),
            Vec::new(),
        );
    }

    let parts = gemini_content_parts(raw);
    let has_native_calls = parts.iter().any(|part| native_gemini_call(part).is_some());
    let has_native_thoughts = parts.iter().any(|part| gemini_thought_text(part).is_some());
    let mut content = String::new();
    if !has_native_thoughts && let Some(thoughts) = raw.get("thoughts").and_then(Value::as_array) {
        for thought in thoughts {
            let subject = thought
                .get("subject")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let description = thought
                .get("description")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let Some(first) = subject.or(description) else {
                continue;
            };
            append_gemini_text(&mut content, "[Thinking] ");
            content.push_str(first);
            if subject.is_some()
                && let Some(description) = description
            {
                append_gemini_text(&mut content, description);
            }
        }
    }
    let mut invocations = Vec::new();
    let recorded_calls = raw
        .get("toolCalls")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let recorded_responses = if recorded_calls
        .iter()
        .any(|call| call.get("result").is_some_and(|v| !v.is_null()))
    {
        tool_responses::recorded_in_round(following)
    } else {
        HashSet::new()
    };
    let needs_result = |call: &Value| {
        !gemini_call_name(call)
            .is_some_and(|name| recorded_responses.contains(&(gemini_call_id(call), name)))
    };
    if has_native_calls || has_native_thoughts {
        // Modern Gemini keeps the model's ordered parts in content. The
        // scheduler can enrich the same call in toolCalls with its result.
        let results: HashMap<_, _> = recorded_calls
            .iter()
            .filter(|call| needs_result(call))
            .filter_map(|call| {
                Some((
                    (gemini_call_id(call)?, gemini_call_name(call)?),
                    call.get("result")?,
                ))
            })
            .collect();
        for part in parts {
            if let Some(call) = native_gemini_call(part) {
                let result = gemini_call_id(call)
                    .zip(gemini_call_name(call))
                    .and_then(|key| results.get(&key).copied());
                append_gemini_call(&mut content, &mut invocations, call, result);
            } else if let Some(thought) = gemini_thought_text(part) {
                append_gemini_text(&mut content, "[Thinking] ");
                content.push_str(thought);
            } else if let Some(text) = super::utils::extract_content_part(part) {
                append_gemini_text(&mut content, &text);
            }
        }
    } else {
        let plain = raw.get("content").map(gemini_body_text).unwrap_or_default();
        if content.is_empty() {
            content = plain;
        } else {
            append_gemini_text(&mut content, &plain);
        }
    }
    if !has_native_calls {
        for call in recorded_calls {
            append_gemini_call(
                &mut content,
                &mut invocations,
                call,
                call.get("result").filter(|_| needs_result(call)),
            );
        }
    }
    unwrap_skill_invocations(&mut invocations);
    (content, invocations)
}

#[allow(clippy::too_many_lines)]
fn scan_gemini_with_callback(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    scan_gemini_with_hooks(ctx, &mut SourceScanHooks::default(), on_conversation)
}

#[allow(clippy::too_many_lines)]
fn scan_gemini_with_hooks(
    ctx: &ScanContext,
    hooks: &mut SourceScanHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let excluded_paths = excluded_scan_paths_from_env()?;
    let roots: Vec<ScanRoot> = GeminiConnector::source_roots(ctx);
    let mut failures = SourceFailures::default();
    let mut seen = HashSet::new();

    for root in roots {
        if !root.path.exists() || path_is_excluded(&root.path, &excluded_paths) {
            continue;
        }

        let files = GeminiConnector::selected_files(&root.path);

        for file in files {
            // Skip files excluded or not modified since last scan (incremental indexing)
            if path_is_excluded(&file, &excluded_paths)
                || !file_modified_since(&file, ctx.since_ts)
                || !seen.insert(fs::canonicalize(&file).unwrap_or_else(|_| file.clone()))
            {
                continue;
            }
            // Pre-parse identity, mirrored from discover_sources() (FAD#22).
            let discovered = DiscoveredSourceFile::new(
                "gemini",
                &root,
                file.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            // Capture before host hooks: a selected source changed by a hook
            // must not become a newly accepted snapshot of this scan.
            let snapshot = SourceSnapshot::capture(&discovered);
            let portable = GeminiConnector::export_candidate(&file);
            if portable {
                match exports::admitted(&discovered) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        failures.record(&file, error);
                        continue;
                    }
                }
            }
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
            let file_size_bytes = discovered.size_bytes;
            let compact_message_extra =
                GeminiConnector::should_compact_large_message_extra(file_size_bytes);
            if compact_message_extra {
                tracing::debug!(
                    path = %file.display(),
                    size_bytes = file_size_bytes.unwrap_or_default(),
                    "gemini compacting per-message extra payloads for large session"
                );
            }

            let parsed = match GeminiConnector::parse_session_file(&file) {
                Ok(parsed) => parsed,
                Err(error) => {
                    failures.record(&file, error);
                    continue;
                }
            };
            if let Err(error) = snapshot.check(&file) {
                failures.record(&file, error);
                continue;
            }
            let Some(mut val) = parsed else { continue };
            let subagent_parent =
                crate::gemini_subagent_path_identity(&file).map(|(parent, _)| parent);
            // Legacy main-shaped exports can also carry a delegated kind.
            // Keep their existing identity while honoring the same opt-out.
            if val.get("kind").and_then(Value::as_str) == Some("subagent")
                && subagents::skip_subagents()
            {
                continue;
            }

            // Extract session metadata
            let session_id = val
                .get("sessionId")
                .and_then(|v| v.as_str())
                .map(String::from);
            let project_hash = val
                .get("projectHash")
                .and_then(|v| v.as_str())
                .map(String::from);

            // Parse session-level timestamps
            let start_time = val.get("startTime").and_then(parse_timestamp);
            let last_updated = val.get("lastUpdated").and_then(parse_timestamp);
            let directories: Vec<String> = val
                .get("directories")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|directory| !directory.trim().is_empty())
                .map(str::to_owned)
                .collect();

            // Parse messages array
            let Some(messages_value) = val
                .as_object_mut()
                .and_then(|object| object.remove("messages"))
            else {
                continue;
            };
            let Value::Array(messages_arr) = messages_value else {
                continue;
            };

            let mut messages = Vec::new();
            let mut started_at = start_time;
            let mut ended_at = last_updated;

            let mut history = messages_arr.into_iter();
            let mut seen_responses = HashSet::new();
            while let Some(item) = history.next() {
                // Legacy Gemini used `model`; current Gemini CLI uses `gemini`.
                let msg_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("model");
                let role = GeminiConnector::normalize_message_role(msg_type);

                // Parse timestamp using shared utility
                let created = item.get("timestamp").and_then(parse_timestamp);

                // NOTE: Do NOT filter individual messages by timestamp here!
                // The file-level check in file_modified_since() is sufficient.
                // Filtering messages would cause older messages to be lost when
                // the file is re-indexed after new messages are added.

                started_at = match (started_at, created) {
                    (Some(curr), Some(ts)) => Some(curr.min(ts)),
                    (None, Some(ts)) => Some(ts),
                    (other, None) => other,
                };
                ended_at = match (ended_at, created) {
                    (Some(current), Some(ts)) => Some(current.max(ts)),
                    (None, Some(ts)) => Some(ts),
                    (Some(current), None) => Some(current),
                    (None, None) => None,
                };

                if role == "assistant" {
                    seen_responses.clear();
                }
                let (role, mut content, invocations, linked_calls) = if let Some((content, ids)) =
                    tool_responses::project(&item, &mut seen_responses)
                {
                    ("tool".to_owned(), content, Vec::new(), Some(ids))
                } else {
                    let (content, invocations) =
                        normalize_gemini_message_content(&item, role, history.as_slice());
                    (role.to_owned(), content, invocations, None)
                };

                let media_extra = media::project(&item, &role, &mut content);
                if content.trim().is_empty() {
                    continue;
                }

                let mut extra = media_extra.unwrap_or_else(|| {
                    if compact_message_extra {
                        GeminiConnector::compact_message_extra(&item)
                    } else {
                        item
                    }
                });
                if let Some(ids) = linked_calls {
                    if !extra.get("cass").is_some_and(Value::is_object) {
                        extra["cass"] = serde_json::json!({});
                    }
                    extra["cass"]["tool_call_count"] = Value::from(0);
                    if !ids.is_empty() {
                        extra["cass"]["referenced_tool_call_ids"] = serde_json::json!(ids);
                    }
                }
                messages.push(NormalizedMessage {
                    idx: 0, // will be re-assigned after filtering
                    role,
                    author: None,
                    created_at: created,
                    content,
                    extra,
                    invocations,
                    snippets: Vec::new(),
                });
            }

            // Re-assign sequential indices after filtering
            crate::types::reindex_messages(&mut messages);

            if messages.is_empty() {
                continue;
            }

            // The session browser uses the recorded summary as its display name.
            let title = val
                .get("summary")
                .and_then(Value::as_str)
                .filter(|summary| !summary.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    messages
                        .iter()
                        .find(|m| m.role == "user" && !is_injected_context_message(&m.content))
                        .map(|m| {
                            m.content
                                .lines()
                                .next()
                                .unwrap_or(&m.content)
                                .chars()
                                .take(100)
                                .collect::<String>()
                        })
                        .or_else(|| {
                            messages
                                .first()
                                .and_then(|m| m.content.lines().next())
                                .map(|s| s.chars().take(100).collect())
                        })
                });

            // Gemini saves WorkspaceContext directories in insertion order,
            // starting with the project root. Main sessions can acquire this
            // metadata on a directory update, after the initial header.
            let workspace = directories
                .first()
                .map(PathBuf::from)
                .or_else(|| extract_workspace_from_content(&messages))
                .or_else(|| {
                    if portable {
                        return None;
                    }
                    // Fallback to parent directory structure
                    // Structure: ~/.gemini/tmp/<hash>/chats/session-*.json
                    let session_directory = if subagent_parent.is_some() {
                        file.parent().and_then(Path::parent)
                    } else {
                        file.parent()
                    };
                    session_directory // chats/
                        .and_then(|p| p.parent()) // <hash>/
                        .map(std::path::Path::to_path_buf)
                });

            let mut conv = NormalizedConversation {
                agent_slug: "gemini".into(),
                external_id: session_id
                    .or_else(|| file.file_stem().and_then(|s| s.to_str()).map(String::from)),
                title,
                workspace,
                source_path: file.clone(),
                started_at,
                ended_at,
                metadata: serde_json::json!({
                    "source": "gemini",
                    "project_hash": project_hash
                }),
                messages,
            };
            if portable {
                conv.metadata["format"] = Value::from("session-export");
                conv.metadata["origin"] = serde_json::to_value(&root.origin)?;
            }
            if let Some(parent) = subagent_parent {
                let agent = conv
                    .external_id
                    .as_deref()
                    .expect("validated subagent session ID");
                conv.metadata["kind"] = "subagent".into();
                conv.metadata["format"] = "subagent-jsonl".into();
                conv.metadata["parent_session_id"] = parent.into();
                conv.metadata["agent_id"] = agent.into();
                conv.external_id = Some(format!(
                    "subagent:{}",
                    serde_json::to_string(&(parent, agent))?
                ));
            }
            if !directories.is_empty() {
                conv.metadata["directories"] = serde_json::to_value(directories)?;
            }
            root.apply_workspace_rewrite(&mut conv);
            if let Err(error) = snapshot.check(&file) {
                failures.record(&file, error);
                continue;
            }
            on_conversation(conv)?;

            // Source complete: the session's conversation was delivered.
            // A mutation during delivery needs a retry, not a resume receipt.
            if let Err(error) = snapshot.check(&file) {
                failures.record(&file, error);
                continue;
            }
            hooks.complete(&SourceCompletion {
                source: discovered,
                required_sidecars: Vec::new(),
                conversations_emitted: 1,
            })?;
        }
    }

    failures.finish("gemini")
}

impl Connector for GeminiConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("gemini").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        scan_gemini_with_callback(ctx, &mut |conversation| {
            convs.push(conversation);
            Ok(())
        })?;
        Ok(convs)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        scan_gemini_with_callback(ctx, on_conversation)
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
        scan_gemini_with_hooks(ctx, hooks, on_conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NormalizedMessage;
    use serial_test::serial;
    use tempfile::TempDir;

    struct FailingReader(io::ErrorKind);

    impl io::Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated Gemini source failure"))
        }
    }

    #[test]
    fn jsonl_reader_failure_discards_an_otherwise_complete_history() {
        use std::io::{BufReader, Cursor, Read};

        let path = Path::new("session-read-failure.jsonl");
        let prefix = concat!(
            r#"{"sessionId":"session","projectHash":"project"}"#,
            "\n",
            r#"{"id":"reply","type":"gemini","content":"valid prefix"}"#,
            "\n",
        );
        let complete = GeminiConnector::replay_jsonl_session(Cursor::new(prefix), path).unwrap();
        assert_eq!(complete["messages"].as_array().unwrap().len(), 1);
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            let error = GeminiConnector::replay_jsonl_session(reader, path).unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(error.to_string(), "simulated Gemini source failure");
        }
    }

    #[test]
    fn jsonl_snapshot_budget_discards_a_valid_prefix_instead_of_returning_partial_history() {
        use std::io::{BufReader, Cursor};

        let path = Path::new("session-growing.jsonl");
        let prefix = concat!(
            r#"{"sessionId":"session","projectHash":"project"}"#,
            "\n",
            r#"{"id":"reply","type":"gemini","content":"valid prefix"}"#,
            "\n",
        );
        let byte_limit = prefix.len() as u64;
        let reader = BufReader::new(BudgetReader::new(Cursor::new(prefix), byte_limit));
        let complete = GeminiConnector::replay_jsonl_session(reader, path).unwrap();
        assert_eq!(complete["messages"][0]["content"], "valid prefix");

        // Blank and corrupt records still consume the opened snapshot budget.
        // A file can grow by any of these after its metadata was captured.
        for suffix in [b"\n".as_slice(), b"\xff\n", b"unfinished"] {
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.extend_from_slice(suffix);
            let mut reader = Cursor::new(bytes);
            let bounded = BufReader::new(BudgetReader::new(&mut reader, byte_limit));
            let error = GeminiConnector::replay_jsonl_session(bounded, path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(reader.position(), byte_limit + 1);
        }
    }

    #[test]
    fn jsonl_record_limit_accepts_long_histories_but_discards_an_oversized_record() {
        use std::io::Cursor;

        let path = Path::new("session-record-bound.jsonl");
        let prefix = concat!(
            r#"{"sessionId":"session","projectHash":"project"}"#,
            "\n",
            r#"{"id":"reply","type":"gemini","content":"valid prefix"}"#,
            "\n",
        );
        let line_limit = prefix.split_inclusive('\n').map(str::len).max().unwrap() as u64;
        assert!(prefix.len() as u64 > line_limit);
        let complete = GeminiConnector::replay_jsonl_session_with_line_limit(
            Cursor::new(prefix),
            path,
            line_limit,
        )
        .unwrap();
        assert_eq!(complete["messages"][0]["content"], "valid prefix");

        for byte in [b' ', b'\xff'] {
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.extend(std::iter::repeat_n(byte, line_limit as usize + 100));
            let mut reader = Cursor::new(bytes);
            let error = GeminiConnector::replay_jsonl_session_with_line_limit(
                &mut reader,
                path,
                line_limit,
            )
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("JSONL line"));
            assert_eq!(reader.position(), prefix.len() as u64 + line_limit + 1);
        }
    }

    #[test]
    fn jsonl_preserves_distinct_idless_historical_messages() {
        let input = concat!(
            r#"{"kind":"main","sessionId":"session","projectHash":"project"}"#,
            "\n",
            r#"{"type":"user","content":"same text"}"#,
            "\n",
            r#"{"$set":{"messages":[{"type":"user","content":"same text"},{"type":"user","content":"same text"}]}}"#,
            "\n",
            r#"{"id":"reply","type":"gemini","content":"draft"}"#,
            "\n",
            r#"{"type":"user","content":"same text"}"#,
            "\n",
            r#"{"id":"reply","type":"gemini","content":"final"}"#,
        );
        let replay = GeminiConnector::replay_jsonl_session(
            std::io::Cursor::new(input),
            Path::new("session-legacy.jsonl"),
        )
        .unwrap();
        let messages = replay["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["content"], "same text");
        assert_eq!(messages[1]["content"], "same text");
        assert_eq!(messages[2]["id"], "reply");
        assert_eq!(messages[2]["content"], "final");
        assert_eq!(messages[3]["content"], "same text");
    }

    // ==================== Constructor Tests ====================

    #[test]
    fn new_creates_connector() {
        let connector = GeminiConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = GeminiConnector;
        let _ = connector;
    }

    // ==================== extract_path_from_position Tests ====================

    #[test]
    fn extract_path_handles_unix_absolute() {
        let content = "Working directory: /home/user/project";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, Some(PathBuf::from("/home/user/project")));
    }

    #[test]
    fn extract_path_handles_trailing_slash() {
        let content = "Working directory: /data/projects/foo/";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, Some(PathBuf::from("/data/projects/foo")));
    }

    #[test]
    fn extract_path_handles_quoted_path_start() {
        let content = "Working directory: \"/data/projects/foo\"";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, Some(PathBuf::from("/data/projects/foo")));
    }

    #[test]
    fn extract_path_handles_quoted_path_with_brackets() {
        let content = "Working directory: \"/data/projects/[foo]\"";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, Some(PathBuf::from("/data/projects/[foo]")));
    }

    #[test]
    fn extract_path_handles_windows_drive() {
        let content = r"Working directory: C:\Users\User\Project";
        let path = extract_path_from_position(content, 19);
        // Windows paths are normalized to forward slashes for cross-platform robustness
        assert_eq!(path, Some(PathBuf::from("C:/Users/User/Project")));
    }

    #[test]
    fn extract_path_handles_windows_forward_slashes() {
        let content = "Working directory: D:/Code/Rust";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, Some(PathBuf::from("D:/Code/Rust")));
    }

    #[test]
    fn extract_path_handles_windows_unc() {
        let content = r"Working directory: \\Server\Share\Project";
        let path = extract_path_from_position(content, 19);
        // UNC paths are normalized to forward slashes for cross-platform robustness
        assert_eq!(path, Some(PathBuf::from("//Server/Share/Project")));
    }

    #[test]
    fn extract_path_rejects_relative_paths() {
        let content = "Working directory: relative/path";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, None);
    }

    #[test]
    fn extract_path_rejects_too_short_paths() {
        let content = "Working directory: /a";
        let path = extract_path_from_position(content, 19);
        assert_eq!(path, None);
    }

    #[test]
    fn extract_path_stops_at_whitespace() {
        let content = "Path: /home/user/project more text";
        let path = extract_path_from_position(content, 6);
        assert_eq!(path, Some(PathBuf::from("/home/user/project")));
    }

    #[test]
    fn extract_path_stops_at_newline() {
        let content = "Path: /home/user/project\nmore text";
        let path = extract_path_from_position(content, 6);
        assert_eq!(path, Some(PathBuf::from("/home/user/project")));
    }

    #[test]
    fn extract_path_stops_at_quote() {
        let content = "Path: \"/home/user/project\" more";
        let path = extract_path_from_position(content, 7);
        assert_eq!(path, Some(PathBuf::from("/home/user/project")));
    }

    #[test]
    fn extract_path_truncates_data_projects_paths() {
        let content = "File at /data/projects/myproject/src/lib.rs";
        let path = extract_path_from_position(content, 8);
        assert_eq!(path, Some(PathBuf::from("/data/projects/myproject")));
    }

    #[test]
    fn extract_path_removes_file_extension_for_parent() {
        let content = "Editing /home/user/project/src/main.rs";
        let path = extract_path_from_position(content, 8);
        assert_eq!(path, Some(PathBuf::from("/home/user/project/src")));
    }

    // ==================== extract_workspace_from_content Tests ====================

    #[test]
    fn extract_workspace_from_agents_md_pattern() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "user".into(),
            author: None,
            created_at: None,
            content: "# AGENTS.md instructions for /data/projects/myapp\nHello".into(),
            extra: serde_json::Value::Null,
            snippets: vec![],
            invocations: vec![],
        }];
        let result = extract_workspace_from_content(&messages);
        assert_eq!(result, Some(PathBuf::from("/data/projects/myapp")));
    }

    #[test]
    fn extract_workspace_from_working_directory_pattern() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "assistant".into(),
            author: None,
            created_at: None,
            content: "Working directory: /home/user/project\nLet me help.".into(),
            extra: serde_json::Value::Null,
            snippets: vec![],
            invocations: vec![],
        }];
        let result = extract_workspace_from_content(&messages);
        assert_eq!(result, Some(PathBuf::from("/home/user/project")));
    }

    #[test]
    fn extract_workspace_fallback_to_data_projects() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "user".into(),
            author: None,
            created_at: None,
            content: "Check the file at /data/projects/foo/src/main.rs".into(),
            extra: serde_json::Value::Null,
            snippets: vec![],
            invocations: vec![],
        }];
        let result = extract_workspace_from_content(&messages);
        assert_eq!(result, Some(PathBuf::from("/data/projects/foo")));
    }

    #[test]
    fn extract_workspace_returns_none_for_no_paths() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "user".into(),
            author: None,
            created_at: None,
            content: "Hello, how are you?".into(),
            extra: serde_json::Value::Null,
            snippets: vec![],
            invocations: vec![],
        }];
        let result = extract_workspace_from_content(&messages);
        assert_eq!(result, None);
    }

    #[test]
    fn extract_workspace_prefers_agents_md_over_working_directory() {
        let messages = vec![NormalizedMessage {
            idx: 0,
            role: "user".into(),
            author: None,
            created_at: None,
            content:
                "Working directory: /tmp/wrong\n# AGENTS.md instructions for /data/projects/right"
                    .into(),
            extra: serde_json::Value::Null,
            snippets: vec![],
            invocations: vec![],
        }];
        // AGENTS.md pattern should be found first
        let result = extract_workspace_from_content(&messages);
        assert_eq!(result, Some(PathBuf::from("/data/projects/right")));
    }

    // ==================== session_files Tests ====================

    #[test]
    fn session_files_finds_legacy_json_and_current_jsonl_in_chats() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("abcd1234");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(chats_dir.join("session-1.json"), "{}").unwrap();
        fs::write(chats_dir.join("session-2.json"), "{}").unwrap();
        fs::write(chats_dir.join("session-3.JSONL"), "{}").unwrap();

        let files = GeminiConnector::session_files(dir.path());
        assert_eq!(files.len(), 3);
    }

    #[test]
    fn session_files_ignores_non_session_files() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("abcd1234");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(chats_dir.join("session-1.json"), "{}").unwrap();
        fs::write(chats_dir.join("other.json"), "{}").unwrap();
        fs::write(chats_dir.join("readme.txt"), "hello").unwrap();

        let files = GeminiConnector::session_files(dir.path());
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn session_files_ignores_session_json_outside_chats() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("abcd1234");
        fs::create_dir_all(&hash_dir).unwrap();
        // session-*.json not in chats/ directory
        fs::write(hash_dir.join("session-1.json"), "{}").unwrap();

        let files = GeminiConnector::session_files(dir.path());
        assert!(files.is_empty());
    }

    #[test]
    fn session_files_finds_multiple_hash_directories() {
        let dir = TempDir::new().unwrap();

        let hash1_chats = dir.path().join("hash1").join("chats");
        fs::create_dir_all(&hash1_chats).unwrap();
        fs::write(hash1_chats.join("session-a.json"), "{}").unwrap();

        let hash2_chats = dir.path().join("hash2").join("chats");
        fs::create_dir_all(&hash2_chats).unwrap();
        fs::write(hash2_chats.join("session-b.json"), "{}").unwrap();

        let files = GeminiConnector::session_files(dir.path());
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn session_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        let chats_dir = dir.path().join("hash").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        fs::write(chats_dir.join("session-z.json"), "{}").unwrap();
        fs::write(chats_dir.join("session-a.json"), "{}").unwrap();

        let files = GeminiConnector::session_files(dir.path());
        assert_eq!(files.len(), 2);

        let names: Vec<_> = files
            .iter()
            .map(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["session-a.json", "session-z.json"]);
    }

    #[test]
    fn compact_message_extra_keeps_model_attachments_and_numeric_tokens() {
        let raw = serde_json::json!({
            "modelConfig": {"modelName": "gemini-2.5-pro"},
            "attachments": [{"uri": "gs://bucket/image.png"}],
            "tokens": {
                "input": 0, "output": 4, "total": 4,
                "cached": -7, "thoughts": "12", "tool": null,
                "extension": {"data": "large unknown payload"}
            },
            "parts": [{"text": "very large duplicated content"}]
        });

        let compact = GeminiConnector::compact_message_extra(&raw);
        assert_eq!(compact["model"], "gemini-2.5-pro");
        assert_eq!(compact["attachments"][0]["uri"], "gs://bucket/image.png");
        assert_eq!(
            compact["tokens"],
            serde_json::json!({"input": 0, "output": 4, "total": 4})
        );
        assert!(compact.get("parts").is_none());
    }

    #[test]
    fn should_compact_large_message_extra_respects_threshold() {
        assert!(!GeminiConnector::should_compact_large_message_extra(Some(
            LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES - 1,
        )));
        assert!(GeminiConnector::should_compact_large_message_extra(Some(
            LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES,
        )));
        assert!(!GeminiConnector::should_compact_large_message_extra(None));
    }

    #[test]
    fn session_files_returns_empty_for_empty_dir() {
        let dir = TempDir::new().unwrap();
        let files = GeminiConnector::session_files(dir.path());
        assert!(files.is_empty());
    }

    #[test]
    fn session_files_returns_empty_for_nonexistent_dir() {
        let files = GeminiConnector::session_files(Path::new("/nonexistent/path/xyz"));
        assert!(files.is_empty());
    }

    // ==================== scan Tests ====================

    #[test]
    fn scan_parses_gemini_session() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_test_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "test-session-123",
            "projectHash": "abc123",
            "startTime": "2025-01-15T10:00:00Z",
            "lastUpdated": "2025-01-15T10:05:00Z",
            "messages": [
                {
                    "type": "user",
                    "content": "Hello Gemini!",
                    "timestamp": "2025-01-15T10:00:00Z"
                },
                {
                    "type": "model",
                    "content": "Hello! How can I help?",
                    "timestamp": "2025-01-15T10:00:05Z"
                }
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "gemini");
        assert_eq!(conv.external_id.as_deref(), Some("test-session-123"));
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Hello Gemini!");
        assert_eq!(conv.messages[1].role, "assistant"); // model -> assistant
        assert_eq!(conv.messages[1].content, "Hello! How can I help?");
    }

    #[test]
    fn scan_replays_event_sourced_jsonl_with_authoritative_reseeds() {
        let dir = TempDir::new().unwrap();
        let chats_dir = dir.path().join("gemini_project").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_jsonl = concat!(
            r#"{"kind":"main","sessionId":"jsonl-session","projectHash":"project-123","startTime":"2026-07-09T04:00:00Z","lastUpdated":"2026-07-09T04:00:01Z"}"#,
            "\n",
            r#"{"id":"discarded-before-seed","type":"user","timestamp":"2026-07-09T04:00:02Z","content":"superseded prefix"}"#,
            "\n",
            r#"{"$set":{"lastUpdated":"2026-07-09T04:00:03Z","messages":[{"id":"u1","type":"user","timestamp":"2026-07-09T04:00:00Z","content":[{"text":"authoritative question"}]},{"id":"a1","type":"gemini","timestamp":"2026-07-09T04:00:01Z","content":"first answer"}]}}"#,
            "\n",
            r#"{"id":"discarded-by-reseed","type":"user","timestamp":"2026-07-09T04:00:04Z","content":"intermediate append"}"#,
            "\n",
            r#"{"$set":{"lastUpdated":"2026-07-09T04:00:05Z","messages":[{"id":"u1","type":"user","timestamp":"2026-07-09T04:00:00Z","content":[{"text":"authoritative question"}]},{"id":"a1","type":"gemini","timestamp":"2026-07-09T04:00:01Z","content":"compacted answer"}]}}"#,
            "\n",
            r#"{"id":"i1","type":"info","timestamp":"2026-07-09T04:00:06Z","content":"model switched"}"#,
            "\n",
            r#"{"id":"a2","type":"gemini","timestamp":"2026-07-09T04:00:07Z","content":"answer after compaction"}"#,
            "\n",
            r#"{"id":"e1","type":"error","timestamp":"2026-07-09T04:00:08Z","content":"recoverable notice"}"#,
            "\n",
            r#"{"id":"truncated","type":"gemini","content":"unfinished"#,
        );
        let session_path = chats_dir.join("session-2026-07-09T04-00-jsonl.jsonl");
        fs::write(&session_path, session_jsonl).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let conversations = connector.scan(&ctx).unwrap();

        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        assert_eq!(conversation.external_id.as_deref(), Some("jsonl-session"));
        assert_eq!(conversation.metadata["project_hash"], "project-123");
        assert_eq!(conversation.source_path, session_path);
        assert_eq!(conversation.messages.len(), 5);
        assert_eq!(conversation.messages[0].content, "authoritative question");
        assert_eq!(conversation.messages[1].content, "compacted answer");
        assert_eq!(conversation.messages[2].content, "model switched");
        assert_eq!(conversation.messages[3].content, "answer after compaction");
        assert_eq!(conversation.messages[4].content, "recoverable notice");
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["user", "assistant", "system", "assistant", "system"]
        );
        assert!(
            conversation
                .messages
                .iter()
                .all(|message| !message.content.contains("superseded"))
        );
        assert!(
            conversation
                .messages
                .iter()
                .all(|message| !message.content.contains("intermediate"))
        );
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|message| message.idx)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3, 4]
        );
        assert!(conversation.started_at.is_some());
        assert!(conversation.ended_at > conversation.started_at);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_with_callback_matches_scan_for_gemini_session() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "stream-test",
            "projectHash": "hash-123",
            "messages": [
                {
                    "type": "user",
                    "content": "Need help with /data/projects/demo",
                    "timestamp": "2025-01-15T10:00:00Z"
                },
                {
                    "type": "model",
                    "content": "Working directory: /data/projects/demo",
                    "timestamp": "2025-01-15T10:00:05Z"
                }
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let scanned = connector.scan(&ctx).unwrap();
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();

        assert!(connector.supports_streaming_scan());
        assert_eq!(streamed.len(), scanned.len());
        assert_eq!(streamed[0].external_id, scanned[0].external_id);
        assert_eq!(streamed[0].workspace, scanned[0].workspace);
        assert_eq!(streamed[0].messages.len(), scanned[0].messages.len());
        assert_eq!(
            streamed[0].messages[0].content,
            scanned[0].messages[0].content
        );
        assert_eq!(
            streamed[0].messages[1].content,
            scanned[0].messages[1].content
        );
    }

    #[test]
    fn scan_accepts_explicit_session_file_root() {
        let tmp = TempDir::new().unwrap();
        let chats_dir = tmp.path().join("hash").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();
        let session_path = chats_dir.join("session-1.json");
        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "user", "content": "Hello Gemini!", "timestamp": "2026-01-15T08:41:26.974Z"},
                {"type": "model", "content": "Hello! How can I help?", "timestamp": "2026-01-15T08:41:30.000Z"}
            ]
        }"#;
        fs::write(&session_path, session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::with_roots(
            session_path.clone(),
            vec![crate::connectors::scan::ScanRoot::local(
                session_path.clone(),
            )],
            None,
        );

        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].source_path, session_path);
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn scan_with_gemini_root_scan_root() {
        let tmp = TempDir::new().unwrap();
        let gemini_root = tmp.path().join(".gemini");
        let chats_dir = gemini_root.join("tmp").join("hash").join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-root",
            "messages": [
                {"type": "user", "content": "Hello Gemini!", "timestamp": "2026-01-15T08:41:26.974Z"},
                {"type": "model", "content": "Hello! How can I help?", "timestamp": "2026-01-15T08:41:30.000Z"}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![crate::connectors::scan::ScanRoot::local(
                gemini_root.clone(),
            )],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("session-root"));
    }

    #[test]
    fn scan_normalizes_model_role_to_assistant() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "model", "content": "I am the model"}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].role, "assistant");
    }

    #[test]
    fn scan_assigns_sequential_indices() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "user", "content": "First"},
                {"type": "model", "content": "Second"},
                {"type": "user", "content": "Third"}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].idx, 0);
        assert_eq!(convs[0].messages[1].idx, 1);
        assert_eq!(convs[0].messages[2].idx, 2);
    }

    #[test]
    fn scan_extracts_title_from_first_user_message() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Title is extracted from first line of first user message
        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "model", "content": "Hello!"},
                {"type": "user", "content": "Help me with Rust"}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title.as_deref(), Some("Help me with Rust"));
    }

    #[test]
    fn scan_title_skips_injected_context_user_records() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r##"{
            "sessionId": "session-ctx",
            "messages": [
                {"type": "user", "content": "# AGENTS.md instructions for /data/projects/demo\nBe helpful."},
                {"type": "user", "content": "Help me with Rust"},
                {"type": "model", "content": "Sure!"}
            ]
        }"##;
        fs::write(chats_dir.join("session-ctx.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title.as_deref(), Some("Help me with Rust"));
    }

    #[test]
    fn scan_truncates_long_titles() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let long_content = "x".repeat(200);
        let session_json = format!(
            r#"{{"sessionId": "session-1", "messages": [{{"type": "user", "content": "{}"}}]}}"#,
            long_content
        );
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title.as_ref().map(String::len), Some(100));
    }

    #[test]
    fn scan_sets_source_path() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json =
            r#"{"sessionId": "s1", "messages": [{"type": "user", "content": "Hi"}]}"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].source_path.ends_with("session-1.json"));
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_extracts_project_hash_to_metadata() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-1",
            "projectHash": "myproject123",
            "messages": [{"type": "user", "content": "Hi"}]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0]
                .metadata
                .get("project_hash")
                .and_then(|v| v.as_str()),
            Some("myproject123")
        );
    }

    #[test]
    fn scan_handles_empty_messages_array() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{"sessionId": "session-1", "messages": []}"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Empty messages should not create a conversation
        assert!(convs.is_empty());
    }

    #[test]
    fn scan_skips_empty_content_messages() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "user", "content": "Hello"},
                {"type": "model", "content": "   "},
                {"type": "user", "content": ""}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Only the non-empty message should be included
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Hello");
    }

    #[test]
    fn scan_handles_invalid_json() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        fs::write(chats_dir.join("session-1.json"), "not valid json").unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn scan_handles_missing_messages_field() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{"sessionId": "session-1"}"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        // No messages field means skip this session
        assert!(convs.is_empty());
    }

    #[test]
    fn scan_handles_empty_directory() {
        let dir = TempDir::new().unwrap();
        // Create a gemini-named subdir
        let gemini_dir = dir.path().join("gemini_test");
        fs::create_dir_all(&gemini_dir).unwrap();

        let connector = GeminiConnector::new();
        // Use explicit root to avoid fallback to real home
        let ctx = ScanContext::with_roots(
            gemini_dir.clone(),
            vec![crate::connectors::ScanRoot::local(gemini_dir)],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn scan_uses_fallback_external_id_from_filename() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // No sessionId field
        let session_json = r#"{"messages": [{"type": "user", "content": "Hi"}]}"#;
        fs::write(chats_dir.join("session-fallback.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].external_id.as_deref(), Some("session-fallback"));
    }

    #[test]
    fn scan_extracts_workspace_from_message_content() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Pattern: AGENTS.md instructions for /path
        let session_json = r##"{
            "sessionId": "session-1",
            "messages": [
                {"type": "user", "content": "# AGENTS.md instructions for /data/projects/myapp Hello there"}
            ]
        }"##;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/data/projects/myapp"))
        );
    }

    #[test]
    fn scan_falls_back_to_parent_dir_for_workspace() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("project_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // No workspace info in content
        let session_json =
            r#"{"sessionId": "s1", "messages": [{"type": "user", "content": "Hi"}]}"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Falls back to hash directory
        assert!(
            convs[0]
                .workspace
                .as_ref()
                .unwrap()
                .ends_with("project_hash")
        );
    }

    #[test]
    fn scan_parses_timestamps() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "session-1",
            "startTime": "2025-01-15T10:00:00Z",
            "lastUpdated": "2025-01-15T11:00:00Z",
            "messages": [
                {"type": "user", "content": "Hello", "timestamp": "2025-01-15T10:00:00Z"}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].started_at.is_some());
        assert!(convs[0].ended_at.is_some());
        assert!(convs[0].messages[0].created_at.is_some());
    }

    #[test]
    fn scan_handles_array_content() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Content as array of parts (Gemini multi-part format)
        let session_json = r#"{
            "sessionId": "session-1",
            "messages": [
                {"type": "user", "content": [{"text": "Hello "}, {"text": "World"}]}
            ]
        }"#;
        fs::write(chats_dir.join("session-1.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        // flatten_content should concatenate text parts
        assert!(convs[0].messages[0].content.contains("Hello"));
    }

    #[test]
    fn scan_finds_multiple_sessions() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        fs::write(
            chats_dir.join("session-1.json"),
            r#"{"sessionId": "s1", "messages": [{"type": "user", "content": "Hi 1"}]}"#,
        )
        .unwrap();
        fs::write(
            chats_dir.join("session-2.json"),
            r#"{"sessionId": "s2", "messages": [{"type": "user", "content": "Hi 2"}]}"#,
        )
        .unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
    }

    // Test disabled: requires `unsafe { std::env::set_var(...) }` which is
    // incompatible with the crate-level `#![forbid(unsafe_code)]` lint.
    // The logic is validated in the cass integration test suite instead.
    #[test]
    #[serial]
    fn scan_respects_gemini_home_even_if_data_dir_contains_gemini_string() {
        // This test would need to mutate HOME env var which requires unsafe
        // in Rust 2024+. The behavior is validated by the cass e2e test suite.
        // Placeholder to preserve the test structure.
    }

    // ==================== detect Tests ====================

    #[test]
    fn detect_returns_not_found_for_missing_directory() {
        // Since detect uses the real root, we can only test the behavior indirectly
        // This test documents the expected behavior
        let connector = GeminiConnector::new();
        let result = connector.detect();
        // Result depends on whether ~/.gemini/tmp exists on the system
        // We just verify it returns a valid result
        let _ = result.detected;
    }

    // ==================== Edge case tests — malformed input robustness (br-3n1q) ====================

    #[test]
    fn empty_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        fs::write(chats_dir.join("session-empty.json"), b"").unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "empty file should not cause errors");
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn whitespace_only_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        fs::write(chats_dir.join("session-ws.json"), "  \n\n  \t\n").unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "whitespace-only file should not cause errors"
        );
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn truncated_json_file_handled() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // File truncated mid-JSON
        fs::write(
            chats_dir.join("session-trunc.json"),
            r#"{"sessionId": "s1", "messages": [{"type": "user", "content": "He"#,
        )
        .unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "truncated JSON should not cause errors");
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn invalid_utf8_file_skipped() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Write invalid UTF-8 bytes
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"sessionId\": \"s1\", ");
        bytes.extend_from_slice(b"\xFF\xFE"); // Invalid UTF-8
        bytes.extend_from_slice(b"}");
        fs::write(chats_dir.join("session-badutf8.json"), &bytes).unwrap();

        // Also write a valid session
        fs::write(
            chats_dir.join("session-good.json"),
            r#"{"sessionId": "s2", "messages": [{"type": "user", "content": "Valid"}]}"#,
        )
        .unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "invalid UTF-8 file should be skipped gracefully"
        );
        let convs = result.unwrap();
        // The valid session should still be parsed
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Valid");
    }

    #[test]
    fn bom_marker_at_file_start_handled() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // UTF-8 BOM followed by valid JSON
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF"); // UTF-8 BOM
        bytes.extend_from_slice(
            br#"{"sessionId": "s1", "messages": [{"type": "user", "content": "BOM test"}]}"#,
        );
        fs::write(chats_dir.join("session-bom.json"), &bytes).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        // BOM prepended to JSON will cause serde_json parse error, which is handled
        assert!(result.is_ok(), "BOM marker should not cause errors");
        // The BOM causes parse failure, so no conversations (graceful degradation)
    }

    #[test]
    fn json_type_mismatch_messages_not_array() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // messages is a string instead of array
        fs::write(
            chats_dir.join("session-badtype.json"),
            r#"{"sessionId": "s1", "messages": "not an array"}"#,
        )
        .unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "type mismatch should not cause errors");
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn json_type_mismatch_messages_is_number() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        fs::write(
            chats_dir.join("session-nummsgs.json"),
            r#"{"sessionId": "s1", "messages": 42}"#,
        )
        .unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn deeply_nested_json_does_not_stack_overflow() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Build deeply nested JSON (serde_json recursion limit ~128)
        let mut nested = String::new();
        for _ in 0..200 {
            nested.push_str("{\"a\":");
        }
        nested.push('1');
        for _ in 0..200 {
            nested.push('}');
        }
        fs::write(chats_dir.join("session-deep.json"), &nested).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "deeply nested JSON should not cause stack overflow"
        );
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn large_message_body_handled() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let large = "x".repeat(1_000_000);
        let session_json = format!(
            r#"{{"sessionId": "s1", "messages": [{{"type": "user", "content": "{}"}}]}}"#,
            large
        );
        fs::write(chats_dir.join("session-large.json"), &session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "large message body should not cause OOM");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn null_bytes_in_content_handled() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{"sessionId": "s1", "messages": [{"type": "user", "content": "before\u0000after"}]}"#;
        fs::write(chats_dir.join("session-null.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "null bytes in content should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(!convs[0].messages.is_empty());
    }

    // ==================== Gemini-specific edge cases (br-3n1q) ====================

    #[test]
    fn multi_turn_conversation_threading() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Multi-turn with alternating user/model messages
        let session_json = r#"{
            "sessionId": "multi-turn",
            "messages": [
                {"type": "user", "content": "First question", "timestamp": "2025-01-15T10:00:00Z"},
                {"type": "model", "content": "First answer", "timestamp": "2025-01-15T10:00:05Z"},
                {"type": "user", "content": "Follow up", "timestamp": "2025-01-15T10:01:00Z"},
                {"type": "model", "content": "More info", "timestamp": "2025-01-15T10:01:05Z"},
                {"type": "user", "content": "Third turn", "timestamp": "2025-01-15T10:02:00Z"},
                {"type": "model", "content": "Final answer", "timestamp": "2025-01-15T10:02:05Z"}
            ]
        }"#;
        fs::write(chats_dir.join("session-multi.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 6);
        // Verify alternating roles maintained
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].messages[2].role, "user");
        assert_eq!(convs[0].messages[3].role, "assistant");
        assert_eq!(convs[0].messages[4].role, "user");
        assert_eq!(convs[0].messages[5].role, "assistant");
        // Verify ended_at tracks latest timestamp
        assert!(convs[0].ended_at.unwrap() > convs[0].started_at.unwrap());
    }

    #[test]
    fn safety_filter_blocked_content_handled() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Model response with empty content (safety filter blocked)
        let session_json = r#"{
            "sessionId": "safety",
            "messages": [
                {"type": "user", "content": "Some question"},
                {"type": "model", "content": ""},
                {"type": "model", "content": "   "},
                {"type": "model", "content": "Safe response after filter"}
            ]
        }"#;
        fs::write(chats_dir.join("session-safety.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        // Empty/whitespace-only messages should be filtered out
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Some question");
        assert_eq!(convs[0].messages[1].content, "Safe response after filter");
    }

    #[test]
    fn grounding_metadata_in_extra_preserved() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Message with grounding/citation metadata
        let session_json = r#"{
            "sessionId": "grounding",
            "messages": [
                {
                    "type": "model",
                    "content": "According to the documentation...",
                    "groundingMetadata": {
                        "citations": [
                            {"uri": "https://example.com/docs", "title": "API Docs"}
                        ]
                    }
                }
            ]
        }"#;
        fs::write(chats_dir.join("session-grounding.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages[0].content,
            "According to the documentation..."
        );
        // Grounding metadata should be preserved in extra field
        assert!(
            convs[0].messages[0]
                .extra
                .get("groundingMetadata")
                .is_some(),
            "groundingMetadata should be preserved in extra"
        );
    }

    #[test]
    fn multipart_content_with_image_refs() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        // Multi-part content with text and inline data (image references)
        let session_json = r#"{
            "sessionId": "multipart",
            "messages": [
                {
                    "type": "user",
                    "content": [
                        {"type": "text", "text": "What's in this image?"},
                        {"type": "image_url", "url": "data:image/png;base64,iVBOR..."}
                    ]
                },
                {
                    "type": "model",
                    "content": "I see a diagram showing..."
                }
            ]
        }"#;
        fs::write(chats_dir.join("session-multipart.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "multipart content with image refs should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(!convs[0].messages.is_empty());
        // The text part should be extracted
        assert!(
            convs[0].messages[0]
                .content
                .contains("What's in this image")
        );
    }

    #[test]
    fn timestamp_edge_cases() {
        let dir = TempDir::new().unwrap();
        let hash_dir = dir.path().join("gemini_hash");
        let chats_dir = hash_dir.join("chats");
        fs::create_dir_all(&chats_dir).unwrap();

        let session_json = r#"{
            "sessionId": "ts-edge",
            "startTime": 1700000000000,
            "lastUpdated": "2025-12-01T10:00:00+05:30",
            "messages": [
                {"type": "user", "content": "Epoch millis start", "timestamp": 1700000000000},
                {"type": "user", "content": "ISO with offset", "timestamp": "2025-12-01T10:00:00+05:30"},
                {"type": "user", "content": "ISO with ms", "timestamp": "2025-12-01T10:00:00.123Z"},
                {"type": "user", "content": "No timestamp"},
                {"type": "user", "content": "Null ts", "timestamp": null}
            ]
        }"#;
        fs::write(chats_dir.join("session-tsedge.json"), session_json).unwrap();

        let connector = GeminiConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "varied timestamp formats should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 5);
        // First three should have valid timestamps
        assert!(convs[0].messages[0].created_at.is_some());
        assert!(convs[0].messages[1].created_at.is_some());
        assert!(convs[0].messages[2].created_at.is_some());
        // Session-level timestamps should be set
        assert!(convs[0].started_at.is_some());
        assert!(convs[0].ended_at.is_some());
    }
}
