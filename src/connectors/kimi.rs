//! Connector for Kimi Code (Moonshot AI) session logs.
//!
//! Kimi Code stores sessions in JSONL files in two layouts:
//!
//! **Legacy** (`~/.kimi/`):
//! - `~/.kimi/sessions/<workspace-hash>/<session-uuid>/wire.jsonl`
//!
//! Each legacy line is a JSON object with `timestamp` and `message` fields.
//! Message types include: `TurnBegin`, `StepBegin`, `ContentPart`, `ToolCall`, etc.
//! Additional files in each legacy session directory:
//! - `context.jsonl` — context/conversation data
//! - `state.json` — session state
//!
//! **Modern** (Kimi Code 0.28+, `$KIMI_CODE_HOME`, default `~/.kimi-code/`):
//! - `~/.kimi-code/sessions/<workDirKey>/<sessionId>/state.json`
//! - `~/.kimi-code/sessions/<workDirKey>/<sessionId>/agents/<agentId>/wire.jsonl`
//!
//! Each modern line is a JSON object with a top-level `type` (`turn.prompt`,
//! `context.append_message`, `context.append_loop_event`, `llm.request`,
//! `usage.record`, ...) and an RFC3339 `time` field. `state.json` carries
//! `title`, `workDir`, `createdAt`, and `updatedAt`.

mod subagent;
mod usage;

use usage::StepUsage;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceGroupHooks,
};
use super::source_read::{GroupSnapshot, SourceFailures};
use super::utils::{
    excluded_scan_paths_from_env, path_is_excluded, read_capped, unwrap_skill_invocations,
};
use super::{
    Connector, file_modified_since, flatten_content, franken_detection_for_connector,
    parse_timestamp,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

/// Parse a Kimi timestamp, which may be a floating-point epoch seconds value.
/// Falls through to the standard `parse_timestamp` for other formats.
fn parse_kimi_timestamp(val: &Value) -> Option<i64> {
    // Kimi uses floating-point seconds (e.g., 1772857971.158032)
    if let Some(f) = val.as_f64() {
        if f.is_finite() && f > 0.0 {
            #[allow(clippy::cast_possible_truncation)]
            let ms = if f < 100_000_000_000.0 {
                (f * 1000.0).round() as i64
            } else {
                f.round() as i64
            };
            return Some(ms);
        }
    }
    parse_timestamp(val)
}

pub struct KimiConnector;

/// One selected transcript and the only optional metadata it may consume.
struct KimiSource {
    root: ScanRoot,
    wire_path: PathBuf,
    state_path: Option<PathBuf>,
}

impl Default for KimiConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl KimiConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// All candidate Kimi sessions roots in priority order.
    ///
    /// `$KIMI_CODE_HOME/sessions` (when the env var is set) is probed first,
    /// then the modern default `~/.kimi-code/sessions`, then the legacy
    /// `~/.kimi/sessions`.
    fn kimi_session_roots() -> Vec<PathBuf> {
        Self::kimi_session_roots_from(
            super::utils::env_path_nonempty("KIMI_CODE_HOME"),
            dirs::home_dir().as_deref(),
        )
    }

    /// Pure candidate-root derivation shared by [`Self::kimi_session_roots`],
    /// split out so env-driven resolution can be unit-tested without mutating
    /// process environment (`std::env::set_var` is `unsafe` and forbidden at
    /// the crate level).
    fn kimi_session_roots_from(
        override_home: Option<PathBuf>,
        home: Option<&Path>,
    ) -> Vec<PathBuf> {
        // An explicit KIMI_CODE_HOME pins the home and suppresses the
        // built-in defaults — matching both the detection registry's
        // env_override_roots semantics and the sibling pi_agent connector's
        // PI_CODING_AGENT_DIR contract, so detect() and scan() cannot
        // disagree about which trees exist (fresh-eyes finding, cass#351).
        if let Some(env_home) = override_home {
            return vec![env_home.join("sessions")];
        }
        let mut out = Vec::new();
        if let Some(home) = home {
            out.push(home.join(".kimi-code").join("sessions"));
            out.push(home.join(".kimi").join("sessions"));
        }
        out
    }

    /// Check whether a path looks like Kimi session storage.
    ///
    /// Uses component-window matching (not substring matching) so `.kimi`
    /// and `.kimi-code` are matched as whole path segments: either a
    /// `.kimi/sessions` / `.kimi-code/sessions` pair anywhere in the path,
    /// or a path whose final component is the `.kimi` / `.kimi-code` home
    /// itself.
    fn looks_like_kimi_storage(path: &Path) -> bool {
        let segments: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();

        // <...>/.kimi/sessions/<...> or <...>/.kimi-code/sessions/<...>
        if segments
            .windows(2)
            .any(|pair| (pair[0] == ".kimi" || pair[0] == ".kimi-code") && pair[1] == "sessions")
        {
            return true;
        }

        // The directory itself is a `.kimi` / `.kimi-code` home.
        segments
            .last()
            .is_some_and(|s| s == ".kimi" || s == ".kimi-code")
    }

    fn is_state_event(path: &Path) -> bool {
        !path.is_dir() && path.file_name().is_some_and(|name| name == "state.json")
    }

    fn is_wire_event(path: &Path) -> bool {
        !path.is_dir() && path.file_name().is_some_and(|name| name == "wire.jsonl")
    }

    fn append_kimi_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        // Keep exact file events narrow, including a deleted state.json. Its
        // owning transcript(s) are selected below without scanning siblings.
        if Self::is_wire_event(base) || Self::is_state_event(base) {
            roots.push(base.to_path_buf());
            return;
        }

        if base
            .file_name()
            .is_some_and(|name| name == ".kimi" || name == ".kimi-code")
        {
            roots.push(base.join("sessions"));
            return;
        }

        if Self::looks_like_kimi_storage(base) {
            roots.push(base.to_path_buf());
            return;
        }

        let mut found_child = false;
        for child in [".kimi-code", ".kimi"] {
            let candidate = base.join(child).join("sessions");
            if candidate.exists() {
                roots.push(candidate);
                found_child = true;
            }
        }
        if found_child {
            return;
        }

        // Relocated homes, sessions containers, and individual sessions remain
        // usable without a literal .kimi / .kimi-code ancestor.
        if base.join("sessions").is_dir() {
            roots.push(base.join("sessions"));
        } else if base.file_name().is_some_and(|name| name == "sessions")
            || base.join("wire.jsonl").is_file()
            || base.join("agents").is_dir()
            || base.join("subagents").is_dir()
        {
            roots.push(base.to_path_buf());
        }
    }

    /// A state event belongs to one session and its directly persisted agents.
    /// Never recurse into sibling or nested sessions.
    fn state_event_wires(path: &Path) -> Vec<PathBuf> {
        let Some(session) = path.parent() else {
            return Vec::new();
        };
        // Match normal WalkDir traversal: an explicitly selected session
        // alias is usable, but nested symlink files/directories are not followed.
        let is_regular_file =
            |path: &Path| fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file());
        let mut out = Vec::new();
        let legacy = session.join("wire.jsonl");
        if is_regular_file(&legacy) {
            out.push(legacy);
        }
        for container in ["agents", "subagents"] {
            let agents = session.join(container);
            if fs::symlink_metadata(&agents).is_ok_and(|metadata| metadata.is_dir()) {
                for agent in fs::read_dir(agents).into_iter().flatten().flatten() {
                    if !agent.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                        continue;
                    }
                    let wire = agent.path().join("wire.jsonl");
                    if is_regular_file(&wire) {
                        out.push(wire);
                    }
                }
            }
        }
        let state_identity = source_identity(path);
        out.retain(|wire| {
            state_path_for_wire(wire).is_some_and(|state| source_identity(&state) == state_identity)
        });
        out.sort();
        out
    }

    /// Find wire logs while preserving exact-file and metadata-event scope.
    fn wire_files(root: &Path) -> Vec<PathBuf> {
        if Self::is_state_event(root) {
            return Self::state_event_wires(root);
        }
        let mut out = Vec::new();
        for entry in WalkDir::new(root).into_iter().flatten() {
            if entry.file_type().is_file() && entry.file_name() == "wire.jsonl" {
                out.push(entry.path().to_path_buf());
            }
        }
        out.sort();
        out
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        if ctx.use_default_detection() {
            let mut candidates = Vec::new();
            Self::append_kimi_roots(&mut candidates, &ctx.data_dir);
            if candidates.is_empty() {
                candidates = Self::kimi_session_roots();
            }
            roots.extend(candidates.into_iter().map(ScanRoot::local));
        } else {
            for scan_root in &ctx.scan_roots {
                let mut mirrored = false;
                for store in [&[".kimi-code", "sessions"][..], &[".kimi", "sessions"][..]] {
                    if let Some(path) = scan_root.mirrored_store(store) {
                        let mut root = scan_root.with_path(path);
                        root.mirrored_source_path
                            .clone_from(&scan_root.mirrored_source_path);
                        roots.push(root);
                        mirrored = true;
                    }
                }
                if mirrored
                    || (scan_root.origin.is_remote() && scan_root.mirrored_source_path.is_some())
                {
                    continue;
                }
                let mut candidates = Vec::new();
                Self::append_kimi_roots(&mut candidates, &scan_root.path);
                roots.extend(candidates.into_iter().map(|path| scan_root.with_path(path)));
            }
        }

        // Resolve ownership before freshness: a narrower source keeps its
        // origin and workspace mapping even when a broad root overlaps it.
        roots.sort_by_cached_key(|root| {
            (
                std::cmp::Reverse(source_identity(&root.path).components().count()),
                root.path.clone(),
            )
        });
        let mut seen = HashSet::new();
        roots.retain(|root| seen.insert(source_identity(&root.path)));
        roots
    }

    fn selected_sources(ctx: &ScanContext, excluded_paths: &[PathBuf]) -> Vec<KimiSource> {
        let roots = Self::source_roots(ctx);
        let state_events: HashSet<_> = roots
            .iter()
            .filter(|root| {
                Self::is_state_event(&root.path) && !path_is_excluded(&root.path, excluded_paths)
            })
            .map(|root| source_identity(&root.path))
            .collect();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for root in roots {
            if path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            for wire_path in Self::wire_files(&root.path) {
                if path_is_excluded(&wire_path, excluded_paths)
                    || !seen.insert(source_identity(&wire_path))
                {
                    continue;
                }
                let candidate = state_path_for_wire(&wire_path);
                let state_event = candidate.as_ref().is_some_and(|path| {
                    state_is_in_scope(&root, path) && state_events.contains(&source_identity(path))
                });
                let state_path = candidate.filter(|path| {
                    !path_is_excluded(path, excluded_paths)
                        && state_is_in_scope(&root, path)
                        && path.is_file()
                });
                if !state_event
                    && !file_modified_since(&wire_path, ctx.since_ts)
                    && !state_path
                        .as_ref()
                        .is_some_and(|path| file_modified_since(path, ctx.since_ts))
                {
                    continue;
                }
                out.push(KimiSource {
                    root: root.clone(),
                    wire_path,
                    state_path,
                });
            }
        }
        out
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        let mut seen_state = HashSet::new();
        for source in Self::selected_sources(ctx, &excluded_paths) {
            out.push(
                DiscoveredSourceFile::new(
                    "kimi",
                    &source.root,
                    source.wire_path,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata(),
            );
            if let Some(state) = source.state_path
                && seen_state.insert(source_identity(&state))
            {
                out.push(
                    DiscoveredSourceFile::new(
                        "kimi",
                        &source.root,
                        state,
                        DiscoveredSourceRole::MetadataSidecar,
                        false,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        Ok(out)
    }
}

impl Connector for KimiConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("kimi").unwrap_or_else(DetectionResult::not_found)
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
        self.scan_with_source_groups(ctx, &mut SourceGroupHooks::default(), on_conversation)
    }

    fn supports_source_groups(&self) -> bool {
        true
    }

    fn scan_with_source_groups(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceGroupHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut failures = SourceFailures::default();
        for source in Self::selected_sources(ctx, &excluded_paths) {
            let snapshot = GroupSnapshot::transcript(
                "kimi",
                &source.root,
                &source.wire_path,
                source.state_path.as_deref(),
            );
            let missing_state = state_path_for_wire(&source.wire_path).filter(|path| {
                source.state_path.is_none()
                    && !path_is_excluded(path, &excluded_paths)
                    && state_is_in_scope(&source.root, path)
            });
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    ctx.tick();
                    failures.record(&source.wire_path, error);
                    continue;
                }
            };
            let check = || snapshot.check_with_missing(missing_state.as_deref());
            if !hooks.should_scan(&snapshot.group) {
                if let Err(error) = check() {
                    failures.record(&source.wire_path, error);
                }
                continue;
            }
            ctx.tick();
            let parsed = check()
                .and_then(|()| {
                    let state = read_kimi_state(source.state_path.as_deref())?;
                    modern_wire_layout(&source.wire_path).map_or_else(
                        || parse_kimi_session(&source.wire_path, state.as_ref()),
                        |layout| {
                            parse_kimi_code_session(&source.wire_path, &layout, state.as_ref())
                        },
                    )
                })
                .and_then(|conversation| {
                    check()?;
                    Ok(conversation)
                });
            match parsed {
                Ok(Some(mut conversation)) => {
                    subagent::apply_mirror_identity(&source.root, &mut conversation);
                    source.root.apply_workspace_rewrite(&mut conversation);
                    on_conversation(conversation)?;
                    match check() {
                        Ok(()) => hooks.complete(&snapshot.group, 1)?,
                        Err(error) => failures.record(&source.wire_path, error),
                    }
                }
                Ok(None) => {}
                Err(error) => failures.record(&source.wire_path, error),
            }
        }
        failures.finish("kimi")
    }

    fn supports_source_boundaries(&self) -> bool {
        // state.json may first appear after a wire log was indexed. Existing
        // receipts cannot represent that absence, and modern agents share the
        // state file. Use the conservative streaming fallback so an unchanged
        // wire receipt cannot hide metadata creation, updates, or file events.
        false
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

fn source_identity(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        // A deleted state-file event still shares the identity of an existing
        // parent directory, including when that parent is a symlink alias.
        path.parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .zip(path.file_name())
            .map_or_else(|| path.to_path_buf(), |(parent, name)| parent.join(name))
    })
}

