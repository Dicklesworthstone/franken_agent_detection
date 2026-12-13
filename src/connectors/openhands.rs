//! `OpenHands` connector.
//!
//! The V0 `FileStore` saves numbered action and observation files under
//! `sessions/<id>/events` or `users/<user>/conversations/<id>/events`.
//! Newer SDK versions persist each conversation as a directory under
//! `~/.openhands/conversations/<conversation-id>/` containing:
//!
//! - `base_state.json` — session metadata (conversation `id`, the agent's LLM
//!   `model`, configured `tools`, and cached agent `skills`).
//! - `events/event-NNNNN-<uuid>.json` — one JSON file per timeline event, where
//!   the zero-padded `NNNNN` ordinal makes lexical filename order match timeline
//!   order.
//!
//! Unlike the message-centric normalized schema, `OpenHands` stores conversations
//! as a flat, heterogeneous **event stream** (see issue #10). Each event file
//! has a `"kind"` discriminator:
//!
//! - `SystemPromptEvent` — the system prompt plus tool definitions. Treated as
//!   conversation metadata; it does not become a message.
//! - `MessageEvent` — a chat message. `source: "user"` maps to `role: "user"`,
//!   `source: "agent"` maps to `role: "assistant"`. The text lives in
//!   `llm_message.content` (a Claude-style content-block array). `activated_skills`
//!   is preserved as message metadata.
//! - `ActionEvent` — a tool invocation. We synthesize an `assistant` message
//!   carrying a [`NormalizedInvocation`] built from `tool_name` /
//!   `tool_call_id` / the parsed `tool_call.arguments`. Any agent `thought`
//!   becomes the message content.
//! - `ObservationEvent` — the result of an `ActionEvent`. We fold the observation
//!   text back onto the originating action's invocation (joined via
//!   `tool_call_id`) under `extra.cass.tool_result`, and also emit a synthetic
//!   `role: "tool"` message so the result remains a first-class timeline entry.
//!
//! This mirrors the synthetic-message convention established by the Codex
//! connector, which is itself an event-stream source.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use walkdir::WalkDir;

mod history;
mod sdk_events;
mod trajectory;
mod v0;

use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::source_read::GroupSnapshot;
use super::utils::{
    dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env, path_is_excluded,
    read_capped, unwrap_skill_invocations,
};
use super::{
    Connector, SourceGroupHooks, file_modified_since, flatten_content,
    franken_detection_for_connector, parse_timestamp,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

mod mirror;

/// Connector for the `OpenHands` coding agent.
pub struct OpenHandsConnector;

/// A selected conversation keeps its owner and watcher change evidence together.
/// The admitted event membership is captured immediately before reading and
/// checked throughout reconstruction, so a lost fragment cannot become a prefix.
struct ConversationSelection {
    root: ScanRoot,
    directory: PathBuf,
    removed_source_event: bool,
    original_id: Option<String>,
    inputs: Vec<ConversationInput>,
}

/// Each supplied scope contributes only its own event fragments and metadata.
/// A copied events directory or exact event cannot borrow base_state.json from
/// its transport container. Overlapping selections read each fragment once.
#[derive(PartialEq, Eq)]
struct ConversationInput {
    legacy: bool,
    events: PathBuf,
    exact_event: Option<PathBuf>,
    base_state: Option<PathBuf>,
    mirror_boundary: Option<PathBuf>,
}

impl ConversationInput {
    fn admits(&self, path: &Path) -> std::io::Result<bool> {
        self.mirror_boundary.as_ref().map_or(Ok(true), |boundary| {
            mirror::path_without_links(boundary, path)
        })
    }

    fn base_state(&self) -> Result<Option<&Path>> {
        let Some(path) = self.base_state.as_deref() else {
            return Ok(None);
        };
        // Exact/event-only copies have no metadata candidate. Complete copies
        // reject links before inspecting a target outside their boundary.
        match self.admits(path) {
            Ok(true) => {}
            Ok(false) => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect OpenHands source {}", path.display()));
            }
        }
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(Some(path)),
            Ok(_) => Err(std::io::Error::other(
                "OpenHands metadata source is not a regular file; retry required",
            ))
            .with_context(|| format!("inspect OpenHands source {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("inspect OpenHands source {}", path.display()))
            }
        }
    }

    fn metadata_modified_since(&self, since_ts: Option<i64>) -> bool {
        (self.exact_event.is_none() && file_modified_since(&self.events, since_ts))
            || self.base_state.as_ref().is_some_and(|path| {
                // The conversation directory observes metadata creation and
                // removal, but is outside an event-only copy's selected scope.
                path.parent()
                    .is_some_and(|parent| file_modified_since(parent, since_ts))
                    || self.base_state().map_or(true, |state| {
                        state.is_some_and(|path| file_modified_since(path, since_ts))
                    })
            })
    }
}

impl ConversationSelection {
    fn native(root: ScanRoot, directory: PathBuf) -> Self {
        let removed_source_event = !root.path.exists()
            && OpenHandsConnector::targeted_conversation_dir(&root.path).is_some();
        let legacy = v0::session_dir(&directory);
        Self {
            root,
            inputs: vec![ConversationInput {
                legacy,
                events: directory.join("events"),
                exact_event: None,
                base_state: Some(directory.join(if legacy {
                    "metadata.json"
                } else {
                    "base_state.json"
                })),
                mirror_boundary: None,
            }],
            directory,
            removed_source_event,
            original_id: None,
        }
    }

    fn identity(&self) -> (PathBuf, bool, Option<String>) {
        let fragment_id = self
            .inputs
            .iter()
            .all(|input| input.exact_event.is_some())
            .then(|| self.original_id.clone())
            .flatten();
        let events = &self.inputs[0].events;
        (
            fs::canonicalize(events).unwrap_or_else(|_| events.clone()),
            self.inputs[0].legacy,
            fragment_id,
        )
    }

    fn merge(&mut self, candidate: Self) {
        self.removed_source_event |= candidate.removed_source_event;
        // Canonical directory aliases share one reconstruction. Exact event
        // selections can still supply the most specific owner and rewrites.
        if Self::root_priority(&candidate.root, &candidate.directory)
            > Self::root_priority(&self.root, &self.directory)
        {
            self.root = candidate.root;
            self.directory = candidate.directory;
            self.original_id = candidate.original_id;
        }
        for input in candidate.inputs {
            if !self.inputs.contains(&input) {
                self.inputs.push(input);
            }
        }
    }

