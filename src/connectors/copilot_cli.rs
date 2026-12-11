//! Connector for GitHub Copilot CLI (`gh copilot`) event logs.
//!
//! The `gh copilot` extension and standalone Copilot CLI binary store session
//! history as JSONL event logs in several platform-specific locations:
//!
//! - `~/.copilot/session-state/{session-id}/events.jsonl`  (v2, since 0.0.342)
//! - `~/.copilot/history-session-state/{session-id}.json`  (v1, legacy)
//! - `~/.copilot/command-history-state.json`
//! - `~/.config/gh-copilot/`
//! - `~/.config/gh/copilot/`
//! - `~/.local/share/github-copilot/`
//!
//! Each line in `events.jsonl` is a JSON object with a `type` field identifying
//! the event kind. Conversation events use `user.message` and `assistant.message`
//! types with `content`, `role`, and `timestamp` fields.
//!
//! This connector is separate from `CopilotConnector` (which handles VS Code
//! Copilot Chat JSON files) so that CLI-specific event logs are discovered and
//! indexed independently.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::Result;
use base64::prelude::*;
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanProgressTick, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use super::source_read::{BudgetReader, SourceFailures, SourceSnapshot};
use super::utils::{
    MAX_SCAN_FILE_BYTES, excluded_scan_paths_from_env, path_is_excluded, read_capped,
};
use super::{
    Connector, extract_invocations_from_content_blocks, file_modified_since, flatten_content,
    parse_timestamp, unwrap_skill_invocations,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

mod compact;
mod journal;

const LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

pub struct CopilotCliConnector;

#[derive(Default)]
struct EventProjection {
    compact_extra: bool,
    messages: Vec<NormalizedMessage>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    session_id: Option<String>,
    workspace: Option<PathBuf>,
    native_session_id: Option<String>,
    native_workspace: Option<PathBuf>,
    seen_events: HashSet<(Option<String>, String)>,
    seen_calls: HashSet<(Option<String>, String)>,
    tool_names: HashMap<(Option<String>, String), String>,
}

impl EventProjection {
    /// Project the same durable events from JSONL and legacy JSON wrappers.
    #[allow(clippy::too_many_lines)]
    fn push(&mut self, mut event: Value) {
        if event.get("ephemeral").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
        let agent_id = event
            .get("agentId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(String::from);
        if event.get("checkpoint").and_then(Value::as_bool) == Some(true) {
            // Replay records can survive even if an older writer removes the
            // journal link. Only the root session header provides metadata.
            if event_type == "session.start" && agent_id.is_none() {
                self.observe_session(&event, event_type);
            }
            return;
        }
        let native = event_type.contains('.') && event.get("data").is_some();
        if native
            && let Some(id) = event.get("id").and_then(Value::as_str)
            && !id.trim().is_empty()
            && !self.seen_events.insert((agent_id.clone(), id.to_string()))
        {
            return;
        }

        let ts = CopilotCliConnector::extract_timestamp(&event);
        if let Some(ts) = ts {
            self.started_at = Some(self.started_at.map_or(ts, |current| current.min(ts)));
            self.ended_at = Some(self.ended_at.map_or(ts, |current| current.max(ts)));
        }
        // Forwarded subagent events cannot replace the enclosing session's
        // identity or workspace. Chronicle envelope id identifies an event.
        if agent_id.is_none() {
            self.observe_session(&event, event_type);
        }

        if event_type == "tool.execution_start" {
            if let (Some(call_id), Some(name)) = (
                CopilotCliConnector::find_nested_str(&event, &["toolCallId"])
                    .filter(|id| !id.trim().is_empty()),
                CopilotCliConnector::find_nested_str(&event, &["toolName"])
                    .filter(|name| !name.trim().is_empty()),
            ) {
                self.tool_names
                    .insert((agent_id, call_id.to_string()), name.to_string());
            }
            // The assistant's toolRequests already represent the invocation;
            // a start notification must not count it a second time.
            return;
        }

        let recorded_response = event_type == "human_response.recorded";
        let (role, mut content) = if recorded_response {
            let Some(response) = CopilotCliConnector::recorded_response(&event) else {
                return;
            };
            response
        } else if event_type == "tool.execution_complete" {
            (
                "tool".to_string(),
                CopilotCliConnector::extract_tool_result(&event),
            )
        } else {
            CopilotCliConnector::extract_event_message(&event, event_type)
        };
        if role.is_empty() {
            return;
        }
        let mut invocations = if role == "tool" || recorded_response {
            Vec::new()
        } else {
            CopilotCliConnector::extract_invocations(&event)
        };
        let had_calls = !invocations.is_empty();
        for invocation in &invocations {
            if let Some(call_id) = &invocation.call_id {
                self.tool_names.insert(
                    (agent_id.clone(), call_id.clone()),
                    invocation
                        .raw_name
                        .as_ref()
                        .unwrap_or(&invocation.name)
                        .clone(),
                );
            }
        }
        if native {
            invocations.retain(|invocation| {
                invocation
                    .call_id
                    .as_ref()
                    .is_none_or(|id| self.seen_calls.insert((agent_id.clone(), id.clone())))
            });
        }
        if content.trim().is_empty() && !invocations.is_empty() {
            content = invocations
                .iter()
                .map(|invocation| format!("[Tool: {}]", invocation.name))
                .collect::<Vec<_>>()
                .join("\n");
        }
        if event_type == "user.message" && role == "user" {
            CopilotCliConnector::project_user_attachments(&mut event, &mut content);
        }
        if content.trim().is_empty()
            && !(role == "assistant" && Self::readable_reasoning(&event).is_some())
        {
            return;
        }

        let call_id = (role == "tool" || recorded_response)
            .then(|| {
                CopilotCliConnector::find_nested_str(
                    &event,
                    &["toolCallId", "tool_call_id", "call_id"],
                )
                .filter(|id| !id.trim().is_empty())
                .map(String::from)
            })
            .flatten();
        let author = match role.as_str() {
            "user" => "user".to_string(),
            "tool" => call_id
                .as_ref()
                .and_then(|id| self.tool_names.get(&(agent_id.clone(), id.clone())))
                .cloned()
                .or_else(|| {
                    CopilotCliConnector::find_nested_str(&event, &["toolName", "name"])
                        .map(String::from)
                })
                .unwrap_or_else(|| "tool".to_string()),
            "system" => "system".to_string(),
            _ => "copilot-cli".to_string(),
        };
        let mut extra = event;
        if had_calls || role == "tool" || recorded_response {
            Self::set_cass_field(
                &mut extra,
                "tool_call_count",
                serde_json::json!(invocations.len()),
            );
        }
        if let Some(call_id) = call_id {
            Self::set_cass_field(
                &mut extra,
                "referenced_tool_call_ids",
                serde_json::json!([call_id]),
            );
        }
        if self.compact_extra {
            Self::set_cass_field(&mut extra, "compact_extra", Value::Bool(true));
            Self::set_cass_field(&mut extra, "tool_call_count", invocations.len().into());
            compact::extra(&mut extra);
        }

        self.messages.push(NormalizedMessage {
            idx: i64::try_from(self.messages.len()).unwrap_or(i64::MAX),
            role,
            author: Some(author),
            created_at: ts,
            content,
            extra,
            invocations,
            snippets: Vec::new(),
        });
    }

    fn readable_reasoning(event: &Value) -> Option<&str> {
        (event.get("type").and_then(Value::as_str) == Some("assistant.message"))
            .then(|| event.pointer("/data/reasoningText").and_then(Value::as_str))
            .flatten()
            .filter(|text| !text.trim().is_empty())
    }

    fn reasoning_call(event: &Value) -> Option<(Option<&str>, &str)> {
        let call_id = event
            .pointer("/data/apiCallId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())?;
        let agent_id = match event.get("agentId") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.as_str()),
            // A malformed scope cannot establish that two records came from
            // the root agent, even when their API call IDs happen to match.
            Some(_) => return None,
        };
        Some((agent_id, call_id))
    }

    /// Native messages retain readable reasoning even without a separate
    /// timeline event. Only identical text from the same agent and API call
    /// proves a duplicate; compare after parsing to handle either event order.
    fn finish_reasoning(&mut self) {
        let include_reasoning: Vec<_> = {
            let mut seen = self
                .messages
                .iter()
                .filter(|message| {
                    message.role == "assistant"
                        && message.extra.get("type").and_then(Value::as_str)
                            == Some("assistant.reasoning")
                })
                .filter_map(|message| {
                    let (agent, call) = Self::reasoning_call(&message.extra)?;
                    Some((agent, call, message.content.trim()))
                })
                .collect::<HashSet<_>>();
            self.messages
                .iter()
                .map(|message| {
                    let Some(reasoning) = Self::readable_reasoning(&message.extra)
                        .filter(|_| message.role == "assistant")
                    else {
                        return false;
                    };
                    Self::reasoning_call(&message.extra)
                        .is_none_or(|(agent, call)| seen.insert((agent, call, reasoning.trim())))
                })
                .collect()
        };
        for (message, include) in self.messages.iter_mut().zip(include_reasoning) {
            if include && let Some(reasoning) = Self::readable_reasoning(&message.extra) {
                message.content = if message.content.trim().is_empty() {
                    format!("[Thinking] {reasoning}")
                } else {
                    format!("[Thinking] {reasoning}\n{}", message.content)
                };
            }
            if self.compact_extra
                && let Some(data) = message.extra.get_mut("data").and_then(Value::as_object_mut)
            {
                data.remove("reasoningText");
            }
        }
        self.messages
            .retain(|message| !message.content.trim().is_empty());
        crate::types::reindex_messages(&mut self.messages);
    }

    fn observe_session(&mut self, event: &Value, event_type: &str) {
        if event_type == "session.start" {
            if let Some(id) = event
                .pointer("/data/sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            {
                self.native_session_id.get_or_insert_with(|| id.to_string());
                self.session_id.clone_from(&self.native_session_id);
            }
            if let Some(cwd) = event
                .pointer("/data/context/cwd")
                .and_then(Value::as_str)
                .filter(|cwd| !cwd.trim().is_empty())
            {
                self.native_workspace
                    .get_or_insert_with(|| PathBuf::from(cwd));
                self.workspace.clone_from(&self.native_workspace);
            }
        }
        if self.session_id.is_none() {
            self.session_id = CopilotCliConnector::find_nested_str(
                event,
                &["session_id", "sessionId", "sessionID"],
            )
            .or_else(|| {
                // Some pre-Chronicle session headers used id for the
                // session itself. Native session.start never does.
                matches!(event_type, "sessionStart" | "session_start")
                    .then(|| event.get("id").and_then(Value::as_str))
                    .flatten()
            })
            .filter(|id| !id.trim().is_empty())
            .map(String::from);
        }
        if self.workspace.is_none() {
            self.workspace = CopilotCliConnector::find_nested_str(
                event,
                &[
                    "cwd",
                    "workingDirectory",
                    "working_directory",
                    "workspace",
                    "workspaceRoot",
                    "workspace_root",
                    "projectPath",
                    "project_path",
                ],
            )
            .filter(|cwd| !cwd.trim().is_empty())
            .map(PathBuf::from);
        }
    }

    fn set_cass_field(extra: &mut Value, key: &str, value: Value) {
        if let Some(object) = extra.as_object_mut() {
            let cass = object
                .entry("cass")
                .or_insert_with(|| serde_json::json!({}));
            if !cass.is_object() {
                *cass = serde_json::json!({});
            }
            cass[key] = value;
        }
    }
}

impl Default for CopilotCliConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CopilotCliConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Candidate paths where `gh copilot` CLI stores session data.
    fn cli_candidate_paths() -> Vec<PathBuf> {
        let Some(home) = dirs::home_dir() else {
            return Vec::new();
        };
        vec![
            // Copilot CLI v2 session storage (since 0.0.342)
            home.join(".copilot/session-state"),
            // Copilot CLI v1 legacy session storage
            home.join(".copilot/history-session-state"),
            // gh copilot extension config/history
            home.join(".config/gh-copilot"),
            home.join(".config/gh/copilot"),
            // XDG data directory (Linux)
            home.join(".local/share/github-copilot"),
        ]
    }

    /// Check whether a path looks like Copilot CLI storage.
    pub(crate) fn looks_like_cli_storage(path: &Path) -> bool {
        let segments: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();

        // ~/.copilot/session-state or ~/.copilot/history-session-state
        if segments.windows(2).any(|pair| {
            pair[0] == ".copilot"
                && (pair[1] == "session-state" || pair[1] == "history-session-state")
        }) {
            return true;
        }

        // ~/.config/gh-copilot
        if segments.iter().any(|s| s == "gh-copilot") {
            return true;
        }

        // ~/.config/gh/copilot
        if segments
            .windows(2)
            .any(|pair| pair[0] == "gh" && pair[1] == "copilot")
        {
            return true;
        }

        // ~/.local/share/github-copilot
        if segments.iter().any(|s| s == "github-copilot") {
            return true;
        }

        false
    }

    fn append_explicit_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        if Self::looks_like_cli_storage(base)
            && (base.exists()
                || (journal::is_archive(base) && base.with_file_name("events.jsonl").is_file()))
        {
            roots.push(base.to_path_buf());
        }

        if base.file_name().is_some_and(|n| n == ".copilot") {
            let session_state = base.join("session-state");
            if session_state.exists() {
                roots.push(session_state);
            }
            let history_state = base.join("history-session-state");
            if history_state.exists() {
                roots.push(history_state);
            }
        }

        if base.file_name().is_some_and(|n| n == ".config") {
            let gh_copilot = base.join("gh-copilot");
            if gh_copilot.exists() {
                roots.push(gh_copilot);
            }
            let gh_copilot_nested = base.join("gh").join("copilot");
            if gh_copilot_nested.exists() {
                roots.push(gh_copilot_nested);
            }
        }

        if base.file_name().is_some_and(|n| n == "gh") {
            let gh_copilot = base.join("copilot");
            if gh_copilot.exists() {
                roots.push(gh_copilot);
            }
        }

        if base.file_name().is_some_and(|n| n == ".local") {
            let github_copilot = base.join("share").join("github-copilot");
            if github_copilot.exists() {
                roots.push(github_copilot);
            }
        }

        if base.file_name().is_some_and(|n| n == "share")
            && base
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n == ".local"))
        {
            let github_copilot = base.join("github-copilot");
            if github_copilot.exists() {
                roots.push(github_copilot);
            }
        }
    }

    /// Find JSON and JSONL files that may contain CLI session data.
    fn find_event_files(root: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if !root.exists() {
            if journal::is_archive(root) && root.with_file_name("events.jsonl").is_file() {
                files.push(root.to_path_buf());
            }
            return files;
        }

        if root.is_file() {
            if root
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "json" || e == "jsonl")
            {
                files.push(root.to_path_buf());
            }
            return files;
        }

        for entry in WalkDir::new(root)
            .max_depth(4)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
        {
            let name = entry.file_name().to_string_lossy();
            if name.ends_with(".json") || name.ends_with(".jsonl") {
                files.push(entry.path().to_path_buf());
            }
        }

        // Keep traversal deterministic.
        files.sort();
        files
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();

        if ctx.use_default_detection() {
            if Self::looks_like_cli_storage(&ctx.data_dir) && ctx.data_dir.exists() {
                roots.push(ScanRoot::local(ctx.data_dir.clone()));
            } else {
                roots.extend(
                    Self::cli_candidate_paths()
                        .into_iter()
                        .filter(|path| path.exists())
                        .map(ScanRoot::local),
                );
            }
        } else {
            for scan_root in &ctx.scan_roots {
                let mut matched_mirror = false;
                for store in [
                    &[".copilot", "session-state"][..],
                    &[".copilot", "history-session-state"][..],
                    &[".config", "gh-copilot"][..],
                    &[".config", "gh", "copilot"][..],
                    &[".local", "share", "github-copilot"][..],
                ] {
                    if let Some(file) = scan_root.mirrored_file_in_store(store)
                        && file
                            .path
                            .extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension == "json" || extension == "jsonl")
                    {
                        roots.push(file);
                        matched_mirror = true;
                    }
                    if let Some(mirrored) = scan_root.mirrored_store(store) {
                        roots.push(scan_root.with_path(mirrored));
                        matched_mirror = true;
                    }
                }
                if matched_mirror
                    || (scan_root.origin.is_remote() && scan_root.mirrored_source_path.is_some())
                {
                    continue;
                }

                let candidates = [
                    scan_root.path.join(".copilot/session-state"),
                    scan_root.path.join(".copilot/history-session-state"),
                    scan_root.path.join(".config/gh-copilot"),
                    scan_root.path.join(".config/gh/copilot"),
                    scan_root.path.join(".local/share/github-copilot"),
                ];

                for candidate in &candidates {
                    if candidate.exists() {
                        roots.push(scan_root.with_path(candidate.clone()));
                    }
                }

                let mut explicit = Vec::new();
                Self::append_explicit_roots(&mut explicit, &scan_root.path);
                roots.extend(explicit.into_iter().map(|path| scan_root.with_path(path)));
            }
        }

        roots.sort_by(|a, b| a.path.cmp(&b.path));
        roots.dedup_by(|a, b| a.path == b.path);
        roots
    }

    fn candidates(
        ctx: &ScanContext,
        exclusions: &[PathBuf],
    ) -> Vec<(ScanRoot, DiscoveredSourceFile)> {
        let mut candidates = Vec::new();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, exclusions) {
                continue;
            }
            for mut path in Self::find_event_files(&root.path) {
                if journal::is_archive(&path) {
                    // A direct archive watcher can wake the owning session. In
                    // a directory scan only the head is a candidate primary.
                    if path != root.path || root.mirrored_file_parent_name().is_some() {
                        continue;
                    }
                    path.set_file_name("events.jsonl");
                    if !path
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_file())
                    {
                        continue;
                    }
                }
                if path_is_excluded(&path, exclusions) {
                    continue;
                }
                let source = DiscoveredSourceFile::new(
                    "copilot_cli",
                    &root,
                    path,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                candidates.push((root.clone(), source));
            }
        }
        candidates
    }

    /// Parse a JSONL event log file into conversations.
    ///
    /// Each line is a JSON event. We extract events with message-like types
    /// (`user.message`, `assistant.message`, or events with `role`+`content`
    /// fields) and assemble them into a single conversation per session file.
    #[allow(clippy::too_many_lines)]
    fn parse_event_log(
        &self,
        path: &Path,
        mirror_parent: Option<&str>,
        progress_tick: Option<&ScanProgressTick>,
    ) -> Result<Vec<NormalizedConversation>> {
        let is_jsonl = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));

        if is_jsonl {
            let file = std::fs::File::open(path)?;
            let length = file.metadata()?.len();
            let reader =
                BufReader::new(BudgetReader::new(file, length).with_progress_tick(progress_tick));
            return self.parse_event_log_jsonl_reader_with_options(
                path,
                reader,
                mirror_parent,
                length >= LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES,
            );
        }

        // Event logs accumulate; enforce the project's 100MB scan cap.
        let content = match read_capped(path) {
            Ok(Some(content)) => content,
            Ok(None) => {
                tracing::warn!(
                    path = %path.display(),
                    "copilot_cli: event log exceeds the scan size cap; skipping"
                );
                return Ok(Vec::new());
            }
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|cause| cause.is::<std::str::Utf8Error>()) =>
            {
                // Unreadable text is an unsupported legacy format. Preserve
                // the tolerant skip without hiding actual reader failures.
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };

        // Single-document dispatch is for legacy `.json` session-state files
        // only. A ONE-LINE `events.jsonl` also starts with `{` and parses as
        // a bare object, but parse_session_json finds no event arrays in it
        // and returns empty — silently dropping the session. (.jsonl is
        // always line-delimited; copilot.rs gates the same dispatch with
        // !is_jsonl.)
        let trimmed = content.trim_start_matches('\u{feff}').trim_start();
        if (trimmed.starts_with('{') || trimmed.starts_with('['))
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
        {
            return Ok(Self::parse_session_document(&val, path));
        }

        self.parse_event_log_jsonl_reader(
            path,
            std::io::Cursor::new(content.into_bytes()),
            mirror_parent,
        )
    }

    #[allow(clippy::too_many_lines, clippy::unused_self)]
    fn parse_event_log_jsonl_reader(
        &self,
        path: &Path,
        reader: impl BufRead,
        mirror_parent: Option<&str>,
    ) -> Result<Vec<NormalizedConversation>> {
        self.parse_event_log_jsonl_reader_with_options(path, reader, mirror_parent, false)
    }

    #[allow(clippy::unused_self)]
    fn parse_event_log_jsonl_reader_with_options(
        &self,
        path: &Path,
        reader: impl BufRead,
        mirror_parent: Option<&str>,
        compact_extra: bool,
    ) -> Result<Vec<NormalizedConversation>> {
        let mut projection = EventProjection {
            compact_extra,
            ..EventProjection::default()
        };
        for line_res in JsonlLines::new(reader) {
            let line = line_res?;
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<Value>(line) {
                projection.push(event);
            }
        }
        Ok(Self::finish_event_projection(
            projection,
            path,
            mirror_parent,
        ))
    }

    fn finish_event_projection(
        mut projection: EventProjection,
        path: &Path,
        mirror_parent: Option<&str>,
    ) -> Vec<NormalizedConversation> {
        projection.finish_reasoning();
        let EventProjection {
            messages,
            mut started_at,
            mut ended_at,
            mut session_id,
            workspace,
            ..
        } = projection;

        if messages.is_empty() {
            return Vec::new();
        }

        // Fall back to parent directory name as session ID.
        if session_id.is_none() {
            session_id = mirror_parent.map(String::from).or_else(|| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            });
        }

        if started_at.is_none() {
            started_at = ended_at;
        }
        if ended_at.is_none() {
            ended_at = started_at;
        }

        let title = messages.iter().find(|m| m.role == "user").map(|m| {
            m.content
                .lines()
                .next()
                .unwrap_or(&m.content)
                .chars()
                .take(120)
                .collect::<String>()
        });

        let metadata = serde_json::json!({
            "source": "copilot-cli",
        });

        vec![NormalizedConversation {
            agent_slug: "copilot_cli".to_string(),
            external_id: session_id,
            title,
            workspace,
            source_path: path.to_path_buf(),
            started_at,
            ended_at,
            metadata,
            messages,
        }]
    }

    /// Project a single legacy wrapper, retaining only an actual session ID.
    fn parse_session_json(val: &Value, path: &Path) -> Option<NormalizedConversation> {
        let events = ["events", "history", "messages", "conversation"]
            .into_iter()
            .find_map(|key| val.get(key).and_then(Value::as_array))?;

        let mut projection = EventProjection::default();
        for event in events {
            projection.push(event.clone());
        }
        projection.finish_reasoning();
        let EventProjection {
            messages,
            mut started_at,
            mut ended_at,
            native_session_id,
            native_workspace,
            ..
        } = projection;

        if messages.is_empty() {
            return None;
        }

        let session_id = ["session_id", "sessionId", "id"]
            .into_iter()
            .find_map(|key| {
                val.get(key)
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
            })
            .map(str::to_owned)
            .or(native_session_id);

        let workspace = val
            .get("cwd")
            .or_else(|| val.get("workingDirectory"))
            .or_else(|| val.get("workspace"))
            .or_else(|| val.get("workspacePath"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from)
            .or(native_workspace);

        if started_at.is_none() {
            started_at = ended_at;
        }
        if ended_at.is_none() {
            ended_at = started_at;
        }

        let title = messages.iter().find(|m| m.role == "user").map(|m| {
            m.content
                .lines()
                .next()
                .unwrap_or(&m.content)
                .chars()
                .take(120)
                .collect::<String>()
        });

        let metadata = serde_json::json!({
            "source": "copilot-cli",
        });

        Some(NormalizedConversation {
            agent_slug: "copilot_cli".to_string(),
            external_id: session_id,
            title,
            workspace,
            source_path: path.to_path_buf(),
            started_at,
            ended_at,
            metadata,
            messages,
        })
    }

    fn parse_session_document(val: &Value, path: &Path) -> Vec<NormalizedConversation> {
        // Preserve the original slot, including skipped entries and nested
        // arrays. Compacting first changes existing IDs when an entry becomes
        // readable. Qualify slots by the file so independent archives coexist.
        fn project(
            array: &[Value],
            path: &Path,
            prefix: &str,
            entries: &mut Vec<(String, NormalizedConversation)>,
        ) {
            for (index, item) in array.iter().enumerate() {
                let slot = format!("{prefix}/{index}");
                if let Some(children) = item.as_array() {
                    project(children, path, &slot, entries);
                } else if let Some(conv) = CopilotCliConnector::parse_session_json(item, path) {
                    entries.push((slot, conv));
                }
            }
        }

        let Some(array) = val.as_array() else {
            return Self::parse_session_json(val, path)
                .map(|mut conv| {
                    if conv.external_id.is_none() {
                        conv.external_id =
                            path.file_stem().and_then(|s| s.to_str()).map(str::to_owned);
                    }
                    conv
                })
                .into_iter()
                .collect();
        };

        let mut entries = Vec::new();
        project(array, path, "", &mut entries);
        let mut used: HashSet<_> = entries
            .iter()
            .filter_map(|(_, conv)| conv.external_id.clone())
            .collect();
        let identity = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let source_key = BASE64_URL_SAFE_NO_PAD.encode(identity.as_os_str().as_encoded_bytes());
        entries
            .into_iter()
            .map(|(slot, mut conv)| {
                if conv.external_id.is_none() {
                    let base = format!("copilot-cli-archive:{source_key}:{slot}");
                    let mut id = base.clone();
                    let mut collision = 0;
                    while !used.insert(id.clone()) {
                        collision += 1;
                        id = format!("{base}:{collision}");
                    }
                    conv.external_id = Some(id);
                }
                conv
            })
            .collect()
    }

    /// Extract role and content from a CLI event log entry.
    fn extract_event_message(event: &Value, event_type: &str) -> (String, String) {
        let type_lower = event_type.to_lowercase();

        // Chronicle prefixes include deltas, turn markers, usage and other
        // telemetry. Restrict its data envelope to durable message/reasoning
        // events; older top-level dotted event names retain their aliases.
        if event.get("data").is_some()
            && (type_lower.starts_with("assistant.")
                || type_lower.starts_with("user.")
                || type_lower.starts_with("tool."))
            && !matches!(
                type_lower.as_str(),
                "user.message" | "assistant.message" | "assistant.reasoning"
            )
        {
            return (String::new(), String::new());
        }

        let role_from_type = if type_lower.contains("user")
            || type_lower == "userpromptsubmitted"
            || type_lower == "prompt"
        {
            Some("user".to_string())
        } else if type_lower.contains("assistant")
            || type_lower == "assistantresponse"
            || type_lower == "response"
            || type_lower == "completion"
        {
            Some("assistant".to_string())
        } else {
            None
        };

        // Explicit role field takes precedence. Chronicle-format events also
        // allow `role` under a nested `data` or `payload` object.
        let explicit_role = Self::find_nested_str(event, &["role", "author", "sender"]);
        let role = explicit_role
            .map(|role| match role.to_ascii_lowercase().as_str() {
                "user" | "human" => "user".to_string(),
                "system" | "developer" => "system".to_string(),
                "tool" | "function" | "toolresult" => "tool".to_string(),
                _ => "assistant".to_string(),
            })
            .or(role_from_type);

        let Some(role) = role else {
            return (String::new(), String::new());
        };

        let content = Self::extract_content(event);

        // If standard extraction failed, try event-specific fields at both
        // the top level and inside `data`/`payload` envelopes.
        if content.trim().is_empty() {
            let wrappers: [Option<&Value>; 3] =
                [Some(event), event.get("data"), event.get("payload")];
            for wrapper in wrappers.into_iter().flatten() {
                for key in ["prompt", "initialPrompt", "initial_prompt"] {
                    if let Some(prompt) = wrapper.get(key) {
                        let text = flatten_content(prompt);
                        if !text.is_empty() {
                            return (role, text);
                        }
                    }
                }
                for key in ["output", "result", "response"] {
                    if let Some(output) = wrapper.get(key) {
                        let text = flatten_content(output);
                        if !text.is_empty() {
                            return (role, text);
                        }
                    }
                }
            }
        }

        (role, content)
    }

    /// Chronicle records answered questions and plan reviews separately from
    /// user.message. Only a trusted direct-interaction actor represents a user.
    /// The offered choices, question and proposed plan remain context in extra.
    fn recorded_response(event: &Value) -> Option<(String, String)> {
        let data = event.get("data")?;
        data.get("requestId")?
            .as_str()
            .filter(|id| !id.trim().is_empty())?;
        let role = match data.get("actor")?.as_str()? {
            "human_response" => "user",
            "host_automation" | "unknown" => "system",
            _ => return None,
        };
        let response = data.get("response")?;
        let content = match response.get("responseKind")?.as_str()? {
            "user_input" if response.get("dismissed").and_then(Value::as_bool) == Some(true) => {
                "[Question dismissed]".to_owned()
            }
            "user_input" => response.get("answer")?.as_str()?.to_owned(),
            "ask_user" => match response.get("action") {
                Some(action) if action.as_str() == Some("decline") => {
                    "[Question declined]".to_owned()
                }
                Some(action) if action.as_str() == Some("cancel") => {
                    "[Question dismissed]".to_owned()
                }
                Some(_) => return None,
                None => {
                    let fields = response.get("content")?.as_object()?;
                    if fields.is_empty() {
                        "[Form submitted]".to_owned()
                    } else {
                        fields
                            .iter()
                            .map(|(field, value)| {
                                value.as_str().map_or_else(
                                    || format!("{field}: {value}"),
                                    |text| format!("{field}: {text}"),
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                }
            },
            "exit_plan_mode" => {
                let mut decision = if response.get("approved")?.as_bool()? {
                    response
                        .get("selectedAction")
                        .and_then(Value::as_str)
                        .filter(|action| !action.trim().is_empty())
                        .map_or_else(
                            || "[Plan approved]".to_owned(),
                            |action| format!("[Plan approved: {action}]"),
                        )
                } else {
                    "[Plan not approved]".to_owned()
                };
                if let Some(feedback) = response.get("feedback").and_then(Value::as_str)
                    && !feedback.trim().is_empty()
                {
                    decision.push('\n');
                    decision.push_str(feedback);
                }
                decision
            }
            _ => return None,
        };
        Some((role.to_owned(), content))
    }

    /// Preserve the display result and failure explanation from a native
    /// completion. The original result, status and call ID remain in extra.
    fn extract_tool_result(event: &Value) -> String {
        let data = event
            .get("data")
            .or_else(|| event.get("payload"))
            .unwrap_or(event);
        let mut content = data
            .get("result")
            .map(|result| {
                ["detailedContent", "content", "contents"]
                    .into_iter()
                    .filter_map(|key| result.get(key))
                    .map(flatten_content)
                    .find(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| flatten_content(result))
            })
            .unwrap_or_default();
        let error = data
            .get("error")
            .map(|error| {
                error
                    .get("message")
                    .map_or_else(|| flatten_content(error), flatten_content)
            })
            .unwrap_or_default();
        if !error.trim().is_empty() && error != content {
            if content.trim().is_empty() {
                content.clear();
            } else {
                content.push('\n');
            }
            content.push_str(&error);
        }
        if content.trim().is_empty() && data.get("success").and_then(Value::as_bool) == Some(false)
        {
            content = "[Tool execution failed]".to_string();
        }
        content
    }

    fn project_user_attachments(event: &mut Value, content: &mut String) {
        let Some(data) = event.get_mut("data").and_then(Value::as_object_mut) else {
            return;
        };
        let Some(attachments) = data.get_mut("attachments").and_then(Value::as_array_mut) else {
            return;
        };
        let attachment_only = content.trim().is_empty();
        if attachment_only {
            content.clear();
        }
        for attachment in attachments {
            Self::append_attachment(content, attachment);
            if attachment_only && let Some(fields) = attachment.as_object_mut() {
                fields.remove("data");
                fields.remove("taggedFilesEntry");
                fields.remove("payload");
            }
        }
        if attachment_only {
            // This turn was previously omitted. Keep its source identity and
            // descriptors without storing another copy of model-input markup.
            data.remove("transformedContent");
        }
    }

    /// Append the display reference and explicitly selected text. Binary data,
    /// model-input markup and extension payloads are absent from searchable text.
    fn append_attachment(content: &mut String, attachment: &Value) {
        let field = |key: &str| {
            attachment
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
        };
        let kind = field("type");
        let label = match kind {
            Some("file" | "directory") => field("displayName").or_else(|| field("path")),
            Some("selection") => field("displayName").or_else(|| field("filePath")),
            Some("blob") => field("displayName").or_else(|| field("mimeType")),
            Some("session_reference") => field("displayName").or_else(|| field("sessionId")),
            Some("extension_context") => field("title"),
            Some(
                "github_reference"
                | "github_commit"
                | "github_release"
                | "github_actions_job"
                | "github_repository"
                | "github_file_diff"
                | "github_tree_comparison"
                | "github_url"
                | "github_file"
                | "github_snippet",
            ) => field("url"),
            _ => None,
        };
        let Some(label) = label else { return };
        if !content.is_empty() {
            content.push('\n');
        }
        content.push_str("[Attachment: ");
        content.push_str(label);
        content.push(']');
        if kind == Some("selection")
            && let Some(text) = field("text")
        {
            content.push('\n');
            content.push_str(text);
        }
    }

    /// Extract message content from various possible field names.
    ///
    /// Copilot CLI's Chronicle-format events (since ~0.0.342) nest the message
    /// payload under a `data` object — e.g.
    /// `{"type":"user.message","data":{"content":"..."}}`. Older formats place
    /// `content` at the top level. We check both shapes plus well-known
    /// alternative keys, preferring the top-level fields first for
    /// backwards compatibility.
    fn extract_content(val: &Value) -> String {
        const CONTENT_KEYS: &[&str] = &["message", "content", "text", "value", "body"];

        // 1. Top-level keys (legacy and some newer events).
        for key in CONTENT_KEYS {
            if let Some(field) = val.get(*key) {
                let text = flatten_content(field);
                if !text.is_empty() {
                    return text;
                }
            }
        }

        // 2. Nested `data` payload (Chronicle v2 format).
        if let Some(data) = val.get("data") {
            // If `data` is itself a string, treat it as the content directly.
            if data.is_string() {
                let text = flatten_content(data);
                if !text.is_empty() {
                    return text;
                }
            }
            for key in CONTENT_KEYS {
                if let Some(field) = data.get(*key) {
                    let text = flatten_content(field);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
        }

        // 3. Nested `payload` envelope (seen in some shim wrappers).
        if let Some(payload) = val.get("payload") {
            for key in CONTENT_KEYS {
                if let Some(field) = payload.get(*key) {
                    let text = flatten_content(field);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
        }

        String::new()
    }

    /// Extract structured tool/skill invocations from top-level or nested
    /// `data`/`payload` envelopes (`content` `tool_use` blocks, Chronicle
    /// `toolRequests`, and OpenAI-style `tool_calls`).
    fn extract_invocations(event: &Value) -> Vec<NormalizedInvocation> {
        let mut invocations = Vec::new();
        let wrappers: [Option<&Value>; 3] = [Some(event), event.get("data"), event.get("payload")];
        for wrapper in wrappers.into_iter().flatten() {
            for key in ["content", "message"] {
                if let Some(field) = wrapper.get(key) {
                    invocations.extend(extract_invocations_from_content_blocks(field));
                }
            }
            for key in ["toolRequests", "tool_requests", "tool_calls", "toolCalls"] {
                let Some(arr) = wrapper.get(key).and_then(Value::as_array) else {
                    continue;
                };
                for call in arr {
                    let func = call.get("function");
                    let name = call
                        .get("name")
                        .or_else(|| call.get("toolName"))
                        .or_else(|| call.get("tool"))
                        .and_then(Value::as_str)
                        .or_else(|| func.and_then(|f| f.get("name")).and_then(Value::as_str))
                        .filter(|n| !n.trim().is_empty());
                    let Some(name) = name else {
                        continue;
                    };
                    let call_id = call
                        .get("id")
                        .or_else(|| call.get("toolCallId"))
                        .or_else(|| call.get("call_id"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .map(String::from);
                    let raw_args = call
                        .get("input")
                        .or_else(|| call.get("arguments"))
                        .or_else(|| func.and_then(|f| f.get("arguments")));
                    let arguments = raw_args.map(|arg| {
                        arg.as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| arg.clone())
                    });
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: name.to_string(),
                        raw_name: None,
                        call_id,
                        arguments,
                    });
                }
            }
        }
        unwrap_skill_invocations(&mut invocations);
        invocations
    }

    /// Look up a string-valued field under any of the provided keys, searching
    /// the top level and one level of nesting (`data`, `payload`, `metadata`).
    fn find_nested_str<'a>(val: &'a Value, keys: &[&str]) -> Option<&'a str> {
        for key in keys {
            if let Some(v) = val.get(*key).and_then(|v| v.as_str()) {
                return Some(v);
            }
        }
        for wrapper in ["data", "payload", "metadata"] {
            if let Some(inner) = val.get(wrapper) {
                for key in keys {
                    if let Some(v) = inner.get(*key).and_then(|v| v.as_str()) {
                        return Some(v);
                    }
                }
            }
        }
        None
    }

    /// Extract timestamp from an event object, checking both the top level and
    /// any `data`/`payload`/`metadata` envelope.
    fn extract_timestamp(val: &Value) -> Option<i64> {
        const TS_KEYS: &[&str] = &[
            "timestamp",
            "createdAt",
            "created_at",
            "time",
            "ts",
            "date",
            "startedAt",
            "started_at",
        ];

        for key in TS_KEYS {
            if let Some(ts) = val.get(*key).and_then(parse_timestamp) {
                return Some(ts);
            }
        }
        for wrapper in ["data", "payload", "metadata"] {
            if let Some(inner) = val.get(wrapper) {
                for key in TS_KEYS {
                    if let Some(ts) = inner.get(*key).and_then(parse_timestamp) {
                        return Some(ts);
                    }
                }
            }
        }
        None
    }
}

impl Connector for CopilotCliConnector {
    fn detect(&self) -> DetectionResult {
        // Probe CLI-specific paths.
        let paths = Self::cli_candidate_paths();
        let mut evidence = Vec::new();
        let mut root_paths = Vec::new();

        for path in &paths {
            if path.exists() {
                evidence.push(format!("copilot CLI root exists: {}", path.display()));
                root_paths.push(path.clone());
            } else {
                evidence.push(format!("copilot CLI root missing: {}", path.display()));
            }
        }

        // Also check for the `gh` CLI in common locations.
        let gh_paths = ["/usr/bin/gh", "/usr/local/bin/gh"];
        for gh_path in &gh_paths {
            if Path::new(gh_path).exists() {
                evidence.push(format!("gh CLI found at {gh_path}"));
                break;
            }
        }

        let detected = !root_paths.is_empty();
        if evidence.is_empty() {
            evidence.push("no copilot CLI probe roots available".to_string());
        }

        DetectionResult {
            detected,
            evidence,
            root_paths,
        }
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), on_conversation)
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let exclusions = excluded_scan_paths_from_env()?;
        let mut failures = SourceFailures::default();
        let mut seen = HashSet::new();
        for (root, source) in Self::candidates(ctx, &exclusions) {
            let key = super::utils::dedupe_path_key(&source.source_path);
            if seen.contains(&key) {
                continue;
            }
            let journal = match journal::Journal::resolve(&source, &root, &exclusions) {
                Ok(Some(journal)) if journal.selected(&root, ctx.since_ts) => journal,
                Ok(_) => continue,
                Err(error) => {
                    if hooks.should_scan(&source) {
                        failures.record(&source.source_path, error);
                    }
                    continue;
                }
            };
            seen.insert(key);
            if !hooks.should_scan(&source) {
                continue;
            }
            ctx.tick();
            let parsed = journal
                .check()
                .and_then(|()| {
                    journal.parse(
                        self,
                        &source.source_path,
                        root.mirrored_file_parent_name(),
                        ctx.progress_tick.as_ref(),
                    )
                })
                .and_then(|conversations| {
                    journal.check()?;
                    Ok(conversations)
                });
            let conversations = match parsed {
                Ok(conversations) => conversations,
                Err(error) => {
                    failures.record(&source.source_path, error);
                    continue;
                }
            };
            let mut emitted = 0;
            for mut conversation in conversations {
                let rewrite_path = if journal::is_archive(&root.path) {
                    &root.path
                } else {
                    &source.source_path
                };
                ctx.apply_workspace_rewrite_for_path(rewrite_path, &mut conversation);
                on_conversation(conversation)?;
                if let Err(error) = journal.check() {
                    failures.record(&source.source_path, error);
                    emitted = 0;
                    break;
                }
                emitted += 1;
            }
            if emitted > 0 && journal.can_complete() {
                hooks.complete(&SourceCompletion {
                    source,
                    required_sidecars: journal.sidecars(),
                    conversations_emitted: emitted,
                })?;
            }
        }
        failures.finish("copilot_cli")
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut all_conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            all_conversations.push(conversation);
            Ok(())
        })?;
        Ok(all_conversations)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let exclusions = excluded_scan_paths_from_env()?;
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for (root, source) in Self::candidates(ctx, &exclusions) {
            let key = super::utils::dedupe_path_key(&source.source_path);
            if !seen.contains(&key)
                && let Some(journal) = journal::Journal::resolve(&source, &root, &exclusions)?
                && journal.selected(&root, ctx.since_ts)
            {
                seen.insert(key);
                files.push(source);
                files.extend(journal.sidecars());
            }
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_file(dir: &Path, filename: &str, content: &str) -> PathBuf {
        let path = dir.join(filename);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn detect_returns_result_without_panic() {
        let connector = CopilotCliConnector::new();
        let result = connector.detect();
        assert!(!result.evidence.is_empty());
    }

    #[test]
    fn scan_empty_dir_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".copilot/session-state");
        fs::create_dir_all(&root).unwrap();

        let connector = CopilotCliConnector::new();
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn scan_parses_jsonl_events() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/abc-123");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"sessionStart","session_id":"abc-123","timestamp":1700000000000,"cwd":"/home/user/myproject"}
{"type":"user.message","role":"user","content":"How do I read a file in Rust?","timestamp":1700000001000}
{"type":"assistant.message","role":"assistant","content":"You can use std::fs::read_to_string().","timestamp":1700000002000}
{"type":"user.message","role":"user","content":"Show me an example","timestamp":1700000003000}
{"type":"assistant.message","role":"assistant","content":"let contents = std::fs::read_to_string(\"file.txt\")?;","timestamp":1700000004000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "copilot_cli");
        assert_eq!(convs[0].external_id.as_deref(), Some("abc-123"));
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/myproject"))
        );
        assert_eq!(convs[0].messages.len(), 4);
        assert_eq!(convs[0].messages[0].role, "user");
        assert!(convs[0].messages[0].content.contains("read a file"));
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].started_at, Some(1_700_000_000_000));
        assert_eq!(convs[0].ended_at, Some(1_700_000_004_000));
        assert!(convs[0].title.as_ref().unwrap().contains("read a file"));
        assert_eq!(convs[0].metadata["source"], "copilot-cli");
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_parses_hook_event_types() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/def-456");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"userPromptSubmitted","content":"Explain ownership","timestamp":1700000010000}
{"type":"assistantResponse","content":"Ownership is Rust's memory management model.","timestamp":1700000011000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert!(convs[0].messages[0].content.contains("ownership"));
        assert_eq!(convs[0].messages[1].role, "assistant");
    }

    #[test]
    fn scan_parses_legacy_session_json() {
        let tmp = TempDir::new().unwrap();
        let legacy_dir = tmp.path().join(".copilot/history-session-state");
        fs::create_dir_all(&legacy_dir).unwrap();

        let session_json = r#"{
            "session_id": "legacy-001",
            "cwd": "/home/user/legacy-project",
            "events": [
                {"type": "user.message", "content": "What is a trait?", "timestamp": 1700000020000},
                {"type": "assistant.message", "content": "A trait defines shared behavior.", "timestamp": 1700000021000}
            ]
        }"#;

        write_file(&legacy_dir, "legacy-001.json", session_json);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/history-session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("legacy-001"));
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/legacy-project"))
        );
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert!(convs[0].messages[0].content.contains("trait"));
    }

    #[test]
    fn scan_legacy_history_workspace_path_preserves_identity_and_source() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".copilot/history-session-state");
        let session = serde_json::json!({
            "history": [
                {"role": "human", "content": "Summarize unicode Ω handling 🚀", "time": 1_700_003_000_000_i64},
                {"role": "assistant", "result": "Unicode stays normalized and searchable.", "time": 1_700_003_001_000_i64}
            ],
            "workspacePath": "/workspaces/legacy-copilot"
        });
        let source = write_file(&root, "legacy-human.json", &session.to_string());
        let bytes = fs::read(&source).unwrap();
        let mtime = fs::metadata(&source).unwrap().modified().unwrap();
        let connector = CopilotCliConnector::new();
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "copilot_cli");
        assert_eq!(conv.external_id.as_deref(), Some("legacy-human"));
        assert_eq!(conv.source_path, source);
        assert_eq!(
            conv.title.as_deref(),
            Some("Summarize unicode Ω handling 🚀")
        );
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/workspaces/legacy-copilot"))
        );
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(
            conv.messages[1].content,
            "Unicode stays normalized and searchable."
        );
        assert_eq!(conv.started_at, Some(1_700_003_000_000));
        assert_eq!(conv.ended_at, Some(1_700_003_001_000));
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), mtime);
    }

    #[test]
    fn scan_legacy_workspace_path_preserves_existing_alias_precedence() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".copilot/history-session-state");
        let connector = CopilotCliConnector::new();
        let ctx = ScanContext::local_default(root.clone(), None);
        for field in ["cwd", "workingDirectory", "workspace"] {
            let mut session = serde_json::json!({
                "history": [{"role": "human", "content": "Keep the explicit workspace"}],
                "workspacePath": "/fallback/workspace"
            });
            session[field] = Value::String("/original/workspace".to_string());
            write_file(&root, "aliases.json", &session.to_string());
            let convs = connector.scan(&ctx).unwrap();
            assert_eq!(convs.len(), 1, "{field}");
            assert_eq!(
                convs[0].workspace.as_deref(),
                Some(Path::new("/original/workspace")),
                "{field}"
            );
        }
    }

    #[test]
    fn scan_legacy_workspace_path_does_not_use_non_string_or_nested_values() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".copilot/history-session-state");
        let connector = CopilotCliConnector::new();
        let ctx = ScanContext::local_default(root.clone(), None);
        for value in [
            None,
            Some(Value::Null),
            Some(serde_json::json!(42)),
            Some(serde_json::json!(["/wrong/array"])),
            Some(serde_json::json!({"path": "/wrong/object"})),
        ] {
            let mut session = serde_json::json!({
                "history": [{"role": "human", "content": "Keep the message", "workspacePath": "/wrong/message"}],
                "metadata": {"workspacePath": "/wrong/nested"}
            });
            if let Some(value) = value {
                session["workspacePath"] = value;
            }
            let source = write_file(&root, "invalid.json", &session.to_string());
            let convs = connector.scan(&ctx).unwrap();
            assert_eq!(convs.len(), 1);
            assert_eq!(convs[0].workspace, None);
            assert_eq!(convs[0].external_id.as_deref(), Some("invalid"));
            assert_eq!(convs[0].source_path, source);
            assert_eq!(convs[0].messages.len(), 1);
            assert_eq!(convs[0].messages[0].content, "Keep the message");
        }
    }

    #[test]
    fn scan_parses_prompt_field() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/ghi-789");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"user.message","prompt":"Deploy to production","timestamp":1700000030000}
{"type":"assistant.message","output":"Running deployment script...","timestamp":1700000031000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert!(convs[0].messages[0].content.contains("Deploy"));
        assert!(convs[0].messages[1].content.contains("deployment"));
    }

    #[test]
    fn scan_skips_non_message_events() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/skip-test");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"sessionStart","timestamp":1700000040000}
{"type":"preToolUse","toolName":"shell","timestamp":1700000041000}
{"type":"user.message","content":"Hello","timestamp":1700000042000}
{"type":"postToolUse","toolName":"shell","timestamp":1700000043000}
{"type":"assistant.message","content":"Hi there!","timestamp":1700000044000}
{"type":"errorOccurred","error":"some error","timestamp":1700000045000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Hello");
        assert_eq!(convs[0].messages[1].content, "Hi there!");
    }

    #[test]
    fn scan_empty_events_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/empty");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"sessionStart","timestamp":1700000050000}
{"type":"sessionEnd","timestamp":1700000051000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn scan_multiple_sessions() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(".copilot/session-state");

        let session_a = root.join("session-a");
        let session_b = root.join("session-b");
        fs::create_dir_all(&session_a).unwrap();
        fs::create_dir_all(&session_b).unwrap();

        write_file(
            &session_a,
            "events.jsonl",
            r#"{"type":"user.message","content":"Question A","timestamp":1700000070000}
{"type":"assistant.message","content":"Answer A","timestamp":1700000071000}
"#,
        );

        write_file(
            &session_b,
            "events.jsonl",
            r#"{"type":"user.message","content":"Question B","timestamp":1700000080000}
{"type":"assistant.message","content":"Answer B","timestamp":1700000081000}
"#,
        );

        let connector = CopilotCliConnector::new();
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
        let ids: Vec<_> = convs
            .iter()
            .filter_map(|c| c.external_id.as_deref())
            .collect();
        assert!(ids.contains(&"session-a"));
        assert!(ids.contains(&"session-b"));
    }

    #[test]
    fn scan_handles_malformed_lines() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/malformed");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"not valid json
{"type":"user.message","content":"valid msg","timestamp":1700000090000}
{incomplete json...
{"type":"assistant.message","content":"also valid","timestamp":1700000091000}

"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "valid msg");
        assert_eq!(convs[0].messages[1].content, "also valid");
    }

    #[test]
    fn scan_with_scan_roots() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("fakehome");
        let session_dir = home.join(".copilot/session-state/remote-sess");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"user.message","content":"from remote","timestamp":1700000060000}
{"type":"assistant.message","content":"acknowledged","timestamp":1700000061000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let scan_root = crate::connectors::ScanRoot::local(home);
        let ctx = ScanContext::with_roots(tmp.path().to_path_buf(), vec![scan_root], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn scan_with_copilot_root_scan_root() {
        let tmp = TempDir::new().unwrap();
        let copilot_root = tmp.path().join(".copilot");
        let session_dir = copilot_root.join("session-state/root-sess");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"user.message","content":"root msg","timestamp":1700000060000}
{"type":"assistant.message","content":"root ack","timestamp":1700000061000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let scan_root = crate::connectors::ScanRoot::local(copilot_root);
        let ctx = ScanContext::with_roots(tmp.path().to_path_buf(), vec![scan_root], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn looks_like_cli_storage_works() {
        assert!(CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.copilot/session-state"
        )));
        assert!(CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.copilot/history-session-state"
        )));
        assert!(CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.config/gh-copilot"
        )));
        assert!(CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.config/gh/copilot"
        )));
        assert!(CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.local/share/github-copilot"
        )));
        assert!(!CopilotCliConnector::looks_like_cli_storage(Path::new(
            "/home/user/.config/Code/User/globalStorage/github.copilot-chat"
        )));
    }

    #[test]
    fn default_impl() {
        let _ = CopilotCliConnector;
    }

    #[test]
    fn agent_slug_is_copilot_cli() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/slug-test");
        fs::create_dir_all(&session_dir).unwrap();

        let events = r#"{"type":"user.message","content":"test","timestamp":1700000100000}
{"type":"assistant.message","content":"reply","timestamp":1700000101000}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "copilot_cli");
        assert_eq!(convs[0].metadata["source"], "copilot-cli");
    }

    /// Regression test for issue #187: Copilot CLI Chronicle events
    /// (since ~0.0.342) nest message payloads under a `data` object. Prior to
    /// the fix, `extract_content` only inspected top-level keys, so these
    /// events produced zero conversations.
    #[test]
    fn scan_parses_chronicle_nested_data_content() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/chronicle-001");
        fs::create_dir_all(&session_dir).unwrap();

        // Exact shape reported in cass issue #187 for cc314.
        let events = r#"{"type":"session.start","data":{"sessionId":"chronicle-001","cwd":"/Users/cc314/projects/demo"},"timestamp":"2026-03-01T10:00:00.000Z"}
{"type":"user.message","data":{"content":"explain this repo"},"timestamp":"2026-03-01T10:00:01.000Z"}
{"type":"assistant.message","data":{"content":"This is a Rust project.","toolRequests":[]},"timestamp":"2026-03-01T10:00:02.000Z"}
{"type":"user.message","data":{"content":"what does lib.rs export?"},"timestamp":"2026-03-01T10:00:03.000Z"}
{"type":"assistant.message","data":{"content":"It re-exports connector factories.","toolRequests":[{"name":"Read","input":{"path":"lib.rs"}}]},"timestamp":"2026-03-01T10:00:04.000Z"}
"#;

        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs.len(),
            1,
            "chronicle events should yield 1 conversation"
        );
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "copilot_cli");
        // session ID extracted from nested data OR the directory name.
        assert!(
            conv.external_id.as_deref() == Some("chronicle-001"),
            "expected session id 'chronicle-001', got {:?}",
            conv.external_id
        );
        assert_eq!(
            conv.workspace,
            Some(PathBuf::from("/Users/cc314/projects/demo")),
            "workspace should come from nested data.cwd"
        );
        assert_eq!(conv.messages.len(), 4, "two user + two assistant messages");
        assert_eq!(conv.messages[0].role, "user");
        assert!(conv.messages[0].content.contains("explain this repo"));
        assert_eq!(conv.messages[1].role, "assistant");
        assert!(conv.messages[1].content.contains("Rust project"));
        assert_eq!(conv.messages[2].role, "user");
        assert!(conv.messages[2].content.contains("lib.rs"));
        assert_eq!(conv.messages[3].role, "assistant");
        assert!(conv.messages[3].content.contains("connector factories"));
        assert_eq!(conv.messages[3].invocations.len(), 1);
        assert_eq!(conv.messages[3].invocations[0].kind, "tool");
        assert_eq!(conv.messages[3].invocations[0].name, "Read");
        assert_eq!(
            conv.messages[3].invocations[0]
                .arguments
                .as_ref()
                .and_then(|a| a.get("path"))
                .and_then(Value::as_str),
            Some("lib.rs")
        );
        // Title derived from first user message.
        assert!(
            conv.title
                .as_deref()
                .is_some_and(|t| t.contains("explain this repo")),
            "title should be the first user message prefix"
        );
        // Timestamps must parse from ISO8601 strings in data/top-level.
        assert!(conv.started_at.is_some());
        assert!(conv.ended_at.is_some());
        assert!(conv.started_at.unwrap() < conv.ended_at.unwrap());
    }

    /// Chronicle sessions where the directory UUID is the only source of the
    /// session id must still be indexed.
    #[test]
    fn scan_chronicle_falls_back_to_directory_uuid() {
        let tmp = TempDir::new().unwrap();
        let uuid = "4c5e9a9e-1234-4abc-9def-000000000001";
        let session_dir = tmp.path().join(format!(".copilot/session-state/{uuid}"));
        fs::create_dir_all(&session_dir).unwrap();

        // No sessionId field anywhere — only nested data.content messages.
        let events = r#"{"type":"user.message","data":{"content":"hi"},"timestamp":"2026-03-01T10:00:00.000Z"}
{"type":"assistant.message","data":{"content":"hello"},"timestamp":"2026-03-01T10:00:01.000Z"}
"#;
        write_file(&session_dir, "events.jsonl", events);

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let ctx = ScanContext::local_default(root, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some(uuid));
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn scan_respects_since_ts() {
        let tmp = TempDir::new().unwrap();
        let session_dir = tmp.path().join(".copilot/session-state/ts-test");
        fs::create_dir_all(&session_dir).unwrap();

        write_file(
            &session_dir,
            "events.jsonl",
            r#"{"type":"user.message","content":"old","timestamp":1700000000000}
{"type":"assistant.message","content":"reply","timestamp":1700000001000}
"#,
        );

        let connector = CopilotCliConnector::new();
        let root = tmp.path().join(".copilot/session-state");
        let far_future = chrono::Utc::now().timestamp_millis() + 86_400_000;
        let ctx = ScanContext::local_default(root, Some(far_future));
        let convs = connector.scan(&ctx).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn copilot_cli_jsonl_mid_read_io_error_discards_incomplete_and_skips_corrupt_utf8() {
        use std::io::{self, BufReader, Cursor, Read};

        struct FailingReader(io::ErrorKind);
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(self.0, "simulated mid-read failure"))
            }
        }

        let connector = CopilotCliConnector::new();
        let prefix = "{\"type\":\"user.message\",\"content\":\"complete prefix\",\"timestamp\":1700000000000}\n";
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            assert!(
                connector
                    .parse_event_log_jsonl_reader(Path::new("events.jsonl"), reader, None)
                    .is_err(),
                "mid-stream {kind:?} must discard incomplete Copilot CLI event log"
            );
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"\xef\xbb\xbf{\"type\":\"user.message\",\"content\":\"first valid\",\"timestamp\":1700000000000}\n",
        );
        bytes.extend_from_slice(b"{\"type\":\"assistant.message\",\"content\":\"\xffcorrupt\"}\n");
        bytes.extend_from_slice(
            b"{\"type\":\"assistant.message\",\"content\":\"second valid\",\"timestamp\":1700000001000}\n",
        );
        let convs = connector
            .parse_event_log_jsonl_reader(Path::new("events.jsonl"), Cursor::new(bytes), None)
            .expect("corrupt UTF-8 line should be skipped");
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "first valid");
        assert_eq!(convs[0].messages[1].content, "second valid");
    }
}