/// Qualified mirrors may only consume metadata copied with their provider
/// scope. An agents/subagents subtree never owns the parent's state.json.
fn state_is_in_scope(root: &ScanRoot, path: &Path) -> bool {
    let Some(source) = root.mirrored_source_path.as_deref() else {
        return true;
    };
    let components: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if components.windows(2).enumerate().any(|(index, pair)| {
        matches!(pair[0], ".kimi" | ".kimi-code")
            && pair[1] == "sessions"
            && matches!(
                components.get(index + 4).copied(),
                Some("agents" | "subagents")
            )
    }) {
        return false;
    }
    source_identity(path).starts_with(source_identity(&root.path))
}

fn state_path_for_wire(wire_path: &Path) -> Option<PathBuf> {
    modern_wire_layout(wire_path).map_or_else(
        || {
            subagent::Layout::of(wire_path).map_or_else(
                || wire_path.parent().map(|parent| parent.join("state.json")),
                |layout| Some(layout.session_root.join("state.json")),
            )
        },
        |layout| Some(layout.session_root.join("state.json")),
    )
}

/// Read only the metadata admitted by source selection. An excluded sidecar
/// never reaches this function, including through legacy workspace inference.
fn read_kimi_state(path: Option<&Path>) -> Result<Option<Value>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let contents = match read_capped(path) {
        // Preserve tolerance for malformed metadata while exposing I/O loss.
        Err(error)
            if error
                .get_ref()
                .is_some_and(|cause| cause.is::<std::str::Utf8Error>()) =>
        {
            None
        }
        result => result.with_context(|| format!("read Kimi state {}", path.display()))?,
    };
    Ok(contents.and_then(|raw| serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()))
}

fn update_time_bounds(started_at: &mut Option<i64>, ended_at: &mut Option<i64>, ts: Option<i64>) {
    if let Some(ts) = ts {
        *started_at = Some(started_at.map_or(ts, |curr| curr.min(ts)));
        *ended_at = Some(ended_at.map_or(ts, |curr| curr.max(ts)));
    }
}

/// Infer workspace from the selected legacy session metadata.
fn infer_workspace(state: Option<&Value>) -> Option<PathBuf> {
    let state = state?;
    ["cwd", "workspace", "workspacePath", "projectPath"]
        .iter()
        .find_map(|key| {
            state
                .get(*key)
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        })
}

/// Infer session UUID from the directory structure.
/// Path pattern: `~/.kimi/sessions/<workspace-hash>/<session-uuid>/wire.jsonl`
fn infer_session_id(wire_path: &Path) -> Option<String> {
    wire_path
        .parent()?
        .file_name()
        .and_then(|n| n.to_str())
        .map(String::from)
}

/// Extract text content from a Kimi `ContentPart` payload.
fn extract_content_part_text(payload: &Value) -> String {
    // Try payload.content (string or array)
    if let Some(content) = payload.get("content") {
        let text = flatten_content(content);
        if !text.is_empty() {
            return text;
        }
    }

    // Try payload.text
    if let Some(text) = payload.get("text").and_then(|v| v.as_str()) {
        if !text.is_empty() {
            return text.to_string();
        }
    }

    // Try payload.value
    if let Some(text) = payload.get("value").and_then(|v| v.as_str()) {
        if !text.is_empty() {
            return text.to_string();
        }
    }

    String::new()
}