    fn base_state(&self) -> Result<Option<&Path>> {
        for input in &self.inputs {
            if let Some(path) = input.base_state()? {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    fn root_priority(root: &ScanRoot, directory: &Path) -> (usize, usize) {
        (
            root.path
                .strip_prefix(directory)
                .map_or(0, |relative| relative.components().count() + 1),
            root.path.components().count(),
        )
    }

    fn selected_event_files(
        &self,
        since_ts: Option<i64>,
        excluded_paths: &[PathBuf],
    ) -> Result<Option<Vec<PathBuf>>> {
        let mut event_files = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for input in &self.inputs {
            if path_is_excluded(&input.events, excluded_paths)
                || input
                    .base_state
                    .as_ref()
                    .is_some_and(|path| path_is_excluded(path, excluded_paths))
            {
                return Ok(None);
            }
            if input.exact_event.is_none()
                && !input.admits(&input.events).with_context(|| {
                    format!("inspect OpenHands events {}", input.events.display())
                })?
            {
                return Ok(None);
            }
            let files = if let Some(file) = &input.exact_event {
                vec![file.clone()]
            } else {
                OpenHandsConnector::event_files_in(&input.events, input.legacy)
                    .with_context(|| format!("list OpenHands events {}", input.events.display()))?
            };
            // Canonicalize the directory once. Resolving only a symlinked
            // leaf would miss ordinary files reached through ancestor aliases.
            let canonical_events =
                fs::canonicalize(&input.events).unwrap_or_else(|_| input.events.clone());
            for file in files {
                if path_is_excluded(&file, excluded_paths)
                    || !input
                        .admits(&file)
                        .with_context(|| format!("inspect OpenHands source {}", file.display()))?
                {
                    return Ok(None);
                }
                let identity = file.strip_prefix(&input.events).map_or_else(
                    |_| dedupe_path_key(&file),
                    |relative| canonical_events.join(relative),
                );
                if seen.insert(identity) {
                    event_files.push(file);
                }
            }
        }
        OpenHandsConnector::sort_event_files(&mut event_files);
        // Every selected fragment belongs to the same reconstruction.
        // Discovery must not advertise a set that scanning refuses to read.
        if event_files.is_empty() {
            return Ok(None);
        }
        if !self.removed_source_event
            && since_ts.is_some()
            && !self
                .inputs
                .iter()
                .any(|input| input.metadata_modified_since(since_ts))
            && !event_files
                .iter()
                .any(|path| file_modified_since(path, since_ts))
        {
            return Ok(None);
        }
        Ok(Some(event_files))
    }
}

impl Default for OpenHandsConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenHandsConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// A conversation directory is recognized by the presence of an `events/`
    /// subdirectory.
    fn is_conversation_dir(path: &Path) -> bool {
        path.join("events").is_dir()
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots = if ctx.use_default_detection() {
            // Preserve explicit local contexts and the native override's
            // precedence. Qualified remote containers are resolved below.
            let d = &ctx.data_dir;
            let looks_like_base = (d.is_file()
                && d.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json")))
                || d.join("conversations").is_dir()
                || (v0::store_base(d) && (d.join("sessions").is_dir() || d.join("users").is_dir()))
                || (d.parent().is_some_and(v0::store_base)
                    && d.file_name()
                        .is_some_and(|name| name == "sessions" || name == "users"))
                || d.file_name().is_some_and(|n| n == "conversations")
                || Self::targeted_conversation_dir(d).is_some();
            env_path_nonempty("CASS_OPENHANDS_DATA_ROOT").map_or_else(
                || {
                    if looks_like_base {
                        return vec![ScanRoot::local(d.clone())];
                    }
                    let home = dirs::home_dir().unwrap_or_default();
                    [".openhands", ".openhands-state"]
                        .iter()
                        .map(|name| ScanRoot::local(home.join(name)))
                        .collect()
                },
                |explicit| vec![ScanRoot::local(explicit)],
            )
        } else {
            ctx.scan_roots.clone()
        };

        roots.sort_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.mirrored_source_path.cmp(&b.mirrored_source_path))
        });
        roots.dedup_by(|a, b| a.path == b.path && a.mirrored_source_path == b.mirrored_source_path);
        roots
    }

