//! Factory Droid connector for JSONL session files.
//!
//! Factory (<https://factory.ai>) is an AI coding assistant that stores sessions
//! at `~/.factory/sessions/` using a JSONL format similar to Claude Code.
//!
//! Directory structure:
//!   - ~/.factory/sessions/{workspace-path-slug}/{session-uuid}.jsonl
//!   - ~/.factory/sessions/{workspace-path-slug}/{session-uuid}.settings.json
//!
//! The workspace path slug encodes the original working directory path,
//! e.g., `-Users-alice-Dev-myproject` for `/Users/alice/Dev/myproject`.

mod exec;
mod message;
mod mirror;
mod settings;

use std::collections::HashSet;
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{
    dedupe_path_key, env_var_nonempty, excluded_scan_paths_from_env, path_is_excluded,
};
use super::{Connector, file_modified_since, franken_detection_for_connector, parse_timestamp};
use crate::types::{DetectionResult, NormalizedConversation};

pub struct FactoryConnector;

impl Default for FactoryConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl FactoryConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Get the Factory sessions directory.
    /// Factory stores sessions in ~/.factory/sessions/
    fn sessions_root() -> Option<PathBuf> {
        dirs::home_dir().map(|h| h.join(".factory/sessions"))
    }

    /// Decode a workspace path slug back to a path.
    /// e.g., `-Users-alice-Dev-myproject` -> `/Users/alice/Dev/myproject`
    ///
    /// The dash-to-slash mapping is lossy for hyphenated directory names;
    /// the raw slug is always available in the session file name. This
    /// matches Factory's own encoding convention and cannot be verified
    /// against the filesystem on mirror scans where the workspace may be
    /// on a different machine.
    fn decode_workspace_slug(slug: &str) -> Option<PathBuf> {
        if slug.starts_with('-') {
            // Replace leading dash and internal dashes with path separators
            let path_str = slug.replacen('-', "/", 1).replace('-', "/");
            Some(PathBuf::from(path_str))
        } else {
            None
        }
    }

    fn append_factory_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        if Self::is_source_event(base) || looks_like_factory_storage(base) {
            roots.push(base.to_path_buf());
            return;
        }

        if base.file_name().is_some_and(|name| name == ".factory") {
            let candidate = base.join("sessions");
            if candidate.exists() {
                roots.push(candidate);
            }
            return;
        }

        let candidate = base.join(".factory/sessions");
        if candidate.exists() {
            roots.push(candidate);
        }
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        if ctx.use_default_detection() {
            let data_dir_is_factory_storage =
                Self::is_source_event(&ctx.data_dir) || looks_like_factory_storage(&ctx.data_dir);
            if data_dir_is_factory_storage {
                roots.push(ScanRoot::local(ctx.data_dir.clone()));
            } else if let Some(root) = Self::sessions_root()
                && root.exists()
            {
                roots.push(ScanRoot::local(root));
            }
        } else {
            for scan_root in &ctx.scan_roots {
                // A qualified transport container is not also a local home or
                // an arbitrary JSONL directory. Even a rejected/missing mirror
                // must not fall through to those broader structural probes.
                if let Some(selected) = mirror::roots(scan_root) {
                    roots.extend(selected);
                    continue;
                }
                let mut candidates = Vec::new();
                if Self::is_result_file(&scan_root.path) {
                    candidates.push(scan_root.path.clone());
                } else {
                    Self::append_factory_roots(&mut candidates, &scan_root.path);
                }
                roots.extend(candidates.into_iter().map(|path| scan_root.with_path(path)));
            }
        }

        // Exact events and narrower roots own overlapping sources before a
        // broader directory can consume them with a different provenance.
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

    fn settings_event_transcript(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            return None;
        }
        let stem = path.file_name()?.to_str()?.strip_suffix(".settings.json")?;
        if stem.is_empty() {
            return None;
        }
        Some(path.with_file_name(format!("{stem}.jsonl")))
    }

    // One-shot JSON exports have no conventional directory or filename.
    // Only explicitly named files are eligible; their contents prove ownership.
    fn is_result_file(path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "json")
            && Self::settings_event_transcript(path).is_none()
            && !path.is_dir()
    }

    fn is_source_event(path: &Path) -> bool {
        !path.is_dir()
            && (path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
                || Self::settings_event_transcript(path).is_some())
    }

    /// A settings-file event selects its transcript, including after deletion.
    /// Directory roots still enumerate lazily so callbacks can stop a scan
    /// before any later transcript is opened.
    fn session_files(root: &Path) -> impl Iterator<Item = PathBuf> {
        let target = Self::settings_event_transcript(root).unwrap_or_else(|| root.to_path_buf());
        let exact_result = Self::is_result_file(root);
        WalkDir::new(target)
            .max_depth(if exact_result { 0 } else { usize::MAX })
            .sort_by_file_name()
            .into_iter()
            .filter_map(Result::ok)
            .filter(move |entry| {
                entry.file_type().is_file()
                    && (exact_result
                        || entry
                            .path()
                            .extension()
                            .is_some_and(|extension| extension == "jsonl"))
            })
            .map(walkdir::DirEntry::into_path)
    }

    fn selected_settings(path: &Path, excluded_paths: &[PathBuf]) -> Option<PathBuf> {
        if Self::is_result_file(path) {
            return None;
        }
        let settings = path.with_extension("settings.json");
        (settings.is_file() && !path_is_excluded(&settings, excluded_paths)).then_some(settings)
    }

    fn source_modified_since(
        root: &ScanRoot,
        transcript: &Path,
        settings: Option<&Path>,
        since_ts: Option<i64>,
    ) -> bool {
        // An exact sidecar event is change evidence even if the sidecar was
        // removed. Timestamp-only scans cannot observe a deleted file.
        Self::settings_event_transcript(&root.path).is_some()
            || file_modified_since(transcript, since_ts)
            || settings.is_some_and(|path| file_modified_since(path, since_ts))
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for path in Self::session_files(&root.path) {
                if path_is_excluded(&path, &excluded_paths) {
                    continue;
                }
                let settings = Self::selected_settings(&path, &excluded_paths);
                if !Self::source_modified_since(&root, &path, settings.as_deref(), ctx.since_ts) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&path)) {
                    continue;
                }
                if Self::is_result_file(&path) && exec::read_result(&path)?.is_none() {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "factory",
                        &root,
                        path,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
                if let Some(settings) = settings {
                    out.push(
                        DiscoveredSourceFile::new(
                            "factory",
                            &root,
                            settings,
                            DiscoveredSourceRole::MetadataSidecar,
                            false,
                        )
                        .with_fs_metadata(),
                    );
                }
            }
        }
        Ok(out)
    }
}

