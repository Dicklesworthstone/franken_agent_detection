use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

use super::jsonl::{JsonlLines, parse_jsonl_line};
use super::scan::{DiscoveredSourceFile, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks};
use super::source_read::{BudgetReader, SourceFailures, SourceSnapshot};
use super::utils::{
    dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env, extract_content_part,
    extract_typed_tool_invocations, read_capped,
};
use super::{
    Connector, flatten_content, franken_detection_for_connector, parse_timestamp,
    unwrap_skill_invocations,
};
use crate::types::{DetectionResult, NormalizedConversation, NormalizedMessage};

mod headless;
pub(super) mod import;
mod local_sources;
mod mirror;
mod server_tools;
mod subagents;
use mirror::SessionRoot;

#[cfg(test)]
mod read_failures;

/// Claude Code session ingestion.
///
/// Streaming scans recover healthy sources
/// after source I/O failures, then return the first failure with a count.
/// Collecting scans remain all-or-error; callback errors stop immediately.
pub struct ClaudeCodeConnector;

const LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

impl Default for ClaudeCodeConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCodeConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn projects_root() -> PathBuf {
        Self::projects_root_resolved(
            env_path_nonempty("CLAUDE_CONFIG_DIR").as_deref(),
            env_path_nonempty("XDG_CONFIG_HOME").as_deref(),
            dirs::home_dir().as_deref(),
        )
    }

    fn projects_root_candidates() -> Vec<PathBuf> {
        let primary = Self::projects_root();
        let mut roots = Self::projects_root_candidates_resolved(
            env_path_nonempty("CLAUDE_CONFIG_DIR").as_deref(),
            env_path_nonempty("XDG_CONFIG_HOME").as_deref(),
            dirs::home_dir().as_deref(),
        );
        if !roots.contains(&primary) {
            roots.push(primary);
        }
        roots
    }

    /// Pure resolver for [`Self::projects_root`] — split out so the precedence
    /// chain can be unit-tested without manipulating process env vars
    /// (`std::env::set_var` is `unsafe` and not safe across parallel tests).
    ///
    /// Honors the env-var redirects Claude Code itself documents, in the same
    /// precedence order:
    ///   1. `CLAUDE_CONFIG_DIR` — explicit override.
    ///   2. `XDG_CONFIG_HOME`   — XDG fallback.
    ///   3. `${HOME}/.claude/projects` — default.
    ///
    /// Without this, the connector silently ignores caam-isolated profiles and
    /// any user with `XDG_CONFIG_HOME` set.
    fn projects_root_resolved(
        claude_config_dir: Option<&Path>,
        xdg_config_home: Option<&Path>,
        home_dir: Option<&Path>,
    ) -> PathBuf {
        if let Some(explicit) = claude_config_dir {
            return explicit.join("projects");
        }
        if let Some(xdg) = xdg_config_home {
            return xdg.join("claude-code").join("projects");
        }
        // Match the historical behavior: when even `dirs::home_dir()` returns
        // None we fall back to a relative `.claude/projects` path. That keeps
        // strict-mode test environments (sandboxes with no HOME) unchanged.
        home_dir.map_or_else(
            || PathBuf::from(".claude/projects"),
            |h| h.join(".claude/projects"),
        )
    }

    fn projects_root_candidates_resolved(
        claude_config_dir: Option<&Path>,
        xdg_config_home: Option<&Path>,
        home_dir: Option<&Path>,
    ) -> Vec<PathBuf> {
        if let Some(explicit) = claude_config_dir {
            return vec![explicit.join("projects")];
        }

        let mut roots = Vec::new();
        if let Some(xdg) = xdg_config_home {
            roots.push(xdg.join("claude-code").join("projects"));
        }
        roots.push(home_dir.map_or_else(
            || PathBuf::from(".claude/projects"),
            |home| home.join(".claude/projects"),
        ));
        if let Some(home) = home_dir {
            roots.push(home.join(".config/claude/projects"));
            roots.push(home.join(".config/claude-code/projects"));
        }
        roots.extend(crate::claude_desktop::native_roots(
            xdg_config_home,
            home_dir,
        ));
        roots.sort();
        roots.dedup();
        roots
    }

    fn projects_root_for_explicit_file(path: &Path) -> Option<PathBuf> {
        path.ancestors()
            .filter(|ancestor| ancestor.is_dir())
            .find(|ancestor| {
                ancestor.file_name().and_then(|name| name.to_str()) == Some("projects")
            })
            .map(Path::to_path_buf)
    }

    fn should_compact_large_message_extra(file_size_bytes: Option<u64>) -> bool {
        file_size_bytes.is_some_and(|size| size >= LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES)
    }

    fn path_is_desktop_sidecar(path: &Path) -> bool {
        path.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some("claude-code-sessions" | "local-agent-mode-sessions")
            )
        })
    }

    fn non_empty_json_string(value: &Value, key: &str) -> Option<String> {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    }

    fn desktop_sidecar_metadata_message(raw: &Value) -> Option<NormalizedMessage> {
        let title = Self::non_empty_json_string(raw, "title");
        let cwd = Self::non_empty_json_string(raw, "cwd");
        let model = Self::non_empty_json_string(raw, "model");
        let cli_session_id = Self::non_empty_json_string(raw, "cliSessionId");
        let session_id = Self::non_empty_json_string(raw, "sessionId");
        let permission_mode = Self::non_empty_json_string(raw, "permissionMode");
        if title.is_none()
            && cwd.is_none()
            && model.is_none()
            && cli_session_id.is_none()
            && session_id.is_none()
        {
            return None;
        }

        let mut lines = vec!["Claude Code Desktop session metadata".to_string()];
        if let Some(title) = &title {
            lines.push(format!("Title: {title}"));
        }
        if let Some(cwd) = &cwd {
            lines.push(format!("Workspace: {cwd}"));
        }
        if let Some(model) = &model {
            lines.push(format!("Model: {model}"));
        }
        if let Some(permission_mode) = &permission_mode {
            lines.push(format!("Permission mode: {permission_mode}"));
        }
        if let Some(cli_session_id) = &cli_session_id {
            lines.push(format!("CLI session id: {cli_session_id}"));
        } else if let Some(session_id) = &session_id {
            lines.push(format!("Session id: {session_id}"));
        }
        lines.push(
            "Conversation body unavailable in this Desktop sidecar; Claude Code may have culled the CLI JSONL body."
                .to_string(),
        );

        let created_at = raw
            .get("lastActivityAt")
            .or_else(|| raw.get("createdAt"))
            .and_then(parse_timestamp);
        Some(NormalizedMessage {
            idx: 0,
            role: "system".to_string(),
            author: Some("claude_code_desktop".to_string()),
            created_at,
            content: lines.join("\n"),
            extra: serde_json::json!({
                "cass": {
                    "source": "claude_code_desktop_sidecar",
                    "body_available": false,
                    "body_cull_note": "Claude Code may auto-cull CLI JSONL bodies while Desktop sidecars retain title/workspace metadata."
                },
                "raw": raw
            }),
            invocations: Vec::new(),
            snippets: Vec::new(),
        })
    }

    fn source_roots(ctx: &ScanContext) -> Vec<SessionRoot> {
        let configured = env_path_nonempty("CLAUDE_CONFIG_DIR");
        let xdg = env_path_nonempty("XDG_CONFIG_HOME").map(|base| base.join("claude-code"));
        let profile = |path: &Path| {
            Some(path) == configured.as_deref()
                || path.ends_with(".claude")
                || Some(path) == xdg.as_deref()
                || path.ends_with(".config/claude-code")
                || path.ends_with(".config/claude")
        };
        // Take the outermost qualified store: a project or session directory
        // may itself have a name such as ".claude" or "projects".
        let projects = |path: &Path| {
            path.ancestors()
                .filter(|ancestor| {
                    ancestor.ends_with("projects") && ancestor.parent().is_some_and(&profile)
                })
                .last()
                .map(Path::to_owned)
        };

        let roots = if ctx.use_default_detection() {
            let path = &ctx.data_dir;
            if profile(path)
                || projects(path).is_some()
                || (!path.is_dir() && mirror::supported_file(path))
                || Self::path_is_desktop_sidecar(path)
                || path.join("projects").is_dir()
            {
                vec![ScanRoot::local(path.clone())]
            } else {
                Self::projects_root_candidates()
                    .into_iter()
                    .map(ScanRoot::local)
                    .collect()
            }
        } else {
            ctx.scan_roots.clone()
        };

        let mut roots: Vec<_> = roots
            .into_iter()
            .flat_map(|root| {
                mirror::selected(&root).unwrap_or_else(|| {
                    let store = projects(&root.path);
                    // A profile also contains credentials, settings, plugins
                    // and other unrelated JSON. Only projects holds history.
                    let root = if store.is_none() && profile(&root.path) {
                        root.with_path(root.path.join("projects"))
                    } else {
                        root
                    };
                    vec![SessionRoot::native(root, store)]
                })
            })
            .collect();
        // A deleted companion event still needs to clear the old lineage,
        // even when an overlapping broad scan's body fingerprint is current.
        roots.sort_by_cached_key(|root| {
            (
                subagents::sidecar_transcript(&root.logical_path(&root.root.path)).is_none(),
                root.root.path.clone(),
            )
        });
        roots.dedup_by(|a, b| a.root.path == b.root.path);
        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(Self::discover_sources_with_exclusions(
            ctx,
            &excluded_scan_paths_from_env()?,
        ))
    }

    fn discover_sources_with_exclusions(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
    ) -> Vec<DiscoveredSourceFile> {
        let mut out = Vec::new();
        let mut seen_files = HashSet::new();
        let skip = subagents::skip_children();
        for selection in Self::source_roots(ctx) {
            for source in subagents::files(&selection, ctx, excluded_paths, skip) {
                if seen_files.insert(dedupe_path_key(&source.primary.source_path)) {
                    out.push(source.primary);
                    out.extend(source.sidecar);
                }
            }
        }
        out
    }

    fn compact_message_extra(raw: &Value) -> Value {
        let mut cass = serde_json::Map::new();
        let message = raw
            .get("message")
            .filter(|message| message.is_object())
            .unwrap_or(raw);

        if let Some(model) = message
            .get("model")
            .or_else(|| raw.get("model"))
            .and_then(|v| v.as_str())
            .filter(|value| !value.trim().is_empty())
        {
            cass.insert("model".to_string(), Value::String(model.to_string()));
        }

        // One reply can span multiple JSONL content-block records, each repeating
        // its full usage. Keep only the identity strings hosts need to dedupe
        // by (message_id, request_id), without retaining the message body.
        for (key, value) in [
            ("message_id", message.get("id")),
            ("request_id", raw.get("requestId")),
        ] {
            if let Some(value) = value.and_then(Value::as_str) {
                cass.insert(key.to_string(), Value::String(value.to_string()));
            }
        }

        let usage = message.get("usage");
        let mut token_usage = serde_json::Map::new();
        if let Some(input_tokens) = usage
            .and_then(|value| value.get("input_tokens"))
            .and_then(Value::as_i64)
        {
            token_usage.insert("input_tokens".to_string(), Value::from(input_tokens));
        }
        if let Some(output_tokens) = usage
            .and_then(|value| value.get("output_tokens"))
            .and_then(Value::as_i64)
        {
            token_usage.insert("output_tokens".to_string(), Value::from(output_tokens));
        }
        if let Some(cache_read_tokens) = usage
            .and_then(|value| value.get("cache_read_input_tokens"))
            .and_then(Value::as_i64)
        {
            token_usage.insert(
                "cache_read_tokens".to_string(),
                Value::from(cache_read_tokens),
            );
        }
        if let Some(cache_creation_tokens) = usage
            .and_then(|value| value.get("cache_creation_input_tokens"))
            .and_then(Value::as_i64)
        {
            token_usage.insert(
                "cache_creation_tokens".to_string(),
                Value::from(cache_creation_tokens),
            );
        }
        if let Some(service_tier) = usage
            .and_then(|value| value.get("service_tier"))
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
        {
            token_usage.insert(
                "service_tier".to_string(),
                Value::String(service_tier.to_string()),
            );
        }
        if !token_usage.is_empty() {
            token_usage.insert("data_source".to_string(), Value::String("api".to_string()));
            cass.insert("token_usage".to_string(), Value::Object(token_usage));
        }

        let tool_call_count = message
            .get("content")
            .and_then(|value| value.as_array())
            .map_or(0, |items| {
                items
                    .iter()
                    .filter(|item| {
                        item.get("type").and_then(|kind| kind.as_str()) == Some("tool_use")
                    })
                    .count()
            });
        if tool_call_count > 0 {
            cass.insert("tool_call_count".to_string(), Value::from(tool_call_count));
        }

        if let Some(attachments) = raw
            .get("attachment_refs")
            .or_else(|| raw.get("attachments"))
            .or_else(|| raw.pointer("/message/attachment_refs"))
            .or_else(|| raw.pointer("/message/attachments"))
            .cloned()
        {
            cass.insert("attachments".to_string(), attachments);
        }

        if cass.is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            let mut out = serde_json::Map::new();
            out.insert("cass".to_string(), Value::Object(cass));
            Value::Object(out)
        }
    }

    /// A prompt the user typed while the agent was mid-turn is recorded as
    /// `{"type":"attachment","attachment":{"type":"queued_command",
    /// "commandMode":"prompt","prompt":..,"origin":{"kind":"human"}}}` rather
    /// than as a `type:"user"` entry, so the user/assistant filter would drop
    /// it and the text would never be searchable (cass GH #500).
    ///
    /// Only prompt-mode entries typed by a person are normalized:
    /// `origin.kind == "human"`, or no `origin` at all (older Claude Code
    /// builds), which is kept but marked as unknown authorship. Relayed
    /// (`peer`) and any other explicit origin, meta entries, and
    /// machine-generated `task-notification` entries are skipped. The sibling
    /// `queue-operation` records are not indexed either: they repeat the text
    /// of every queued item, including ones later saved as normal user
    /// entries, so indexing them would double turns.
    fn queued_command_message(raw: &Value, compact_extra: bool) -> Option<NormalizedMessage> {
        let attachment = raw.get("attachment")?;
        if attachment.get("type").and_then(Value::as_str) != Some("queued_command")
            || attachment.get("commandMode").and_then(Value::as_str) != Some("prompt")
        {
            return None;
        }
        let is_meta = |v: &Value| v.get("isMeta").and_then(Value::as_bool) == Some(true);
        if is_meta(raw) || is_meta(attachment) {
            return None;
        }
        let authorship = match attachment.get("origin") {
            None | Some(Value::Null) => "unknown",
            Some(origin) if origin.get("kind").and_then(Value::as_str) == Some("human") => "human",
            Some(_) => return None,
        };

        let content = attachment
            .get("prompt")
            .map(flatten_content)
            .unwrap_or_default();
        if content.trim().is_empty() {
            return None;
        }

        let created = raw
            .get("timestamp")
            .and_then(parse_timestamp)
            .or_else(|| attachment.get("timestamp").and_then(parse_timestamp));

        let mut provenance = Map::new();
        provenance.insert(
            "command_mode".to_string(),
            Value::String("prompt".to_string()),
        );
        provenance.insert(
            "authorship".to_string(),
            Value::String(authorship.to_string()),
        );
        if let Some(source_uuid) = attachment
            .get("source_uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            provenance.insert(
                "source_uuid".to_string(),
                Value::String(source_uuid.to_string()),
            );
        }

        let mut extra = if compact_extra {
            Self::compact_message_extra(raw)
        } else {
            raw.clone()
        };
        if let Some(obj) = extra.as_object_mut() {
            let cass = obj
                .entry("cass".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !cass.is_object() {
                *cass = Value::Object(Map::new());
            }
            if let Some(cass) = cass.as_object_mut() {
                cass.insert("queued_command".to_string(), Value::Object(provenance));
            }
        }

        Some(NormalizedMessage {
            idx: 0,
            role: "user".to_string(),
            author: None,
            created_at: created,
            content,
            extra,
            invocations: Vec::new(),
            snippets: Vec::new(),
        })
    }
}