fn legacy_tool_call(payload: &Value) -> (String, Vec<NormalizedInvocation>) {
    let name = payload
        .pointer("/function/name")
        .and_then(Value::as_str)
        .or_else(|| payload["name"].as_str())
        .or_else(|| payload["toolName"].as_str())
        .unwrap_or("unknown");
    let arguments = if let Some(args) = payload.pointer("/function/arguments") {
        match args {
            Value::Null => None,
            Value::String(raw) => Some(serde_json::from_str(raw).unwrap_or_else(|_| args.clone())),
            value => Some(value.clone()),
        }
    } else {
        payload
            .get("input")
            .or_else(|| payload.get("arguments"))
            .or_else(|| payload.get("parameters"))
            .cloned()
    };
    let description = arguments.as_ref().and_then(|args| {
        ["description", "file_path", "path", "command"]
            .iter()
            .find_map(|key| args.get(*key).and_then(Value::as_str))
            .or_else(|| args.as_str())
    });
    let content = match description {
        Some(text) if !text.is_empty() => format!("[Tool: {name} - {text}]"),
        _ => format!("[Tool: {name}]"),
    };
    let mut calls = Vec::new();
    if !payload.is_null() {
        calls.push(NormalizedInvocation {
            kind: "tool".to_owned(),
            name: name.to_owned(),
            raw_name: None,
            call_id: payload["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            arguments,
        });
        unwrap_skill_invocations(&mut calls);
    }
    (content, calls)
}

/// The Python CLI recorder writes merged content and tool calls. Requests,
/// approvals and orphaned argument fragments are not independent actions.
fn legacy_wire_message(mut record: Value, created_at: Option<i64>) -> Option<NormalizedMessage> {
    let envelope = record.get("message")?;
    let kind = envelope.get("type")?.as_str()?;
    let payload = &envelope["payload"];
    let mut author = None;
    let mut invocations = Vec::new();
    let mut projected_payload = None;
    let (role, content) = match kind {
        "TurnBegin" | "SteerInput" if payload.get("user_input").is_some() => {
            // Media input can carry a full inline data URL. Preserve its text
            // without retaining a duplicate of every attachment in extra.
            projected_payload = Some(serde_json::json!({}));
            ("user", flatten_content(&payload["user_input"]))
        }
        "TurnBegin" => {
            let role = if matches!(payload["role"].as_str(), Some("human" | "user")) {
                "user"
            } else {
                "assistant"
            };
            (role, extract_content_part_text(payload))
        }
        "ContentPart" if payload["type"] == "think" => {
            let text = payload["think"]
                .as_str()
                .or_else(|| payload["text"].as_str())?;
            author = Some("reasoning".to_owned());
            projected_payload = Some(serde_json::json!({"type":"think"}));
            ("assistant", text.to_owned())
        }
        "ContentPart" => ("assistant", extract_content_part_text(payload)),
        "ToolCall" => {
            let (content, calls) = legacy_tool_call(payload);
            invocations = calls;
            ("assistant", content)
        }
        "ToolResult" => {
            let result = payload.get("return_value")?;
            let mut text = flatten_content(&result["output"]);
            let message = result["message"].as_str().unwrap_or_default();
            if !message.trim().is_empty() && message.trim() != text.trim() {
                if !text.trim().is_empty() {
                    text.push('\n');
                }
                text.push_str(message);
            }
            // Display blocks and extras can duplicate output or embed media.
            projected_payload = Some(serde_json::json!({
                "tool_call_id": payload["tool_call_id"],
                "return_value": {"is_error": result["is_error"]},
            }));
            ("tool", text)
        }
        _ => return None,
    };
    if content.trim().is_empty() {
        return None;
    }
    if let Some(payload) = projected_payload {
        record["message"]["payload"] = payload;
    }
    if !invocations.is_empty() {
        let cass = &mut record["cass"];
        if cass.is_null() || cass.is_object() {
            cass["tool_call_count"] = Value::from(invocations.len());
        }
    }
    Some(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author,
        created_at,
        content,
        extra: record,
        invocations,
        snippets: Vec::new(),
    })
}

/// Parse a Kimi wire.jsonl session file into a `NormalizedConversation`.
fn parse_kimi_session(
    path: &Path,
    state: Option<&Value>,
) -> Result<Option<NormalizedConversation>> {
    let file =
        fs::File::open(path).with_context(|| format!("open kimi wire file {}", path.display()))?;
    parse_kimi_session_reader(path, std::io::BufReader::new(file), state)
}

fn parse_kimi_session_reader(
    path: &Path,
    reader: impl BufRead,
    state: Option<&Value>,
) -> Result<Option<NormalizedConversation>> {
    let mut transcript = subagent::Transcript::default();
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;

    for (line_number, line_res) in JsonlLines::new(reader).enumerate() {
        let line = line_res.with_context(|| format!("read kimi wire file {}", path.display()))?;

        if line.trim().is_empty() {
            continue;
        }

        // Strip a UTF-8 BOM so the first record is not silently lost.
        let Ok(val) = serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) else {
            continue;
        };

        // Parse timestamp (floating-point seconds or ISO string)
        let created = val.get("timestamp").and_then(parse_kimi_timestamp);
        update_time_bounds(&mut started_at, &mut ended_at, created);

        transcript.push(val, created, path, line_number.saturating_add(1));
    }

    let mut messages = transcript.finish();
    crate::types::reindex_messages(&mut messages);

    if messages.is_empty() {
        return Ok(None);
    }

    let child = subagent::Layout::of(path);
    let session_id = child.as_ref().map_or_else(
        || infer_session_id(path),
        |layout| Some(layout.session_id.clone()),
    );
    let external_id = child
        .as_ref()
        .map_or_else(|| session_id.clone(), |layout| Some(layout.external_id()));
    let workspace = infer_workspace(state);

    let first_user = messages
        .iter()
        .find(|m| {
            m.role == "user"
                && m.extra.pointer("/cass/subagent/relayed") != Some(&Value::Bool(true))
        })
        .or_else(|| messages.iter().find(|m| m.role == "user"));
    let title = first_user.map(|m| {
        m.content
            .lines()
            .next()
            .unwrap_or(&m.content)
            .chars()
            .take(100)
            .collect::<String>()
    });

    let mut metadata = serde_json::json!({"source": "kimi", "sessionId": session_id});
    if let Some(child) = child {
        metadata["agentId"] = Value::from(child.agent_id);
        metadata["source_format"] = Value::from("kimi_python_subagent");
    }
    Ok(Some(NormalizedConversation {
        agent_slug: "kimi".into(),
        external_id,
        title,
        workspace,
        source_path: path.to_path_buf(),
        started_at,
        ended_at,
        metadata,
        messages,
    }))
}

// ---------------------------------------------------------------------------
// Modern Kimi Code (0.28+) layout
// ---------------------------------------------------------------------------

/// Placement of a modern Kimi Code wire file:
/// `<sessions>/<workDirKey>/<sessionId>/agents/<agentId>/wire.jsonl`.
struct ModernWireLayout {
    /// The `<sessionId>` directory (holds `state.json` and `agents/`).
    session_root: PathBuf,
    session_id: String,
    agent_id: String,
}

impl ModernWireLayout {
    /// Stable conversation identifier. The main agent owns the plain session
    /// id; sub-agents are suffixed so two agents of one session never collide
    /// (and two sessions' `main` agent dirs never collapse to `"main"`).
    fn external_id(&self) -> String {
        if self.agent_id == "main" {
            self.session_id.clone()
        } else {
            format!("{}:{}", self.session_id, self.agent_id)
        }
    }
}

/// Classify a wire file as modern-layout when it lives in
/// `<sessionId>/agents/<agentId>/wire.jsonl`. Returns `None` for the legacy
/// `<sessionId>/wire.jsonl` layout.
fn modern_wire_layout(wire_path: &Path) -> Option<ModernWireLayout> {
    // wire_dir is `agents/<agentId>`; its parent must be the `agents` dir.
    let wire_dir = wire_path.parent()?;
    let agents_dir = wire_dir.parent()?;
    if agents_dir.file_name()? != "agents" {
        return None;
    }
    let session_root = agents_dir.parent()?;
    let session_id = session_root.file_name()?.to_str()?.to_string();
    let agent_id = wire_dir.file_name()?.to_str()?.to_string();
    Some(ModernWireLayout {
        session_root: session_root.to_path_buf(),
        session_id,
        agent_id,
    })
}

/// Session-level metadata parsed from a modern session's `state.json`.
#[derive(Default)]
struct KimiCodeState {
    title: Option<String>,
    workspace: Option<PathBuf>,
    created_at: Option<i64>,
    updated_at: Option<i64>,
}

/// Project selected metadata; missing, malformed, or excluded state leaves the
/// wire log usable without opening an unadmitted sidecar from inside a parser.
fn parse_kimi_code_state(state: Option<&Value>) -> KimiCodeState {
    let Some(val) = state else {
        return KimiCodeState::default();
    };
    KimiCodeState {
        title: val
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from),
        workspace: val
            .get("workDir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
        created_at: val.get("createdAt").and_then(parse_timestamp),
        updated_at: val.get("updatedAt").and_then(parse_timestamp),
    }
}

