//! Craft Agents workspace histories (craft-ai-agents/craft-agents-oss,
//! packages/shared/src/sessions/{types,jsonl}.ts and packages/core/src/types/message.ts).
mod lines;
mod mirror;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};

use self::lines::SessionLines;
use super::scan::ScanProgressTick;
use super::utils::{
    excluded_scan_paths_from_env, path_is_excluded, read_capped, unwrap_skill_invocations,
};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, file_modified_since, franken_detection_for_connector,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

const SLUG: &str = "craft_agent";
const LOG: &str = "session.jsonl";

#[derive(Default)]
pub struct CraftAgentConnector;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    id: String,
    workspace_root_path: String,
    created_at: i64,
    last_used_at: i64,
    last_message_at: Option<i64>,
    working_directory: Option<String>,
    name: Option<String>,
    model: Option<String>,
    llm_connection: Option<String>,
    parent_session_id: Option<String>,
    hidden: Option<bool>,
    token_usage: Option<Usage>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    total_tokens: Option<u64>,
    context_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_creation_tokens: Option<u64>,
    cost_usd: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    content: String,
    attachments: Option<Vec<Attachment>>,
    timestamp: Option<i64>,
    turn_id: Option<String>,
    is_queued: Option<bool>,
    tool_name: Option<String>,
    tool_use_id: Option<String>,
    tool_input: Option<Value>,
    tool_result: Option<String>,
    plan_path: Option<String>,
}

// Project the display name only. Craft also persists binary thumbnail and
// resized-image data alongside it, which do not belong in a transcript.
#[derive(Deserialize)]
struct Attachment {
    name: String,
}

fn expand_argument_paths(value: &mut Value, session_dir: &str) {
    match value {
        Value::String(text) if text.contains("{{SESSION_PATH}}") => {
            *text = text.replace("{{SESSION_PATH}}", session_dir);
        }
        Value::Array(items) => {
            for item in items {
                expand_argument_paths(item, session_dir);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                expand_argument_paths(item, session_dir);
            }
        }
        _ => {}
    }
}

fn ordinary_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn readable_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.len() > 0 && meta.blocks() == 0 {
            tracing::debug!(path = %path.display(), "Craft file is cloud-evicted");
            return false;
        }
    }
    meta.is_file()
}

fn child_dirs(path: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    if path_is_excluded(path, excluded) || !ordinary_dir(path) {
        return vec![];
    }
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|p| !path_is_excluded(p, excluded))
        .collect()
}

