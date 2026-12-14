//! Connector for Aider session logs.
//!
//! Aider stores markdown chat history at:
//! - `<project>/.aider.chat.history.md`
//!
//! Aider writes each user prompt line as `#### <text>`, its own status and
//! tool output (the launch command, model banner, "Applied edit to …", token
//! counts, confirmations) as `> ` blockquotes, and the model's replies as
//! plain markdown (`aider/io.py`: `user_input`, `tool_output`, `ai_output`).
//! Each run starts with `# aider chat started at …`. Markers inside a fenced
//! block stay content.

mod history;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{Local, NaiveDateTime, TimeZone};
use serde_json::json;
use walkdir::WalkDir;

use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
#[cfg(test)]
use super::utils::read_capped;
use super::utils::{
    excluded_scan_paths_from_env, path_is_excluded, source_file_modified_since,
    unwrap_skill_invocations,
};
use super::{Connector, franken_detection_for_connector};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct AiderConnector;

impl Default for AiderConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl AiderConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Find aider chat history files under the provided roots (limited depth to avoid wide scans).
    fn find_chat_files(roots: &[&Path], configured: Option<&Path>) -> Vec<PathBuf> {
        let configured_identity = configured.and_then(|path| fs::canonicalize(path).ok());
        let mut files = Vec::new();
        for root in roots {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(root)
                .max_depth(5)
                .into_iter()
                .filter_entry(|e| {
                    // Warn when the depth cutoff silently prunes a subtree
                    // (the entry itself would have been visited but its
                    // children won't be).
                    if e.depth() == 5 && e.file_type().is_dir() {
                        tracing::debug!(
                            path = %e.path().display(),
                            "aider: depth cutoff at level 5 may skip deeper history files"
                        );
                    }
                    true
                })
                .flatten()
                .filter(|e| e.file_type().is_file())
            {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n == ".aider.chat.history.md")
                    || configured.is_some_and(|path| {
                        path.file_name() == Some(entry.file_name())
                            && (entry.path() == path
                                || configured_identity.as_ref().is_some_and(|identity| {
                                    fs::canonicalize(entry.path()).as_ref().ok() == Some(identity)
                                }))
                    })
                {
                    files.push(entry.path().to_path_buf());
                }
            }
        }
        // Keep connector traversal deterministic across filesystems/runs.
        // Dedup is mandatory: default mode adds both cwd and $HOME as roots,
        // which overlap by construction, and explicit nested scan_roots can
        // overlap too — without dedup every history under the shared prefix
        // would be parsed (and emitted) once per covering root.
        files.sort();
        files.dedup();
        files
    }

    fn extract_model_from_line(line: &str) -> Option<String> {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix("Main model:")
            .or_else(|| trimmed.strip_prefix("Model:"))
            .or_else(|| trimmed.strip_prefix("Models:"))?;
        let model = rest
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()?
            .trim();
        (!model.is_empty()).then(|| model.to_string())
    }

    fn extract_invocations(role: &str, content: &str) -> Vec<NormalizedInvocation> {
        let mut invocations = Vec::new();
        let mut fence = None;

        for line in content.lines() {
            let trimmed_start = line.trim_start();
            if fenced_line(line, &mut fence) {
                continue;
            }
            let trimmed = trimmed_start.trim_end();
            if role == "user" {
                if let Some(cmd) = trimmed
                    .strip_prefix("/run ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "run".to_string(),
                        raw_name: Some("/run".to_string()),
                        call_id: None,
                        arguments: Some(json!({"command": cmd})),
                    });
                } else if let Some(cmd) = trimmed
                    .strip_prefix("/test ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "test".to_string(),
                        raw_name: Some("/test".to_string()),
                        call_id: None,
                        arguments: Some(json!({"command": cmd})),
                    });
                } else if let Some(args) = trimmed
                    .strip_prefix("/git ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "git".to_string(),
                        raw_name: Some("/git".to_string()),
                        call_id: None,
                        arguments: Some(json!({"args": args})),
                    });
                } else if trimmed == "/lint" || trimmed.starts_with("/lint ") {
                    let args = trimmed.strip_prefix("/lint").unwrap_or("").trim();
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "lint".to_string(),
                        raw_name: Some("/lint".to_string()),
                        call_id: None,
                        arguments: (!args.is_empty()).then(|| json!({"args": args})),
                    });
                } else if let Some(url) = trimmed
                    .strip_prefix("/web ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "web".to_string(),
                        raw_name: Some("/web".to_string()),
                        call_id: None,
                        arguments: Some(json!({"url": url})),
                    });
                } else if let Some(skill) = trimmed
                    .strip_prefix("/skill ")
                    .or_else(|| trimmed.strip_prefix("/load_skill "))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "skill".to_string(),
                        raw_name: None,
                        call_id: None,
                        arguments: Some(json!({"name": skill})),
                    });
                }
            } else if let Some(cmd) = trimmed
                .strip_prefix("Running ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: "run".to_string(),
                    raw_name: None,
                    call_id: None,
                    arguments: Some(json!({"command": cmd})),
                });
            }
        }

        unwrap_skill_invocations(&mut invocations);
        invocations
    }

    fn build_message(
        idx: i64,
        role: &str,
        content: String,
        active_model: Option<&str>,
    ) -> NormalizedMessage {
        let invocations = Self::extract_invocations(role, &content);
        let mut extra = serde_json::Map::new();
        if role == "assistant"
            && let Some(model) = active_model
        {
            extra.insert("model".to_string(), json!(model));
        }
        if !invocations.is_empty() {
            extra.insert(
                "cass".to_string(),
                json!({"tool_call_count": invocations.len()}),
            );
        }
        NormalizedMessage {
            idx,
            role: role.to_string(),
            author: Some(role.to_string()),
            created_at: None,
            content,
            extra: serde_json::Value::Object(extra),
            invocations,
            snippets: Vec::new(),
        }
    }

    #[cfg(test)]
    #[allow(clippy::unused_self)]
    fn parse_chat_history(&self, path: &Path) -> Result<NormalizedConversation> {
        let (text, mtime) = Self::read_chat_history(path)?.ok_or_else(|| {
            anyhow::anyhow!("history has an unsupported encoding or exceeds the scan size cap")
        })?;
        let run = history_runs(text.trim_start_matches('\u{feff}'))
            .next()
            .unwrap();
        Ok(run.conversation(path, 0, mtime, false))
    }

    #[cfg(test)]
    fn read_chat_history(path: &Path) -> Result<Option<(String, i64)>> {
        // History files accumulate for years; enforce the project's 100MB scan cap.
        let text = match read_capped(path) {
            Ok(Some(text)) => text,
            Ok(None) => {
                tracing::warn!(
                    path = %path.display(),
                    "aider: history exceeds the scan size cap; skipping"
                );
                return Ok(None);
            }
            // `read_capped` identifies decoding errors explicitly. A real
            // reader InvalidData error still needs to be reported for retry.
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<std::str::Utf8Error>()) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let mtime = fs::metadata(path)?.modified()?;
        let ts = i64::try_from(
            mtime
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);

        Ok(Some((text, ts)))
    }

    fn source_roots(ctx: &ScanContext, configured: Option<&Path>) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();

        let mut add_root = |root: ScanRoot| {
            if !roots.iter().any(|existing| {
                existing.path == root.path && existing.origin.source_id == root.origin.source_id
            }) {
                roots.push(root);
            }
        };

        if ctx.use_default_detection() {
            let data_is_history_file = ctx
                .data_dir
                .file_name()
                .is_some_and(|n| n == ".aider.chat.history.md");
            // Guard against ingesting archived/copied aider histories that
            // live inside the cass state dir as phantom live conversations.
            // The agent_search.db marker alone misses fresh/partly-
            // initialised state dirs; also exclude when the data_dir IS
            // (or is under) a directory explicitly named for cass state.
            // Match a complete name token (cass, .cass, cass-state, etc.),
            // not an arbitrary substring in a user or project name such as
            // /home/cassie/projects/cassette-player.
            let is_cass_db_dir = ctx.data_dir.join("agent_search.db").exists()
                || ctx.data_dir.components().any(|component| {
                    component.as_os_str().to_str().is_some_and(|name| {
                        name.split(|ch: char| !ch.is_ascii_alphanumeric())
                            .any(|token| token.eq_ignore_ascii_case("cass"))
                    })
                });

            if let Ok(override_root) = dotenvy::var("CASS_AIDER_DATA_ROOT")
                && !override_root.trim().is_empty()
            {
                add_root(ScanRoot::local(PathBuf::from(override_root.trim())));
            } else if let Some(file) = configured {
                // AIDER_CHAT_HISTORY_FILE names one file. A missing or invalid
                // target does not authorize a walk of another project.
                if file.is_file() {
                    add_root(ScanRoot::local(file.to_path_buf()));
                }
            } else if data_is_history_file || (!is_cass_db_dir && ctx.data_dir.is_dir()) {
                // A named history file is an exact scope, including when it
                // is missing. Expanding it to its parent can ingest unrelated
                // projects instead of returning an empty result. An explicit
                // file also takes precedence over the directory-name heuristic.
                add_root(ScanRoot::local(ctx.data_dir.clone()));
            } else {
                if let Ok(cwd) = std::env::current_dir() {
                    add_root(ScanRoot::local(cwd));
                }
                if let Some(home) = dirs::home_dir()
                    && home.join(".aider.chat.history.md").exists()
                {
                    add_root(ScanRoot::local(home));
                }
            }
        } else {
            for root in &ctx.scan_roots {
                add_root(root.clone());
            }
        }

        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let configured = crate::aider_env_history_file();
        let mut roots: Vec<_> = Self::source_roots(ctx, configured.as_deref())
            .into_iter()
            .map(|root| {
                let scope = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
                (scope, root)
            })
            .collect();
        // A narrow watch owns its files ahead of overlapping ancestors. Several
        // sources can deliberately assign distinct origins to that same mount.
        roots.sort_by_cached_key(|(scope, root)| {
            (
                std::cmp::Reverse(scope.components().count()),
                root.path.clone(),
            )
        });
        let mut owners = std::collections::HashMap::new();
        let mut sources = Vec::new();
        for (scope, root) in &roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            let named_file = if root.origin.is_remote() {
                None
            } else {
                configured.as_deref()
            };
            for path in Self::find_chat_files(&[&root.path], named_file) {
                if path_is_excluded(&path, &excluded_paths)
                    || !source_file_modified_since(&path, ctx.since_ts, &root.origin)
                {
                    continue;
                }
                let identity = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                let (owner, origins) = owners
                    .entry(identity)
                    .or_insert_with(|| (scope.as_path(), Vec::new()));
                let source_id = root.origin.source_id.as_str();
                if *owner == scope.as_path() && !origins.contains(&source_id) {
                    origins.push(source_id);
                    sources.push(
                        DiscoveredSourceFile::new(
                            "aider",
                            root,
                            path,
                            DiscoveredSourceRole::PrimarySessionLog,
                            true,
                        )
                        .with_fs_metadata(),
                    );
                }
            }
        }
        sources.sort_by(|a, b| {
            a.source_path
                .cmp(&b.source_path)
                .then_with(|| a.origin.source_id.cmp(&b.origin.source_id))
        });
        Ok(sources)
    }
}