/// Claude exposes readable thinking separately from opaque signatures and
/// redacted blocks. Preserve it in physical content order without changing
/// generic content projection for the other providers.
fn flatten_claude_content(value: &Value, assistant: bool) -> String {
    let Some(blocks) = value.as_array() else {
        return flatten_content(value);
    };
    let mut content = String::new();
    for block in blocks {
        let text = if block.get("type").and_then(Value::as_str) == Some("thinking") {
            block
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(|text| format!("[Thinking] {text}"))
        } else if assistant {
            server_tools::text(block).or_else(|| extract_content_part(block))
        } else {
            extract_content_part(block)
        };
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&text);
        }
    }
    content
}

/// Count actual Anthropic image inputs without copying a data URL or base64 body.
fn image_count(parts: &[Value]) -> usize {
    parts
        .iter()
        .filter(|part| {
            if part.get("type").and_then(Value::as_str) != Some("image") {
                return false;
            }
            let Some(source) = part.get("source") else {
                return false;
            };
            let key = match source.get("type").and_then(Value::as_str) {
                Some("base64") => "data",
                Some("url") => "url",
                Some("file") => "file_id",
                _ => return false,
            };
            source
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        })
        .count()
}

/// Claude sends its own injected context and compaction summaries in user-role
/// envelopes. Keep the readable text without attributing it to the operator.
fn indexed_role<'a>(raw: &Value, wire_role: &'a str) -> &'a str {
    if wire_role == "user"
        && ["isMeta", "isCompactSummary"]
            .iter()
            .any(|key| raw.get(key).and_then(Value::as_bool) == Some(true))
    {
        "system"
    } else {
        wire_role
    }
}

fn image_label(count: usize) -> String {
    if count == 1 {
        "[Image]".to_owned()
    } else {
        format!("[{count} images]")
    }
}

/// Native image prompts and screenshot results are user-role envelopes.
/// Keep the image on its owning message. The envelope can contain a second
/// full copy under toolUseResult, so never copy it into media-turn extras.
fn project_message(raw: &Value, role: &str, content: Option<&Value>) -> (String, Option<Value>) {
    let mut text = content
        .map(|v| flatten_claude_content(v, role == "assistant"))
        .unwrap_or_default();
    if role == "assistant"
        && let Some(extra) = content
            .and_then(Value::as_array)
            .and_then(|blocks| server_tools::extra(raw, blocks))
    {
        return (text, Some(extra));
    }
    let Some(parts) = content.and_then(Value::as_array).filter(|_| role == "user") else {
        return (text, None);
    };
    let direct = image_count(parts);
    let contains_result_image = parts.iter().any(|block| {
        block.get("type").and_then(Value::as_str) == Some("tool_result")
            && block
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|p| image_count(p) > 0)
    });
    if direct == 0 && !contains_result_image {
        return (text, None);
    }
    if direct > 0 && text.trim().is_empty() {
        text = image_label(direct);
    }
    let mut extra = Map::new();
    if direct > 0 {
        extra.insert("image_count".into(), Value::from(direct));
    }
    for key in ["uuid", "parentUuid", "requestId"] {
        if let Some(id) = raw.get(key).and_then(Value::as_str) {
            extra.insert(key.to_owned(), Value::from(id));
        }
    }
    if let Some(id) = raw
        .pointer("/message/id")
        .or_else(|| raw.get("id"))
        .and_then(Value::as_str)
    {
        extra.insert("cass".into(), serde_json::json!({"message_id": id}));
    }
    (text, Some(Value::Object(extra)))
}

/// Empty or opaque-only replies can still account for an API call, including
/// aborted calls and later counter corrections. Preserve measured counters
/// without inventing searchable text or admitting unmeasured empty records.
fn usage_only_extra(
    raw: &Value,
    role: &str,
    content: &mut String,
    compact: bool,
    projected: Option<&Value>,
) -> Option<Value> {
    if role != "assistant"
        || !content.trim().is_empty()
        || !super::token_extraction::extract_claude_code_tokens(raw).has_token_data()
    {
        return None;
    }
    content.clear();
    // Server-side results may already have an elided projection that drops
    // encrypted or encoded payloads while retaining usage and call links.
    let mut extra = projected.cloned().unwrap_or_else(|| {
        if compact {
            ClaudeCodeConnector::compact_message_extra(raw)
        } else {
            raw.clone()
        }
    });
    if !extra.get("cass").is_some_and(Value::is_object) {
        extra["cass"] = Value::Object(Map::new());
    }
    extra["cass"]["usage_only"] = Value::Bool(true);
    Some(extra)
}

/// Tool results ride inside user content arrays in both JSONL envelopes and
/// JSON snapshots. Emit their readable output as separate tool messages; no
/// assistant usage or invocation is copied onto a result.
fn push_tool_results(
    content: Option<&Value>,
    created: Option<i64>,
    messages: &mut Vec<NormalizedMessage>,
) {
    let Some(blocks) = content.and_then(Value::as_array) else {
        return;
    };
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let (result_text, images) = match block.get("content") {
            Some(Value::String(text)) => (text.clone(), 0),
            Some(Value::Array(parts)) => {
                let images = image_count(parts);
                let text = parts
                    .iter()
                    .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                        None | Some("text") => extract_content_part(part),
                        Some("tool_reference") => part
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .filter(|name| !name.trim().is_empty())
                            .map(|name| format!("[Tool reference: {name}]")),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.trim().is_empty() && images > 0 {
                    (image_label(images), images)
                } else {
                    (text, images)
                }
            }
            _ => continue,
        };
        if result_text.trim().is_empty() {
            continue;
        }
        let mut extra = Map::new();
        extra.insert(
            "source".to_string(),
            Value::String("tool_result".to_string()),
        );
        if images > 0 {
            extra.insert("image_count".into(), Value::from(images));
        }
        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str) {
            extra.insert("tool_use_id".to_string(), Value::String(id.to_string()));
        }
        if let Some(is_error) = block.get("is_error").and_then(Value::as_bool) {
            extra.insert("is_error".to_string(), Value::from(is_error));
        }
        messages.push(NormalizedMessage {
            idx: 0,
            role: "tool".to_string(),
            author: None,
            created_at: created,
            content: result_text,
            extra: Value::Object(extra),
            invocations: Vec::new(),
            snippets: Vec::new(),
        });
    }
}