#[derive(Deserialize)]
struct Registration {
    workspaces: Vec<Workspace>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Workspace {
    root_path: Option<String>,
}

fn registration(config: &Path, excluded: &[PathBuf]) -> Option<Registration> {
    if path_is_excluded(config, excluded) || !readable_file(config) {
        return None;
    }
    serde_json::from_str(&read_capped(config).ok()??).ok()
}

fn config_home(path: &Path) -> bool {
    crate::craft_config_dir().is_some_and(|home| path == home)
        || path.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
            s == ".craft-agent"
                || s.strip_prefix(".craft-agent-")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn workspace_path(value: &str) -> PathBuf {
    crate::expand_leading_tilde(value, dirs::home_dir().as_deref())
}

/// The configuration directory `root` selects, itself or by its config file.
fn config_dir(root: &Path) -> Option<&Path> {
    if root.file_name().is_some_and(|n| n == "config.json") {
        root.parent()
    } else if config_home(root) && ordinary_dir(root) {
        Some(root)
    } else {
        None
    }
}

/// Session stores of the workspaces a configuration names, wherever they are.
fn registered_stores(config: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    registration(&config.join("config.json"), excluded)
        .into_iter()
        .flat_map(|registered| registered.workspaces)
        .filter_map(|ws| ws.root_path)
        .map(|path| workspace_path(&path))
        .filter(|path| path.is_absolute() && ordinary_dir(path))
        .map(|path| path.join("sessions"))
        .collect()
}

fn candidates(root: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    if path_is_excluded(root, excluded) {
        return vec![];
    }
    if root.file_name().is_some_and(|n| n == LOG) {
        return vec![root.to_owned()];
    }
    let mut stores = Vec::new();
    if let Some(dir) = config_dir(root) {
        stores.extend(registered_stores(dir, excluded));
        for name in ["workspaces", "workspaces.noindex"] {
            stores.extend(
                child_dirs(&dir.join(name), excluded)
                    .into_iter()
                    .map(|p| p.join("sessions")),
            );
        }
    } else if ordinary_dir(root) {
        if root.file_name().is_some_and(|n| n == "sessions") {
            stores.push(root.to_owned());
        } else if root.parent().is_some_and(|p| p.ends_with("sessions")) {
            return vec![root.join(LOG)];
        } else {
            stores.push(root.join("sessions"));
        }
    }
    stores
        .into_iter()
        .flat_map(|store| child_dirs(&store, excluded))
        .map(|dir| dir.join(LOG))
        .collect()
}

fn open_session(
    path: &Path,
    progress: Option<&ScanProgressTick>,
) -> Result<(Header, SessionLines)> {
    let mut lines = SessionLines::open(path, progress)?;
    let first = lines
        .by_ref()
        .find(|line| line.as_ref().map_or(true, |s| !s.trim_ascii().is_empty()))
        .context("missing Craft session header")??;
    let header: Header = serde_json::from_slice(&first)?;
    ensure!(
        !header.id.is_empty() && !header.workspace_root_path.trim().is_empty(),
        "invalid Craft identity"
    );
    Ok((header, lines))
}

pub(crate) fn detect_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(excluded) = excluded_scan_paths_from_env() else {
        return vec![];
    };
    let mut found: Vec<PathBuf> = roots
        .iter()
        .filter(|root| {
            !path_is_excluded(root, &excluded)
                && ((config_home(root)
                    && registration(&root.join("config.json"), &excluded).is_some())
                    || (root.ends_with("config.json") && registration(root, &excluded).is_some())
                    || candidates(root, &excluded).iter().any(|p| {
                        !path_is_excluded(p, &excluded)
                            && readable_file(p)
                            && open_session(p, None).is_ok()
                    }))
        })
        .cloned()
        .collect();
    // A registered workspace can live anywhere. A host that watches the
    // detected roots would not notice its sessions otherwise. Name the session
    // store only: the workspace itself can be a whole project tree.
    let outside: Vec<_> = found
        .iter()
        .filter_map(|root| config_dir(root))
        .flat_map(|dir| {
            registered_stores(dir, &excluded)
                .into_iter()
                .filter(move |store| !store.starts_with(dir))
        })
        .filter(|store| !path_is_excluded(store, &excluded) && ordinary_dir(store))
        .collect();
    for store in outside {
        if !found.contains(&store) {
            found.push(store);
        }
    }
    found
}

struct Source {
    root: ScanRoot,
    file: DiscoveredSourceFile,
    remote_session_dir: Option<String>,
}

impl Source {
    // A registration can point outside the configuration tree altogether.
    // The exact transcript, session or workspace that actually contains this
    // file owns its provenance and rewrites ahead of that broad selection.
    fn distance_from_root(&self) -> usize {
        self.file
            .source_path
            .strip_prefix(&self.root.path)
            .map_or(usize::MAX, |relative| relative.components().count())
    }
}

fn sources(ctx: &ScanContext) -> Result<Vec<Source>> {
    let excluded = excluded_scan_paths_from_env()?;
    let roots = if ctx.use_default_detection() {
        crate::craft_config_dir()
            .map(ScanRoot::local)
            .into_iter()
            .collect()
    } else {
        ctx.scan_roots.clone()
    };
    let mut sources = Vec::<Source>::new();
    let mut by_path = HashMap::<PathBuf, usize>::new();
    for root in roots {
        let remote = if root.origin.is_remote() {
            let Some(selection) = mirror::Selection::resolve(&root, &excluded) else {
                continue;
            };
            Some(selection)
        } else {
            None
        };
        let selected_root = remote.as_ref().map_or(&root, |selection| &selection.root);
        let mut files = remote.as_ref().map_or_else(
            || candidates(&root.path, &excluded),
            |selection| selection.files(&excluded),
        );
        files.sort();
        for path in files {
            if path_is_excluded(&path, &excluded)
                || !readable_file(&path)
                || !file_modified_since(&path, ctx.since_ts)
            {
                continue;
            }
            let identity = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let remote_session_dir = remote
                .as_ref()
                .and_then(|selection| selection.session_directory(&path));
            let file = DiscoveredSourceFile::new(
                SLUG,
                selected_root,
                path,
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            let source = Source {
                root: selected_root.clone(),
                file,
                remote_session_dir,
            };
            if let Some(&index) = by_path.get(&identity) {
                if source.distance_from_root() < sources[index].distance_from_root() {
                    sources[index] = source;
                }
            } else {
                by_path.insert(identity, sources.len());
                sources.push(source);
            }
        }
    }
    Ok(sources)
}

fn message(
    mut row: Row,
    idx: usize,
    header: &Header,
    session_dir: &str,
) -> Option<NormalizedMessage> {
    if row.is_queued == Some(true) {
        return None;
    }
    let role = match row.kind.as_str() {
        "user" => "user",
        "assistant" | "plan" => "assistant",
        "tool" => "tool",
        "error" | "info" | "status" | "warning" => "system",
        _ => return None,
    };
    let mut calls = Vec::new();
    let mut content = row.content;
    if role == "user" {
        for file in row.attachments.into_iter().flatten() {
            if !file.name.trim().is_empty() {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str("[Attachment: ");
                content.push_str(&file.name);
                content.push(']');
            }
        }
    } else if role == "tool" {
        if let Some(input) = &mut row.tool_input {
            expand_argument_paths(input, session_dir);
        }
        if let Some(name) = row.tool_name.take().filter(|n| !n.is_empty()) {
            calls.push(NormalizedInvocation {
                kind: "tool".into(),
                name: name.clone(),
                raw_name: None,
                call_id: row.tool_use_id,
                arguments: row.tool_input,
            });
            if content.is_empty() {
                content = format!("[Tool: {name}]");
            }
        }
        if let Some(result) = row.tool_result.filter(|r| !r.is_empty() && r != &content) {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&result);
        }
    } else if content.is_empty() && row.kind == "plan" {
        content = row.plan_path.unwrap_or_default();
    }
    if content.trim().is_empty() {
        return None;
    }
    unwrap_skill_invocations(&mut calls);
    Some(NormalizedMessage {
        idx: i64::try_from(idx).ok()?,
        role: role.into(),
        author: None,
        created_at: row.timestamp,
        content: content.replace("{{SESSION_PATH}}", session_dir),
        extra: json!({"id":row.id,"type":row.kind,"turnId":row.turn_id,
            "model":header.model, "cass":{"tool_call_count":calls.len()}}),
        snippets: vec![],
        invocations: calls,
    })
}

fn read_rows(
    lines: impl Iterator<Item = io::Result<Vec<u8>>>,
    header: &Header,
    session_dir: &str,
) -> Result<(Vec<NormalizedMessage>, usize)> {
    let mut messages = Vec::new();
    let mut skipped_rows = 0;
    let mut tail_error = None;
    for line in lines {
        let line = line?;
        if line.trim_ascii().is_empty() {
            continue;
        }
        // Craft restores messages independently. A later well-formed record
        // proves the bad row is interior, whereas an unreadable tail may be an
        // active write. Keep the existing all-or-retry behavior for that tail.
        match serde_json::from_slice::<Row>(&line) {
            Ok(row) => {
                tail_error = None;
                if let Some(m) = message(row, messages.len(), header, session_dir) {
                    messages.push(m);
                }
            }
            Err(error) => {
                skipped_rows += 1;
                tail_error = Some(error);
            }
        }
    }
    if let Some(error) = tail_error {
        return Err(error.into());
    }
    Ok((sent_prompts_after_their_answers(messages), skipped_rows))
}

/// Craft shows a session in timestamp order. A prompt typed while the agent
/// works is saved queued at that point of the file and left out until it is
/// sent. Craft then clears the flag on the same row and gives it a later
/// timestamp, so the answer saved behind it stays above it on screen.
/// Numbered in file order, the sent prompt would take the place of that answer
/// and every later message would move. So a user message goes behind the
/// messages that follow it with an earlier time, and nothing else moves; a
/// message without a time keeps its place.
fn sent_prompts_after_their_answers(messages: Vec<NormalizedMessage>) -> Vec<NormalizedMessage> {
    let mut ordered = Vec::with_capacity(messages.len());
    let mut held = std::collections::VecDeque::new();
    for message in messages {
        match message.created_at {
            Some(_) if message.role == "user" => held.push_back(message),
            Some(at) => {
                while held
                    .front()
                    .is_some_and(|prompt: &NormalizedMessage| prompt.created_at <= Some(at))
                {
                    ordered.extend(held.pop_front());
                }
                ordered.push(message);
            }
            None => {
                ordered.extend(std::mem::take(&mut held));
                ordered.push(message);
            }
        }
    }
    ordered.extend(held);
    for (idx, message) in (0_i64..).zip(&mut ordered) {
        message.idx = idx;
    }
    ordered
}

fn read_conversation(
    root: &ScanRoot,
    path: &Path,
    skip_subagents: bool,
    remote_session_dir: Option<&str>,
    progress: Option<&ScanProgressTick>,
) -> Result<(Option<NormalizedConversation>, usize)> {
    let (header, lines) = open_session(path, progress)?;
    if header.hidden == Some(true) || (skip_subagents && header.parent_session_id.is_some()) {
        return Ok((None, 0));
    }
    let session_dir = if root.origin.is_remote() {
        remote_session_dir.map_or_else(
            || mirror::recorded_session_directory(&header.workspace_root_path, &header.id),
            str::to_owned,
        )
    } else {
        path.parent()
            .context("missing session directory")?
            .to_string_lossy()
            .into_owned()
    };
    let (messages, skipped_rows) = read_rows(lines, &header, &session_dir)?;
    if messages.is_empty() {
        return Ok((None, skipped_rows));
    }
    let title = header.name.filter(|s| !s.trim().is_empty()).or_else(|| {
        messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.content.chars().take(120).collect())
    });
    // The header alone can predate the last answer: version 0.11.4 records
    // the time of the prompt there.
    let last_row = messages.iter().filter_map(|m| m.created_at).max();
    let mut conversation = NormalizedConversation {
        agent_slug: SLUG.into(),
        external_id: Some(format!("{}:{}", header.workspace_root_path, header.id)),
        title,
        source_path: path.to_owned(),
        workspace: Some({
            let workspace = header
                .working_directory
                .as_deref()
                .unwrap_or(&header.workspace_root_path);
            if root.origin.is_remote() {
                PathBuf::from(workspace)
            } else {
                workspace_path(workspace)
            }
        }),
        started_at: Some(header.created_at),
        ended_at: Some(
            header
                .last_message_at
                .max(last_row)
                .unwrap_or(header.last_used_at),
        ),
        metadata: json!({"session_id":header.id, "parent_session_id":header.parent_session_id,
            "workspace_root_path":header.workspace_root_path, "llm_connection":header.llm_connection,
            "token_usage":header.token_usage}),
        messages,
    };
    if root.origin.is_remote() {
        conversation.metadata["cass"] = json!({"session_path_original": session_dir});
    }
    if skipped_rows > 0 {
        conversation.metadata["cass"]["skipped_message_rows"] = json!(skipped_rows);
    }
    Ok((Some(conversation), skipped_rows))
}