impl Connector for AiderConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("aider").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            conversations.push(conv);
            Ok(())
        })?;
        Ok(conversations)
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
        let mut failures = SourceFailures::default();
        'sources: for discovered in Self::discover_sources(ctx)? {
            let snapshot = SourceSnapshot::capture(&discovered);
            if !hooks.should_scan(&discovered) {
                continue;
            }
            ctx.tick();
            let snapshot = match snapshot.and_then(|snapshot| {
                snapshot.check(&discovered.source_path)?;
                Ok(snapshot)
            }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    failures.record(&discovered.source_path, error);
                    continue;
                }
            };
            let parsed = match history::HistoryReader::open(
                &discovered.source_path,
                ctx.progress_tick.as_ref(),
            ) {
                Ok(history) => history,
                Err(error) => {
                    failures.record(&discovered.source_path, error);
                    continue;
                }
            };
            if let Err(error) = snapshot.check(&discovered.source_path) {
                failures.record(&discovered.source_path, error);
                continue;
            }
            if let Some(mut history) = parsed {
                let owner = ctx.scan_roots.iter().find(|root| {
                    root.path == discovered.scan_root && root.origin == discovered.origin
                });
                let mut count = 0;
                for index in 0..history.runs.len() {
                    let range = history.runs[index];
                    let text = match history
                        .read_run(range, ctx.progress_tick.as_ref())
                        .and_then(|text| {
                            snapshot.check(&discovered.source_path)?;
                            Ok(text)
                        }) {
                        Ok(text) => text,
                        Err(error) => {
                            failures.record(&discovered.source_path, error);
                            continue 'sources;
                        }
                    };
                    let mut conv = HistoryRun {
                        content: &text,
                        started: range.started,
                    }
                    .conversation(
                        &discovered.source_path,
                        index,
                        history.modified_at_ms,
                        discovered.origin.is_remote(),
                    );
                    conv.metadata["origin"] = json!(discovered.origin);
                    if let Some(root) = owner {
                        root.apply_workspace_rewrite(&mut conv);
                    }
                    on_conversation(conv)?;
                    count += 1;
                    if let Err(error) = history
                        .check()
                        .and_then(|()| snapshot.check(&discovered.source_path))
                    {
                        failures.record(&discovered.source_path, error);
                        continue 'sources;
                    }
                }
                hooks.complete(&SourceCompletion {
                    source: discovered,
                    required_sidecars: Vec::new(),
                    conversations_emitted: count,
                })?;
            }
        }
        failures.finish("aider")
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