    fn is_event_path(path: &Path) -> bool {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("event-"))
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    }

    /// Resolve exact watcher paths, including deleted events and metadata.
    /// Only the native file names beneath an existing conversation qualify;
    /// arbitrary files never widen into a neighboring conversation.
    fn targeted_conversation_dir(path: &Path) -> Option<PathBuf> {
        if Self::is_conversation_dir(path) {
            return Some(path.to_path_buf());
        }
        let parent = path.parent()?;
        let name = path.file_name()?.to_str()?;
        let candidate = match name {
            "events" => parent,
            "base_state.json" if !v0::session_dir(parent) => parent,
            "metadata.json" if v0::session_dir(parent) => parent,
            _ if parent.file_name().is_some_and(|name| name == "events") => {
                let directory = parent.parent()?;
                let admitted = if v0::session_dir(directory) {
                    v0::event_id(path).is_some()
                } else {
                    Self::is_event_path(path)
                };
                admitted.then_some(directory)?
            }
            _ => return None,
        };
        Self::is_conversation_dir(candidate).then(|| candidate.to_path_buf())
    }

    /// Resolve every conversation directory reachable from a scan target.
    ///
    /// The target may itself be a conversation directory (an explicit single
    /// session) or a parent directory containing many of them.
    fn conversation_dirs(scan_target: &Path) -> Vec<PathBuf> {
        if let Some(directory) = Self::targeted_conversation_dir(scan_target) {
            return vec![directory];
        }

        if v0::store_base(scan_target) {
            return ["conversations", "sessions", "users"]
                .iter()
                .flat_map(|name| Self::conversation_dirs(&scan_target.join(name)))
                .collect();
        }

        let mut out = Vec::new();
        // Conversations live exactly one level under the root, but allow a
        // little nesting tolerance for users who group sessions in subfolders.
        for entry in WalkDir::new(scan_target)
            .min_depth(1)
            .max_depth(3)
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_dir() && Self::is_conversation_dir(entry.path()) {
                out.push(entry.path().to_path_buf());
            }
        }

        out.sort();
        out.dedup();
        out
    }

    /// Event files for a conversation, in numeric event order.
    #[cfg(test)]
    fn event_files(conversation_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        Self::event_files_in(
            &conversation_dir.join("events"),
            v0::session_dir(conversation_dir),
        )
    }

    fn event_files_in(events_dir: &Path, legacy: bool) -> std::io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(events_dir)? {
            let path = entry?.path();
            let admitted = if legacy {
                v0::event_id(&path).is_some()
            } else {
                Self::is_event_path(&path)
            };
            if admitted && fs::metadata(&path)?.is_file() {
                files.push(path);
            }
        }
        Self::sort_event_files(&mut files);
        Ok(files)
    }

    fn sort_event_files(files: &mut [PathBuf]) {
        // Numeric ordinals preserve timeline order past 99,999 events, also
        // when several exact mirror selections contribute separate fragments.
        let event_ordinal = |path: &Path| -> u64 {
            if let Some(id) = v0::event_id(path) {
                return id;
            }
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("event-"))
                .and_then(|rest| rest.split('-').next())
                .and_then(|digits| digits.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        };
        files.sort_by(|a, b| {
            event_ordinal(a)
                .cmp(&event_ordinal(b))
                .then_with(|| a.file_name().cmp(&b.file_name()))
                .then_with(|| a.cmp(b))
        });
    }

    fn conversation_sources(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
    ) -> Vec<ConversationSelection> {
        let mut selected: BTreeMap<(PathBuf, bool, Option<String>), ConversationSelection> =
            BTreeMap::new();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            let candidates = mirror::selections(&root).unwrap_or_else(|| {
                Self::conversation_dirs(&root.path)
                    .into_iter()
                    .map(|directory| ConversationSelection::native(root.clone(), directory))
                    .collect()
            });
            for mut candidate in candidates {
                if path_is_excluded(&candidate.directory, excluded_paths)
                    || path_is_excluded(&candidate.root.path, excluded_paths)
                {
                    continue;
                }
                let mut key = candidate.identity();
                let directory_key = (key.0.clone(), key.1, None);
                if key.2.is_some() && selected.contains_key(&directory_key) {
                    // A complete selected directory already owns this exact
                    // fragment. Merge it without dropping the other events.
                    key = directory_key;
                } else if key.2.is_none() {
                    // Full directory scopes coalesce physical aliases and any
                    // previously selected fragments of that same directory.
                    let fragments: Vec<_> = selected
                        .keys()
                        .filter(|(directory, legacy, id)| {
                            directory == &key.0 && *legacy == key.1 && id.is_some()
                        })
                        .cloned()
                        .collect();
                    for fragment in fragments {
                        if let Some(previous) = selected.remove(&fragment) {
                            candidate.merge(previous);
                        }
                    }
                }
                match selected.entry(key) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(candidate);
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().merge(candidate);
                    }
                }
            }
        }
        selected.into_values().collect()
    }

    fn read_json_file(path: &Path) -> Result<Option<Value>> {
        let content = match read_capped(path) {
            // Preserve corrupt-event recovery without swallowing an actual
            // filesystem read failure whose kind happens to be InvalidData.
            Err(error)
                if error.get_ref().is_some_and(
                    <dyn std::error::Error + Send + Sync>::is::<std::str::Utf8Error>,
                ) =>
            {
                return Ok(None);
            }
            result => result,
        };
        let Some(content) =
            content.with_context(|| format!("read OpenHands source {}", path.display()))?
        else {
            return Ok(None);
        };
        Ok(serde_json::from_str(content.trim_start_matches('\u{feff}')).ok())
    }

    fn conversation_id(
        conversation_dir: &Path,
        base_state: Option<&Value>,
        original_id: Option<&str>,
    ) -> Option<String> {
        base_state
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .or_else(|| original_id.map(str::to_owned))
            .or_else(|| {
                conversation_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
    }

    fn model_from_base_state(base_state: Option<&Value>) -> Option<String> {
        base_state?
            .pointer("/agent/llm/model")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
    }

    /// Distill the verbose `base_state.json` into compact conversation metadata.
    ///
    /// We keep only the model and the configured tool kinds; the rest (system
    /// prompts, full skill bodies, retry config) is large and not needed for
    /// timeline reconstruction.
    fn conversation_metadata(base_state: Option<&Value>, configured_tools: &[String]) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("source".to_string(), Value::String("openhands".to_string()));
        if let Some(model) = Self::model_from_base_state(base_state) {
            map.insert("model".to_string(), Value::String(model));
        }
        if !configured_tools.is_empty() {
            map.insert(
                "tools".to_string(),
                Value::Array(
                    configured_tools
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }
        Value::Object(map)
    }

    /// Tool names declared in a `SystemPromptEvent`'s `tools` array.
    fn tool_names_from_system_prompt(event: &Value) -> Vec<String> {
        event
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|tool| {
                tool.get("title")
                    .or_else(|| tool.get("kind"))
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .collect()
    }
}

/// Parse an `OpenHands` event timestamp.
///
/// `OpenHands` records naive `ISO-8601` timestamps in UTC *without* a `Z` suffix
/// (e.g. `2026-05-20T19:00:55.619644`), which the shared [`parse_timestamp`]
/// helper does not accept. Normalize by appending `Z` so it is read as UTC,
/// then fall back to the shared parser for any other shape (epoch ints, `RFC3339`).
fn parse_event_timestamp(val: &Value) -> Option<i64> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        let looks_naive_iso = trimmed.len() >= 19
            && trimmed.as_bytes().get(10) == Some(&b'T')
            && !trimmed.ends_with('Z')
            && !trimmed.contains('+')
            // Exclude a trailing numeric-offset like `-05:00`; a bare naive
            // datetime has no '-' after the date portion.
            && !trimmed[10..].contains('-');
        if looks_naive_iso {
            let normalized = format!("{trimmed}Z");
            if let Some(ms) = parse_timestamp(&Value::String(normalized)) {
                return Some(ms);
            }
        }
    }
    parse_timestamp(val)
}

/// Map an `OpenHands` `source` to a normalized message role.
fn role_for_source(source: &str) -> &'static str {
    match source {
        "user" => "user",
        // OpenHands "environment" carries tool results; everything else
        // (notably "agent") is the assistant speaking.
        _ => "assistant",
    }
}