impl Connector for FactoryConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("factory").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    // Do not retain every transcript until discovery is exhausted. A large
    // synced Factory store must yield each completed session before opening the
    // next one; a consumer error stops parsing immediately.
    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let roots = Self::source_roots(ctx);
        if roots.is_empty() {
            return Ok(());
        }

        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut failures = SourceFailures::default();
        let skip_subagents = env_var_nonempty("CASS_SKIP_SUBAGENTS").is_some_and(|value| {
            matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        });

        for root in roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }

            for path in Self::session_files(&root.path) {
                if path_is_excluded(&path, &excluded_paths) {
                    continue;
                }

                let settings = Self::selected_settings(&path, &excluded_paths);
                if !Self::source_modified_since(&root, &path, settings.as_deref(), ctx.since_ts) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&path)) {
                    continue;
                }

                // Capture before the host tick: it can run arbitrary code,
                // including removing or replacing a selected source.
                let snapshots = std::iter::once((
                    path.as_path(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                ))
                .chain(
                    settings
                        .as_deref()
                        .map(|path| (path, DiscoveredSourceRole::MetadataSidecar, false)),
                )
                .map(|(path, role, required)| {
                    let source = DiscoveredSourceFile::new(
                        "factory",
                        &root,
                        path.to_owned(),
                        role,
                        required,
                    )
                    .with_fs_metadata();
                    SourceSnapshot::capture(&source).map(|snapshot| (path, snapshot))
                })
                .collect::<Result<Vec<_>>>();
                let candidate = path.with_extension("settings.json");
                let missing_settings = (!Self::is_result_file(&path)
                    && settings.is_none()
                    && !path_is_excluded(&candidate, &excluded_paths))
                .then_some(candidate);
                ctx.tick();
                let snapshots = match snapshots {
                    Ok(snapshots) => snapshots,
                    Err(error) => {
                        failures.record(&path, error);
                        continue;
                    }
                };
                let check = || -> Result<()> {
                    for (path, snapshot) in &snapshots {
                        snapshot
                            .check(path)
                            .with_context(|| format!("check Factory source {}", path.display()))?;
                    }
                    if missing_settings.as_ref().is_some_and(|path| path.is_file()) {
                        return Err(std::io::Error::other(
                            "Factory settings appeared during scanning; retry required",
                        )
                        .into());
                    }
                    Ok(())
                };
                let parsed = check()
                    .and_then(|()| {
                        if Self::is_result_file(&path) {
                            return Ok(exec::read_result(&path)?.into_iter().collect());
                        }
                        parse_factory_session(
                            &path,
                            settings.as_deref(),
                            skip_subagents,
                            root.path == path,
                        )
                    })
                    .and_then(|conversation| {
                        check()?;
                        Ok(conversation)
                    });
                match parsed {
                    Ok(conversations) => {
                        for mut conv in conversations {
                            conv.metadata["origin"] = serde_json::json!(root.origin);
                            root.apply_workspace_rewrite(&mut conv);
                            on_conversation(conv)?;
                            if let Err(error) = check() {
                                failures.record(&path, error);
                                break;
                            }
                        }
                    }
                    Err(error) => failures.record(&path, error),
                }
            }
        }

        failures.finish("factory")
    }

    fn supports_source_boundaries(&self) -> bool {
        // The optional settings file can be created after a transcript was
        // indexed. A transcript-only receipt (or one naming only existing
        // sidecars) cannot detect that change, so use the trait's streaming
        // fallback without consulting an incomplete resume ledger.
        false
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

/// Check if a directory looks like Factory storage
fn looks_like_factory_storage(path: &Path) -> bool {
    // Structural, not substring-based: a `.factory` dir with `sessions/`,
    // the `sessions/` dir whose parent is `.factory`, or a dir containing
    // session JSONLs directly (explicit single-dir scans). A substring
    // test hijacked default detection onto lookalikes such as
    // `/home/u/factory-reset/sessions-archive`, silently missing real
    // `~/.factory/sessions`.
    let is_factory_sessions = path.file_name().is_some_and(|n| n == "sessions")
        && path
            .parent()
            .is_some_and(|p| p.file_name().is_some_and(|n| n == ".factory"));
    if is_factory_sessions || path.file_name().is_some_and(|n| n == ".factory") {
        return true;
    }
    // A directory that directly holds session JSONLs also counts, so an
    // explicit single-store scan keeps working regardless of its name.
    std::fs::read_dir(path).is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
    })
}