struct HistoryRun<'a> {
    content: &'a str,
    started: Option<NaiveDateTime>,
}

impl HistoryRun<'_> {
    fn conversation(
        &self,
        path: &Path,
        index: usize,
        mtime: i64,
        remote: bool,
    ) -> NormalizedConversation {
        let (messages, model) = parse_history_messages(self.content);
        let mut metadata = model.map_or_else(|| json!({}), |model| json!({"model": model}));
        let (started_at, ended_at) = self.started.map_or((Some(mtime), Some(mtime)), |started| {
            // InputOutput.__init__ writes datetime.now() without a zone.
            // A remote writer or a DST fold has no unambiguous local instant.
            metadata["started_at_local"] = json!(started.to_string());
            let start = if remote {
                None
            } else {
                Local
                    .from_local_datetime(&started)
                    .single()
                    .map(|time| time.timestamp_millis())
            };
            (start, None)
        });
        let path_id = path.to_string_lossy();
        let id = if index == 0 {
            path_id.into_owned()
        } else {
            format!("{path_id}#aider-run-{}", index + 1)
        };
        let directory = path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .unwrap_or("unknown");
        let title = self
            .started
            .and_then(|_| {
                messages
                    .iter()
                    .find(|message| message.role == "user")
                    .and_then(|message| message.content.lines().next())
                    .map(|line| line.chars().take(100).collect())
            })
            .unwrap_or_else(|| format!("Aider Chat: {directory}"));
        NormalizedConversation {
            agent_slug: "aider".to_string(),
            external_id: Some(id),
            title: Some(title),
            workspace: path.parent().map(Path::to_path_buf),
            source_path: path.to_path_buf(),
            started_at,
            ended_at,
            metadata,
            messages,
        }
    }
}