/// Render a modern `tool.call` loop event in the same `[Tool: ...]` style as
/// the Python wire reader.
fn extract_kimi_code_tool_call_text(event: &Value) -> String {
    let tool_name = event
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown");

    let desc = event
        .get("args")
        .and_then(|args| {
            args.get("description")
                .or_else(|| args.get("file_path"))
                .or_else(|| args.get("path"))
                .or_else(|| args.get("command"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");

    if desc.is_empty() {
        format!("[Tool: {tool_name}]")
    } else {
        format!("[Tool: {tool_name} - {desc}]")
    }
}

/// Extract result text from a modern `tool.result` loop event.
fn extract_kimi_code_tool_result_text(event: &Value) -> String {
    let Some(result) = event.get("result") else {
        return String::new();
    };
    if let Some(s) = result.as_str() {
        return s.to_string();
    }
    if let Some(output) = result.get("output") {
        let text = flatten_content(output);
        if !text.is_empty() {
            return text;
        }
    }
    flatten_content(result)
}

/// Fold a `tool.result` onto the originating `tool.call` message (matched by
/// `toolCallId`), storing the payload under `extra.cass.tool_result` like the
/// openhands connector does for observations.
fn attach_tool_result_to_call(
    messages: &mut [NormalizedMessage],
    call_index_by_id: &HashMap<String, usize>,
    tool_call_id: &str,
    result_text: &str,
    is_error: bool,
) -> bool {
    let Some(&idx) = call_index_by_id.get(tool_call_id) else {
        return false;
    };
    let Some(message) = messages.get_mut(idx) else {
        return false;
    };

    // First result wins: a duplicate toolCallId (or a repeated result for
    // the same call) must not silently clobber the recorded output — the
    // caller emits the extra result as a standalone tool message instead.
    if message
        .extra
        .pointer("/cass/tool_result")
        .is_some_and(|existing| !existing.is_null())
    {
        return false;
    }

    if !message.extra.is_object() {
        message.extra = Value::Object(serde_json::Map::new());
    }
    if let Some(extra) = message.extra.as_object_mut() {
        let cass = extra
            .entry("cass".to_string())
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !cass.is_object() {
            *cass = Value::Object(serde_json::Map::new());
        }
        if let Some(cass_obj) = cass.as_object_mut() {
            let mut result = serde_json::Map::new();
            result.insert(
                "content".to_string(),
                Value::String(result_text.to_string()),
            );
            result.insert("is_error".to_string(), Value::Bool(is_error));
            cass_obj.insert("tool_result".to_string(), Value::Object(result));
        }
    }
    true
}

/// A `turn.prompt` awaiting its `context.append_message` echo: prompt text,
/// timestamp, and the raw wire line.
type PendingPrompt = (String, Option<i64>, Value);

/// Emit an un-matched pending `turn.prompt` as a user message.
fn flush_pending_prompt(
    messages: &mut Vec<NormalizedMessage>,
    pending: &mut Option<PendingPrompt>,
) {
    if let Some((text, created, raw)) = pending.take() {
        messages.push(NormalizedMessage {
            idx: 0,
            role: "user".to_string(),
            author: None,
            created_at: created,
            content: text,
            extra: raw,
            invocations: Vec::new(),
            snippets: Vec::new(),
        });
    }
}

/// Parse a modern Kimi Code wire.jsonl (one JSON event per line, RFC3339
/// timestamps in top-level `time`) into a `NormalizedConversation`.
///
/// Tolerance matches the legacy parser: invalid UTF-8, blank, and malformed
/// lines are skipped; an I/O error fails the entire source rather than
/// returning an incomplete prefix. No renderable messages yields `Ok(None)`.
fn parse_kimi_code_session(
    path: &Path,
    layout: &ModernWireLayout,
    state: Option<&Value>,
) -> Result<Option<NormalizedConversation>> {
    let file =
        fs::File::open(path).with_context(|| format!("open kimi wire file {}", path.display()))?;
    parse_kimi_code_session_reader(path, layout, std::io::BufReader::new(file), state)
}

#[allow(clippy::too_many_lines)]
fn parse_kimi_code_session_reader(
    path: &Path,
    layout: &ModernWireLayout,
    reader: impl BufRead,
    state: Option<&Value>,
) -> Result<Option<NormalizedConversation>> {
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut started_at: Option<i64> = None;
    let mut ended_at: Option<i64> = None;
    // A turn.prompt is held back until the next event: the user prompt is
    // usually echoed as a context.append_message with identical text, and the
    // pair must collapse into a single user message.
    let mut pending_prompt: Option<PendingPrompt> = None;
    // toolCallId -> index of the message carrying that tool.call invocation.
    let mut call_index_by_id: HashMap<String, usize> = HashMap::new();
    let mut step = StepUsage::default();
    let mut active_model: Option<String> = None;

    for line_res in JsonlLines::new(reader) {
        let line = line_res.with_context(|| format!("read kimi wire file {}", path.display()))?;

        if line.trim().is_empty() {
            continue;
        }

        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        let created = val.get("time").and_then(parse_kimi_timestamp);
        update_time_bounds(&mut started_at, &mut ended_at, created);

        let top_type = val.get("type").and_then(Value::as_str).unwrap_or_default();

        match top_type {
            "turn.ended" => step.finish(&mut messages),
            "turn.prompt" => {
                step.finish(&mut messages);
                // Two prompts in a row: the first was never echoed, emit it.
                flush_pending_prompt(&mut messages, &mut pending_prompt);
                let text = val.get("input").map(flatten_content).unwrap_or_default();
                if !text.trim().is_empty() {
                    pending_prompt = Some((text, created, val));
                }
            }
            "context.append_message" => {
                let message = val.get("message");
                let role = message
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or("assistant")
                    .to_string();
                let text = message
                    .and_then(|m| m.get("content"))
                    .map(flatten_content)
                    .unwrap_or_default();

                if matches!(role.as_str(), "user" | "human") {
                    step.finish(&mut messages);
                }

                // The echo of the held-back turn.prompt: emit exactly once.
                // "user" and "human" are both user-role spellings in the
                // wild, and prompt/echo text can differ by surrounding
                // whitespace (multi-part inputs join with '\n'), so compare
                // trimmed.
                if matches!(role.as_str(), "user" | "human")
                    && pending_prompt
                        .as_ref()
                        .is_some_and(|(pending_text, _, _)| pending_text.trim() == text.trim())
                {
                    flush_pending_prompt(&mut messages, &mut pending_prompt);
                    continue;
                }

                flush_pending_prompt(&mut messages, &mut pending_prompt);
                if !text.trim().is_empty() {
                    messages.push(NormalizedMessage {
                        idx: 0,
                        role,
                        author: None,
                        created_at: created,
                        content: text,
                        extra: val,
                        invocations: Vec::new(),
                        snippets: Vec::new(),
                    });
                }
            }
            "context.append_loop_event" => {
                let Some(event) = val.get("event") else {
                    continue;
                };
                let event_type = event
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                // Bookkeeping loop events can arrive between a turn.prompt
                // and its context.append_message echo; only content-bearing
                // events force the pending prompt out (in order, ahead of
                // the assistant content).
                if !matches!(event_type, "step.begin" | "step.end") {
                    flush_pending_prompt(&mut messages, &mut pending_prompt);
                }

                match event_type {
                    "step.begin" => step.finish(&mut messages),
                    "step.end" => {
                        if let Some(usage) = event.get("usage") {
                            step.record(usage, active_model.as_deref());
                        }
                    }
                    "content.part" => {
                        let part = event.get("part");
                        let part_type = part
                            .and_then(|p| p.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or("text");
                        let text = part
                            .and_then(|p| p.get("text"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if text.trim().is_empty() {
                            continue;
                        }
                        let content = text.to_string();
                        let author = (part_type == "think").then(|| "reasoning".to_string());
                        let mut extra = val;
                        if let Some(ref model) = active_model {
                            if let Some(obj) = extra.as_object_mut() {
                                let cass = obj
                                    .entry("cass")
                                    .or_insert_with(|| Value::Object(serde_json::Map::new()));
                                if let Some(cass_obj) = cass.as_object_mut() {
                                    cass_obj
                                        .entry("model".to_string())
                                        .or_insert_with(|| Value::String(model.clone()));
                                }
                            }
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "assistant".to_string(),
                            author,
                            created_at: created,
                            content,
                            extra,
                            invocations: Vec::new(),
                            snippets: Vec::new(),
                        });
                    }
                    "tool.call" => {
                        let tool_name = event
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let call_id = event
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .map(String::from);
                        let content = extract_kimi_code_tool_call_text(event);
                        let mut invocations = vec![crate::types::NormalizedInvocation {
                            kind: "tool".to_string(),
                            name: tool_name.to_string(),
                            raw_name: None,
                            call_id: call_id.clone(),
                            arguments: event.get("args").cloned(),
                        }];
                        unwrap_skill_invocations(&mut invocations);
                        if let Some(id) = call_id {
                            call_index_by_id.insert(id, messages.len());
                        }
                        let mut extra = val;
                        if let Some(obj) = extra.as_object_mut() {
                            let cass = obj
                                .entry("cass")
                                .or_insert_with(|| Value::Object(serde_json::Map::new()));
                            if let Some(cass_obj) = cass.as_object_mut() {
                                cass_obj.insert(
                                    "tool_call_count".to_string(),
                                    Value::from(invocations.len()),
                                );
                                if let Some(ref model) = active_model {
                                    cass_obj
                                        .entry("model".to_string())
                                        .or_insert_with(|| Value::String(model.clone()));
                                }
                            }
                        }
                        messages.push(NormalizedMessage {
                            idx: 0,
                            role: "assistant".to_string(),
                            author: None,
                            created_at: created,
                            content,
                            extra,
                            invocations,
                            snippets: Vec::new(),
                        });
                    }
                    "tool.result" => {
                        let Some(tool_call_id) = event.get("toolCallId").and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let result_text = extract_kimi_code_tool_result_text(event);
                        if result_text.trim().is_empty() {
                            continue;
                        }
                        let is_error = event
                            .pointer("/result/error")
                            .is_some_and(|err| !err.is_null());
                        if !attach_tool_result_to_call(
                            &mut messages,
                            &call_index_by_id,
                            tool_call_id,
                            &result_text,
                            is_error,
                        ) {
                            // Out-of-order result, duplicate toolCallId, or a
                            // call whose slot already holds a result: emit as
                            // a standalone tool message instead of dropping
                            // real output (fresh-eyes finding, cass#351).
                            messages.push(NormalizedMessage {
                                idx: 0,
                                role: "tool".to_string(),
                                author: None,
                                created_at: created,
                                content: format!("[Tool result: {tool_call_id}] {result_text}"),
                                extra: val,
                                invocations: Vec::new(),
                                snippets: Vec::new(),
                            });
                        }
                    }
                    // step.begin / step.end and unknown loop events carry no
                    // renderable content.
                    _ => {}
                }
            }
            // llm.request, usage.record, and unknown top-level types are
            // bookkeeping and can legitimately arrive between a turn.prompt
            // and its context.append_message echo — the pending prompt must
            // survive them or the dedup only works under strict adjacency
            // and the prompt duplicates (fresh-eyes finding, cass#351).
            "llm.request" => {
                if let Some(model) = val
                    .get("model")
                    .or_else(|| val.pointer("/request/model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    active_model = Some(model.to_string());
                }
            }
            "usage.record" => {
                if val
                    .get("usageScope")
                    .and_then(Value::as_str)
                    .is_some_and(|scope| scope != "turn")
                {
                    continue;
                }
                let block = val.get("usage").unwrap_or(&val);
                let record_model = val
                    .get("model")
                    .or_else(|| block.get("model"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(String::from);
                if let Some(ref model) = record_model {
                    active_model = Some(model.clone());
                }
                if step.record(block, active_model.as_deref()) {
                    continue;
                }
                // Compatibility with older snake_case records whose cache
                // counts have no declared additive/subset semantics.
                let field = |key: &str| {
                    block.get(key).and_then(Value::as_i64).or_else(|| {
                        block
                            .pointer(&format!("/tokens/{key}"))
                            .and_then(Value::as_i64)
                    })
                };
                let input_tokens = field("input_tokens");
                let output_tokens = field("output_tokens");
                if input_tokens.is_none() && output_tokens.is_none() {
                    continue;
                }
                let mut usage = serde_json::Map::new();
                if let Some(input) = input_tokens {
                    usage.insert("input_tokens".to_string(), Value::from(input));
                }
                if let Some(output) = output_tokens {
                    usage.insert("output_tokens".to_string(), Value::from(output));
                }
                if let Some(model) = record_model.as_ref().or(active_model.as_ref()) {
                    usage.insert("model".to_string(), Value::String(model.clone()));
                }
                // Cache-field semantics are unpublished for Kimi; preserve
                // alternate spellings VERBATIM rather than remapping onto
                // `cache_read_tokens`, whose additive-total contract would
                // be wrong if the source's input_tokens already includes
                // cached tokens.
                for cache_key in ["cached_input_tokens", "cache_read_tokens"] {
                    if let Some(cache) = field(cache_key) {
                        usage.insert(cache_key.to_string(), Value::from(cache));
                    }
                }
                usage.insert("data_source".to_string(), Value::String("api".to_string()));

                let target = step
                    .messages(&mut messages)
                    .iter_mut()
                    .rev()
                    .find(|m| m.role == "assistant" && m.invocations.is_empty());
                if let Some(message) = target {
                    if let Some(extra_obj) = message.extra.as_object_mut() {
                        let cass = extra_obj
                            .entry("cass")
                            .or_insert_with(|| Value::Object(serde_json::Map::new()));
                        if let Some(cass_obj) = cass.as_object_mut() {
                            if let Some(model) = record_model.as_ref().or(active_model.as_ref()) {
                                cass_obj
                                    .entry("model".to_string())
                                    .or_insert_with(|| Value::String(model.clone()));
                            }
                            cass_obj.insert("token_usage".to_string(), Value::Object(usage));
                        }
                    }
                }
            }
            // llm.request and unknown top-level types are bookkeeping and
            // can legitimately arrive between a turn.prompt and its
            // context.append_message echo — the pending prompt must survive
            // them or the dedup only works under strict adjacency and the
            // prompt duplicates (fresh-eyes finding, cass#351).
            _ => {}
        }
    }

    flush_pending_prompt(&mut messages, &mut pending_prompt);

    step.finish(&mut messages);
    crate::types::reindex_messages(&mut messages);

    if messages.is_empty() {
        return Ok(None);
    }

    let state = parse_kimi_code_state(state);
    update_time_bounds(&mut started_at, &mut ended_at, state.created_at);
    update_time_bounds(&mut started_at, &mut ended_at, state.updated_at);

    let title = state.title.or_else(|| {
        messages.iter().find(|m| m.role == "user").map(|m| {
            m.content
                .lines()
                .next()
                .unwrap_or(&m.content)
                .chars()
                .take(100)
                .collect::<String>()
        })
    });

    Ok(Some(NormalizedConversation {
        agent_slug: "kimi".into(),
        external_id: Some(layout.external_id()),
        title,
        workspace: state.workspace,
        source_path: path.to_path_buf(),
        started_at,
        ended_at,
        metadata: serde_json::json!({
            "source": "kimi",
            "sessionId": layout.session_id,
            "agentId": layout.agent_id,
        }),
        messages,
    }))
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
    fn legacy_parser_discards_complete_message_prefix_on_source_read_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session").join("wire.jsonl");
        let prefix = concat!(
            r#"{"message":{"type":"TurnBegin","payload":{"role":"human","content":"Complete prefix"}}}"#,
            "\n",
        );
        let complete = parse_kimi_session_reader(&path, Cursor::new(prefix), None)
            .unwrap()
            .unwrap();
        assert_eq!(complete.messages.len(), 1);
        assert_eq!(complete.messages[0].content, "Complete prefix");

        for kind in [io::ErrorKind::Other, io::ErrorKind::InvalidData] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            let error = parse_kimi_session_reader(&path, reader, None).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("wire.jsonl"));
        }
    }

    #[test]
    fn modern_parser_discards_messages_and_pending_prompt_on_source_read_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("session/agents/main/wire.jsonl");
        let layout = modern_wire_layout(&path).unwrap();
        let prefix = concat!(
            r#"{"type":"context.append_message","message":{"role":"user","content":"Complete prefix"}}"#,
            "\n",
            r#"{"type":"turn.prompt","input":"Pending prompt"}"#,
            "\n",
        );
        let complete = parse_kimi_code_session_reader(&path, &layout, Cursor::new(prefix), None)
            .unwrap()
            .unwrap();
        assert_eq!(complete.messages.len(), 2);
        assert_eq!(complete.messages[0].content, "Complete prefix");
        assert_eq!(complete.messages[1].content, "Pending prompt");

        for kind in [io::ErrorKind::Other, io::ErrorKind::InvalidData] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            let error = parse_kimi_code_session_reader(&path, &layout, reader, None).unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(error.to_string().contains("wire.jsonl"));
        }
    }

    // =========================================================================
    // Constructor tests
    // =========================================================================

    #[test]
    fn new_creates_connector() {
        let connector = KimiConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = KimiConnector;
        let _ = connector;
    }

    // =========================================================================
    // Helper to create Kimi storage layout
    // =========================================================================

    fn create_kimi_storage(dir: &TempDir) -> PathBuf {
        let storage = dir.path().join(".kimi").join("sessions");
        fs::create_dir_all(&storage).unwrap();
        storage
    }

    fn write_wire_file(storage: &Path, workspace_hash: &str, session_id: &str, lines: &[&str]) {
        let session_dir = storage.join(workspace_hash).join(session_id);
        fs::create_dir_all(&session_dir).unwrap();
        let file_path = session_dir.join("wire.jsonl");
        fs::write(&file_path, lines.join("\n")).unwrap();
    }

    // =========================================================================
    // Detection tests
    // =========================================================================

    #[test]
    fn detect_not_found_without_sessions_dir() {
        let connector = KimiConnector::new();
        let result = connector.detect();
        let _ = result.detected;
    }

    // =========================================================================
    // JSONL parsing tests
    // =========================================================================

    #[test]
    fn scan_parses_turn_begin_and_content_parts() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"type": "metadata", "protocol_version": "1.3"}"#,
            r#"{"timestamp": 1772857971.158, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Hello Kimi"}}}"#,
            r#"{"timestamp": 1772857980.325, "message": {"type": "ContentPart", "payload": {"content": "Hello! How can I help you?"}}}"#,
        ];
        write_wire_file(&storage, "abc123", "sess-001", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "kimi");
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[0].content, "Hello Kimi");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert!(
            convs[0].messages[1]
                .content
                .contains("Hello! How can I help")
        );
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_with_explicit_roots_scans_all_roots() {
        let dir_a = TempDir::new().unwrap();
        let dir_b = TempDir::new().unwrap();
        let storage_a = create_kimi_storage(&dir_a);
        let storage_b = create_kimi_storage(&dir_b);

        let lines_a = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Hello A"}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Hi A"}}}"#,
        ];
        let lines_b = vec![
            r#"{"timestamp": 1772857972.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Hello B"}}}"#,
            r#"{"timestamp": 1772857981.0, "message": {"type": "ContentPart", "payload": {"content": "Hi B"}}}"#,
        ];

        write_wire_file(&storage_a, "work-a", "sess-a", &lines_a);
        write_wire_file(&storage_b, "work-b", "sess-b", &lines_b);

        let connector = KimiConnector::new();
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
    fn scan_with_explicit_root_at_kimi_dir() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"type": "metadata", "protocol_version": "1.3"}"#,
            r#"{"timestamp": 1772857971.158, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Hello Kimi"}}}"#,
        ];
        write_wire_file(&storage, "abc123", "sess-001", &lines);

        let kimi_dir = dir.path().join(".kimi");

        let connector = KimiConnector::new();
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(kimi_dir)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-001".to_string()));
    }

    #[test]
    fn scan_extracts_tool_calls() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Read main.rs"}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ToolCall", "payload": {"name": "Read", "input": {"file_path": "/src/main.rs"}}}}"#,
            r#"{"timestamp": 1772857985.0, "message": {"type": "ContentPart", "payload": {"content": "Here is the file content."}}}"#,
        ];
        write_wire_file(&storage, "abc123", "sess-002", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 3);
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert!(convs[0].messages[1].content.contains("[Tool: Read"));
    }

    #[test]
    fn scan_infers_session_id_from_directory() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "test"}}}"#,
        ];
        write_wire_file(&storage, "wshash", "my-session-uuid", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("my-session-uuid".to_string()));
    }

    #[test]
    fn scan_reads_workspace_from_state_json() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let session_dir = storage.join("wshash").join("sess-ws");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("wire.jsonl"),
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "hello"}}}"#,
        )
        .unwrap();
        fs::write(
            session_dir.join("state.json"),
            r#"{"cwd": "/home/user/myproject"}"#,
        )
        .unwrap();

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/myproject"))
        );
    }

    #[test]
    fn scan_generates_title_from_first_user_message() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Explain the architecture of this project"}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Sure, let me explain..."}}}"#,
        ];
        write_wire_file(&storage, "wshash", "sess-title", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].title,
            Some("Explain the architecture of this project".to_string())
        );
    }

    #[test]
    fn scan_tracks_time_bounds() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "first"}}}"#,
            r#"{"timestamp": 1772858000.0, "message": {"type": "ContentPart", "payload": {"content": "second"}}}"#,
        ];
        write_wire_file(&storage, "wshash", "sess-time", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert!(convs[0].started_at.is_some());
        assert!(convs[0].ended_at.is_some());
        assert!(convs[0].started_at.unwrap() <= convs[0].ended_at.unwrap());
    }

    #[test]
    fn scan_role_switches_on_turn_begin() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "User message"}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Assistant reply"}}}"#,
            r#"{"timestamp": 1772857990.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Second user message"}}}"#,
        ];
        write_wire_file(&storage, "wshash", "sess-roles", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].messages[2].role, "user");
    }

    // =========================================================================
    // Edge case tests
    // =========================================================================

    #[test]
    fn edge_empty_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let session_dir = storage.join("ws").join("sess-empty");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(session_dir.join("wire.jsonl"), b"").unwrap();

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn edge_metadata_only_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![r#"{"type": "metadata", "protocol_version": "1.3"}"#];
        write_wire_file(&storage, "ws", "sess-meta-only", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn edge_malformed_json_lines_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let session_dir = storage.join("ws").join("sess-malformed");
        fs::create_dir_all(&session_dir).unwrap();
        let content = concat!(
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Valid"}}}"#,
            "\n",
            "not valid json {{{",
            "\n",
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Also valid"}}}"#,
            "\n",
        );
        fs::write(session_dir.join("wire.jsonl"), content).unwrap();

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn edge_empty_content_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "ContentPart", "payload": {"content": ""}}}"#,
            r#"{"timestamp": 1772857975.0, "message": {"type": "ContentPart", "payload": {"content": "   "}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Real content"}}}"#,
        ];
        write_wire_file(&storage, "ws", "sess-empty-content", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Real content");
    }

    #[test]
    fn edge_multiple_sessions_found() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines1 = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Session 1"}}}"#,
        ];
        let lines2 = vec![
            r#"{"timestamp": 1772858000.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Session 2"}}}"#,
        ];
        write_wire_file(&storage, "ws1", "sess-a", &lines1);
        write_wire_file(&storage, "ws2", "sess-b", &lines2);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
    }

    #[test]
    fn edge_step_begin_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_storage(&dir);

        let lines = vec![
            r#"{"timestamp": 1772857971.0, "message": {"type": "TurnBegin", "payload": {"role": "human", "content": "Hello"}}}"#,
            r#"{"timestamp": 1772857975.0, "message": {"type": "StepBegin", "payload": {"step": 1}}}"#,
            r#"{"timestamp": 1772857980.0, "message": {"type": "ContentPart", "payload": {"content": "Response"}}}"#,
        ];
        write_wire_file(&storage, "ws", "sess-step", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Hello");
        assert_eq!(convs[0].messages[1].content, "Response");
    }

    // =========================================================================
    // Modern Kimi Code (0.28+) layout helpers
    // =========================================================================

    fn create_kimi_code_storage(dir: &TempDir) -> PathBuf {
        let storage = dir.path().join(".kimi-code").join("sessions");
        fs::create_dir_all(&storage).unwrap();
        storage
    }

    fn write_modern_wire_file(
        storage: &Path,
        work_dir_key: &str,
        session_id: &str,
        agent_id: &str,
        lines: &[&str],
    ) -> PathBuf {
        let agent_dir = storage
            .join(work_dir_key)
            .join(session_id)
            .join("agents")
            .join(agent_id);
        fs::create_dir_all(&agent_dir).unwrap();
        let file_path = agent_dir.join("wire.jsonl");
        fs::write(&file_path, lines.join("\n")).unwrap();
        file_path
    }

    fn write_modern_state(storage: &Path, work_dir_key: &str, session_id: &str, json: &str) {
        let session_dir = storage.join(work_dir_key).join(session_id);
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(session_dir.join("state.json"), json).unwrap();
    }

    fn ts(rfc3339: &str) -> i64 {
        parse_timestamp(&serde_json::json!(rfc3339)).unwrap()
    }

    // =========================================================================
    // Modern Kimi Code (0.28+) tests
    // =========================================================================

    #[test]
    fn modern_main_agent_session_end_to_end() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Fix the bug"}],"origin":"cli","time":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"Fix the bug"}],"toolCalls":[],"origin":"cli"},"time":"2026-01-01T00:00:01Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.begin"},"time":"2026-01-01T00:00:02Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Looking at the bug now."}},"time":"2026-01-01T00:00:03Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.call","toolCallId":"call_1","name":"ReadFile","args":{"path":"/src/main.rs"}},"time":"2026-01-01T00:00:04Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"call_1","result":{"output":"fn main() {}"}},"time":"2026-01-01T00:00:05Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.end"},"time":"2026-01-01T00:00:06Z"}"#,
            r#"{"type":"usage.record","usage":{"input":10},"time":"2026-01-01T00:00:07Z"}"#,
        ];
        let wire_path = write_modern_wire_file(&storage, "wdk-1", "sess-e2e", "main", &lines);
        write_modern_state(
            &storage,
            "wdk-1",
            "sess-e2e",
            r#"{"title":"Bug fix session","createdAt":"2025-12-31T23:59:59Z","updatedAt":"2026-01-01T00:01:00Z","workDir":"/home/user/proj","agents":{"main":{"type":"main"}}}"#,
        );

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "kimi");
        // external_id is the session id, NOT the agent dir name "main".
        assert_eq!(conv.external_id, Some("sess-e2e".to_string()));
        assert_eq!(conv.source_path, wire_path);
        assert_eq!(conv.workspace, Some(PathBuf::from("/home/user/proj")));
        assert_eq!(conv.title, Some("Bug fix session".to_string()));
        assert_eq!(conv.metadata["sessionId"], "sess-e2e");
        assert_eq!(conv.metadata["agentId"], "main");

        // Time bounds merge state.json createdAt/updatedAt with wire times.
        assert_eq!(conv.started_at, Some(ts("2025-12-31T23:59:59Z")));
        assert_eq!(conv.ended_at, Some(ts("2026-01-01T00:01:00Z")));

        // turn.prompt + duplicate context.append_message collapse to ONE
        // user message.
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Fix the bug");
        assert_eq!(
            conv.messages[0].created_at,
            Some(ts("2026-01-01T00:00:00Z"))
        );

        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(conv.messages[1].content, "Looking at the bug now.");
        assert!(conv.messages[1].author.is_none());

        assert_eq!(conv.messages[2].role, "assistant");
        assert_eq!(conv.messages[2].content, "[Tool: ReadFile - /src/main.rs]");
        assert_eq!(conv.messages[2].invocations.len(), 1);
        let invocation = &conv.messages[2].invocations[0];
        assert_eq!(invocation.kind, "tool");
        assert_eq!(invocation.name, "ReadFile");
        assert_eq!(invocation.raw_name, None);
        assert_eq!(invocation.call_id, Some("call_1".to_string()));
        assert_eq!(
            invocation.arguments,
            Some(serde_json::json!({"path": "/src/main.rs"}))
        );

        // The tool.result is folded onto the tool.call message.
        assert_eq!(
            conv.messages[2]
                .extra
                .pointer("/cass/tool_result/content")
                .and_then(Value::as_str),
            Some("fn main() {}")
        );
        assert_eq!(
            conv.messages[2]
                .extra
                .pointer("/cass/tool_result/is_error")
                .and_then(Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn modern_two_main_agent_sessions_have_distinct_external_ids() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines_a = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Session one"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        let lines_b = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Session two"}],"time":"2026-01-02T00:00:00Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-one", "main", &lines_a);
        write_modern_wire_file(&storage, "wdk-2", "sess-two", "main", &lines_b);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let mut convs = connector.scan(&ctx).unwrap();
        convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));

        let ids: Vec<_> = convs
            .iter()
            .filter_map(|c| c.external_id.as_deref())
            .collect();
        // The agent dir is literally `main` for both; external ids must not
        // collapse to "main".
        assert_eq!(ids, vec!["sess-one", "sess-two"]);
    }

    #[test]
    fn modern_subagent_external_id_includes_agent_id() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Research the codebase"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-sub", "researcher-1", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].external_id,
            Some("sess-sub:researcher-1".to_string())
        );
        assert_eq!(convs[0].metadata["agentId"], "researcher-1");
    }

    #[test]
    fn modern_usage_record_attaches_token_usage_to_latest_assistant() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Fix the bug"}],"time":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"Fix the bug"}],"toolCalls":[],"origin":"cli"},"time":"2026-01-01T00:00:01Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Looking now."}},"time":"2026-01-01T00:00:03Z"}"#,
            r#"{"type":"usage.record","usage":{"input_tokens":100,"output_tokens":30},"time":"2026-01-01T00:00:04Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"step.begin"},"time":"2026-01-01T00:00:05Z"}"#,
        ];
        let wire_path = write_modern_wire_file(&storage, "wdk-u", "sess-tok", "main", &lines);
        let source_before = fs::read(&wire_path).unwrap();
        write_modern_state(
            &storage,
            "wdk-u",
            "sess-tok",
            r#"{"title":"Token session","createdAt":"2025-12-31T23:59:59Z","updatedAt":"2026-01-01T00:01:00Z","workDir":"/home/user/proj","agents":{"main":{"type":"main"}}}"#,
        );

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let usage = convs[0].messages[1]
            .extra
            .pointer("/cass/token_usage")
            .expect("token usage attached to latest assistant turn");
        assert_eq!(usage["input_tokens"], 100);
        assert_eq!(usage["output_tokens"], 30);
        assert_eq!(usage["data_source"], "api");

        let message = &convs[0].messages[1];
        let extracted = crate::connectors::extract_tokens_for_agent(
            &convs[0].agent_slug,
            &message.extra,
            &message.content,
            &message.role,
        );
        assert_eq!(extracted.input_tokens, Some(100));
        assert_eq!(extracted.output_tokens, Some(30));
        assert_eq!(extracted.total_tokens(), Some(130));
        assert_eq!(
            extracted.data_source,
            crate::connectors::TokenDataSource::Api
        );
        assert_eq!(fs::read(&wire_path).unwrap(), source_before);
    }

    #[test]
    fn modern_usage_record_shapes_reach_public_token_extraction() {
        use crate::connectors::{TokenDataSource, extract_tokens_for_agent};

        for (usage_line, expected_input, expected_output) in [
            (
                r#"{"type":"usage.record","input_tokens":100,"output_tokens":30}"#,
                Some(100),
                Some(30),
            ),
            (
                r#"{"type":"usage.record","usage":{"input_tokens":100,"output_tokens":30}}"#,
                Some(100),
                Some(30),
            ),
            (
                r#"{"type":"usage.record","tokens":{"input_tokens":100,"output_tokens":30}}"#,
                Some(100),
                Some(30),
            ),
            (
                r#"{"type":"usage.record","usage":{"tokens":{"input_tokens":100,"output_tokens":30}}}"#,
                Some(100),
                Some(30),
            ),
            (
                r#"{"type":"usage.record","usage":{"input_tokens":0}}"#,
                Some(0),
                None,
            ),
            (
                r#"{"type":"usage.record","usage":{"output_tokens":17}}"#,
                None,
                Some(17),
            ),
        ] {
            let dir = TempDir::new().unwrap();
            let storage = create_kimi_code_storage(&dir);
            let wire_path = write_modern_wire_file(
                &storage,
                "wdk-usage",
                "session",
                "main",
                &[
                    r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Looking now."}}}"#,
                    usage_line,
                ],
            );
            let source_before = fs::read(&wire_path).unwrap();
            let ctx = ScanContext::local_default(storage, None);
            let conversations = KimiConnector::new().scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].messages.len(), 1);
            let message = &conversations[0].messages[0];
            let usage = extract_tokens_for_agent(
                &conversations[0].agent_slug,
                &message.extra,
                &message.content,
                &message.role,
            );
            assert_eq!(usage.input_tokens, expected_input, "{usage_line}");
            assert_eq!(usage.output_tokens, expected_output, "{usage_line}");
            assert_eq!(usage.data_source, TokenDataSource::Api, "{usage_line}");
            assert_eq!(fs::read(&wire_path).unwrap(), source_before);
        }
    }

    #[test]
    fn modern_repeated_usage_updates_keep_one_attachment_per_assistant() {
        use crate::connectors::{TokenDataSource, extract_tokens_for_agent};

        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);
        let wire_path = write_modern_wire_file(
            &storage,
            "wdk-usage",
            "session",
            "main",
            &[
                // Orphan bookkeeping must not become an independently counted message.
                r#"{"type":"usage.record","input_tokens":9000,"output_tokens":9000}"#,
                r#"{"type":"turn.prompt","input":"Explain the result"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Looking now."}}}"#,
                r#"{"type":"usage.record","usage":{"input_tokens":100,"output_tokens":30}}"#,
                r#"{"type":"usage.record","usage":{"input_tokens":100,"output_tokens":30}}"#,
                r#"{"type":"usage.record","usage":{"input_tokens":110,"output_tokens":33,"cached_input_tokens":90,"cache_read_tokens":90}}"#,
                // Identical visible text still represents a separate assistant turn.
                r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Looking now."}}}"#,
                r#"{"type":"usage.record","tokens":{"input_tokens":200,"output_tokens":40}}"#,
                // Unknown or cumulative-only fields must not overwrite known per-message counts.
                r#"{"type":"usage.record","usage":{"total_tokens":999999,"total_token_usage":{"input_tokens":999000,"output_tokens":999}}}"#,
                r#"{"type":"usage.record","usage":{"input_tokens":"invalid","output_tokens":null}}"#,
            ],
        );
        let source_before = fs::read(&wire_path).unwrap();
        let ctx = ScanContext::local_default(storage, None);
        let connector = KimiConnector::new();
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages.len(), 3);
        let api_usage: Vec<_> = conversations[0]
            .messages
            .iter()
            .map(|message| {
                extract_tokens_for_agent(
                    &conversations[0].agent_slug,
                    &message.extra,
                    &message.content,
                    &message.role,
                )
            })
            .filter(|usage| usage.data_source == TokenDataSource::Api)
            .collect();
        assert_eq!(api_usage.len(), 2);
        assert_eq!(api_usage[0].input_tokens, Some(110));
        assert_eq!(api_usage[0].output_tokens, Some(33));
        assert_eq!(api_usage[1].input_tokens, Some(200));
        assert_eq!(api_usage[1].output_tokens, Some(40));
        assert_eq!(
            api_usage
                .iter()
                .filter_map(crate::connectors::ExtractedTokenUsage::total_tokens)
                .sum::<i64>(),
            383,
        );
        assert_eq!(
            conversations[0].messages[1].extra["cass"]["token_usage"]["cache_read_tokens"], 90,
            "ambiguous cache metadata is preserved without adding it to totals",
        );
        assert_eq!(api_usage[0].cache_read_tokens, None);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
        assert_eq!(fs::read(&wire_path).unwrap(), source_before);
    }

    #[test]
    fn modern_think_part_maps_to_reasoning_author() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Why is it slow?"}],"time":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"think","text":"The user probably means the parser."}},"time":"2026-01-01T00:00:01Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"It is slow because of the parser."}},"time":"2026-01-01T00:00:02Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-think", "main", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 3);
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].messages[1].author, Some("reasoning".to_string()));
        assert_eq!(
            convs[0].messages[1].content,
            "The user probably means the parser."
        );
        assert_eq!(convs[0].messages[2].role, "assistant");
        assert!(convs[0].messages[2].author.is_none());
    }

    #[test]
    fn modern_missing_state_json_still_parses() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Hello modern Kimi"}],"time":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Hi!"}},"time":"2026-01-01T00:00:05Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-nostate", "main", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.external_id, Some("sess-nostate".to_string()));
        assert_eq!(conv.workspace, None);
        // Title falls back to the first user line.
        assert_eq!(conv.title, Some("Hello modern Kimi".to_string()));
        // Time bounds come from the wire `time` fields alone.
        assert_eq!(conv.started_at, Some(ts("2026-01-01T00:00:00Z")));
        assert_eq!(conv.ended_at, Some(ts("2026-01-01T00:00:05Z")));
    }

    #[test]
    fn modern_malformed_middle_line_and_truncated_tail_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let session_dir = storage.join("wdk-1").join("sess-broken");
        let agent_dir = session_dir.join("agents").join("main");
        fs::create_dir_all(&agent_dir).unwrap();
        let content = concat!(
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Survives"}],"time":"2026-01-01T00:00:00Z"}"#,
            "\n",
            "not valid json {{{",
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Also survives"}},"time":"2026-01-01T00:00:01Z"}"#,
            "\n",
            r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","te"#,
        );
        fs::write(agent_dir.join("wire.jsonl"), content).unwrap();

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Survives");
        assert_eq!(convs[0].messages[1].content, "Also survives");
    }

    #[test]
    fn modern_scan_with_explicit_root_at_kimi_code_dir() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"From home dir root"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-root-home", "main", &lines);

        let kimi_code_dir = dir.path().join(".kimi-code");

        let connector = KimiConnector::new();
        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(kimi_code_dir)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-root-home".to_string()));
    }

    #[test]
    fn modern_scan_with_explicit_root_at_sessions_dir() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"From sessions root"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-root-sessions", "main", &lines);

        let connector = KimiConnector::new();
        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(storage.clone())], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-root-sessions".to_string()));
    }

    #[test]
    fn modern_scan_with_explicit_root_at_session_dir() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"From session dir"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-root-session", "main", &lines);

        let session_dir = storage.join("wdk-1").join("sess-root-session");

        let connector = KimiConnector::new();
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(session_dir)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-root-session".to_string()));
    }

    #[test]
    fn modern_scan_with_explicit_root_at_wire_file() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"From wire file"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        let wire_path = write_modern_wire_file(&storage, "wdk-1", "sess-root-wire", "main", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(wire_path.clone())],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id, Some("sess-root-wire".to_string()));
        assert_eq!(convs[0].source_path, wire_path);
    }

    #[test]
    fn modern_prompt_without_echo_flushes_as_user_message() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        // The append_message text differs from the prompt: both must be
        // emitted, prompt first.
        let lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Original prompt"}],"time":"2026-01-01T00:00:00Z"}"#,
            r#"{"type":"context.append_message","message":{"role":"user","content":[{"type":"text","text":"Different text"}]},"time":"2026-01-01T00:00:01Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-noecho", "main", &lines);

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[0].content, "Original prompt");
        assert_eq!(convs[0].messages[1].role, "user");
        assert_eq!(convs[0].messages[1].content, "Different text");
    }

    #[test]
    fn modern_discovery_covers_scan_sources_and_lists_state_sidecar_once() {
        let dir = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&dir);

        let main_lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Main agent"}],"time":"2026-01-01T00:00:00Z"}"#,
        ];
        let sub_lines = vec![
            r#"{"type":"turn.prompt","input":[{"type":"text","text":"Sub agent"}],"time":"2026-01-01T00:00:01Z"}"#,
        ];
        write_modern_wire_file(&storage, "wdk-1", "sess-disc", "main", &main_lines);
        write_modern_wire_file(&storage, "wdk-1", "sess-disc", "sub-1", &sub_lines);
        write_modern_state(
            &storage,
            "wdk-1",
            "sess-disc",
            r#"{"title":"Discovery","workDir":"/w","createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:02Z"}"#,
        );

        let connector = KimiConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);

        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);

        let sources = connector.discover_source_files(&ctx).unwrap();
        let sidecars: Vec<_> = sources
            .iter()
            .filter(|s| s.role == DiscoveredSourceRole::MetadataSidecar)
            .collect();
        // Both agents share one session-level state.json; it is listed once.
        assert_eq!(sidecars.len(), 1);
        assert_eq!(
            sidecars[0].source_path,
            storage.join("wdk-1").join("sess-disc").join("state.json")
        );
        assert!(!sidecars[0].required_for_reconstruction);
    }

    // =========================================================================
    // KIMI_CODE_HOME root resolution (pure helper, no env mutation)
    // =========================================================================

    #[test]
    fn kimi_session_roots_from_env_override_replaces_defaults() {
        // KIMI_CODE_HOME pins the home — matching the detection registry's
        // env_override_roots semantics and pi_agent's PI_CODING_AGENT_DIR
        // contract, so detect() and scan() agree on which trees exist.
        let roots = KimiConnector::kimi_session_roots_from(
            Some(PathBuf::from("/custom/kimi-home")),
            Some(Path::new("/home/u")),
        );
        assert_eq!(roots, vec![PathBuf::from("/custom/kimi-home/sessions")]);
    }

    #[test]
    fn kimi_session_roots_from_defaults_without_override() {
        let roots = KimiConnector::kimi_session_roots_from(None, Some(Path::new("/home/u")));
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/home/u/.kimi-code/sessions"),
                PathBuf::from("/home/u/.kimi/sessions"),
            ]
        );
    }

    #[test]
    fn kimi_session_roots_from_override_without_home() {
        let roots =
            KimiConnector::kimi_session_roots_from(Some(PathBuf::from("/custom/kimi-home")), None);
        assert_eq!(roots, vec![PathBuf::from("/custom/kimi-home/sessions")]);
    }

    #[test]
    fn kimi_session_roots_from_empty_without_override_or_home() {
        assert!(KimiConnector::kimi_session_roots_from(None, None).is_empty());
    }

    // =========================================================================
    // Fresh-eyes regression tests (cass#351 adversarial review)
    // =========================================================================

    /// Bookkeeping events (`step.begin`, `llm.request`, `usage.record`) can
    /// arrive between a `turn.prompt` and its `context.append_message` echo;
    /// the pair must still collapse to one user message. The echo may also
    /// differ by surrounding whitespace and may use the `human` role spelling.
    #[test]
    fn modern_prompt_echo_dedup_survives_bookkeeping_whitespace_and_human_role() {
        let tmp = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&tmp);
        write_modern_wire_file(
            &storage,
            "wd",
            "sess-dedup-hard",
            "main",
            &[
                r#"{"type":"turn.prompt","input":[{"type":"text","text":"Fix the bug\n"}],"time":"2026-01-01T00:00:00Z"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"step.begin"},"time":"2026-01-01T00:00:00Z"}"#,
                r#"{"type":"llm.request","time":"2026-01-01T00:00:00Z"}"#,
                r#"{"type":"context.append_message","message":{"role":"human","content":[{"type":"text","text":"Fix the bug"}]},"time":"2026-01-01T00:00:01Z"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"On it."}},"time":"2026-01-01T00:00:02Z"}"#,
            ],
        );

        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(storage.clone())], None);
        let convs = KimiConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let user_count = convs[0]
            .messages
            .iter()
            .filter(|m| m.role == "user" || m.role == "human")
            .count();
        assert_eq!(
            user_count,
            1,
            "prompt + delayed whitespace-variant human echo must collapse to one message: {:?}",
            convs[0]
                .messages
                .iter()
                .map(|m| (&m.role, &m.content))
                .collect::<Vec<_>>()
        );
    }

    /// A tool.result arriving before its call, or after the call's slot is
    /// already filled, must surface as a standalone tool message instead of
    /// vanishing; the first attached result must not be clobbered.
    #[test]
    fn modern_out_of_order_and_duplicate_tool_results_are_not_dropped() {
        let tmp = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&tmp);
        write_modern_wire_file(
            &storage,
            "wd",
            "sess-tool-order",
            "main",
            &[
                r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"call_1","result":{"output":"EARLY RESULT"}},"time":"2026-01-01T00:00:00Z"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"tool.call","toolCallId":"call_1","name":"ReadFile","args":{"path":"a.rs"}},"time":"2026-01-01T00:00:01Z"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"call_1","result":{"output":"FIRST ATTACHED"}},"time":"2026-01-01T00:00:02Z"}"#,
                r#"{"type":"context.append_loop_event","event":{"type":"tool.result","toolCallId":"call_1","result":{"output":"SECOND RESULT"}},"time":"2026-01-01T00:00:03Z"}"#,
            ],
        );

        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(storage.clone())], None);
        let convs = KimiConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let messages = &convs[0].messages;

        // The early and duplicate results each surface as standalone tool
        // messages.
        let standalone: Vec<_> = messages
            .iter()
            .filter(|m| m.role == "tool")
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            standalone.iter().any(|c| c.contains("EARLY RESULT")),
            "early result must not vanish: {standalone:?}"
        );
        assert!(
            standalone.iter().any(|c| c.contains("SECOND RESULT")),
            "duplicate result must not clobber or vanish: {standalone:?}"
        );

        // The call keeps the FIRST attached result.
        let call = messages
            .iter()
            .find(|m| !m.invocations.is_empty())
            .expect("tool.call message");
        assert_eq!(
            call.extra
                .pointer("/cass/tool_result/content")
                .and_then(serde_json::Value::as_str),
            Some("FIRST ATTACHED"),
            "first attached result must win"
        );
    }

    /// `~/.kimi` symlinked to `~/.kimi-code` (a plausible migration shim)
    /// must not double-index the same physical sessions with colliding
    /// `external_ids`.
    #[cfg(unix)]
    #[test]
    fn symlinked_legacy_home_does_not_double_index() {
        let tmp = TempDir::new().unwrap();
        let storage = create_kimi_code_storage(&tmp);
        write_modern_wire_file(
            &storage,
            "wd",
            "sess-symlink",
            "main",
            &[
                r#"{"type":"turn.prompt","input":[{"type":"text","text":"hello"}],"time":"2026-01-01T00:00:00Z"}"#,
            ],
        );
        std::os::unix::fs::symlink(tmp.path().join(".kimi-code"), tmp.path().join(".kimi"))
            .unwrap();

        // Both homes resolve through explicit roots at the fake home dir; the
        // canonical-identity dedup must collapse them to one scan root.
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(tmp.path().to_path_buf())],
            None,
        );
        let convs = KimiConnector::new().scan(&ctx).unwrap();
        assert_eq!(
            convs.len(),
            1,
            "symlinked homes must not duplicate sessions: {:?}",
            convs
                .iter()
                .map(|c| (&c.external_id, &c.source_path))
                .collect::<Vec<_>>()
        );
    }

    // =========================================================================
    // Storage-shape classification
    // =========================================================================

    #[test]
    fn looks_like_kimi_storage_matches_segment_windows_not_substrings() {
        assert!(KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/u/.kimi/sessions/ws/sess"
        )));
        assert!(KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/u/.kimi-code/sessions"
        )));
        assert!(KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/u/.kimi-code"
        )));
        assert!(KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/u/.kimi"
        )));
        // Substring lookalikes must NOT match.
        assert!(!KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/u/.kimiarchive/sessions"
        )));
        assert!(!KimiConnector::looks_like_kimi_storage(Path::new(
            "/home/sessions-user/backup"
        )));
    }
}