/// Parse an `ActionEvent`'s tool arguments.
///
/// `OpenHands` stores arguments twice: as a JSON string in `tool_call.arguments`
/// (the raw model output) and as a structured object in `action`. Prefer the
/// parsed string form; fall back to the structured `action` object.
fn action_arguments(event: &Value) -> Option<Value> {
    if let Some(raw) = event
        .pointer("/tool_call/arguments")
        .and_then(Value::as_str)
    {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            return Some(parsed);
        }
        return Some(Value::String(raw.to_string()));
    }
    event.get("action").cloned()
}

fn update_time_bounds(started_at: &mut Option<i64>, ended_at: &mut Option<i64>, ts: Option<i64>) {
    if let Some(ts) = ts {
        *started_at = Some(started_at.map_or(ts, |cur| cur.min(ts)));
        *ended_at = Some(ended_at.map_or(ts, |cur| cur.max(ts)));
    }
}

/// Fold an observation's result text onto the originating action message.
///
/// Returns `true` when a matching action message was found and updated.
fn attach_observation_to_action(
    messages: &mut [NormalizedMessage],
    action_index_by_call_id: &HashMap<String, usize>,
    tool_call_id: &str,
    result_text: &str,
    is_error: bool,
) -> bool {
    let Some(&idx) = action_index_by_call_id.get(tool_call_id) else {
        return false;
    };
    let Some(message) = messages.get_mut(idx) else {
        return false;
    };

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

/// Guard both reconstruction passes and callback delivery as one source bundle.
/// A new event or head update changes the branch even when old files are intact.
struct ConversationSnapshot {
    events: Vec<PathBuf>,
    files: GroupSnapshot,
    base_state: Option<PathBuf>,
}

impl ConversationSnapshot {
    fn capture(selected: &ConversationSelection, events: &[PathBuf]) -> Result<Self> {
        let mut files = Vec::with_capacity(events.len() + 1);
        for path in events {
            let source = DiscoveredSourceFile::new(
                "openhands",
                &selected.root,
                path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            files.push(source);
        }
        // Freeze only the metadata path admitted by the contributing inputs.
        // A flat exact/event-directory copy cannot acquire container metadata.
        let base_state = selected.base_state()?.map(Path::to_path_buf);
        if let Some(state) = &base_state {
            let source = DiscoveredSourceFile::new(
                "openhands",
                &selected.root,
                state.clone(),
                DiscoveredSourceRole::MetadataSidecar,
                false,
            )
            .with_fs_metadata();
            files.push(source);
        }
        Ok(Self {
            events: events.to_vec(),
            files: GroupSnapshot::capture(files)?,
            base_state,
        })
    }

    fn check(&self, selected: &ConversationSelection, excluded_paths: &[PathBuf]) -> Result<()> {
        self.files.check()?;
        // Re-enumerate the admitted selection, not its logical conversation
        // directory: merged exact copies monitor only their selected fragments,
        // while a directory copy must detect newly added event files. Repeating
        // admission also catches a source becoming an unapproved mirror link.
        if selected
            .selected_event_files(None, excluded_paths)?
            .as_deref()
            != Some(self.events.as_slice())
            || selected.base_state()? != self.base_state.as_deref()
        {
            return Err(Self::changed());
        }
        Ok(())
    }

    fn changed() -> anyhow::Error {
        std::io::Error::other(
            "OpenHands conversation changed during reconstruction; retry required",
        )
        .into()
    }
}

fn event_identity(event: &Value) -> serde_json::Map<String, Value> {
    let mut extra = serde_json::Map::new();
    for (field, key) in [("id", "event_id"), ("parent_id", "parent_id")] {
        if let Some(value) = event.get(field) {
            extra.insert(key.to_string(), value.clone());
        }
    }
    extra
}

// The prefix retains an action's thought when its final answer is replaced.
struct EditableMessage {
    index: usize,
    prefix: String,
}

#[allow(clippy::too_many_lines)]
fn parse_conversation(
    selected: &ConversationSelection,
    event_files: &[PathBuf],
    base_state_path: Option<&Path>,
) -> Result<Option<NormalizedConversation>> {
    let base_state = base_state_path
        .map(OpenHandsConnector::read_json_file)
        .transpose()?
        .flatten();
    if selected.inputs.first().is_some_and(|input| input.legacy) {
        return v0::parse(selected, event_files, base_state.as_ref());
    }
    let history = history::select(event_files, base_state.as_ref())?;
    let external_id = OpenHandsConnector::conversation_id(
        &selected.directory,
        base_state.as_ref(),
        selected.original_id.as_deref(),
    );

    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut started_at = None;
    let mut ended_at = None;
    let mut configured_tools: Vec<String> = Vec::new();
    let mut workspace: Option<PathBuf> = None;
    // call_id -> index of the action message carrying its invocation.
    let mut action_index_by_call_id: HashMap<String, usize> = HashMap::new();
    let mut editable_messages: HashMap<String, EditableMessage> = HashMap::new();

    // The first event file is the conversation's stable representative source
    // path, matching the file-oriented `discover_source_files` contract.
    let source_path = event_files
        .first()
        .cloned()
        .unwrap_or_else(|| selected.directory.clone());

    for &event_index in &history.event_indices {
        let event_path = &event_files[event_index];
        let Some(event) = OpenHandsConnector::read_json_file(event_path)? else {
            continue;
        };
        let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
        let created = event.get("timestamp").and_then(parse_event_timestamp);

        match kind {
            "SystemPromptEvent" => {
                // Metadata only: collect tool names, no message emitted.
                for name in OpenHandsConnector::tool_names_from_system_prompt(&event) {
                    if !configured_tools.contains(&name) {
                        configured_tools.push(name);
                    }
                }
                update_time_bounds(&mut started_at, &mut ended_at, created);
            }
            "MessageEvent" => {
                let source = event
                    .get("source")
                    .and_then(Value::as_str)
                    .unwrap_or("agent");
                // Prefer the authoritative llm_message.role when present (a
                // MessageEvent may carry source:"environment" while its
                // llm_message.role is the real user/assistant role); fall back
                // to the top-level source otherwise.
                let role = event
                    .pointer("/llm_message/role")
                    .and_then(Value::as_str)
                    .map_or_else(|| role_for_source(source), role_for_source);
                let content = event
                    .pointer("/llm_message/content")
                    .map(flatten_content)
                    .unwrap_or_default();
                let mut extra = event_identity(&event);
                if let Some(skills) = event
                    .get("activated_skills")
                    .and_then(Value::as_array)
                    .filter(|arr| !arr.is_empty())
                {
                    extra.insert("activated_skills".to_string(), Value::Array(skills.clone()));
                }

                let author = if role == "assistant" {
                    OpenHandsConnector::model_from_base_state(base_state.as_ref())
                } else {
                    None
                };
                if let Some(ref model) = author {
                    extra.insert("model".to_string(), Value::String(model.clone()));
                }

                if source == "agent"
                    && role == "assistant"
                    && let Some(id) = event.get("id").and_then(Value::as_str)
                {
                    editable_messages.insert(
                        id.to_string(),
                        EditableMessage {
                            index: messages.len(),
                            prefix: String::new(),
                        },
                    );
                }
                // Retain a blank authored slot until edits are applied. Empty
                // messages are removed only after the active branch is read.
                update_time_bounds(&mut started_at, &mut ended_at, created);
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: role.to_string(),
                    author,
                    created_at: created,
                    content,
                    extra: Value::Object(extra),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
                let injected = event
                    .get("extended_content")
                    .map(flatten_content)
                    .unwrap_or_default();
                if !injected.trim().is_empty() {
                    let mut extra = event_identity(&event);
                    extra.insert(
                        "cass".to_string(),
                        serde_json::json!({"is_injected_context": true}),
                    );
                    messages.push(NormalizedMessage {
                        idx: 0,
                        role: "system".to_string(),
                        author: Some("environment".to_string()),
                        created_at: created,
                        content: injected,
                        extra: Value::Object(extra),
                        invocations: Vec::new(),
                        snippets: Vec::new(),
                    });
                }
            }
            "ActionEvent" => {
                let tool_name = event
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let call_id = event
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(String::from);
                let arguments = action_arguments(&event);

                // The agent's pre-tool reasoning, when present, is the message
                // content; otherwise summarize the tool call.
                let thought = event
                    .get("thought")
                    .map(flatten_content)
                    .unwrap_or_default();
                let summary = event
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let final_text = event
                    .pointer("/action/message")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = if thought.trim().is_empty() {
                    String::new()
                } else {
                    format!("{thought}\n\n")
                };
                let content = if !final_text.trim().is_empty() {
                    if thought.trim() == final_text.trim() {
                        final_text.to_string()
                    } else {
                        format!("{prefix}{final_text}")
                    }
                } else if !thought.trim().is_empty() {
                    thought
                } else if !summary.trim().is_empty() {
                    format!("[Tool: {tool_name} - {summary}]")
                } else {
                    format!("[Tool: {tool_name}]")
                };

                update_time_bounds(&mut started_at, &mut ended_at, created);
                let message_index = messages.len();
                if (tool_name == "finish"
                    || event.pointer("/action/kind").and_then(Value::as_str)
                        == Some("FinishAction"))
                    && event
                        .get("source")
                        .and_then(Value::as_str)
                        .unwrap_or("agent")
                        == "agent"
                    && let Some(id) = event.get("id").and_then(Value::as_str)
                {
                    editable_messages.insert(
                        id.to_string(),
                        EditableMessage {
                            index: message_index,
                            prefix,
                        },
                    );
                }
                if let Some(id) = &call_id {
                    action_index_by_call_id.insert(id.clone(), message_index);
                }
                let author = OpenHandsConnector::model_from_base_state(base_state.as_ref());
                let mut action_extra = event_identity(&event);
                if let Some(ref model) = author {
                    action_extra.insert("model".to_string(), Value::String(model.clone()));
                }
                action_extra.insert(
                    "cass".to_string(),
                    serde_json::json!({ "tool_call_count": 1 }),
                );
                let mut invocations = vec![NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: tool_name,
                    raw_name: None,
                    call_id,
                    arguments,
                }];
                unwrap_skill_invocations(&mut invocations);
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "assistant".to_string(),
                    author,
                    created_at: created,
                    content,
                    extra: Value::Object(action_extra),
                    invocations,
                    snippets: Vec::new(),
                });
            }
            "ObservationEvent" => {
                let tool_call_id = event
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let result_text = event
                    .pointer("/observation/content")
                    .map(flatten_content)
                    .unwrap_or_default();
                let is_error = event
                    .pointer("/observation/is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(cwd) = event
                    .pointer("/observation/metadata/working_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    workspace.get_or_insert_with(|| PathBuf::from(cwd));
                }

                // Fold the result onto the originating action's invocation.
                if !tool_call_id.is_empty() {
                    attach_observation_to_action(
                        &mut messages,
                        &action_index_by_call_id,
                        tool_call_id,
                        &result_text,
                        is_error,
                    );
                }

                if result_text.trim().is_empty() {
                    continue;
                }

                let mut extra = event_identity(&event);
                if !tool_call_id.is_empty() {
                    extra.insert(
                        "tool_call_id".to_string(),
                        Value::String(tool_call_id.to_string()),
                    );
                }
                extra.insert("is_error".to_string(), Value::Bool(is_error));

                update_time_bounds(&mut started_at, &mut ended_at, created);
                // Emit the result as a first-class timeline entry. Role "tool"
                // is one of the schema's standard roles for tool results.
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "tool".to_string(),
                    author: Some("environment".to_string()),
                    created_at: created,
                    content: result_text,
                    extra: Value::Object(extra),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
            }
            "ACPToolCallEvent" if history.acp_terminal_indices.contains(&event_index) => {
                let projected = sdk_events::acp_messages(
                    &event,
                    created,
                    OpenHandsConnector::model_from_base_state(base_state.as_ref()),
                );
                if !projected.is_empty() {
                    update_time_bounds(&mut started_at, &mut ended_at, created);
                    messages.extend(projected);
                }
            }
            "MessageEditEvent" if event.get("source").and_then(Value::as_str) == Some("agent") => {
                if let (Some(target), Some(text)) = (
                    event
                        .get("target_event_id")
                        .and_then(Value::as_str)
                        .and_then(|id| editable_messages.get(id)),
                    event.get("text").and_then(Value::as_str),
                ) {
                    let message = &mut messages[target.index];
                    message.content = format!("{}{text}", target.prefix);
                    if !message.extra.get("cass").is_some_and(Value::is_object) {
                        message.extra["cass"] = serde_json::json!({});
                    }
                    message.extra["cass"]["edited"] = Value::Bool(true);
                    if let Some(id) = event.get("id") {
                        message.extra["cass"]["edit_event_id"] = id.clone();
                    }
                    message.extra["cass"]["edited_at"] = serde_json::json!(created);
                    update_time_bounds(&mut started_at, &mut ended_at, created);
                }
            }
            _ => {}
        }
    }

    messages
        .retain(|message| !message.content.trim().is_empty() || !message.invocations.is_empty());
    if messages.is_empty() {
        return Ok(None);
    }

    crate::types::reindex_messages(&mut messages);

    let title = messages
        .iter()
        .find(|m| m.role == "user")
        .or_else(|| messages.first())
        .and_then(|m| m.content.lines().next())
        .map(|line| line.chars().take(100).collect::<String>());

    let mut metadata =
        OpenHandsConnector::conversation_metadata(base_state.as_ref(), &configured_tools);
    metadata["cass"] = serde_json::json!({
        "active_leaf_event_id": history.active_leaf_id,
        "archived_event_count": history.archived_event_count,
    });

    let mut conv = NormalizedConversation {
        agent_slug: "openhands".to_string(),
        external_id,
        title,
        workspace,
        source_path,
        started_at,
        ended_at,
        metadata,
        messages,
    };
    selected.root.apply_workspace_rewrite(&mut conv);
    Ok(Some(conv))
}