fn update_time_bounds(started_at: &mut Option<i64>, ended_at: &mut Option<i64>, ts: Option<i64>) {
    if let Some(ts) = ts {
        *started_at = Some(started_at.map_or(ts, |curr| curr.min(ts)));
        *ended_at = Some(ended_at.map_or(ts, |curr| curr.max(ts)));
    }
}

/// Parse a Factory session JSONL file into a `NormalizedConversation`.
fn parse_factory_session(
    path: &Path,
    settings: Option<&Path>,
    skip_subagents: bool,
    allow_exec: bool,
) -> Result<Vec<NormalizedConversation>> {
    let file =
        fs::File::open(path).with_context(|| format!("open session file {}", path.display()))?;
    parse_factory_session_reader(
        path,
        std::io::BufReader::new(file),
        settings,
        skip_subagents,
        allow_exec,
    )
}

#[allow(clippy::too_many_lines)]
fn parse_factory_session_reader(
    path: &Path,
    reader: impl BufRead,
    settings: Option<&Path>,
    skip_subagents: bool,
    allow_exec: bool,
) -> Result<Vec<NormalizedConversation>> {
    let mut captures = allow_exec.then(exec::Captures::default);
    let mut messages = Vec::new();
    let mut session_id: Option<String> = None;
    let mut title: Option<String> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut owner: Option<String> = None;
    let mut parent_session_id = None;
    let mut parent_tool_call_id = None;
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;

    // Try to infer workspace from parent directory name if not in session_start
    let parent_dir_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());

    for line_res in JsonlLines::new(reader) {
        let line = line_res.with_context(|| format!("read session file {}", path.display()))?;

        if line.trim().is_empty() {
            continue;
        }

        // Strip a UTF-8 BOM so the first record is not silently lost.
        let Ok(val) = serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) else {
            continue;
        };

        let entry_type = val.get("type").and_then(|v| v.as_str());

        // A native envelope always owns its file. Headless captures are
        // admitted only when a caller selected this exact JSONL file.
        if entry_type == Some("session_start")
            || (entry_type == Some("message") && val["message"].is_object())
        {
            captures = None;
        } else if let Some(captures) = &mut captures {
            captures.record(&val);
        }
        match entry_type {
            Some("session_start") => {
                // Extract session metadata
                session_id = val.get("id").and_then(|v| v.as_str()).map(String::from);
                let own_id = session_id.as_deref().or_else(|| path.file_stem()?.to_str());
                parent_session_id = val["callingSessionId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| {
                        !id.is_empty()
                            && !id.contains(['/', '\\'])
                            && !id.chars().any(char::is_control)
                            && Some(*id) != own_id
                    })
                    .map(str::to_owned);
                if skip_subagents && parent_session_id.is_some() {
                    return Ok(Vec::new());
                }
                parent_tool_call_id = val["callingToolUseId"]
                    .as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                title = val.get("title").and_then(|v| v.as_str()).map(String::from);
                owner = val.get("owner").and_then(|v| v.as_str()).map(String::from);
                workspace = val
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from)
                    .or_else(|| {
                        // Fallback: decode workspace from parent directory name
                        parent_dir_name.and_then(FactoryConnector::decode_workspace_slug)
                    });
            }
            Some("message") => {
                // Parse timestamp
                let created = val.get("timestamp").and_then(parse_timestamp);

                // Track session bounds robustly even if events are out of order.
                update_time_bounds(&mut started_at, &mut ended_at, created);

                message::append(val, created, &mut messages);
            }
            // Skip other types: todo_state, tool_result, etc.
            _ => {}
        }
    }

    // Reassign sequential indices
    crate::types::reindex_messages(&mut messages);

    if messages.is_empty() {
        return Ok(captures.map_or_else(Vec::new, |captures| captures.finish(path)));
    }

    // Infer workspace from parent directory name if not set by session_start
    if workspace.is_none() {
        workspace = parent_dir_name.and_then(FactoryConnector::decode_workspace_slug);
    }

    // Generate title from first user message if not in session_start
    let final_title = title.or_else(|| {
        messages
            .iter()
            .find(|m| m.role == "user")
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
                // Fallback to workspace directory name
                workspace
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
    });

    // Consult only the sidecar admitted by the shared source selection. An
    // excluded optional settings file must never be reopened by the parser.
    let mut metadata = serde_json::json!({
        "source": "factory", "sessionId": session_id, "owner": owner, "model": null
    });
    if let Some(parent) = parent_session_id {
        metadata["is_sidechain"] = true.into();
        metadata["parent_session_id"] = parent.into();
        if let Some(call) = parent_tool_call_id {
            metadata["parent_tool_call_id"] = call.into();
        }
    }
    if let Some(path) = settings {
        settings::append_metadata(path, &mut metadata)?;
    }

    Ok(vec![NormalizedConversation {
        agent_slug: "factory".into(),
        external_id: session_id
            .clone()
            .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(String::from)),
        title: final_title,
        workspace,
        source_path: path.to_path_buf(),
        started_at,
        ended_at,
        metadata,
        messages,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::ScanRoot;
    use std::fs;
    use std::io::{self, BufReader, Cursor, Read};
    use std::path::PathBuf;
    use tempfile::TempDir;

    struct FailingReader(io::ErrorKind);

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, "simulated source read failure"))
        }
    }

    #[test]
    fn parser_discards_complete_message_prefix_on_source_read_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("read-error.jsonl");
        let prefix = concat!(
            r#"{"type":"message","message":{"role":"user","content":"Complete prefix"}}"#,
            "\n",
        );
        let complete = parse_factory_session_reader(&path, Cursor::new(prefix), None, false, false)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(complete.messages.len(), 1);
        assert_eq!(complete.messages[0].content, "Complete prefix");

        for kind in [io::ErrorKind::Other, io::ErrorKind::InvalidData] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            let error =
                parse_factory_session_reader(&path, reader, None, false, false).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("read-error.jsonl"));
        }
    }

    // =========================================================================
    // Constructor tests
    // =========================================================================

    #[test]
    fn new_creates_connector() {
        let connector = FactoryConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = FactoryConnector;
        let _ = connector;
    }

    #[test]
    fn sessions_root_returns_factory_sessions_path() {
        if let Some(root) = FactoryConnector::sessions_root() {
            assert!(root.ends_with(".factory/sessions"));
        }
    }

    // =========================================================================
    // Workspace slug decoding tests
    // =========================================================================

    #[test]
    fn decode_workspace_slug_basic() {
        let result = FactoryConnector::decode_workspace_slug("-Users-alice-Dev-myproject");
        assert_eq!(result, Some(PathBuf::from("/Users/alice/Dev/myproject")));
    }

    #[test]
    fn decode_workspace_slug_deep_path() {
        let result = FactoryConnector::decode_workspace_slug("-Users-bob-Dev-sites-example.com");
        assert_eq!(
            result,
            Some(PathBuf::from("/Users/bob/Dev/sites/example.com"))
        );
    }

    #[test]
    fn decode_workspace_slug_no_leading_dash() {
        let result = FactoryConnector::decode_workspace_slug("invalid-path");
        assert_eq!(result, None);
    }

    #[test]
    fn decode_workspace_slug_empty() {
        let result = FactoryConnector::decode_workspace_slug("");
        assert_eq!(result, None);
    }

    // =========================================================================
    // Detection tests
    // =========================================================================

    #[test]
    fn detect_not_found_without_sessions_dir() {
        let connector = FactoryConnector::new();
        let result = connector.detect();
        // Just verify detect() doesn't panic
        let _ = result.detected;
    }

    // =========================================================================
    // JSONL parsing tests
    // =========================================================================

    fn create_factory_storage(dir: &TempDir) -> PathBuf {
        let storage = dir.path().join(".factory").join("sessions");
        fs::create_dir_all(&storage).unwrap();
        storage
    }

    fn write_session_file(storage: &Path, workspace_slug: &str, session_id: &str, lines: &[&str]) {
        let session_dir = storage.join(workspace_slug);
        fs::create_dir_all(&session_dir).unwrap();
        let file_path = session_dir.join(format!("{session_id}.jsonl"));
        fs::write(&file_path, lines.join("\n")).unwrap();
    }

    #[test]
    fn scan_parses_session_start_and_messages() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![
            r#"{"type":"session_start","id":"sess-001","title":"Test Session","owner":"testuser","cwd":"/home/user/project"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello Factory"}}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:05Z","message":{"role":"assistant","content":"Hello! How can I help?"}}"#,
        ];
        write_session_file(&storage, "-home-user-project", "sess-001", &lines);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, Some("Test Session".to_string()));
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/project"))
        );
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[0].content, "Hello Factory");
        assert_eq!(convs[0].messages[1].role, "assistant");
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_with_explicit_roots_scans_all_roots() {
        let dir_a = TempDir::new().unwrap();
        let dir_b = TempDir::new().unwrap();
        let storage_a = create_factory_storage(&dir_a);
        let storage_b = create_factory_storage(&dir_b);

        let lines_a = vec![
            r#"{"type":"session_start","id":"sess-a","title":"A","owner":"test","cwd":"/home/user/a"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello A"}}"#,
        ];
        let lines_b = vec![
            r#"{"type":"session_start","id":"sess-b","title":"B","owner":"test","cwd":"/home/user/b"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello B"}}"#,
        ];

        write_session_file(&storage_a, "-home-user-a", "sess-a", &lines_a);
        write_session_file(&storage_b, "-home-user-b", "sess-b", &lines_b);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::local(dir_a.path().to_path_buf()),
                ScanRoot::local(dir_b.path().to_path_buf()),
            ],
            None,
        );

        let mut convs = connector.scan(&ctx).unwrap();
        convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));
        let ids: Vec<_> = convs
            .iter()
            .filter_map(|c| c.external_id.as_deref())
            .collect();
        assert_eq!(ids, vec!["sess-a", "sess-b"]);
    }

    #[test]
    fn scan_with_explicit_root_at_factory_dir() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![
            r#"{"type":"session_start","id":"sess-001","title":"Test Session","owner":"testuser","cwd":"/home/user/project"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello Factory"}}"#,
        ];
        write_session_file(&storage, "-home-user-project", "sess-001", &lines);

        let factory_dir = dir.path().join(".factory");

        let connector = FactoryConnector::new();
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(factory_dir)], None);

        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-001".to_string()));
    }

    #[test]
    fn scan_extracts_session_metadata() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![
            r#"{"type":"session_start","id":"sess-meta","title":"Metadata Test","owner":"alice","cwd":"/projects/app"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Test"}}"#,
        ];
        write_session_file(&storage, "-projects-app", "sess-meta", &lines);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].metadata["sessionId"], "sess-meta");
        assert_eq!(convs[0].metadata["owner"], "alice");
        assert_eq!(convs[0].external_id, Some("sess-meta".to_string()));
    }

    #[test]
    fn scan_handles_array_content() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![
            r#"{"type":"session_start","id":"sess-arr","cwd":"/test"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"assistant","content":[{"type":"text","text":"First part"},{"type":"tool_use","name":"Read"},{"type":"text","text":"Second part"}]}}"#,
        ];
        write_session_file(&storage, "-test", "sess-arr", &lines);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages.len(), 1);
        let msg_content = &convs[0].messages[0].content;
        assert!(msg_content.contains("First part"));
        assert!(msg_content.contains("Read"));
    }

    #[test]
    fn scan_infers_workspace_from_directory() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        // Session without cwd field
        let lines = vec![
            r#"{"type":"session_start","id":"sess-no-cwd"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Test"}}"#,
        ];
        write_session_file(&storage, "-Users-test-myproject", "sess-no-cwd", &lines);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/Users/test/myproject"))
        );
    }

    #[test]
    fn scan_empty_messages_returns_none() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![r#"{"type":"session_start","id":"sess-empty","cwd":"/test"}"#];
        write_session_file(&storage, "-test", "sess-empty", &lines);

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn scan_reads_model_from_settings() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);

        let lines = vec![
            r#"{"type":"session_start","id":"sess-model","cwd":"/test"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello"}}"#,
        ];
        write_session_file(&storage, "-test", "sess-model", &lines);

        // Write settings file
        let settings_path = storage.join("-test").join("sess-model.settings.json");
        fs::write(&settings_path, r#"{"model":"claude-opus-4-5-20251101"}"#).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].metadata["model"], "claude-opus-4-5-20251101");
    }

    // =========================================================================
    // Edge case tests — malformed input robustness (br-27y8)
    // =========================================================================

    #[test]
    fn edge_truncated_jsonl_mid_json_returns_partial_results() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        // First line valid, second truncated mid-JSON
        let content = br#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Valid"}}
{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","con"#;
        fs::write(session_dir.join("truncated.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "truncated file should not cause an error");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            1,
            "should yield only the 1 valid message from truncated file"
        );
        assert_eq!(convs[0].messages[0].content, "Valid");
    }

    #[test]
    fn edge_truncated_mid_utf8_does_not_panic() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            br#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"OK"}}"#,
        );
        bytes.push(b'\n');
        // Incomplete 4-byte UTF-8 sequence (U+1F600 = F0 9F 98 80, only 2 bytes)
        bytes.extend_from_slice(b"\xF0\x9F");

        fs::write(session_dir.join("utf8trunc.jsonl"), &bytes).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "truncated mid-UTF8 should not panic");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "OK");
    }

    #[test]
    fn edge_invalid_utf8_skips_corrupted_lines() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            br#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Before"}}"#,
        );
        bytes.push(b'\n');
        bytes.extend_from_slice(b"\xFF\xFE invalid utf8 line\n");
        bytes.extend_from_slice(
            br#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"After"}}"#,
        );
        bytes.push(b'\n');

        fs::write(session_dir.join("badbytes.jsonl"), &bytes).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "invalid UTF-8 should not cause a panic");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            2,
            "should extract valid messages around invalid UTF-8"
        );
        assert_eq!(convs[0].messages[0].content, "Before");
        assert_eq!(convs[0].messages[1].content, "After");
    }

    #[test]
    fn edge_empty_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        fs::write(session_dir.join("empty.jsonl"), b"").unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "empty file should not cause errors");
        let convs = result.unwrap();
        assert!(
            convs.is_empty(),
            "empty file should produce no conversations"
        );
    }

    #[test]
    fn edge_whitespace_only_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        fs::write(session_dir.join("whitespace.jsonl"), "  \n\n  \t\n").unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "whitespace-only file should not cause errors"
        );
        let convs = result.unwrap();
        assert!(
            convs.is_empty(),
            "whitespace-only file should produce no conversations"
        );
    }

    #[test]
    fn edge_json_type_mismatch_skips_gracefully() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            // message field is a string instead of object
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":"not an object"}"#,
            "\n",
            // type is a number
            r#"{"type":123,"message":{"role":"user","content":"num type"}}"#,
            "\n",
            // content is a number
            r#"{"type":"message","message":{"role":"user","content":99}}"#,
            "\n",
            // Correct entry
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Correct"}}"#,
            "\n",
        );
        fs::write(session_dir.join("types.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "type mismatches should not cause errors");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(
            convs[0].messages.iter().any(|m| m.content == "Correct"),
            "should extract the correctly typed entry"
        );
    }

    #[test]
    fn edge_deeply_nested_json_does_not_stack_overflow() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        // serde_json has a recursion limit of 128; 200 levels will trigger parse error
        let mut nested = String::new();
        for _ in 0..200 {
            nested.push_str(r#"{"a":"#);
        }
        nested.push('1');
        for _ in 0..200 {
            nested.push('}');
        }

        let content = format!(
            "{}\n{}\n",
            nested,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"After nesting"}}"#
        );
        fs::write(session_dir.join("deep.jsonl"), &content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "deeply nested JSON should not cause stack overflow"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "After nesting");
    }

    #[test]
    fn edge_large_message_body_handled_without_oom() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let large_content = "x".repeat(1_000_000);
        let line = format!(
            r#"{{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{{"role":"user","content":"{}"}}}}"#,
            large_content
        );
        fs::write(session_dir.join("large.jsonl"), &line).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "large message body should not cause OOM");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn edge_null_bytes_embedded_in_content_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"before\u0000after"}}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Clean"}}"#,
            "\n"
        );
        fs::write(session_dir.join("null.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "null bytes in content should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(!convs[0].messages.is_empty());
    }

    #[test]
    fn edge_bom_marker_at_file_start_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF"); // UTF-8 BOM
        bytes.extend_from_slice(
            br#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"BOM line"}}"#,
        );
        bytes.push(b'\n');
        bytes.extend_from_slice(
            br#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Second"}}"#,
        );
        bytes.push(b'\n');
        fs::write(session_dir.join("bom.jsonl"), &bytes).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "BOM marker should not cause errors");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(
            !convs[0].messages.is_empty(),
            "should extract at least the second line after BOM"
        );
        assert!(
            convs[0].messages.iter().any(|m| m.content == "Second"),
            "second line should parse correctly regardless of BOM"
        );
    }

    #[test]
    fn edge_missing_message_field_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            // message type without message field
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z"}"#,
            "\n",
            // session_start without required fields
            r#"{"type":"session_start"}"#,
            "\n",
            // Valid message
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"user","content":"Has message"}}"#,
            "\n",
        );
        fs::write(session_dir.join("nomsg.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "missing message field should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Has message");
    }

    #[test]
    fn edge_empty_content_messages_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Has content"}}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":""}}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:02Z","message":{"role":"assistant","content":"   "}}"#,
            "\n",
        );
        fs::write(session_dir.join("empty-content.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "empty content should not cause errors");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            1,
            "empty content messages should be skipped"
        );
        assert_eq!(convs[0].messages[0].content, "Has content");
    }

    #[test]
    fn edge_unknown_entry_types_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            r#"{"type":"todo_state","tasks":[]}"#,
            "\n",
            r#"{"type":"tool_result","name":"bash","output":"ok"}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Real message"}}"#,
            "\n",
        );
        fs::write(session_dir.join("unknown.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "unknown entry types should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Real message");
    }

    #[test]
    fn edge_timestamp_parsing_variations() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            // ISO 8601 with milliseconds
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00.123Z","message":{"role":"user","content":"ms precision"}}"#,
            "\n",
            // ISO 8601 with timezone offset
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00+05:30","message":{"role":"user","content":"tz offset"}}"#,
            "\n",
            // Unix epoch milliseconds as number
            r#"{"type":"message","timestamp":1700000000000,"message":{"role":"user","content":"epoch millis"}}"#,
            "\n",
            // No timestamp
            r#"{"type":"message","message":{"role":"user","content":"no timestamp"}}"#,
            "\n",
            // Null timestamp
            r#"{"type":"message","timestamp":null,"message":{"role":"user","content":"null ts"}}"#,
            "\n",
        );
        fs::write(session_dir.join("timestamps.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "varied timestamp formats should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            5,
            "all 5 messages should be extracted regardless of timestamp format"
        );
        // Messages with valid timestamps should have created_at set
        assert!(convs[0].messages[0].created_at.is_some());
        assert!(convs[0].messages[1].created_at.is_some());
        assert!(convs[0].messages[2].created_at.is_some());
    }

    #[test]
    fn edge_timestamp_bounds_handle_out_of_order_events() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            r#"{"type":"message","timestamp":"2025-12-01T11:00:00Z","message":{"role":"assistant","content":"Later event first"}}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Earlier event second"}}"#,
            "\n",
        );
        fs::write(session_dir.join("out-of-order.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        let expected_start = conv.messages.iter().filter_map(|m| m.created_at).min();
        let expected_end = conv.messages.iter().filter_map(|m| m.created_at).max();

        assert_eq!(conv.started_at, expected_start);
        assert_eq!(conv.ended_at, expected_end);
        assert!(conv.ended_at >= conv.started_at);
    }

    #[test]
    fn edge_workspace_path_with_special_chars() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        // Workspace path with spaces and unicode
        let content = concat!(
            r#"{"type":"session_start","id":"sess-special","cwd":"/home/user/my project/src"}"#,
            "\n",
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Spaces path"}}"#,
            "\n",
        );
        fs::write(session_dir.join("special.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/my project/src"))
        );
    }

    #[test]
    fn edge_model_in_message_extracted_as_author() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let content = concat!(
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"assistant","content":"Response","model":"claude-opus-4-5"}}"#,
            "\n",
        );
        fs::write(session_dir.join("model.jsonl"), content).unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages[0].author,
            Some("claude-opus-4-5".to_string())
        );
    }

    #[test]
    fn edge_settings_file_malformed_ignored() {
        let dir = TempDir::new().unwrap();
        let storage = create_factory_storage(&dir);
        let session_dir = storage.join("-test");
        fs::create_dir_all(&session_dir).unwrap();

        let lines = vec![
            r#"{"type":"session_start","id":"sess-bad-settings","cwd":"/test"}"#,
            r#"{"type":"message","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello"}}"#,
        ];
        write_session_file(&storage, "-test", "sess-bad-settings", &lines);

        // Write malformed settings file
        let settings_path = session_dir.join("sess-bad-settings.settings.json");
        fs::write(&settings_path, "not valid json {{{").unwrap();

        let connector = FactoryConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "malformed settings file should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert!(
            convs[0].metadata["model"].is_null(),
            "model should be null when settings file is malformed"
        );
    }
}