// Aider appends one native header per invocation, including launches that end
// before the first prompt. Keep headerless imports and nonempty older prefixes.
#[cfg(test)]
fn history_runs(content: &str) -> impl Iterator<Item = HistoryRun<'_>> {
    let mut starts = Vec::new();
    let mut fence = None;
    let mut before_fence = 0;
    let mut offset = 0;
    for line in content.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let was_fenced = fence.is_some();
        fenced_line(body, &mut fence);
        if !was_fenced && fence.is_some() {
            before_fence = starts.len();
        } else if was_fenced && fence.is_none() {
            // Examples in balanced fences are part of the answer. An
            // abandoned fence at EOF can still be followed by real launches.
            starts.truncate(before_fence);
        } else if let Some(date) = body.strip_prefix("# aider chat started at ")
            && date.len() == 19
            && let Ok(started) = NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S")
        {
            starts.push((offset, Some(started)));
        }
        offset += line.len();
    }
    if starts
        .first()
        .is_none_or(|(start, _)| !content[..*start].trim().is_empty())
    {
        starts.insert(0, (0, None));
    }
    let mut starts = starts.into_iter().peekable();
    std::iter::from_fn(move || {
        let (start, started) = starts.next()?;
        let end = starts.peek().map_or(content.len(), |(offset, _)| *offset);
        Some(HistoryRun {
            content: &content[start..end],
            started,
        })
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryBlock {
    /// `# aider chat started at …` and anything before the first prompt.
    Preamble,
    /// `#### ` prompt lines.
    User,
    /// `> ` lines: Aider's own status and tool output.
    Status,
    /// Plain markdown: the model's reply.
    Assistant,
}

impl HistoryBlock {
    const fn role(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Preamble | Self::Status => "system",
        }
    }
}

/// Track matching Markdown fences so examples cannot become prompts, tool
/// calls, or model announcements. Delimiters include their own lines.
fn fenced_line(line: &str, fence: &mut Option<(u8, usize)>) -> bool {
    let trimmed = line.trim_start();
    let bytes = trimmed.as_bytes();
    let Some(&marker @ (b'`' | b'~')) = bytes.first() else {
        return fence.is_some();
    };
    let length = bytes.iter().take_while(|&&byte| byte == marker).count();
    if let Some((open, minimum)) = *fence {
        if marker == open && length >= minimum && trimmed[length..].trim().is_empty() {
            *fence = None;
        }
        return true;
    }
    if length >= 3 && !(marker == b'`' && trimmed[length..].contains('`')) {
        *fence = Some((marker, length));
        return true;
    }
    false
}

/// Split the writer's prompt, status and reply records. A model announcement
/// applies to subsequent replies until the next announcement or run header.
fn parse_history_messages(content: &str) -> (Vec<NormalizedMessage>, Option<String>) {
    let mut messages = Vec::new();
    // A copied tail can start at a status record with no launch header.
    // The following plain Markdown is already the model's reply. Preserve
    // the preamble for full launches and unmarked introductory text.
    let mut block = if content.trim_start_matches(['\r', '\n']).starts_with('>') {
        HistoryBlock::Status
    } else {
        HistoryBlock::Preamble
    };
    let mut text = String::new();
    let mut fence = None;
    let mut blank_separator = false;
    let mut active_model: Option<String> = None;

    for line in content.lines() {
        let was_fenced = fence.is_some();
        let fenced = fenced_line(line, &mut fence);
        let (next, body) = if was_fenced {
            (None, line)
        } else if let Some(prompt) = line
            .strip_prefix("#### ")
            .or_else(|| (line.trim_end() == "####").then_some(""))
        {
            (Some(HistoryBlock::User), prompt.trim_end())
        } else if let Some(status) = line.strip_prefix("> ").or_else(|| line.strip_prefix('>')) {
            (Some(HistoryBlock::Status), status.trim_end())
        } else if !line.trim().is_empty()
            && matches!(block, HistoryBlock::User | HistoryBlock::Status)
        {
            (Some(HistoryBlock::Assistant), line)
        } else {
            (None, line)
        };
        if let Some(next) = next {
            // The launch banner's status lines belong to the session header.
            let continues = (next == block
                && next != HistoryBlock::Preamble
                && !(next == HistoryBlock::User && blank_separator))
                || (block == HistoryBlock::Preamble && next == HistoryBlock::Status);
            if !continues {
                if !text.trim().is_empty() {
                    let role = block.role();
                    let idx = i64::try_from(messages.len()).unwrap_or(i64::MAX);
                    messages.push(AiderConnector::build_message(
                        idx,
                        role,
                        text.trim().to_string(),
                        active_model.as_deref(),
                    ));
                }
                text.clear();
                block = next;
            }
        }
        // The writer prefixes every line of one multiline prompt, including
        // blank lines. An unprefixed blank separates distinct user inputs.
        blank_separator = line.trim().is_empty();
        if !fenced
            && matches!(block, HistoryBlock::Preamble | HistoryBlock::Status)
            && let Some(model) = AiderConnector::extract_model_from_line(body)
        {
            active_model = Some(model);
        }
        text.push_str(body);
        text.push('\n');
    }
    if !text.trim().is_empty() {
        let role = block.role();
        let idx = i64::try_from(messages.len()).unwrap_or(i64::MAX);
        messages.push(AiderConnector::build_message(
            idx,
            role,
            text.trim().to_string(),
            active_model.as_deref(),
        ));
    }
    (messages, active_model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // =====================================================
    // Constructor Tests
    // =====================================================

    #[test]
    fn new_creates_connector() {
        let connector = AiderConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = AiderConnector;
        let _ = connector;
    }

    // =====================================================
    // find_chat_files() Tests
    // =====================================================

    #[test]
    fn find_chat_files_finds_aider_history() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "# Chat\n> Hello").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()], None);
        assert_eq!(files.len(), 1);
        assert!(
            files[0]
                .to_str()
                .unwrap()
                .contains(".aider.chat.history.md")
        );
    }

    #[test]
    fn find_chat_files_finds_nested_history() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("project").join("subdir");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join(".aider.chat.history.md"), "# Chat").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()], None);
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn find_chat_files_ignores_other_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".aider.conf.yml"), "config").unwrap();
        fs::write(dir.path().join("chat.md"), "# Chat").unwrap();
        fs::write(dir.path().join("README.md"), "# README").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()], None);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_respects_max_depth() {
        let dir = TempDir::new().unwrap();
        // Create deeply nested structure (6 levels deep - beyond max_depth=5)
        let deep = dir
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("e")
            .join("f");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join(".aider.chat.history.md"), "# Deep").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()], None);
        // Should not find file beyond max_depth=5
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_returns_empty_for_nonexistent_root() {
        let nonexistent = PathBuf::from("/nonexistent/path/to/aider");
        let files = AiderConnector::find_chat_files(&[&nonexistent], None);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_searches_multiple_roots() {
        let dir1 = TempDir::new().unwrap();
        let dir2 = TempDir::new().unwrap();

        fs::write(dir1.path().join(".aider.chat.history.md"), "# Chat 1").unwrap();
        fs::write(dir2.path().join(".aider.chat.history.md"), "# Chat 2").unwrap();

        let files = AiderConnector::find_chat_files(&[dir1.path(), dir2.path()], None);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn find_chat_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(project.join("z")).unwrap();
        fs::create_dir_all(project.join("a")).unwrap();
        fs::write(project.join("z").join(".aider.chat.history.md"), "# z").unwrap();
        fs::write(project.join("a").join(".aider.chat.history.md"), "# a").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()], None);
        assert_eq!(files.len(), 2);

        let parents: Vec<_> = files
            .iter()
            .map(|p| {
                p.parent()
                    .and_then(|x| x.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(parents, vec!["a", "z"]);
    }

    // =====================================================
    // parse_chat_history() Tests
    // =====================================================

    #[test]
    fn parse_chat_history_parses_user_messages() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "#### Hello, Aider!  \n#### How are you?  \n").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
        assert!(conv.messages[0].content.contains("Hello, Aider!"));
        assert!(conv.messages[0].content.contains("How are you?"));
    }

    #[test]
    fn parse_chat_history_parses_assistant_messages() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### User message  \nAssistant response here.\nMore response.";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
        assert!(conv.messages[1].content.contains("Assistant response"));
    }

    #[test]
    fn parse_chat_history_handles_conversation_flow() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### First user message  \nFirst assistant response\n\n#### Second user message  \nSecond assistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 4);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(conv.messages[2].role, "user");
        assert_eq!(conv.messages[3].role, "assistant");
    }

    #[test]
    fn parse_chat_history_sets_agent_slug() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.agent_slug, "aider");
    }

    #[test]
    fn parse_chat_history_sets_workspace_to_parent() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("my-project");
        fs::create_dir_all(&project).unwrap();
        let history_file = project.join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.workspace, Some(project));
    }

    #[test]
    fn parse_chat_history_sets_title() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.title.is_some());
        assert!(conv.title.unwrap().contains("Aider Chat"));
    }

    #[test]
    fn parse_chat_history_sets_external_id() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(
            conv.external_id,
            Some(history_file.to_string_lossy().to_string())
        );
    }

    #[test]
    fn parse_chat_history_assigns_sequential_indices() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### First\nResponse 1\n#### Second\nResponse 2";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].idx, 0);
        assert_eq!(conv.messages[1].idx, 1);
        assert_eq!(conv.messages[2].idx, 2);
        assert_eq!(conv.messages[3].idx, 3);
    }

    #[test]
    fn parse_chat_history_sets_author_to_role() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### User says\nAssistant says";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].author, Some("user".to_string()));
        assert_eq!(conv.messages[1].author, Some("assistant".to_string()));
    }

    #[test]
    fn parse_chat_history_handles_empty_file() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 0);
    }

    #[test]
    fn parse_chat_history_handles_only_whitespace() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "   \n\n   \n").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // Should handle gracefully (system message with whitespace may be produced)
        // The important thing is it doesn't crash
        assert!(conv.messages.is_empty() || conv.messages[0].content.trim().is_empty());
    }

    #[test]
    fn parse_chat_history_strips_quote_prefix() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello world").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].content.trim(), "Hello world");
        assert!(!conv.messages[0].content.contains("> "));
    }

    #[test]
    fn parse_chat_history_uses_file_mtime_for_timestamp() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.started_at.is_some());
        assert!(conv.ended_at.is_some());
        // Timestamp should be recent (within last minute)
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        assert!(conv.started_at.unwrap() > now - 60000);
    }

    // =====================================================
    // scan() Tests
    // =====================================================

    #[test]
    fn scan_finds_and_parses_history_files() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "#### Hello Aider\nHello! How can I help?").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "aider");
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn scan_handles_empty_directory() {
        let dir = TempDir::new().unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_finds_multiple_history_files() {
        let dir = TempDir::new().unwrap();
        let proj1 = dir.path().join("project1");
        let proj2 = dir.path().join("project2");
        fs::create_dir_all(&proj1).unwrap();
        fs::create_dir_all(&proj2).unwrap();

        fs::write(proj1.join(".aider.chat.history.md"), "> Hello 1").unwrap();
        fs::write(proj2.join(".aider.chat.history.md"), "> Hello 2").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
    }

    #[test]
    fn scan_sets_source_path() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].source_path, history_file);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    // =====================================================
    // Edge Cases
    // =====================================================

    #[test]
    fn parse_chat_history_handles_multiline_user_message() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### Line 1  \n#### Line 2  \n#### Line 3  \nAssistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // User message should contain all three lines
        assert!(conv.messages[0].content.contains("Line 1"));
        assert!(conv.messages[0].content.contains("Line 2"));
        assert!(conv.messages[0].content.contains("Line 3"));
    }

    #[test]
    fn parse_chat_history_handles_code_blocks() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### Add a function\nHere's the code:\n```python\ndef hello():\n    print(\"Hello\")\n```\nDone!";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 2);
        assert!(conv.messages[1].content.contains("```python"));
        assert!(conv.messages[1].content.contains("def hello"));
    }

    #[test]
    fn parse_chat_history_handles_special_characters() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "#### What does `foo()` do?\nThe function `foo()` returns \"bar\".";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.messages[0].content.contains("`foo()`"));
        assert!(conv.messages[1].content.contains("\"bar\""));
    }

    // =====================================================
    // Edge case tests — malformed input robustness (br-2w98)
    // =====================================================

    #[test]
    fn parse_chat_history_invalid_utf8_returns_error() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Write invalid UTF-8 bytes
        fs::write(&history_file, b"\xFF\xFE invalid utf8 bytes here").unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        // fs::read_to_string will fail on invalid UTF-8
        assert!(result.is_err(), "invalid UTF-8 file should return an error");
    }

    #[test]
    fn parse_chat_history_large_file_handled() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Create a 1MB file with repeated user/assistant exchanges
        let mut content = String::new();
        for i in 0..1000 {
            let _ = writeln!(content, "#### User message number {i}");
            let _ = writeln!(content, "Assistant response number {i}\n");
        }
        fs::write(&history_file, &content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(
            conv.messages.len() >= 2000,
            "large file should produce many messages"
        );
    }

    #[test]
    fn parse_chat_history_bare_quote_marker_only() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Lines with just ">" and no content
        let content = ">\n>\n>\nAssistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "bare quote markers should not cause errors");
    }

    #[test]
    fn parse_chat_history_only_user_messages_no_assistant() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content =
            "#### First user message  \n#### Second user message  \n#### Third user message  ";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // All user messages should be in a single user message
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
    }

    #[test]
    fn parse_chat_history_only_assistant_no_user() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // No "#### " prompt yet: text before the first prompt is the system preamble
        let content = "Just some text without any quote markers\nMore text here";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // Should produce a system message
        assert!(!conv.messages.is_empty());
        assert_eq!(conv.messages[0].role, "system");
    }

    #[test]
    fn parse_chat_history_very_long_single_line() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let long_line = format!("> {}", "x".repeat(1_000_000));
        fs::write(&history_file, &long_line).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn parse_chat_history_null_bytes_in_content() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> Hello\0World\nResponse\0here";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "null bytes should not cause errors");
    }

    #[test]
    fn parse_chat_history_bom_marker_at_start() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // UTF-8 BOM followed by valid content
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF> Hello after BOM\n");
        bytes.extend_from_slice(b"Assistant response\n");
        fs::write(&history_file, &bytes).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "BOM marker should not cause errors");
        let conv = result.unwrap();
        // BOM may affect first line parsing but shouldn't crash
        assert!(!conv.messages.is_empty());
    }

    #[test]
    fn parse_chat_history_nonexistent_file_returns_error() {
        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(Path::new("/nonexistent/file.md"));
        assert!(result.is_err(), "nonexistent file should return error");
    }

    #[test]
    fn parse_chat_history_mixed_line_endings() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Mix of \r\n (Windows) and \n (Unix) line endings
        let content = "#### Hello  \r\n#### World  \r\nAssistant response\nMore response\r\n";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "mixed line endings should not cause errors");
        let conv = result.unwrap();
        assert!(
            conv.messages.len() >= 2,
            "should extract user and assistant messages"
        );
    }

    #[test]
    fn parse_chat_history_extracts_model_headings_and_slash_invocations() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "\
# aider chat started at 2025-02-01 10:15:30
Main model: claude-3-7-sonnet-20250219 with diff edit format
#### /run cargo test --lib
#### /skill github-prs
Running cargo test --lib
All tests passed!
";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.metadata["model"], "claude-3-7-sonnet-20250219");
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[0].role, "system");

        let user_msg = &conv.messages[1];
        assert_eq!(user_msg.role, "user");
        assert_eq!(user_msg.invocations.len(), 2);
        assert_eq!(user_msg.invocations[0].kind, "tool");
        assert_eq!(user_msg.invocations[0].name, "run");
        assert_eq!(user_msg.invocations[0].raw_name.as_deref(), Some("/run"));
        assert_eq!(
            user_msg.invocations[0].arguments,
            Some(json!({"command": "cargo test --lib"}))
        );
        assert_eq!(user_msg.invocations[1].kind, "skill");
        assert_eq!(user_msg.invocations[1].name, "github-prs");
        assert_eq!(user_msg.invocations[1].raw_name.as_deref(), Some("skill"));
        assert_eq!(user_msg.extra["cass"]["tool_call_count"], 2);

        let asst_msg = &conv.messages[2];
        assert_eq!(asst_msg.role, "assistant");
        assert_eq!(asst_msg.extra["model"], "claude-3-7-sonnet-20250219");
        assert_eq!(asst_msg.invocations.len(), 1);
        assert_eq!(asst_msg.invocations[0].name, "run");
        assert_eq!(asst_msg.extra["cass"]["tool_call_count"], 1);

        let usage = crate::connectors::extract_tokens_for_agent(
            "aider",
            &asst_msg.extra,
            &asst_msg.content,
            &asst_msg.role,
        );
        assert_eq!(usage.tool_call_count, 1);
        assert!(usage.has_tool_calls);
        assert_eq!(
            usage.model_name.as_deref(),
            Some("claude-3-7-sonnet-20250219")
        );
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
    }

    /// The layout aider/io.py writes: header, banner and confirmations as
    /// `> ` status, prompts as `#### ` lines ending in two spaces, replies plain.
    const REAL_HISTORY: &str = "\n# aider chat started at 2026-11-21 09:14:02\n\n\
> /usr/local/bin/aider --model sonnet  \n\
> Aider v0.86.1  \n\
> Model: claude-sonnet-4-5 with diff edit format  \n\
\n\
#### the refresh token is stored in localStorage  \n\
#### move it to an httpOnly cookie  \n\
\n\
> Add src/auth/session.ts to the chat? (Y)es/(N)o [Yes]: y  \n\
\n\
Storing it in a cookie keeps it out of reach of page scripts.\n\
\n\
```markdown\n\
#### not a prompt: a heading inside a fenced block\n\
> not status either\n\
```\n\
\n\
> Applied edit to src/auth/session.ts  \n\
\n\
#### also clear it on logout  \n\
\n\
Done: logout now expires the cookie.\n";

    #[test]
    fn parse_history_reads_aider_markers_as_aider_writes_them() {
        let messages = parse_history_messages(REAL_HISTORY).0;
        let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(
            roles,
            [
                "system",
                "user",
                "system",
                "assistant",
                "system",
                "user",
                "assistant"
            ]
        );
        assert!(messages[0].content.starts_with("# aider chat started at"));
        assert!(messages[0].content.contains("Aider v0.86.1"));
        assert_eq!(
            messages[1].content,
            "the refresh token is stored in localStorage\nmove it to an httpOnly cookie"
        );
        assert!(messages[2].content.starts_with("Add src/auth/session.ts"));
        assert!(messages[3].content.contains("#### not a prompt"));
        assert!(messages[3].content.contains("> not status either"));
        assert_eq!(messages[4].content, "Applied edit to src/auth/session.ts");
        assert_eq!(messages[5].content, "also clear it on logout");
        let idx: Vec<i64> = messages.iter().map(|m| m.idx).collect();
        assert_eq!(idx, [0, 1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn parse_history_banner_only_session_is_one_system_message() {
        // A run that stopped before the first prompt, as aider leaves it.
        let content = "\n# aider chat started at 2025-12-01 20:07:47\n\n\
> aider --no-git --message hello world  \n> Aider v0.86.1  \n";
        let messages = parse_history_messages(content).0;
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, "system");
    }

    #[test]
    fn parse_history_each_session_header_starts_a_new_preamble() {
        let content = "# aider chat started at 2026-01-01 10:00:00\n#### one\nreply one\n\
```\nunclosed fence\n\
# aider chat started at 2026-01-02 10:00:00\n#### two\nreply two\n";
        let roles: Vec<String> = history_runs(content)
            .flat_map(|run| parse_history_messages(run.content).0)
            .map(|m| m.role)
            .collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "system", "user", "assistant"]
        );
    }
}