fn scan_openhands_with_callback(
    ctx: &ScanContext,
    hooks: &mut SourceGroupHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let excluded_paths = excluded_scan_paths_from_env()?;
    let mut first_read_error: Option<anyhow::Error> = None;
    let mut read_failure_count = 0_usize;
    let mut record_failure = |path: &Path, error: anyhow::Error| {
        read_failure_count = read_failure_count.saturating_add(1);
        tracing::warn!(conversation = %path.display(), error = %error, "openhands: skipping unreadable selected conversation");
        if first_read_error.is_none() {
            first_read_error = Some(error);
        }
    };
    for selected in OpenHandsConnector::conversation_sources(ctx, &excluded_paths) {
        let parsed = selected
            .selected_event_files(ctx.since_ts, &excluded_paths)
            .and_then(|event_files| {
                let Some(event_files) = event_files else {
                    return Ok(None);
                };
                let snapshot = ConversationSnapshot::capture(&selected, &event_files)?;
                if !hooks.should_scan(&snapshot.files.group) {
                    // A host predicate may itself change event membership.
                    snapshot.check(&selected, &excluded_paths)?;
                    return Ok(None);
                }
                ctx.tick();
                snapshot.check(&selected, &excluded_paths)?;
                let conversation =
                    parse_conversation(&selected, &event_files, snapshot.base_state.as_deref())?;
                snapshot.check(&selected, &excluded_paths)?;
                Ok(conversation.map(|conversation| (conversation, snapshot)))
            });
        match parsed {
            Ok(Some((conversation, snapshot))) => {
                // A callback error takes precedence over a deferred source
                // error and stops traversal immediately.
                on_conversation(conversation).with_context(|| {
                    format!(
                        "emit OpenHands conversation {}",
                        selected.directory.display()
                    )
                })?;
                if let Err(error) = snapshot.check(&selected, &excluded_paths) {
                    record_failure(&selected.directory, error);
                    continue;
                }
                hooks.complete(&snapshot.files.group, 1)?;
            }
            Ok(None) => {}
            Err(error) => record_failure(&selected.directory, error),
        }
    }
    for selected in trajectory::selections(ctx, &excluded_paths) {
        let path = &selected.source.source_path;
        match selected.read(ctx, hooks) {
            Ok(Some((conversation, snapshot))) => {
                on_conversation(conversation)
                    .with_context(|| format!("emit OpenHands trajectory {}", path.display()))?;
                if let Err(error) = selected.check(&snapshot) {
                    record_failure(path, error);
                } else {
                    hooks.complete(&snapshot.group, 1)?;
                }
            }
            Ok(None) => {}
            Err(error) => record_failure(path, error),
        }
    }

    first_read_error.map_or_else(
        || Ok(()),
        |error| {
            Err(error.context(format!(
                "failed to read {read_failure_count} OpenHands conversation source(s)"
            )))
        },
    )
}

fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
    let excluded_paths = excluded_scan_paths_from_env()?;
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for selected in OpenHandsConnector::conversation_sources(ctx, &excluded_paths) {
        let Some(event_files) = selected.selected_event_files(ctx.since_ts, &excluded_paths)?
        else {
            continue;
        };
        let root = &selected.root;
        // The base_state.json is a metadata sidecar (model, tools, skills).
        if let Some(base_state_path) = selected.base_state()?
            && seen.insert(dedupe_path_key(base_state_path))
        {
            out.push(
                DiscoveredSourceFile::new(
                    "openhands",
                    root,
                    base_state_path.to_path_buf(),
                    DiscoveredSourceRole::MetadataSidecar,
                    false,
                )
                .with_fs_metadata(),
            );
        }

        // Each event file is a required primary-session-log fragment.
        for event_path in event_files {
            if !seen.insert(dedupe_path_key(&event_path)) {
                continue;
            }
            out.push(
                DiscoveredSourceFile::new(
                    "openhands",
                    root,
                    event_path,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata(),
            );
        }
    }

    for selected in trajectory::selections(ctx, &excluded_paths) {
        if !seen.contains(&dedupe_path_key(&selected.source.source_path))
            && selected
                .read(ctx, &mut SourceGroupHooks::default())?
                .is_some()
        {
            out.push(selected.source);
        }
    }
    Ok(out)
}