/// Deliver healthy sessions first, then report the first unreadable one.
#[derive(Default)]
struct Failures {
    count: usize,
    first: Option<anyhow::Error>,
}

impl Failures {
    fn record(&mut self, path: &Path, error: anyhow::Error) {
        tracing::warn!(path = %path.display(), %error, "Craft session needs a retry");
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(error.context(format!("session source {}", path.display())));
        }
    }

    fn finish(self) -> Result<()> {
        self.first.map_or(Ok(()), |error| {
            Err(error).with_context(|| {
                format!(
                    "{SLUG}: {} source(s) could not be read completely",
                    self.count
                )
            })
        })
    }
}

impl CraftAgentConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Connector for CraftAgentConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(SLUG).unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut items = Vec::new();
        self.scan_with_callback(ctx, &mut |c| {
            items.push(c);
            Ok(())
        })?;
        Ok(items)
    }
    fn supports_streaming_scan(&self) -> bool {
        true
    }
    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        // An unreadable session must not hide the readable ones from a host
        // that copies sources before parsing. The scan reports the failure.
        Ok(sources(ctx)?
            .into_iter()
            .map(|source| source.file)
            .filter(
                |file| match open_session(&file.source_path, ctx.progress_tick.as_ref()) {
                    Ok(_) => true,
                    Err(error) => {
                        if error.is::<io::Error>() {
                            tracing::warn!(path = %file.source_path.display(), %error, "unreadable Craft session");
                        }
                        false
                    }
                },
            )
            .collect())
    }
    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), emit)
    }

    /// Craft saves a session by renaming a complete new file over the old one,
    /// so an opened file stays whole. A session saved meanwhile is delivered as
    /// it was opened; only the receipt is withheld, and the next scan reads it
    /// again. This is what the other connectors of this release line do. An
    /// error is reserved for a session that could not be read.
    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let skip_subagents = std::env::var("CASS_SKIP_SUBAGENTS")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        let mut failures = Failures::default();
        for Source {
            root,
            file: source,
            remote_session_dir,
        } in sources(ctx)?
        {
            if !hooks.should_scan(&source) {
                continue;
            }
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
            let (item, skipped_rows) = match read_conversation(
                &root,
                &source.source_path,
                skip_subagents,
                remote_session_dir.as_deref(),
                ctx.progress_tick.as_ref(),
            ) {
                Ok(item) => item,
                Err(error) => {
                    let path = &source.source_path;
                    if !error.is::<io::Error>() {
                        tracing::warn!(path = %path.display(), %error, "skipped unsupported Craft session");
                    } else if source.fs_metadata_changed() {
                        // On Windows, Craft removes the old file before the
                        // rename. The next scan finds the new one.
                        tracing::debug!(path = %path.display(), %error, "Craft session replaced while it was read");
                    } else {
                        failures.record(path, error);
                    }
                    continue;
                }
            };
            let count = usize::from(item.is_some());
            if let Some(item) = item {
                emit(item)?;
            }
            if skipped_rows > 0 {
                tracing::warn!(path = %source.source_path.display(), skipped_rows, "recovered Craft history with unreadable message rows");
                continue;
            }
            if source.fs_metadata_changed() {
                continue;
            }
            hooks.complete(&SourceCompletion {
                source,
                required_sidecars: vec![],
                conversations_emitted: count,
            })?;
        }
        failures.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{BufReader, Cursor, Read};

    #[test]
    fn reader_failures_discard_complete_prefix_without_retrying() {
        struct Failure<'a> {
            calls: &'a Cell<usize>,
            kind: io::ErrorKind,
        }
        impl Read for Failure<'_> {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.calls.set(self.calls.get() + 1);
                Err(io::Error::new(self.kind, "injected Craft read failure"))
            }
        }
        let header: Header = serde_json::from_value(json!({
            "id":"session", "workspaceRootPath":"/work", "createdAt":1, "lastUsedAt":2,
        }))
        .unwrap();
        let prefix = b"{\"id\":\"first\",\"type\":\"user\",\"content\":\"complete prefix\"}\n{\"id\":\"unfinished";
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let calls = Cell::new(0);
            let reader = Cursor::new(prefix).chain(Failure {
                calls: &calls,
                kind,
            });
            let mut lines = lines::Records::new(BufReader::with_capacity(7, reader), 1024);
            let error = read_rows(&mut lines, &header, "/work/sessions/session").unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert_eq!(calls.get(), 1);
            assert!(lines.next().is_none());
            assert_eq!(calls.get(), 1);
        }
    }
}