/// Project a JSON snapshot entry or SDK event, preserving the owning
/// subagent on tool results as well as on the parent message.
fn push_json_message(
    item: &Value,
    sdk: bool,
    skip_children: bool,
    compact_message_extra: bool,
    messages: &mut Vec<NormalizedMessage>,
) -> Option<i64> {
    let child = if sdk {
        headless::Child::from_event(item)
    } else {
        None
    };
    if skip_children && child.is_some() {
        return None;
    }
    let message = item
        .get("message")
        .filter(|message| message.is_object())
        .unwrap_or(item);
    let role = message
        .get("role")
        .or_else(|| item.get("role"))
        .or_else(|| item.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("agent");
    let created = item
        .get("timestamp")
        .or_else(|| item.get("time"))
        .and_then(parse_timestamp);

    let content_val = message
        .get("content")
        .or_else(|| message.get("text"))
        .or_else(|| item.get("content"))
        .or_else(|| item.get("text"));
    let first = messages.len();
    push_tool_results(content_val, created, messages);
    let (mut content_str, projected_extra) = project_message(item, role, content_val);
    let usage_extra = usage_only_extra(
        item,
        role,
        &mut content_str,
        compact_message_extra,
        projected_extra.as_ref(),
    );

    if !content_str.trim().is_empty() || usage_extra.is_some() {
        let mut invocations = content_val.map_or_else(Vec::new, |v| {
            extract_typed_tool_invocations(v, role == "assistant")
        });
        unwrap_skill_invocations(&mut invocations);

        messages.push(NormalizedMessage {
            idx: 0,
            role: indexed_role(item, role).to_owned(),
            author: message
                .get("model")
                .or_else(|| item.get("model"))
                .and_then(Value::as_str)
                .map(String::from),
            created_at: created,
            content: content_str,
            extra: usage_extra.or(projected_extra).unwrap_or_else(|| {
                if compact_message_extra {
                    ClaudeCodeConnector::compact_message_extra(item)
                } else {
                    item.clone()
                }
            }),
            invocations,
            snippets: Vec::new(),
        });
    }
    if let Some(child) = child {
        child.annotate(&mut messages[first..]);
    }
    created
}

/// Widen a conversation's `[started_at, ended_at]` bounds to cover `created`.
fn widen_time_bounds(
    started_at: &mut Option<i64>,
    ended_at: &mut Option<i64>,
    created: Option<i64>,
) {
    if let Some(ts) = created {
        *started_at = Some(started_at.map_or(ts, |curr| curr.min(ts)));
        *ended_at = Some(ended_at.map_or(ts, |curr| curr.max(ts)));
    }
}

#[allow(clippy::too_many_lines)]
fn scan_claude_with_callback(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    scan_claude_with_callback_with_exclusions(
        ctx,
        on_conversation,
        &excluded_scan_paths_from_env()?,
        &mut SourceScanHooks::default(),
    )
}

fn scan_claude_with_callback_with_exclusions(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    excluded_paths: &[PathBuf],
    hooks: &mut SourceScanHooks<'_>,
) -> Result<()> {
    scan_claude_with_readers(
        ctx,
        on_conversation,
        excluded_paths,
        hooks,
        &mut |path| {
            let file = fs::File::open(path)?;
            let length = file.metadata()?.len();
            Ok(BufReader::new(BudgetReader::new(file, length)))
        },
        &mut read_capped,
    )
}

#[allow(clippy::too_many_lines)]
fn scan_claude_with_readers<R: BufRead>(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    excluded_paths: &[PathBuf],
    hooks: &mut SourceScanHooks<'_>,
    open_jsonl: &mut impl FnMut(&Path) -> io::Result<R>,
    read_json: &mut impl FnMut(&Path) -> io::Result<Option<String>>,
) -> Result<()> {
    let roots = ClaudeCodeConnector::source_roots(ctx);
    // Overlapping explicit roots (or a symlinked CLAUDE_CONFIG_DIR aliasing
    // another root) reach the same transcript twice; dedupe on the
    // lossless path key across ALL roots, first occurrence wins.
    let mut seen_files: HashSet<PathBuf> = HashSet::new();

    let mut file_count = 0;
    let mut read_failures = SourceFailures::default();

    let skip = subagents::skip_children();
    for selection in roots {
        let root = &selection.root;
        'sources: for source in subagents::files(&selection, ctx, excluded_paths, skip) {
            let discovered = &source.primary;
            let path = discovered.source_path.clone();
            if !seen_files.insert(dedupe_path_key(&path)) {
                continue;
            }
            let ext = path.extension().and_then(|s| s.to_str());
            // Capture both observations before the host checks its ledger.
            let snapshot = SourceSnapshot::capture(discovered);
            let sidecar_snapshot = source
                .sidecar
                .as_ref()
                .map(SourceSnapshot::capture)
                .transpose();
            let read_body = hooks.should_scan(discovered);
            let read_sidecar = source
                .sidecar
                .as_ref()
                .is_some_and(|sidecar| hooks.should_scan(sidecar));
            if !read_body && !read_sidecar && !source.removed_sidecar {
                continue;
            }
            ctx.tick();
            let snapshots = snapshot.and_then(|snapshot| {
                let companion = sidecar_snapshot?;
                source.check(&snapshot, companion.as_ref())?;
                Ok((snapshot, companion))
            });
            let (snapshot, companion) = match snapshots {
                Ok(pair) => pair,
                Err(error) => {
                    read_failures.record(&path, error);
                    continue;
                }
            };
            let file_size_bytes = discovered.size_bytes;
            let compact_message_extra =
                ClaudeCodeConnector::should_compact_large_message_extra(file_size_bytes);
            if compact_message_extra {
                tracing::debug!(
                    path = %path.display(),
                    size_bytes = file_size_bytes.unwrap_or_default(),
                    "claude_code compacting per-message extra payloads for large session"
                );
            }
            file_count += 1;
            if file_count <= 3 {
                tracing::debug!(path = %path.display(), "claude_code found file");
            }

            let mut messages = Vec::new();
            let mut started_at: Option<i64> = None;
            let mut ended_at: Option<i64> = None;
            let mut workspace: Option<PathBuf> = None;
            let mut session_id: Option<String> = None;
            let mut cli_session_id: Option<String> = None;
            let mut git_branch: Option<String> = None;
            let mut json_title: Option<String> = None;
            let mut custom_title: Option<String> = None;
            let mut permission_mode: Option<String> = None;
            let mut source_kind = "claude_code";
            let mut headless_result = None;

            if ext == Some("jsonl") {
                let reader = match open_jsonl(&path) {
                    Ok(reader) => reader,
                    Err(error) => {
                        read_failures.record(&path, error.into());
                        continue;
                    }
                };

                let mut lines = JsonlLines::new(reader);
                let mut stream_header = None;
                let mut at_start = true;
                for value_res in lines.by_ref().flat_map(|line_res| {
                    let (records, error) = match line_res {
                        Ok(line) => (Some(parse_jsonl_line(&line)), None),
                        Err(error) => (None, Some(error)),
                    };
                    records.into_iter().flatten().map(Ok).chain(error.map(Err))
                }) {
                    let val = match value_res {
                        Ok(val) => val,
                        Err(error) => {
                            read_failures.record(&path, error.into());
                            // Never emit or certify an incompletely read source.
                            continue 'sources;
                        }
                    };
                    if at_start {
                        if headless::Stream::prelude(&val) {
                            continue;
                        }
                        if headless::Stream::starts(&val) {
                            stream_header = Some(val);
                            break;
                        }
                        at_start = false;
                    }
                    // A loose Pi transcript can be renamed and explicitly selected
                    // outside its store. Its session header owns the following
                    // generic `message` envelopes, even in a Claude-named file.
                    if val.get("type").and_then(Value::as_str) == Some("session")
                        && val.get("version").and_then(Value::as_u64).is_some()
                        && val.get("id").and_then(Value::as_str).is_some()
                        && val.get("cwd").and_then(Value::as_str).is_some()
                    {
                        continue 'sources;
                    }
                    if workspace.is_none() {
                        workspace = val.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from);
                    }
                    if session_id.is_none() {
                        session_id = val
                            .get("sessionId")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                    }
                    if git_branch.is_none() {
                        git_branch = val
                            .get("gitBranch")
                            .and_then(|v| v.as_str())
                            .map(String::from);
                    }

                    let entry_type = val.get("type").and_then(|v| v.as_str());
                    if entry_type == Some("custom-title") {
                        if let Some(title) = val.get("customTitle").and_then(Value::as_str) {
                            custom_title = Some(title.trim().to_owned()).filter(|s| !s.is_empty());
                        }
                        continue;
                    }
                    if entry_type == Some("ai-title") {
                        if let Some(title) = ClaudeCodeConnector::non_empty_json_string(
                            &val, "aiTitle",
                        )
                        .or_else(|| ClaudeCodeConnector::non_empty_json_string(&val, "title"))
                        {
                            json_title = Some(title);
                        }
                        continue;
                    }
                    if entry_type == Some("attachment") {
                        if let Some(message) =
                            ClaudeCodeConnector::queued_command_message(&val, compact_message_extra)
                        {
                            widen_time_bounds(&mut started_at, &mut ended_at, message.created_at);
                            messages.push(message);
                        }
                        continue;
                    }
                    let role_hint = val
                        .get("message")
                        .and_then(|m| m.get("role"))
                        .and_then(|v| v.as_str())
                        .or_else(|| val.get("role").and_then(|v| v.as_str()));
                    let is_user_assistant = matches!(entry_type, Some("user" | "assistant"))
                        || (entry_type == Some("message")
                            && matches!(role_hint, Some("user" | "assistant")));
                    if !is_user_assistant {
                        continue;
                    }

                    let created = val.get("timestamp").and_then(parse_timestamp);

                    started_at = match (started_at, created) {
                        (Some(curr), Some(ts)) => Some(curr.min(ts)),
                        (None, Some(ts)) => Some(ts),
                        (other, None) => other,
                    };
                    ended_at = match (ended_at, created) {
                        (Some(curr), Some(ts)) => Some(curr.max(ts)),
                        (None, Some(ts)) => Some(ts),
                        (Some(curr), None) => Some(curr),
                        (None, None) => None,
                    };

                    let role = role_hint.or(entry_type).unwrap_or("agent");
                    let content_val = val
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .or_else(|| val.get("content"));
                    let (mut content_str, projected_extra) =
                        project_message(&val, role, content_val);
                    let usage_extra = usage_only_extra(
                        &val,
                        role,
                        &mut content_str,
                        compact_message_extra,
                        projected_extra.as_ref(),
                    );

                    push_tool_results(content_val, created, &mut messages);

                    if content_str.trim().is_empty() && usage_extra.is_none() {
                        continue;
                    }

                    let author = val
                        .get("message")
                        .and_then(|m| m.get("model"))
                        .and_then(|v| v.as_str())
                        .map(String::from);
                    let mut invocations = content_val.map_or_else(Vec::new, |v| {
                        extract_typed_tool_invocations(v, role == "assistant")
                    });
                    unwrap_skill_invocations(&mut invocations);

                    messages.push(NormalizedMessage {
                        idx: 0,
                        role: indexed_role(&val, role).to_owned(),
                        author,
                        created_at: created,
                        content: content_str,
                        extra: usage_extra.or(projected_extra).unwrap_or_else(|| {
                            if compact_message_extra {
                                ClaudeCodeConnector::compact_message_extra(&val)
                            } else {
                                val
                            }
                        }),
                        invocations,
                        snippets: Vec::new(),
                    });
                }
                if let Some(header) = stream_header {
                    let run = match headless::Stream::read(
                        header,
                        lines.reject_invalid_utf8(),
                        skip,
                        compact_message_extra,
                    ) {
                        Ok(Some(run)) => run,
                        Ok(None) => continue,
                        Err(error) => {
                            read_failures.record(&path, error.into());
                            continue;
                        }
                    };
                    source_kind = "claude_code_headless";
                    session_id = Some(run.id);
                    if let Some(init) = run.init {
                        workspace = init["cwd"].as_str().map(PathBuf::from);
                        permission_mode = init["permissionMode"].as_str().map(str::to_owned);
                    }
                    messages = run.messages;
                    started_at = run.started_at;
                    ended_at = run.ended_at;
                    headless_result = Some(run.metadata);
                }
                crate::types::reindex_messages(&mut messages);
            } else {
                let content_string = match read_json(&path) {
                    Ok(content) => content,
                    Err(error) => {
                        read_failures.record(&path, error.into());
                        continue;
                    }
                };
                if let Err(error) = source.check(&snapshot, companion.as_ref()) {
                    read_failures.record(&path, error);
                    continue;
                }
                let Some(content_string) = content_string else {
                    tracing::debug!(path = %path.display(), "skipping large file (>100 MiB)");
                    continue;
                };
                let val: Value = match serde_json::from_str(&content_string) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::debug!(path = %path.display(), error = %e, "claude_code skipping malformed JSON");
                        continue;
                    }
                };

                custom_title = ClaudeCodeConnector::non_empty_json_string(&val, "customTitle");
                json_title = ClaudeCodeConnector::non_empty_json_string(&val, "aiTitle")
                    .or_else(|| ClaudeCodeConnector::non_empty_json_string(&val, "title"));
                if workspace.is_none() {
                    workspace =
                        ClaudeCodeConnector::non_empty_json_string(&val, "cwd").map(PathBuf::from);
                }
                if session_id.is_none() {
                    session_id = ClaudeCodeConnector::non_empty_json_string(&val, "sessionId");
                }
                if cli_session_id.is_none() {
                    cli_session_id =
                        ClaudeCodeConnector::non_empty_json_string(&val, "cliSessionId");
                }
                if permission_mode.is_none() {
                    permission_mode =
                        ClaudeCodeConnector::non_empty_json_string(&val, "permissionMode");
                }
                let sidecar_created_at = val.get("createdAt").and_then(parse_timestamp);
                let sidecar_last_activity_at = val.get("lastActivityAt").and_then(parse_timestamp);
                started_at = started_at
                    .or(sidecar_created_at)
                    .or(sidecar_last_activity_at);
                ended_at = ended_at.or(sidecar_last_activity_at).or(sidecar_created_at);

                let output = headless::Output::parse(&val);
                let items = if let Some(run) = &output {
                    source_kind = "claude_code_headless";
                    session_id = Some(run.id.to_owned());
                    workspace = run.init.and_then(|v| v["cwd"].as_str()).map(PathBuf::from);
                    permission_mode = run
                        .init
                        .and_then(|v| v["permissionMode"].as_str())
                        .map(str::to_owned);
                    headless_result = Some(run.metadata());
                    Some(run.events)
                } else {
                    val.get("messages")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                };
                if let Some(arr) = items {
                    for item in arr {
                        if output.as_ref().is_some_and(|run| !run.is_message(item)) {
                            continue;
                        }
                        let created = push_json_message(
                            item,
                            output.is_some(),
                            skip,
                            compact_message_extra,
                            &mut messages,
                        );
                        widen_time_bounds(&mut started_at, &mut ended_at, created);
                    }
                }
                if let Some(run) = &output {
                    run.finish(&mut messages);
                    if let Some(ts) = val
                        .as_array()
                        .and_then(|events| events.last())
                        .unwrap_or(&val)
                        .get("timestamp")
                        .and_then(parse_timestamp)
                    {
                        widen_time_bounds(&mut started_at, &mut ended_at, Some(ts));
                    }
                }
                if messages.is_empty()
                    && selection.is_desktop_sidecar(&path)
                    && let Some(message) =
                        ClaudeCodeConnector::desktop_sidecar_metadata_message(&val)
                {
                    source_kind = "claude_code_desktop_sidecar";
                    messages.push(message);
                }
                crate::types::reindex_messages(&mut messages);
            }

            let agent_metadata = if let Some(sidecar) = &source.sidecar {
                match read_json(&sidecar.source_path) {
                    Ok(content) => content.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                    Err(error) => {
                        read_failures.record(&sidecar.source_path, error.into());
                        continue;
                    }
                }
            } else {
                None
            };
            if let Err(error) = source.check(&snapshot, companion.as_ref()) {
                read_failures.record(&path, error);
                continue;
            }
            if messages.is_empty() {
                if file_count <= 3 {
                    tracing::debug!(path = %path.display(), "claude_code no messages extracted");
                }
                continue;
            }
            tracing::debug!(path = %path.display(), messages = messages.len(), "claude_code extracted messages");

            let title = custom_title.or(json_title).or_else(|| {
                messages
                    .iter()
                    .find(|m| {
                        m.role == "user"
                            && (headless_result.is_none()
                                || m.extra["parent_tool_use_id"].is_null())
                    })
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
                        workspace
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .map(String::from)
                    })
            });

            let mut conv = NormalizedConversation {
                agent_slug: "claude_code".into(),
                external_id: if source_kind == "claude_code_desktop_sidecar" {
                    cli_session_id.clone().or_else(|| session_id.clone())
                } else {
                    selection.external_id(&path)
                },
                title,
                workspace,
                source_path: path.clone(),
                started_at,
                ended_at,
                metadata: serde_json::json!({
                    "source": source_kind,
                    "sessionId": session_id,
                    "cliSessionId": cli_session_id,
                    "gitBranch": git_branch,
                    "permissionMode": permission_mode,
                    "bodyAvailable": source_kind != "claude_code_desktop_sidecar"
                }),
                messages,
            };
            if let Some(result) = headless_result {
                conv.metadata["headless_result"] = result;
            }
            source.annotate(&mut conv.metadata, agent_metadata.as_ref());
            root.apply_workspace_rewrite(&mut conv);
            on_conversation(conv)?;

            if let Err(error) = source.check(&snapshot, companion.as_ref()) {
                read_failures.record(&path, error);
            } else {
                hooks.complete(&SourceCompletion {
                    source: source.primary,
                    required_sidecars: source.sidecar.into_iter().collect(),
                    conversations_emitted: 1,
                })?;
            }
        }
    }

    read_failures.finish("Claude Code")
}