impl Connector for OpenHandsConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("openhands").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            convs.push(conv);
            Ok(())
        })?;
        Ok(convs)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn supports_source_boundaries(&self) -> bool {
        // A receipt for the first event and existing sidecars cannot capture
        // a newly appended event or a base_state.json which first appears
        // later. The trait's streaming fallback preserves every new turn.
        false
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        discover_sources(ctx)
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
        scan_openhands_with_callback(ctx, hooks, on_conversation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::assert_discovery_covers_scan_sources;
    use crate::connectors::{SourceCompletion, SourceScanHooks};
    use std::path::Path;
    use tempfile::TempDir;

    /// Path to the checked-in realistic fixture conversation directory.
    fn fixture_conversation_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures")
            .join("openhands")
            .join("conversations")
            .join("a1b2c3d4e5f64718a9b0c1d2e3f40516")
    }

    fn fixture_ctx() -> ScanContext {
        let dir = fixture_conversation_dir();
        ScanContext::with_roots(dir.clone(), vec![ScanRoot::local(dir)], None)
    }

    #[test]
    fn new_creates_connector() {
        let _ = OpenHandsConnector::new();
        let _ = OpenHandsConnector;
    }

    #[test]
    fn default_detection_scopes_to_openhands_base_data_dir() {
        // The checked-in fixture base holds conversations/<uuid>/events;
        // default detection with THIS base as data_dir must scan here, not
        // the machine's real ~/.openhands/conversations.
        let base = fixture_conversation_dir()
            .parent()
            .and_then(Path::parent)
            .expect("fixture base")
            .to_path_buf();
        assert!(base.join("conversations").is_dir());

        let convs = OpenHandsConnector::new()
            .scan(&ScanContext::local_default(base, None))
            .unwrap();
        assert_eq!(
            convs.len(),
            1,
            "default detection with an openhands-base data_dir must scan that base"
        );
    }

    #[test]
    fn is_conversation_dir_requires_events_subdir() {
        let dir = TempDir::new().unwrap();
        assert!(!OpenHandsConnector::is_conversation_dir(dir.path()));
        fs::create_dir_all(dir.path().join("events")).unwrap();
        assert!(OpenHandsConnector::is_conversation_dir(dir.path()));
    }

    #[test]
    fn event_files_sort_by_numeric_ordinal_past_99999() {
        let dir = TempDir::new().unwrap();
        let events = dir.path().join("events");
        fs::create_dir_all(&events).unwrap();
        // Names chosen so a lexical sort would wrongly place event-100000/100001
        // BEFORE event-99999. Written in non-sorted order to defeat readdir luck.
        for name in [
            "event-100001-cccc.json",
            "event-00009-aaaa.json",
            "event-100000-bbbb.json",
            "event-99999-dddd.json",
        ] {
            fs::write(events.join(name), "{}").unwrap();
        }
        let got: Vec<String> = OpenHandsConnector::event_files(dir.path())
            .unwrap()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            got,
            vec![
                "event-00009-aaaa.json".to_string(),
                "event-99999-dddd.json".to_string(),
                "event-100000-bbbb.json".to_string(),
                "event-100001-cccc.json".to_string(),
            ],
            "event files must sort by numeric ordinal, not lexically",
        );
    }

    #[test]
    fn event_files_are_sorted_and_filtered() {
        let dir = TempDir::new().unwrap();
        let events = dir.path().join("events");
        fs::create_dir_all(&events).unwrap();
        fs::write(events.join("event-00002-z.json"), "{}").unwrap();
        fs::write(events.join("event-00000-a.json"), "{}").unwrap();
        fs::write(events.join("event-00001-m.json"), "{}").unwrap();
        fs::write(events.join("notes.txt"), "ignore").unwrap();
        fs::write(events.join("base_state.json"), "{}").unwrap();

        let files = OpenHandsConnector::event_files(dir.path()).unwrap();
        let names: Vec<_> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            vec![
                "event-00000-a.json",
                "event-00001-m.json",
                "event-00002-z.json"
            ]
        );
    }

    #[test]
    fn discovery_covers_scan_sources_for_fixture() {
        let ctx = fixture_ctx();
        let connector = OpenHandsConnector::new();
        assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn discovery_finds_fixture_event_files_and_base_state() {
        let ctx = fixture_ctx();
        let connector = OpenHandsConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();

        assert!(
            discovered
                .iter()
                .any(|d| d.source_path.ends_with("base_state.json")
                    && d.role == DiscoveredSourceRole::MetadataSidecar
                    && !d.required_for_reconstruction),
            "base_state.json should be discovered as an optional metadata sidecar"
        );
        let event_count = discovered
            .iter()
            .filter(|d| d.role == DiscoveredSourceRole::PrimarySessionLog)
            .count();
        assert!(
            event_count >= 8,
            "expected the fixture's event files to be discovered, got {event_count}"
        );
        assert!(
            discovered.iter().all(|d| d.provider_slug == "openhands"),
            "every discovered source should be tagged openhands"
        );
    }

    #[test]
    fn scan_parses_fixture_into_messages_and_invocations() {
        let ctx = fixture_ctx();
        let connector = OpenHandsConnector::new();
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1, "fixture is a single conversation");
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "openhands");
        assert_eq!(
            conv.external_id.as_deref(),
            Some("a1b2c3d4-e5f6-4718-a9b0-c1d2e3f40516"),
            "external_id should come from base_state.json id"
        );
        assert_eq!(conv.metadata["model"], "openai/gpt-5.1");
        assert!(conv.started_at.is_some() && conv.ended_at.is_some());
        assert!(conv.started_at.unwrap() <= conv.ended_at.unwrap());

        // SystemPromptEvent contributes no message but populates tool metadata.
        let tool_meta = conv.metadata["tools"]
            .as_array()
            .expect("tools metadata array");
        assert!(tool_meta.iter().any(|t| t == "terminal"));
        assert!(tool_meta.iter().any(|t| t == "file_editor"));

        // Roles: at least one user, assistant, and tool message.
        assert!(conv.messages.iter().any(|m| m.role == "user"));
        assert!(conv.messages.iter().any(|m| m.role == "assistant"));
        assert!(conv.messages.iter().any(|m| m.role == "tool"));

        // Sequential indices.
        for (i, m) in conv.messages.iter().enumerate() {
            assert_eq!(m.idx, i64::try_from(i).unwrap());
        }
    }

    #[test]
    fn first_user_message_is_first_in_timeline() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];
        // The first event after the system prompt is a user MessageEvent.
        assert_eq!(conv.messages[0].role, "user");
        assert!(
            conv.messages[0].content.contains("uuid_service"),
            "first user message content should be preserved, got: {}",
            conv.messages[0].content
        );
    }

    #[test]
    fn action_event_yields_assistant_message_with_invocation() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];

        let action_msg = conv
            .messages
            .iter()
            .find(|m| m.invocations.iter().any(|inv| inv.name == "file_editor"))
            .expect("file_editor action message");
        assert_eq!(action_msg.role, "assistant");
        let inv = &action_msg.invocations[0];
        assert_eq!(inv.kind, "tool");
        assert_eq!(inv.call_id.as_deref(), Some("call_view_readme_0001"));
        // Arguments parsed from the JSON-string form.
        assert_eq!(inv.arguments.as_ref().unwrap()["command"], "view");
        assert_eq!(
            inv.arguments.as_ref().unwrap()["path"],
            "/mnt/2TBSSD/Projects/uuid_service/README.md"
        );
    }

    #[test]
    fn observation_joins_action_by_call_id() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];

        let action_msg = conv
            .messages
            .iter()
            .find(|m| {
                m.invocations
                    .iter()
                    .any(|inv| inv.call_id.as_deref() == Some("call_view_readme_0001"))
            })
            .expect("action message with call id");

        let result = action_msg
            .extra
            .pointer("/cass/tool_result/content")
            .and_then(Value::as_str)
            .expect("tool_result folded onto action via call_id");
        assert!(
            result.contains("UUID Service"),
            "observation content should be joined onto the action, got: {result}"
        );
        assert_eq!(
            action_msg
                .extra
                .pointer("/cass/tool_result/is_error")
                .and_then(Value::as_bool),
            Some(false)
        );
    }

    #[test]
    fn observation_also_emitted_as_tool_message() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];

        let tool_msg = conv
            .messages
            .iter()
            .find(|m| {
                m.role == "tool"
                    && m.extra.get("tool_call_id").and_then(Value::as_str)
                        == Some("call_view_readme_0001")
            })
            .expect("synthetic tool-result message");
        assert_eq!(tool_msg.author.as_deref(), Some("environment"));
        assert!(tool_msg.content.contains("UUID Service"));
    }

    #[test]
    fn activated_skills_preserved_as_message_metadata() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];

        let skilled = conv
            .messages
            .iter()
            .find(|m| m.extra.get("activated_skills").is_some())
            .expect("a message with activated_skills");
        let skills = skilled.extra["activated_skills"]
            .as_array()
            .expect("activated_skills array");
        assert!(skills.iter().any(|s| s == "docker"));
    }

    #[test]
    fn timeline_ordering_is_preserved() {
        let ctx = fixture_ctx();
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        let conv = &convs[0];

        // Every action message must precede its joined tool-result message.
        for (action_idx, msg) in conv.messages.iter().enumerate() {
            for inv in &msg.invocations {
                let Some(call_id) = inv.call_id.as_deref() else {
                    continue;
                };
                let result_pos = conv.messages.iter().position(|m| {
                    m.role == "tool"
                        && m.extra.get("tool_call_id").and_then(Value::as_str) == Some(call_id)
                });
                if let Some(result_idx) = result_pos {
                    assert!(
                        action_idx < result_idx,
                        "action for {call_id} (idx {action_idx}) must precede its result (idx {result_idx})"
                    );
                }
            }
        }
    }

    #[test]
    fn scan_with_callback_matches_scan() {
        let ctx = fixture_ctx();
        let connector = OpenHandsConnector::new();
        let scanned = connector.scan(&ctx).unwrap();
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conv| {
                streamed.push(conv);
                Ok(())
            })
            .unwrap();

        assert_eq!(streamed.len(), scanned.len());
        assert_eq!(streamed[0].messages.len(), scanned[0].messages.len());
    }

    #[test]
    fn discovery_finds_conversation_under_parent_root() {
        // Point at the conversations/ parent rather than the conversation dir.
        let parent = fixture_conversation_dir().parent().unwrap().to_path_buf();
        let ctx = ScanContext::with_roots(parent.clone(), vec![ScanRoot::local(parent)], None);
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1, "should resolve nested conversation dir");
    }

    #[test]
    fn scan_returns_empty_for_missing_root() {
        let ctx = ScanContext::with_roots(
            PathBuf::from("/no/such/openhands"),
            vec![ScanRoot::local(PathBuf::from("/no/such/openhands"))],
            None,
        );
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn since_ts_in_future_skips_conversation() {
        let ctx = ScanContext::with_roots(
            fixture_conversation_dir(),
            vec![ScanRoot::local(fixture_conversation_dir())],
            Some(i64::MAX),
        );
        let convs = OpenHandsConnector::new().scan(&ctx).unwrap();
        assert!(
            convs.is_empty(),
            "future since_ts should skip older fixture"
        );
    }

    #[test]
    fn scan_with_source_boundaries_uses_truthful_streaming_fallback() {
        let ctx = fixture_ctx();
        let connector = OpenHandsConnector::new();
        assert!(!connector.supports_source_boundaries());

        let mut emitted = Vec::new();
        let mut should_scan = |_: &DiscoveredSourceFile| {
            panic!("a first-event fingerprint cannot authorize an OpenHands resume skip")
        };
        let mut on_complete = |_: &SourceCompletion| -> Result<()> {
            panic!("the fallback must not certify an incomplete reconstruction set")
        };
        let mut hooks = SourceScanHooks {
            should_scan_source: Some(&mut should_scan),
            on_source_complete: Some(&mut on_complete),
        };
        connector
            .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conv| {
                emitted.push(conv);
                Ok(())
            })
            .unwrap();
        assert_eq!(emitted.len(), 1);
    }
}