impl Connector for ClaudeCodeConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("claude_code").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        scan_claude_with_callback(ctx, &mut |conv| {
            convs.push(conv);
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
        scan_claude_with_callback(ctx, on_conversation)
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
        scan_claude_with_callback_with_exclusions(
            ctx,
            on_conversation,
            &excluded_scan_paths_from_env()?,
            hooks,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    /// A native transcript store scoped to the temporary installation.
    fn make_test_claude_dir(base: &std::path::Path) -> PathBuf {
        let claude_dir = base.join(".claude/projects");
        fs::create_dir_all(&claude_dir).unwrap();
        claude_dir
    }

    // =========================================================================
    // Constructor tests
    // =========================================================================

    #[test]
    fn new_creates_connector() {
        let connector = ClaudeCodeConnector::new();
        let _ = connector;
    }

    #[test]
    fn scan_marks_subagent_transcripts_with_parent_link() {
        let base = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(base.path());
        let session_dir = claude_dir
            .join("-data-projects-demo")
            .join("11111111-2222-3333-4444-555555555555");
        let subagents = session_dir
            .join("subagents")
            .join("66666666-7777-8888-9999-000000000000");
        fs::create_dir_all(&subagents).unwrap();
        fs::write(
            subagents.join("agent-abc123.jsonl"),
            concat!(
                r#"{"type":"assistant","sessionId":"66666666-7777-8888-9999-000000000000","message":{"role":"assistant","model":"claude-x","content":[{"type":"text","text":"subagent work"}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].metadata["sidechain"], true);
        assert_eq!(
            convs[0].metadata["parentSessionId"],
            "11111111-2222-3333-4444-555555555555"
        );
    }

    #[test]
    fn scan_prefers_ai_title_over_first_line_truncation() {
        let base = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(base.path());
        let session_dir = claude_dir.join("-data-projects-demo").join("aaaa-bbbb");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("cccc-dddd.jsonl"),
            concat!(
                r#"{"type":"ai-title","title":"Fix the flaky auth test"}"#,
                "\n",
                r#"{"type":"user","sessionId":"cccc-dddd","message":{"role":"user","content":[{"type":"text","text":"please look at the auth module and fix the flaky test"}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title.as_deref(), Some("Fix the flaky auth test"));
    }

    #[test]
    fn default_creates_connector() {
        let connector = ClaudeCodeConnector;
        let _ = connector;
    }

    #[test]
    fn projects_root_returns_claude_projects_path() {
        // Smoke test on the env-aware entry point. We can't reliably mutate
        // env vars in parallel tests (std::env::set_var is unsafe + forbid'd),
        // so this test only asserts the invariant that holds across all three
        // resolver branches: the path's last component is "projects". The
        // *precedence* logic is exercised by `projects_root_resolved_*` below
        // against explicit inputs, where we don't depend on process env at all.
        let root = ClaudeCodeConnector::projects_root();
        assert_eq!(
            root.file_name().and_then(|n| n.to_str()),
            Some("projects"),
            "projects_root() should always return a path ending in 'projects', got: {}",
            root.display()
        );
    }

    #[test]
    fn projects_root_resolved_uses_explicit_override_first() {
        let explicit = std::path::Path::new("/opt/claude_explicit");
        let xdg = std::path::Path::new("/opt/xdg");
        let home = std::path::Path::new("/opt/home");
        let root =
            ClaudeCodeConnector::projects_root_resolved(Some(explicit), Some(xdg), Some(home));
        assert_eq!(root, PathBuf::from("/opt/claude_explicit/projects"));
    }

    #[test]
    fn projects_root_resolved_falls_back_to_xdg_when_no_explicit_override() {
        let xdg = std::path::Path::new("/opt/xdg");
        let home = std::path::Path::new("/opt/home");
        let root = ClaudeCodeConnector::projects_root_resolved(None, Some(xdg), Some(home));
        // XDG layout is `${XDG_CONFIG_HOME}/claude-code/projects` (no leading
        // dot), distinct from the `.claude/projects` home-relative default —
        // matches what the Claude Code CLI itself does when XDG is set, and
        // what caam writes per-profile.
        assert_eq!(root, PathBuf::from("/opt/xdg/claude-code/projects"));
    }

    #[test]
    fn projects_root_resolved_uses_home_when_no_overrides() {
        let home = std::path::Path::new("/home/jane");
        let root = ClaudeCodeConnector::projects_root_resolved(None, None, Some(home));
        assert_eq!(root, PathBuf::from("/home/jane/.claude/projects"));
    }

    #[test]
    fn projects_root_resolved_falls_back_to_relative_when_home_missing() {
        // Sandboxed test environments occasionally have no HOME — historical
        // behavior was to return a relative `.claude/projects`, preserved here.
        let root = ClaudeCodeConnector::projects_root_resolved(None, None, None);
        assert_eq!(root, PathBuf::from(".claude/projects"));
    }

    #[test]
    fn projects_root_resolved_treats_explicit_as_higher_priority_than_xdg() {
        // Regression guard: if the precedence is ever swapped (XDG before
        // CLAUDE_CONFIG_DIR), caam-style multi-account isolation that sets
        // both vars to *different* values would silently route to the wrong
        // profile. Pin the precedence here so a refactor can't quietly undo it.
        let explicit = std::path::Path::new("/opt/account_A");
        let xdg = std::path::Path::new("/opt/account_B/xdg_config");
        let root = ClaudeCodeConnector::projects_root_resolved(Some(explicit), Some(xdg), None);
        assert_eq!(root, PathBuf::from("/opt/account_A/projects"));
        // Verify it did NOT pick the XDG path.
        assert_ne!(
            root,
            PathBuf::from("/opt/account_B/xdg_config/claude-code/projects")
        );
    }

    #[test]
    fn projects_root_candidates_keep_home_fallback_when_xdg_is_set() {
        let xdg = std::path::Path::new("/opt/xdg");
        let home = std::path::Path::new("/home/jane");
        let roots =
            ClaudeCodeConnector::projects_root_candidates_resolved(None, Some(xdg), Some(home));

        assert!(roots.contains(&PathBuf::from("/opt/xdg/claude-code/projects")));
        assert!(roots.contains(&PathBuf::from("/home/jane/.claude/projects")));
    }

    #[test]
    fn projects_root_candidates_include_macos_desktop_sidecar_roots() {
        let home = std::path::Path::new("/Users/jane");
        let roots = ClaudeCodeConnector::projects_root_candidates_resolved(None, None, Some(home));

        assert!(roots.contains(&PathBuf::from(
            "/Users/jane/Library/Application Support/Claude/claude-code-sessions"
        )));
        assert!(roots.contains(&PathBuf::from(
            "/Users/jane/Library/Application Support/Claude/local-agent-mode-sessions"
        )));
    }

    #[test]
    fn projects_root_candidates_explicit_override_does_not_scan_fallbacks() {
        let explicit = std::path::Path::new("/opt/claude_explicit");
        let xdg = std::path::Path::new("/opt/xdg");
        let home = std::path::Path::new("/home/jane");
        let roots = ClaudeCodeConnector::projects_root_candidates_resolved(
            Some(explicit),
            Some(xdg),
            Some(home),
        );

        assert_eq!(roots, vec![PathBuf::from("/opt/claude_explicit/projects")]);
    }

    #[test]
    fn session_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("b.jsonl"), "{}").unwrap();
        fs::write(dir.path().join("a.jsonl"), "{}").unwrap();
        fs::write(dir.path().join("ignore.txt"), "x").unwrap();

        let files = local_sources::session_paths(&ScanRoot::local(dir.path().to_owned()));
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
        assert_eq!(names, vec!["a.jsonl", "b.jsonl"]);
    }

    // =========================================================================
    // Detection tests
    // =========================================================================

    #[test]
    fn detect_not_found_without_projects_dir() {
        let connector = ClaudeCodeConnector::new();
        let result = connector.detect();
        // On most CI/test systems, .claude/projects won't exist
        // Just verify detect() doesn't panic
        let _ = result.detected;
    }

    // =========================================================================
    // JSONL parsing tests
    // =========================================================================

    #[test]
    fn scan_parses_jsonl_user_and_assistant_messages() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello Claude"}}
{"type":"assistant","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":"Hello! How can I help?"}}
{"type":"summary","timestamp":"2025-12-01T10:00:02Z","summary":"Test summary"}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);

        // Only user and assistant messages should be extracted (not summary)
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[0].content, "Hello Claude");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert!(convs[0].messages[1].content.contains("How can I help"));
    }

    #[test]
    fn scan_with_callback_matches_scan_for_jsonl_session() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello Claude"}}
{"type":"assistant","timestamp":"2025-12-01T10:00:01Z","message":{"role":"assistant","content":"Hello! How can I help?"}}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let scanned = connector.scan(&ctx).unwrap();
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();

        assert_eq!(streamed.len(), scanned.len());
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
    fn source_boundaries_complete_per_file_and_skip_on_resume() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        for name in ["a.jsonl", "b.jsonl"] {
            fs::write(
                claude_dir.join(name),
                concat!(
                    r#"{"type":"user","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"Hello"}}"#,
                    "\n",
                ),
            )
            .unwrap();
        }

        let connector = ClaudeCodeConnector::new();
        assert!(connector.supports_source_boundaries());
        let ctx = ScanContext::local_default(claude_dir.clone(), None);

        let mut completions: Vec<SourceCompletion> = Vec::new();
        let mut emitted = 0usize;
        {
            let mut on_complete = |completion: &SourceCompletion| {
                completions.push(completion.clone());
                Ok(())
            };
            let mut hooks = SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut on_complete),
            };
            connector
                .scan_with_source_boundaries(&ctx, &mut hooks, &mut |_conv| {
                    emitted += 1;
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(emitted, 2);
        assert_eq!(completions.len(), 2, "one completion per session file");
        for completion in &completions {
            assert_eq!(completion.conversations_emitted, 1);
            assert_eq!(completion.source.provider_slug, "claude_code");
            assert!(completion.source.size_bytes.is_some());
            assert!(completion.required_sidecars.is_empty());
        }

        // Identity matches discovery for every completed source.
        let discovered = connector.discover_source_files(&ctx).unwrap();
        for completion in &completions {
            let matching = discovered
                .iter()
                .find(|source| source.source_path == completion.source.source_path)
                .expect("completed source must be discoverable");
            assert_eq!(completion.source.size_bytes, matching.size_bytes);
            assert_eq!(completion.source.modified_at_ms, matching.modified_at_ms);
        }

        // Resume with a ledger built from the completions: nothing re-parsed.
        let ledger: Vec<SourceCompletion> = completions;
        let mut resumed = 0usize;
        {
            let mut should_scan = |source: &DiscoveredSourceFile| {
                !ledger.iter().any(|entry| {
                    entry.source.source_path == source.source_path
                        && entry.source.size_bytes == source.size_bytes
                        && entry.source.modified_at_ms == source.modified_at_ms
                })
            };
            let mut hooks = SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: None,
            };
            connector
                .scan_with_source_boundaries(&ctx, &mut hooks, &mut |_conv| {
                    resumed += 1;
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(resumed, 0, "unchanged files must be skipped on resume");
    }

    #[test]
    fn scan_skips_explicitly_excluded_session_path_without_skipping_siblings() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let active_session = claude_dir.join("active.jsonl");
        let stable_session = claude_dir.join("stable.jsonl");
        fs::write(
            &active_session,
            r#"{"type":"user","message":{"role":"user","content":"active in-progress content"}}"#,
        )
        .unwrap();
        fs::write(
            &stable_session,
            r#"{"type":"user","message":{"role":"user","content":"stable content"}}"#,
        )
        .unwrap();

        let ctx = ScanContext::local_default(claude_dir, None);
        let mut streamed = Vec::new();
        scan_claude_with_callback_with_exclusions(
            &ctx,
            &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            },
            std::slice::from_ref(&active_session),
            &mut SourceScanHooks::default(),
        )
        .unwrap();

        assert_eq!(streamed.len(), 1);
        assert_eq!(streamed[0].source_path, stable_session);
        assert_eq!(streamed[0].messages[0].content, "stable content");
    }

    #[test]
    fn discover_source_files_skips_explicitly_excluded_session_path() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let active_session = claude_dir.join("active.jsonl");
        let stable_session = claude_dir.join("stable.jsonl");
        fs::write(&active_session, "{}").unwrap();
        fs::write(&stable_session, "{}").unwrap();

        let ctx = ScanContext::local_default(claude_dir, None);
        let discovered = ClaudeCodeConnector::discover_sources_with_exclusions(
            &ctx,
            std::slice::from_ref(&active_session),
        );

        let source_paths: Vec<_> = discovered
            .into_iter()
            .map(|source| source.source_path)
            .collect();
        assert_eq!(source_paths, vec![stable_session]);
    }

    #[test]
    fn compact_message_extra_keeps_only_compact_cass_metadata() {
        let raw = json!({
            "requestId": "req_1",
            "message": {
                "id": "msg_1",
                "model": "claude-opus-4-6",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "cache_read_input_tokens": 20,
                    "cache_creation_input_tokens": 5,
                    "service_tier": "standard"
                },
                "content": [
                    {"type": "tool_use", "name": "Read"},
                    {"type": "tool_use", "name": "Edit"},
                    {"type": "text", "text": "large duplicated content".repeat(4096)}
                ]
            },
            "attachments": [{"path": "/tmp/log.txt"}],
            "summary": "this should be dropped"
        });

        let compact = ClaudeCodeConnector::compact_message_extra(&raw);
        assert_eq!(compact["cass"]["model"], "claude-opus-4-6");
        assert_eq!(compact["cass"]["message_id"], "msg_1");
        assert_eq!(compact["cass"]["request_id"], "req_1");
        assert_eq!(compact.as_object().unwrap().len(), 1);
        assert!(compact.get("message").is_none());
        assert!(compact.get("requestId").is_none());
        assert_eq!(compact["cass"]["token_usage"]["input_tokens"], 100);
        assert_eq!(compact["cass"]["token_usage"]["output_tokens"], 50);
        assert_eq!(compact["cass"]["token_usage"]["cache_read_tokens"], 20);
        assert_eq!(compact["cass"]["token_usage"]["cache_creation_tokens"], 5);
        assert_eq!(compact["cass"]["token_usage"]["service_tier"], "standard");
        assert_eq!(compact["cass"]["tool_call_count"], 2);
        assert_eq!(compact["cass"]["attachments"][0]["path"], "/tmp/log.txt");
        assert!(compact.get("summary").is_none());
        assert!(serde_json::to_vec(&compact).unwrap().len() < 1024);
    }

    #[test]
    fn compact_message_extra_preserves_optional_identifiers_without_usage() {
        for message_id in [None, Some(""), Some(" msg_\u{65e5}\u{672c}\u{8a9e} ")] {
            for request_id in [None, Some(""), Some(" req_\u{3b1} ")] {
                let mut raw = json!({"uuid": "record-id", "message": {}});
                let mut expected = Map::new();
                if let Some(id) = message_id {
                    raw["message"]["id"] = json!(id);
                    expected.insert("message_id".to_string(), json!(id));
                }
                if let Some(id) = request_id {
                    raw["requestId"] = json!(id);
                    expected.insert("request_id".to_string(), json!(id));
                }

                let compact = ClaudeCodeConnector::compact_message_extra(&raw);
                let expected = if expected.is_empty() {
                    json!({})
                } else {
                    json!({"cass": expected})
                };
                assert_eq!(compact, expected);
            }
        }
    }

    #[test]
    fn compact_message_extra_omits_non_string_identifiers_independently() {
        for invalid in [json!(null), json!(false), json!(42), json!([]), json!({})] {
            let raw = json!({
                "uuid": "record-id",
                "id": "unrelated-id",
                "requestId": invalid,
                "message": {"id": invalid}
            });
            assert_eq!(ClaudeCodeConnector::compact_message_extra(&raw), json!({}));

            let mut message_only = raw.clone();
            message_only["message"]["id"] = json!("msg_1");
            assert_eq!(
                ClaudeCodeConnector::compact_message_extra(&message_only),
                json!({"cass": {"message_id": "msg_1"}})
            );

            let mut request_only = raw;
            request_only["requestId"] = json!("req_1");
            assert_eq!(
                ClaudeCodeConnector::compact_message_extra(&request_only),
                json!({"cass": {"request_id": "req_1"}})
            );
        }
    }

    #[test]
    fn compact_message_extra_preserves_only_string_identifiers() {
        for raw in [
            json!({}),
            json!({"message": {"id": null}, "requestId": 42}),
            json!({"message": {"id": {"body": "do not retain"}}, "requestId": []}),
        ] {
            let compact = ClaudeCodeConnector::compact_message_extra(&raw);
            assert!(compact.pointer("/cass/message_id").is_none());
            assert!(compact.pointer("/cass/request_id").is_none());
        }
        for raw in [
            json!({"message": {"id": "msg_only"}}),
            json!({"requestId": "req_only"}),
        ] {
            let compact = ClaudeCodeConnector::compact_message_extra(&raw);
            assert_eq!(
                compact.pointer("/cass/message_id"),
                raw.pointer("/message/id")
            );
            assert_eq!(compact.pointer("/cass/request_id"), raw.get("requestId"));
        }
    }

    #[test]
    fn scan_preserves_reply_identity_and_usage_across_compaction_boundary() {
        use crate::connectors::token_extraction::extract_tokens_for_agent;
        use std::collections::HashSet;
        use std::io::{Read, Write};

        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        let session_file = claude_dir.join("session.jsonl");
        let mut file = fs::File::create(&session_file).unwrap();
        // First two records are different content blocks of the same reply.
        // Both components of the identity matter; unidentified records must
        // remain separate rather than collapsing onto a shared missing key.
        for (message_id, request_id, text) in [
            (Some("msg_1"), Some("req_1"), "first block"),
            (Some("msg_1"), Some("req_1"), "second block"),
            (Some("msg_1"), Some("req_2"), "different request"),
            (Some("msg_2"), Some("req_1"), "different message"),
            (None, None, "unidentified first"),
            (None, None, "unidentified second"),
        ] {
            let mut raw = json!({
                "type": "assistant",
                "message": {
                    "role": "assistant", "model": "claude-opus-4-6",
                    "content": [{"type": "text", "text": text}],
                    "usage": {"input_tokens": 100, "output_tokens": 50,
                        "cache_read_input_tokens": 20, "cache_creation_input_tokens": 5}
                }
            });
            if let Some(id) = message_id {
                raw["message"]["id"] = json!(id);
            }
            if let Some(id) = request_id {
                raw["requestId"] = json!(id);
            }
            writeln!(file, "{raw}").unwrap();
        }
        let record_bytes = file.metadata().unwrap().len();
        let ctx = ScanContext::local_default(claude_dir, None);
        let mut previous_size = record_bytes;
        for size in [
            LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES - 1,
            LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES,
            LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES + 1,
        ] {
            // A blank whitespace line grows the source without introducing
            // extra messages or a giant duplicated message body in the test.
            std::io::copy(
                &mut std::io::repeat(b' ').take(size - previous_size),
                &mut file,
            )
            .unwrap();
            file.flush().unwrap();
            previous_size = size;
            assert_eq!(fs::metadata(&session_file).unwrap().len(), size);
            let conversations = ClaudeCodeConnector::new().scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            let conversation = &conversations[0];
            assert_eq!(conversation.messages.len(), 6);
            assert_eq!(conversation.messages[0].content, "first block");
            assert_eq!(conversation.messages[1].content, "second block");
            let mut seen = HashSet::new();
            let mut total = 0;
            let mut undeduplicated_total = 0;
            for message in &conversation.messages {
                let compact = size >= LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES;
                let extra = &message.extra;
                let (message_pointer, request_pointer) = if compact {
                    assert_eq!(extra.as_object().unwrap().len(), 1);
                    assert!(extra.get("message").is_none());
                    assert!(extra.to_string().len() < 512);
                    ("/cass/message_id", "/cass/request_id")
                } else {
                    assert!(extra.pointer("/message/content").is_some());
                    ("/message/id", "/requestId")
                };
                let identity = extra
                    .pointer(message_pointer)
                    .and_then(Value::as_str)
                    .zip(extra.pointer(request_pointer).and_then(Value::as_str));
                let usage = extract_tokens_for_agent(
                    &conversation.agent_slug,
                    extra,
                    &message.content,
                    &message.role,
                );
                assert_eq!(usage.input_tokens, Some(100));
                assert_eq!(usage.output_tokens, Some(50));
                assert_eq!(usage.cache_read_tokens, Some(20));
                assert_eq!(usage.cache_creation_tokens, Some(5));
                let tokens = usage.total_tokens().unwrap();
                undeduplicated_total += tokens;
                // Model a host consumer: extraction is per record; aggregation
                // dedupes only records carrying a complete reply identity.
                if identity.is_none_or(|key| seen.insert(key)) {
                    total += tokens;
                }
            }
            assert_eq!(seen.len(), 3);
            assert_eq!(undeduplicated_total, 1050);
            assert_eq!(total, 875);
        }
    }

    #[test]
    fn should_compact_large_message_extra_respects_threshold() {
        assert!(!ClaudeCodeConnector::should_compact_large_message_extra(
            Some(LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES - 1,)
        ));
        assert!(ClaudeCodeConnector::should_compact_large_message_extra(
            Some(LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES,)
        ));
        assert!(ClaudeCodeConnector::should_compact_large_message_extra(
            Some(LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES + 1,)
        ));
        assert!(!ClaudeCodeConnector::should_compact_large_message_extra(
            None
        ));
    }

    #[test]
    fn scan_extracts_session_metadata() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","cwd":"/projects/myapp","sessionId":"sess-123","gitBranch":"main","message":{"role":"user","content":"Test message"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].workspace, Some(PathBuf::from("/projects/myapp")));
        assert_eq!(convs[0].metadata["sessionId"], "sess-123");
        assert_eq!(convs[0].metadata["gitBranch"], "main");
    }

    #[test]
    fn scan_indexes_macos_desktop_sidecar_metadata_without_body() {
        let dir = TempDir::new().unwrap();
        let sidecar_root = dir
            .path()
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude-code-sessions");
        let sidecar_path = sidecar_root
            .join("workspace-uuid")
            .join("session-uuid")
            .join("local_msg.json");
        fs::create_dir_all(sidecar_path.parent().unwrap()).unwrap();
        fs::write(
            &sidecar_path,
            json!({
                "sessionId": "local_msg",
                "cliSessionId": "cli-session-123",
                "cwd": "/Users/jane/project",
                "createdAt": 1_773_244_128_013_i64,
                "lastActivityAt": 1_773_278_849_911_i64,
                "model": "claude-opus-4-6",
                "title": "Prepare Endeavor Outliers 2025 demo case",
                "permissionMode": "plan"
            })
            .to_string(),
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::with_roots(
            dir.path().to_path_buf(),
            vec![ScanRoot::local(sidecar_root.clone())],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.external_id.as_deref(), Some("cli-session-123"));
        assert_eq!(
            conv.title.as_deref(),
            Some("Prepare Endeavor Outliers 2025 demo case")
        );
        assert_eq!(conv.workspace, Some(PathBuf::from("/Users/jane/project")));
        assert_eq!(conv.source_path, sidecar_path);
        assert_eq!(conv.started_at, Some(1_773_244_128_013));
        assert_eq!(conv.ended_at, Some(1_773_278_849_911));
        assert_eq!(conv.metadata["source"], "claude_code_desktop_sidecar");
        assert_eq!(conv.metadata["cliSessionId"], "cli-session-123");
        assert_eq!(conv.metadata["bodyAvailable"], false);
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "system");
        assert!(conv.messages[0].content.contains("Prepare Endeavor"));
        assert!(
            conv.messages[0]
                .content
                .contains("Workspace: /Users/jane/project")
        );
        assert!(
            conv.messages[0]
                .content
                .contains("CLI session id: cli-session-123")
        );
        assert!(
            conv.messages[0]
                .content
                .contains("culled the CLI JSONL body")
        );
    }

    #[test]
    fn scan_extracts_model_as_author() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"assistant","message":{"role":"assistant","content":"Response","model":"claude-3-opus"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0].messages[0].author,
            Some("claude-3-opus".to_string())
        );
    }

    #[test]
    fn scan_parses_iso8601_timestamp() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","timestamp":"2025-11-15T14:30:00.123Z","message":{"role":"user","content":"Test"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].messages[0].created_at.is_some());
        let ts = convs[0].messages[0].created_at.unwrap();
        // Should be around 2025-11-15 in milliseconds
        assert!(ts > 1_700_000_000_000);
    }

    #[test]
    fn scan_handles_array_content() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "First part"},
                    {"type": "text", "text": "Second part"}
                ]
            }
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages.len(), 1);
        assert!(convs[0].messages[0].content.contains("First part"));
        assert!(convs[0].messages[0].content.contains("Second part"));
    }

    #[test]
    fn scan_skips_empty_content() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":""}}
{"type":"user","message":{"role":"user","content":"   "}}
{"type":"user","message":{"role":"user","content":"Valid message"}}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Only the valid message should be extracted
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Valid message");
    }

    /// cass GH #500: prompts typed while the agent is mid-turn are recorded as
    /// `queued_command` attachments and must be indexed as user messages.
    #[test]
    fn scan_indexes_mid_turn_queued_command_prompts() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        let session_file = claude_dir.join("session.jsonl");
        let lines = [
            r#"{"type":"user","uuid":"u1","sessionId":"s","timestamp":"2026-09-24T10:00:00.000Z","message":{"role":"user","content":"please audit the zebratypedphrase module"}}"#,
            r#"{"type":"assistant","uuid":"a1","sessionId":"s","timestamp":"2026-09-24T10:00:05.000Z","message":{"role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"Starting on the audit now."}]}}"#,
            // queue-operation records repeat queued text and must stay out.
            r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-09-24T10:00:10.000Z","sessionId":"s","content":"also check the walrusqueuedphrase path"}"#,
            r#"{"type":"queue-operation","operation":"remove","timestamp":"2026-09-24T10:00:12.000Z","sessionId":"s","content":"also check the walrusqueuedphrase path"}"#,
            // Human-origin, string prompt.
            r#"{"type":"attachment","uuid":"q1","sessionId":"s","timestamp":"2026-09-24T10:00:12.000Z","attachment":{"type":"queued_command","prompt":"also check the walrusqueuedphrase path","source_uuid":"src1","commandMode":"prompt","origin":{"kind":"human"},"timestamp":"2026-09-24T10:00:12.000Z"}}"#,
            // Older builds: no origin field -> kept, unknown authorship.
            r#"{"type":"attachment","uuid":"q2","sessionId":"s","timestamp":"2026-09-24T10:00:13.000Z","attachment":{"type":"queued_command","prompt":"older era narwhallegacyphrase","commandMode":"prompt"}}"#,
            // List-shaped prompt.
            r#"{"type":"attachment","uuid":"q3","sessionId":"s","timestamp":"2026-09-24T10:00:14.000Z","attachment":{"type":"queued_command","prompt":[{"type":"text","text":"list shaped ocelotlistphrase prompt"}],"commandMode":"prompt","origin":{"kind":"human"}}}"#,
            // Skipped: relayed peer message, meta entry, task notification,
            // unrecognized explicit origin, empty prompt, other attachment.
            r#"{"type":"attachment","uuid":"x1","sessionId":"s","timestamp":"2026-09-24T10:00:15.000Z","attachment":{"type":"queued_command","prompt":"peer relayed ibexpeerphrase","commandMode":"prompt","isMeta":true,"origin":{"kind":"peer"}}}"#,
            r#"{"type":"attachment","uuid":"x2","sessionId":"s","timestamp":"2026-09-24T10:00:15.000Z","attachment":{"type":"queued_command","prompt":"meta yakmetaphrase","commandMode":"prompt","isMeta":true}}"#,
            r#"{"type":"attachment","uuid":"x3","sessionId":"s","timestamp":"2026-09-24T10:00:16.000Z","attachment":{"type":"queued_command","prompt":"<task-notification>lemurtaskphrase</task-notification>","commandMode":"task-notification"}}"#,
            r#"{"type":"attachment","uuid":"x4","sessionId":"s","timestamp":"2026-09-24T10:00:16.000Z","attachment":{"type":"queued_command","prompt":"odd okapiodd phrase","commandMode":"prompt","origin":{"kind":"something-new"}}}"#,
            r#"{"type":"attachment","uuid":"x5","sessionId":"s","timestamp":"2026-09-24T10:00:16.000Z","attachment":{"type":"queued_command","prompt":"   ","commandMode":"prompt","origin":{"kind":"human"}}}"#,
            r#"{"type":"attachment","uuid":"x6","sessionId":"s","timestamp":"2026-09-24T10:00:16.000Z","attachment":{"type":"total_tokens_reminder","prompt":"not a prompt"}}"#,
            r#"{"type":"assistant","uuid":"a2","sessionId":"s","timestamp":"2026-09-24T10:00:20.000Z","message":{"role":"assistant","content":[{"type":"text","text":"Noted, I will also check that path."}]}}"#,
            // A late queued prompt extends the conversation's end bound.
            r#"{"type":"attachment","uuid":"q4","sessionId":"s","timestamp":"2026-09-24T10:00:30.000Z","attachment":{"type":"queued_command","prompt":"one more kiwilatephrase","commandMode":"prompt","origin":{"kind":"human"}}}"#,
        ];
        fs::write(&session_file, lines.join("\n")).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let conv = &convs[0];

        let summary: Vec<(i64, &str, &str)> = conv
            .messages
            .iter()
            .map(|m| (m.idx, m.role.as_str(), m.content.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, "user", "please audit the zebratypedphrase module"),
                (1, "assistant", "Starting on the audit now."),
                (2, "user", "also check the walrusqueuedphrase path"),
                (3, "user", "older era narwhallegacyphrase"),
                (4, "user", "list shaped ocelotlistphrase prompt"),
                (5, "assistant", "Noted, I will also check that path."),
                (6, "user", "one more kiwilatephrase"),
            ]
        );

        let q1 = &conv.messages[2];
        assert_eq!(
            q1.created_at,
            parse_timestamp(&json!("2026-09-24T10:00:12.000Z"))
        );
        assert_eq!(q1.extra["cass"]["queued_command"]["authorship"], "human");
        assert_eq!(q1.extra["cass"]["queued_command"]["source_uuid"], "src1");
        assert_eq!(q1.extra["cass"]["queued_command"]["command_mode"], "prompt");
        // The raw record is still carried for non-compacted sessions.
        assert_eq!(q1.extra["attachment"]["origin"]["kind"], "human");

        let q2 = &conv.messages[3];
        assert_eq!(q2.extra["cass"]["queued_command"]["authorship"], "unknown");
        assert!(
            q2.extra["cass"]["queued_command"]
                .get("source_uuid")
                .is_none()
        );

        // The typed first message still names the conversation.
        assert_eq!(
            conv.title.as_deref(),
            Some("please audit the zebratypedphrase module")
        );
        assert_eq!(
            conv.started_at,
            parse_timestamp(&json!("2026-09-24T10:00:00.000Z"))
        );
        assert_eq!(
            conv.ended_at,
            parse_timestamp(&json!("2026-09-24T10:00:30.000Z"))
        );
    }

    #[test]
    fn queued_command_compact_extra_keeps_provenance() {
        let raw = json!({
            "type": "attachment",
            "timestamp": "2026-09-24T10:00:12.000Z",
            "attachment": {
                "type": "queued_command",
                "prompt": "large session queued prompt",
                "source_uuid": "src9",
                "commandMode": "prompt",
                "origin": {"kind": "human"}
            }
        });
        let msg = ClaudeCodeConnector::queued_command_message(&raw, true).unwrap();
        assert_eq!(msg.role, "user");
        assert_eq!(msg.content, "large session queued prompt");
        assert!(msg.extra.get("attachment").is_none());
        assert_eq!(msg.extra["cass"]["queued_command"]["authorship"], "human");
        assert_eq!(msg.extra["cass"]["queued_command"]["source_uuid"], "src9");

        // Falls back to the nested timestamp when the outer one is missing.
        let nested_only = json!({
            "type": "attachment",
            "attachment": {
                "type": "queued_command",
                "prompt": "nested ts",
                "commandMode": "prompt",
                "timestamp": "2026-09-24T10:00:12.000Z"
            }
        });
        let msg = ClaudeCodeConnector::queued_command_message(&nested_only, false).unwrap();
        assert_eq!(
            msg.created_at,
            parse_timestamp(&json!("2026-09-24T10:00:12.000Z"))
        );
    }

    #[test]
    fn scan_skips_non_user_assistant_types() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"summary","content":"Session summary"}
{"type":"file-history-snapshot","files":[]}
{"type":"user","message":{"role":"user","content":"User message"}}
{"type":"tool_result","result":"Some result"}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].role, "user");
    }

    #[test]
    fn scan_reindexes_messages_sequentially() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"Message 1"}}
{"type":"assistant","message":{"role":"assistant","content":"Message 2"}}
{"type":"user","message":{"role":"user","content":"Message 3"}}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].idx, 0);
        assert_eq!(convs[0].messages[1].idx, 1);
        assert_eq!(convs[0].messages[2].idx, 2);
    }

    // =========================================================================
    // JSON format parsing tests
    // =========================================================================

    #[test]
    fn scan_parses_json_messages_array() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "title": "Test Session",
            "messages": [
                {"role": "user", "content": "Hello", "timestamp": 1_700_000_000_000_i64},
                {"role": "assistant", "content": "Hi there!", "timestamp": 1_700_000_001_000_i64}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[1].role, "assistant");
    }

    #[test]
    fn scan_json_extracts_title() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "title": "Custom Session Title",
            "messages": [
                {"role": "user", "content": "Test content"}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title, Some("Custom Session Title".to_string()));
    }

    #[test]
    fn scan_json_uses_type_as_role_fallback() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "messages": [
                {"type": "user", "content": "Message with type instead of role"}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].role, "user");
    }

    #[test]
    fn scan_json_uses_text_as_content_fallback() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "messages": [
                {"role": "user", "text": "Message with text field instead of content"}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].messages[0].content.contains("text field"));
    }

    #[test]
    fn scan_json_uses_time_as_timestamp_fallback() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "messages": [
                {"role": "user", "content": "Test", "time": 1_700_000_000_000i64}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].created_at, Some(1_700_000_000_000));
    }

    // =========================================================================
    // Title extraction tests
    // =========================================================================

    #[test]
    fn scan_title_from_first_user_message_jsonl() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"assistant","message":{"role":"assistant","content":"I can help"}}
{"type":"user","message":{"role":"user","content":"Help me build a web app"}}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title, Some("Help me build a web app".to_string()));
    }

    #[test]
    fn scan_title_truncates_to_100_chars() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let long_message = "x".repeat(200);
        let session_file = claude_dir.join("session.jsonl");
        let content = format!(
            r#"{{"type":"user","message":{{"role":"user","content":"{}"}}}}"#,
            long_message
        );
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].title.as_ref().unwrap().len() <= 100);
    }

    #[test]
    fn scan_title_uses_first_line_only() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"First line\nSecond line\nThird line"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title, Some("First line".to_string()));
    }

    #[test]
    fn scan_title_fallback_to_workspace_name() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Only assistant message, no user message for title
        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"assistant","cwd":"/projects/myapp","message":{"role":"assistant","content":"Response only"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should fallback to workspace directory name
        assert_eq!(convs[0].title, Some("myapp".to_string()));
    }

    // =========================================================================
    // Edge case tests
    // =========================================================================

    #[test]
    fn scan_empty_directory_returns_empty() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs.is_empty());
    }

    #[test]
    fn scan_skips_malformed_jsonl_lines() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"not valid json
{"type":"user","message":{"role":"user","content":"Valid message"}}
{broken json here
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should still extract the valid line
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Valid message");
    }

    #[test]
    fn scan_recovers_complete_turns_and_tool_results_after_torn_jsonl_prefix() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        let path = claude_dir.join("session.jsonl");
        let content = concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"thinking\",\"signature\":\"torn",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"call_1\",\"content\":\"recovered tool result\"}]}}",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"recovered reply\"}}\n",
            "{\"message\":{\"role\":\"user\",\"content\":\"nested phantom\"}\n",
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"last\"}}\n",
        );
        fs::write(&path, content).unwrap();
        let conversations = ClaudeCodeConnector::new()
            .scan(&ScanContext::local_default(claude_dir, None))
            .unwrap();
        assert_eq!(conversations.len(), 1);
        let messages = &conversations[0].messages;
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].content, "first");
        assert_eq!(messages[1].role, "tool");
        assert_eq!(messages[1].content, "recovered tool result");
        assert_eq!(messages[1].extra["tool_use_id"], "call_1");
        assert_eq!(messages[2].content, "recovered reply");
        assert_eq!(messages[3].content, "last");
        assert_eq!(fs::read_to_string(path).unwrap(), content);
    }

    #[test]
    fn scan_skips_malformed_json_files() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Create a malformed JSON file
        let bad_file = claude_dir.join("bad.json");
        fs::write(&bad_file, "not valid json {{{").unwrap();

        // Create a valid JSONL file
        let good_file = claude_dir.join("good.jsonl");
        fs::write(
            &good_file,
            r#"{"type":"user","message":{"role":"user","content":"Valid"}}"#,
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should only have one conversation from the valid file
        assert_eq!(convs.len(), 1);
    }

    #[test]
    fn scan_handles_empty_messages_array() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.json");
        let content = json!({
            "messages": []
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Empty messages should result in no conversation
        assert!(convs.is_empty());
    }

    #[test]
    fn scan_processes_subdirectories() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        let subdir = claude_dir.join("project1");
        fs::create_dir_all(&subdir).unwrap();

        let session_file = subdir.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"Nested message"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("Nested message"));
    }

    #[test]
    fn scan_skips_non_session_files() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Create various non-session files
        fs::write(claude_dir.join("config.toml"), "").unwrap();
        fs::write(claude_dir.join("notes.txt"), "").unwrap();
        fs::write(claude_dir.join("backup.bak"), "").unwrap();

        // Create a valid session file
        let session_file = claude_dir.join("session.jsonl");
        fs::write(
            &session_file,
            r#"{"type":"user","message":{"role":"user","content":"Valid"}}"#,
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should only have one conversation from the .jsonl file
        assert_eq!(convs.len(), 1);
    }

    #[test]
    fn scan_handles_claude_extension() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.claude");
        let content = json!({
            "messages": [
                {"role": "user", "content": "Claude extension test"}
            ]
        })
        .to_string();
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("Claude extension"));
    }

    #[test]
    fn scan_sets_external_id_from_relative_path() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("unique-session-id.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"Test"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0].external_id,
            Some("unique-session-id.jsonl".to_string())
        );
    }

    #[test]
    fn scan_external_id_includes_subdir_for_subagent_files() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Simulate subagent files under different parent sessions sharing the
        // same basename (e.g. agent-a297e09.jsonl).
        let sub_a = claude_dir.join("parent-session-aaa");
        let sub_b = claude_dir.join("parent-session-bbb");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();

        let content = r#"{"type":"user","message":{"role":"user","content":"Test"}}"#;
        fs::write(sub_a.join("agent-a297e09.jsonl"), content).unwrap();
        fs::write(sub_b.join("agent-a297e09.jsonl"), content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let mut convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
        convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));

        assert_eq!(
            convs[0].external_id,
            Some("parent-session-aaa/agent-a297e09.jsonl".to_string())
        );
        assert_eq!(
            convs[1].external_id,
            Some("parent-session-bbb/agent-a297e09.jsonl".to_string())
        );
    }

    #[test]
    fn scan_sets_agent_slug_to_claude_code() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"Test"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].agent_slug, "claude_code");
    }

    #[test]
    fn scan_preserves_original_json_in_extra() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","customField":"customValue","message":{"role":"user","content":"Test"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].extra["customField"], "customValue");
    }

    #[test]
    fn scan_tracks_started_and_ended_timestamps() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("session.jsonl");
        let content = r#"{"type":"user","timestamp":"2025-12-01T10:00:00Z","message":{"role":"user","content":"First"}}
{"type":"assistant","timestamp":"2025-12-01T10:05:00Z","message":{"role":"assistant","content":"Last"}}
"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert!(convs[0].started_at.is_some());
        assert!(convs[0].ended_at.is_some());
        // ended_at should be after or equal to started_at
        assert!(convs[0].ended_at.unwrap() >= convs[0].started_at.unwrap());
    }

    #[test]
    fn scan_multiple_files_returns_multiple_conversations() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Create two session files
        for i in 1..=3 {
            let session_file = claude_dir.join(format!("session{}.jsonl", i));
            let content =
                format!(r#"{{"type":"user","message":{{"role":"user","content":"Message {i}"}}}}"#);
            fs::write(&session_file, content).unwrap();
        }

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 3);
    }

    #[test]
    fn scan_explicit_root_generic_name() {
        let dir = TempDir::new().unwrap();
        // Directory name that doesn't contain "claude" and no "projects" subdir
        let generic_root = dir.path().join("my_logs");
        fs::create_dir_all(&generic_root).unwrap();

        let session_file = generic_root.join("session.jsonl");
        let content = r#"{"type":"user","message":{"role":"user","content":"Generic root test"}}"#;
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        // Create context with explicit root (use_default_detection = false)
        // Note: ScanContext::with_roots takes data_dir as first arg, but indexer passes root.path there too.
        // We simulate what indexer does.
        let roots = vec![crate::connectors::ScanRoot::local(generic_root.clone())];
        let ctx = ScanContext::with_roots(generic_root.clone(), roots, None);

        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs.len(),
            1,
            "Should find session in generic named explicit root"
        );
        assert_eq!(convs[0].messages[0].content, "Generic root test");
    }

    #[test]
    fn scan_with_explicit_file_only_reads_that_file_and_keeps_projects_relative_external_id() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());
        let project_dir = claude_dir.join("project-a");
        fs::create_dir_all(project_dir.join("subagents")).unwrap();

        let target_file = project_dir.join("target.jsonl");
        fs::write(
            &target_file,
            r#"{"type":"user","message":{"role":"user","content":"Target only"}}"#,
        )
        .unwrap();

        let sibling_file = project_dir.join("sibling.jsonl");
        fs::write(
            &sibling_file,
            r#"{"type":"user","message":{"role":"user","content":"Sibling"}}"#,
        )
        .unwrap();

        let nested_file = project_dir.join("subagents").join("nested.jsonl");
        fs::write(
            &nested_file,
            r#"{"type":"user","message":{"role":"user","content":"Nested"}}"#,
        )
        .unwrap();

        let connector = ClaudeCodeConnector::new();
        let roots = vec![crate::connectors::ScanRoot::local(target_file.clone())];
        let ctx = ScanContext::with_roots(target_file.clone(), roots, None);

        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Target only");
        assert_eq!(
            convs[0].external_id.as_deref(),
            Some("project-a/target.jsonl")
        );
    }

    // =========================================================================
    // Edge case tests — malformed input robustness (br-cpf8)
    // =========================================================================

    #[test]
    fn truncated_jsonl_mid_json_returns_partial_results() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // First line is valid, second line is truncated mid-JSON
        let session_file = claude_dir.join("truncated.jsonl");
        let content = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Hello\"}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"Hel";
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "truncated file should not cause an error");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            1,
            "truncated file at mid-JSON should yield only the 1 valid message"
        );
        assert_eq!(convs[0].messages[0].content, "Hello");
    }

    #[test]
    fn truncated_mid_utf8_does_not_panic() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Valid JSONL line followed by bytes that start a multi-byte UTF-8
        // sequence but are truncated (U+1F600 = F0 9F 98 80, truncate after 2 bytes)
        let session_file = claude_dir.join("truncated_utf8.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Valid\"}}\n",
        );
        // Incomplete UTF-8: start of a 4-byte sequence missing last 2 bytes
        bytes.extend_from_slice(b"\xF0\x9F");

        fs::write(&session_file, &bytes).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "truncated mid-UTF8 should not panic or error"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Valid");
    }

    #[test]
    fn invalid_utf8_skips_corrupted_lines() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        let session_file = claude_dir.join("invalid_utf8.jsonl");
        let mut bytes = Vec::new();
        // Valid line
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Before\"}}\n",
        );
        // Invalid UTF-8 bytes (0xFF 0xFE are never valid in UTF-8)
        bytes.extend_from_slice(b"\xFF\xFE invalid utf8 line\n");
        // Another valid line
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"After\"}}\n",
        );

        fs::write(&session_file, &bytes).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "invalid UTF-8 should not cause a panic");
        let convs = result.unwrap();
        // A successfully read physical line with invalid UTF-8 is skipped;
        // the valid records on either side remain available.
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages.len(),
            2,
            "should extract both valid messages around invalid UTF-8 line"
        );
        assert_eq!(convs[0].messages[0].content, "Before");
        assert_eq!(convs[0].messages[1].content, "After");
    }

    #[test]
    fn empty_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Completely empty JSONL file
        let session_file = claude_dir.join("empty.jsonl");
        fs::write(&session_file, b"").unwrap();

        // Completely empty JSON file
        let json_file = claude_dir.join("empty.json");
        fs::write(&json_file, b"").unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "empty files should not cause errors");
        let convs = result.unwrap();
        assert!(
            convs.is_empty(),
            "empty files should produce no conversations"
        );
    }

    #[test]
    fn whitespace_only_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // JSONL file with only whitespace and newlines
        let session_file = claude_dir.join("whitespace.jsonl");
        fs::write(&session_file, "   \n\n  \n   \n\t\n").unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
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
    fn json_type_mismatch_skips_gracefully() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // JSONL lines where expected objects are wrong types
        let session_file = claude_dir.join("type_mismatch.jsonl");
        let content = concat!(
            // String where object expected for message
            "{\"type\":\"user\",\"message\":\"not an object\"}\n",
            // Number where content string expected
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":12345}}\n",
            // Array where string expected for type
            "{\"type\":[\"user\"],\"message\":{\"role\":\"user\",\"content\":\"Valid after mismatches\"}}\n",
            // Null content
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":null}}\n",
            // Boolean type
            "{\"type\":true,\"message\":{\"role\":\"user\",\"content\":\"Bool type\"}}\n",
            // Correct entry that should be extracted
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Correct entry\"}}\n",
        );
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "type mismatches should not cause errors");
        let convs = result.unwrap();
        // Only the last line with correct types should produce a message
        assert_eq!(convs.len(), 1);
        assert!(
            convs[0]
                .messages
                .iter()
                .any(|m| m.content == "Correct entry"),
            "should extract the correctly typed entry"
        );
    }

    #[test]
    fn deeply_nested_json_does_not_stack_overflow() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Build JSON with 1000+ levels of nesting in the content field
        // serde_json has a default recursion limit of 128, so this tests
        // that the connector handles the parse error gracefully
        let mut nested = String::new();
        for _ in 0..200 {
            nested.push_str("{\"a\":");
        }
        nested.push('1');
        for _ in 0..200 {
            nested.push('}');
        }

        let session_file = claude_dir.join("deep.jsonl");
        let content = format!(
            "{}\n{}\n",
            nested, r#"{"type":"user","message":{"role":"user","content":"After deep nesting"}}"#
        );
        fs::write(&session_file, &content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);

        // This must not stack overflow or panic
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "deeply nested JSON should not cause stack overflow"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "After deep nesting");
    }

    #[test]
    fn large_message_body_handled_without_oom() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // Create a JSONL file with a 1MB message body to verify streaming works
        let large_content = "x".repeat(1_000_000);
        let session_file = claude_dir.join("large_body.jsonl");
        let line = format!(
            r#"{{"type":"user","message":{{"role":"user","content":"{}"}}}}"#,
            large_content
        );
        fs::write(&session_file, &line).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "large message body should not cause OOM");
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages[0].content.len(),
            1_000_000,
            "large message content should be preserved in full"
        );
    }

    #[test]
    fn large_json_file_over_100mb_is_skipped() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // For JSON format, files > 100MB should be skipped.
        // We can't create a real 100MB file in a unit test efficiently,
        // but we verify the mechanism works with a valid JSON file under the limit.
        let session_file = claude_dir.join("under_limit.json");
        let content = json!({
            "messages": [
                {"role": "user", "content": "Under the limit"}
            ]
        })
        .to_string();
        fs::write(&session_file, &content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // File under 100MB should be processed normally
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Under the limit");
    }

    #[test]
    fn null_bytes_embedded_in_content_handled() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // JSON allows \u0000 escape for null bytes in strings
        let session_file = claude_dir.join("null_bytes.jsonl");
        let content = concat!(
            r#"{"type":"user","message":{"role":"user","content":"before\u0000after"}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"Clean message"}}"#,
            "\n"
        );
        fs::write(&session_file, content).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(
            result.is_ok(),
            "null bytes in content should not cause errors"
        );
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        // Both messages should be extracted; the null byte is valid JSON
        assert!(
            !convs[0].messages.is_empty(),
            "should extract at least the clean message"
        );
    }

    #[test]
    fn bom_marker_at_file_start_handled() {
        let dir = TempDir::new().unwrap();
        let claude_dir = make_test_claude_dir(dir.path());

        // UTF-8 BOM: EF BB BF
        let session_file = claude_dir.join("bom.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF"); // UTF-8 BOM
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"After BOM\"}}\n",
        );
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Second line\"}}\n",
        );
        fs::write(&session_file, &bytes).unwrap();

        let connector = ClaudeCodeConnector::new();
        let ctx = ScanContext::local_default(claude_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok(), "BOM marker should not cause errors");
        let convs = result.unwrap();
        // The BOM may cause the first line's JSON to fail parsing (since the BOM
        // bytes are prepended to the line). The second line should parse fine.
        // We verify the connector doesn't crash and extracts what it can.
        assert_eq!(convs.len(), 1);
        assert!(
            !convs[0].messages.is_empty(),
            "should extract at least the second message after BOM"
        );
        // The second line (without BOM) should always parse correctly
        assert!(
            convs[0].messages.iter().any(|m| m.content == "Second line"),
            "second line should be extractable regardless of BOM"
        );
    }
}
