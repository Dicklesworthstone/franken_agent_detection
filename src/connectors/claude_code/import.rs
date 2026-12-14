//! Native record projection for bounded, caller-owned transcript imports.
//!
//! The import boundary supplies identity and authority. This module only
//! interprets observations, using the same message projection as local scans.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{ClaudeCodeConnector, headless, push_json_message};
use crate::connectors::token_extraction::extract_claude_code_tokens;
use crate::connectors::transcript::TranscriptRejection;
use crate::types::NormalizedMessage;

const MAX_LABEL_BYTES: usize = 4096;
const MAX_DIAGNOSTICS: usize = 8;
const MAX_MODEL_SUMMARIES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionLimit {
    Messages,
    Sessions,
}

#[derive(Debug)]
pub struct Projection {
    pub session_id: Option<String>,
    pub messages: Vec<NormalizedMessage>,
    pub metadata: Value,
    pub rejections: Vec<TranscriptRejection>,
    pub limit: Option<ProjectionLimit>,
    admitted: bool,
}

impl Projection {
    fn new() -> Self {
        Self {
            session_id: None,
            messages: Vec::new(),
            metadata: json!({}),
            rejections: Vec::new(),
            limit: None,
            admitted: false,
        }
    }

    fn reject(&mut self, rejection: TranscriptRejection) {
        if self.rejections.len() < MAX_DIAGNOSTICS && !self.rejections.contains(&rejection) {
            self.rejections.push(rejection);
        }
    }

    fn invalid(&mut self, detail: &str) {
        self.reject(TranscriptRejection::InvalidRecord(detail.to_owned()));
    }

    fn unknown(&mut self, detail: &str) {
        self.reject(TranscriptRejection::UnknownRecord(detail.to_owned()));
    }

    const fn budget(&mut self, needed: usize, remaining: usize) -> bool {
        if needed > remaining {
            self.limit = Some(ProjectionLimit::Messages);
            false
        } else {
            true
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct SdkSession {
    init: Option<Value>,
    last_root_text: Option<Value>,
    terminal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Projector {
    sdk: bool,
    max_sessions: usize,
    native_sessions: BTreeSet<Option<String>>,
    sdk_sessions: BTreeMap<String, SdkSession>,
}

impl Projector {
    #[must_use]
    pub const fn new(sdk: bool, max_sessions: usize) -> Self {
        Self {
            sdk,
            max_sessions,
            native_sessions: BTreeSet::new(),
            sdk_sessions: BTreeMap::new(),
        }
    }

    pub(in crate::connectors) fn validate_resume(
        &self,
        sdk: bool,
        max_sessions: usize,
    ) -> Result<()> {
        if self.sdk != sdk || self.max_sessions != max_sessions {
            bail!("normalized transcript continuation Claude mode or session limit changed");
        }
        Ok(())
    }

    #[must_use]
    pub fn unfinished_sessions(&self) -> Vec<String> {
        self.sdk_sessions
            .iter()
            .filter(|(_, session)| !session.terminal)
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn project(&mut self, raw: &Value, max_messages: usize) -> Projection {
        let mut out = Projection::new();
        if !raw.is_object() {
            out.invalid("Claude records must be JSON objects");
            return out;
        }
        if !bounded_identifiers(raw, &mut out) {
            return out;
        }
        let Some(kind) = label(raw, "type") else {
            out.invalid("Claude record requires a nonblank type");
            return out;
        };
        let identity_field = if self.sdk { "session_id" } else { "sessionId" };
        if raw.get(identity_field).is_some_and(Value::is_string)
            && label(raw, identity_field).is_none()
        {
            out.invalid("Claude session identity must be nonblank when present");
            return out;
        }
        out.session_id = label(raw, identity_field).map(str::to_owned);
        out.metadata = observation_metadata(raw);
        if self.sdk {
            self.project_sdk(raw, kind, max_messages, &mut out);
        } else {
            self.project_native(raw, kind, max_messages, &mut out);
            if out.admitted {
                let lineage = native_lineage(raw);
                if lineage.as_object().is_some_and(|fields| !fields.is_empty()) {
                    out.metadata["native_lineage"] = lineage.clone();
                    for message in &mut out.messages {
                        if !message.extra["cass"].is_object() {
                            message.extra["cass"] = json!({});
                        }
                        message.extra["cass"]["native_lineage"] = lineage.clone();
                    }
                }
            }
        }
        if !out.admitted {
            out.metadata = json!({});
        }
        out
    }

    fn reserve_native(&mut self, out: &mut Projection) -> bool {
        if !self.native_sessions.contains(&out.session_id) {
            if self.native_sessions.len() >= self.max_sessions {
                out.limit = Some(ProjectionLimit::Sessions);
                return false;
            }
            self.native_sessions.insert(out.session_id.clone());
        }
        true
    }

    fn project_native(
        &mut self,
        raw: &Value,
        kind: &str,
        max_messages: usize,
        out: &mut Projection,
    ) {
        if raw.get("session_id").is_some()
            || kind == "result"
            || (kind == "system" && label(raw, "subtype") == Some("init"))
        {
            out.unknown("SDK stream captures require the Claude stream format");
            return;
        }
        match kind {
            "user" | "assistant" | "message" => {
                let Some(role) = message_role(raw, kind, false, out) else {
                    return;
                };
                validate_message(raw, role, out);
                let needed = message_count(raw, role);
                if !out.budget(needed, max_messages)
                    || ((needed > 0 || out.session_id.is_some()) && !self.reserve_native(out))
                {
                    return;
                }
                out.admitted = true;
                push_json_message(raw, false, false, true, &mut out.messages);
            }
            "attachment" => {
                let Some(attachment) = raw.get("attachment").filter(|v| v.is_object()) else {
                    out.invalid("Claude attachment record requires an attachment object");
                    return;
                };
                if label(attachment, "type") != Some("queued_command") {
                    out.unknown("Unsupported Claude attachment kind");
                    return;
                }
                if label(attachment, "commandMode").is_none() {
                    out.invalid("Queued command requires commandMode");
                    return;
                }
                if label(attachment, "commandMode") == Some("prompt") {
                    validate_prompt(attachment.get("prompt"), out);
                }
                let eligible = label(attachment, "commandMode") == Some("prompt")
                    && raw.get("isMeta").and_then(Value::as_bool) != Some(true)
                    && attachment.get("isMeta").and_then(Value::as_bool) != Some(true)
                    && match attachment.get("origin") {
                        None | Some(Value::Null) => true,
                        Some(origin) => label(origin, "kind") == Some("human"),
                    };
                let needed =
                    usize::from(eligible && attachment.get("prompt").is_some_and(ordinary_text));
                if !out.budget(needed, max_messages)
                    || ((needed > 0 || out.session_id.is_some()) && !self.reserve_native(out))
                {
                    return;
                }
                out.admitted = true;
                if let Some(message) = ClaudeCodeConnector::queued_command_message(raw, true) {
                    out.messages.push(message);
                }
                out.metadata["control"] = Value::Bool(out.messages.is_empty());
            }
            "custom-title"
            | "ai-title"
            | "summary"
            | "queue-operation"
            | "file-history-snapshot" => {
                if out.session_id.is_some() && !self.reserve_native(out) {
                    return;
                }
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            "system" => {
                if !matches!(
                    label(raw, "subtype"),
                    Some("compact_boundary" | "turn_duration" | "stop_hook_summary" | "api_error")
                ) {
                    out.unknown("Unsupported Claude system record");
                    return;
                }
                if out.session_id.is_some() && !self.reserve_native(out) {
                    return;
                }
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            _ => out.unknown("Unsupported native Claude record type"),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn project_sdk(&mut self, raw: &Value, kind: &str, max_messages: usize, out: &mut Projection) {
        let Some(id) = label(raw, "session_id") else {
            out.invalid("SDK record requires a nonblank session_id");
            return;
        };
        if raw.get("sessionId").is_some() {
            out.invalid("SDK records cannot mix native sessionId and session_id");
            return;
        }
        match kind {
            "system" if label(raw, "subtype") == Some("init") => {
                if !self.sdk_sessions.contains_key(id)
                    && self.sdk_sessions.len() >= self.max_sessions
                {
                    out.limit = Some(ProjectionLimit::Sessions);
                    return;
                }
                let session = self.sdk_sessions.entry(id.to_owned()).or_default();
                if session.init.is_some() && !session.terminal {
                    out.invalid("SDK session has a second init before its terminal result");
                    return;
                }
                *session = SdkSession {
                    init: Some(json!({"model": raw.get("model")})),
                    last_root_text: None,
                    terminal: false,
                };
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            "user" | "assistant" => {
                let Some(role) = message_role(raw, kind, true, out) else {
                    return;
                };
                validate_message(raw, role, out);
                if !out.budget(message_count(raw, role), max_messages) {
                    return;
                }
                if !self.sdk_sessions.contains_key(id)
                    && self.sdk_sessions.len() >= self.max_sessions
                {
                    out.limit = Some(ProjectionLimit::Sessions);
                    return;
                }
                let session = self.sdk_sessions.entry(id.to_owned()).or_default();
                if session.terminal {
                    out.invalid("SDK message follows a terminal result without a new init");
                    *session = SdkSession::default();
                } else if session.init.is_none() {
                    out.invalid("SDK message precedes the session init");
                }
                out.admitted = true;
                push_json_message(raw, true, false, true, &mut out.messages);
                if role == "assistant" && raw["parent_tool_use_id"].is_null() {
                    session.last_root_text =
                        root_reply_text(message_content(raw)).map(Value::String);
                }
            }
            "result" => self.finish_sdk(raw, id, max_messages, out),
            "stream_event" => {
                out.unknown(
                    "Incremental SDK stream events require completed-message reconciliation",
                );
                if self
                    .sdk_sessions
                    .get(id)
                    .is_none_or(|session| session.init.is_none())
                {
                    out.invalid("SDK stream event has no initialized session");
                    return;
                }
                if self
                    .sdk_sessions
                    .get(id)
                    .is_some_and(|session| session.terminal)
                {
                    out.invalid("SDK stream event follows its terminal result");
                    return;
                }
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            "tool_progress" | "tool_use_summary" | "auth_status" | "rate_limit_event" => {
                if self
                    .sdk_sessions
                    .get(id)
                    .is_none_or(|session| session.init.is_none())
                {
                    out.invalid("SDK control record has no initialized session");
                    return;
                } else if self
                    .sdk_sessions
                    .get(id)
                    .is_some_and(|session| session.terminal)
                {
                    out.invalid("SDK control record follows its terminal result");
                    return;
                }
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            "system" => {
                if !matches!(
                    label(raw, "subtype"),
                    Some(
                        "status"
                            | "compact_boundary"
                            | "task_started"
                            | "task_progress"
                            | "task_notification"
                    )
                ) {
                    out.unknown("Unsupported SDK system record");
                    return;
                } else if self
                    .sdk_sessions
                    .get(id)
                    .is_none_or(|session| session.init.is_none())
                {
                    out.invalid("SDK system record has no initialized session");
                    return;
                } else if self
                    .sdk_sessions
                    .get(id)
                    .is_some_and(|session| session.terminal)
                {
                    out.invalid("SDK system record follows its terminal result");
                    return;
                }
                out.admitted = true;
                out.metadata["control"] = Value::Bool(true);
            }
            _ => out.unknown("Unsupported Claude SDK record type"),
        }
    }

    fn finish_sdk(&mut self, raw: &Value, id: &str, max_messages: usize, out: &mut Projection) {
        if label(raw, "parent_tool_use_id").is_some() {
            out.invalid("A nested SDK result cannot complete the root capture");
            return;
        }
        let Some(mut run) = headless::Output::parse(raw) else {
            out.invalid("SDK terminal result lacks required result fields");
            return;
        };
        if !self.sdk_sessions.contains_key(id) {
            if self.sdk_sessions.values().any(|session| !session.terminal) {
                out.invalid("SDK result does not match an unfinished session");
                return;
            }
            if self.sdk_sessions.len() >= self.max_sessions {
                out.limit = Some(ProjectionLimit::Sessions);
                return;
            }
        }
        let session = self.sdk_sessions.entry(id.to_owned()).or_default();
        if session.terminal {
            out.invalid("SDK session has a second terminal result");
            return;
        }
        if session.init.is_none() {
            out.invalid("SDK result has no initialized session");
        }
        validate_result(raw, out);
        let needed = result_message_count(raw, session.last_root_text.as_ref());
        if !out.budget(needed, max_messages) {
            return;
        }
        out.admitted = true;
        run.init = session.init.as_ref();
        run.finish_with_last(&mut out.messages, session.last_root_text.as_ref());
        let metadata = result_metadata(raw, out);
        out.metadata["sdk_result"] = metadata;
        out.metadata["terminal"] = Value::Bool(true);
        session.terminal = true;
        session.last_root_text = None;
    }
}

fn label<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

fn bounded_labels(value: &Value, keys: &[&str], out: &mut Projection) -> bool {
    for key in keys {
        match value.get(*key) {
            None | Some(Value::Null) => {}
            Some(Value::String(text)) if text.len() <= MAX_LABEL_BYTES => {}
            Some(_) => {
                out.invalid(
                    "Claude identity, actor, or metadata label is invalid or exceeds 4 KiB",
                );
                return false;
            }
        }
    }
    true
}

fn bounded_identifiers(raw: &Value, out: &mut Projection) -> bool {
    if !bounded_labels(
        raw,
        &[
            "type",
            "subtype",
            "sessionId",
            "session_id",
            "uuid",
            "parentUuid",
            "requestId",
            "id",
            "role",
            "model",
            "parent_tool_use_id",
            "agent_id",
            "cwd",
            "gitBranch",
            "permissionMode",
            "stop_reason",
            "terminal_reason",
            "customTitle",
            "aiTitle",
            "title",
            "agentId",
            "parentSessionId",
            "parentAgentId",
            "toolUseId",
        ],
        out,
    ) {
        return false;
    }
    for key in ["isMeta", "isCompactSummary", "isSidechain"] {
        if raw
            .get(key)
            .is_some_and(|value| !value.is_null() && !value.is_boolean())
        {
            out.invalid("Claude native context and lineage flags must be booleans");
            return false;
        }
    }
    let message = raw.get("message").unwrap_or(raw);
    if !bounded_labels(message, &["id", "role", "model"], out)
        || !bounded_labels(&message["usage"], &["service_tier"], out)
        || !bounded_labels(
            &raw["attachment"],
            &["type", "commandMode", "source_uuid"],
            out,
        )
    {
        return false;
    }
    if let Some(blocks) = message_content(raw)
        .or_else(|| raw.pointer("/attachment/prompt"))
        .and_then(Value::as_array)
    {
        for block in blocks {
            if !bounded_labels(
                block,
                &["type", "id", "name", "tool_use_id", "tool_name"],
                out,
            ) {
                return false;
            }
            if let Some(parts) = block.get("content").and_then(Value::as_array) {
                for part in parts {
                    if !bounded_labels(part, &["type", "tool_name"], out) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

fn native_lineage(raw: &Value) -> Value {
    let mut lineage = Map::new();
    for (wire, normalized) in [
        ("uuid", "record_uuid"),
        ("parentUuid", "parent_uuid"),
        ("agentId", "agent_id"),
        ("parentSessionId", "parent_session_id"),
        ("parentAgentId", "parent_agent_id"),
        ("toolUseId", "parent_tool_use_id"),
    ] {
        if let Some(value) = label(raw, wire) {
            lineage.insert(normalized.to_owned(), Value::from(value));
        }
    }
    if let Some(sidechain) = raw.get("isSidechain").and_then(Value::as_bool) {
        lineage.insert("sidechain".to_owned(), Value::Bool(sidechain));
    }
    Value::Object(lineage)
}

fn observation_metadata(raw: &Value) -> Value {
    let mut metadata = Map::new();
    for (source, destination) in [
        ("type", "record_type"),
        ("subtype", "record_subtype"),
        ("sessionId", "native_session_id"),
        ("session_id", "native_session_id"),
        ("cwd", "reported_workspace"),
        ("uuid", "native_uuid"),
        ("parentUuid", "parent_uuid"),
        ("gitBranch", "git_branch"),
        ("customTitle", "custom_title"),
        ("aiTitle", "ai_title"),
        ("title", "title"),
        ("model", "reported_model"),
    ] {
        if let Some(value) = label(raw, source) {
            metadata.insert(destination.to_owned(), Value::from(value));
        }
    }
    Value::Object(metadata)
}

fn message_role<'a>(
    raw: &'a Value,
    kind: &'a str,
    sdk: bool,
    out: &mut Projection,
) -> Option<&'a str> {
    if sdk && !raw.get("message").is_some_and(Value::is_object) {
        out.invalid("SDK messages require a message object");
        return None;
    }
    if raw.get("message").is_some_and(|v| !v.is_object()) {
        out.invalid("Claude message field must be an object");
        return None;
    }
    let role = raw
        .get("message")
        .and_then(|message| label(message, "role"))
        .or_else(|| label(raw, "role"))
        .unwrap_or(kind);
    if !matches!(role, "user" | "assistant") || (kind != "message" && kind != role) {
        out.invalid("Claude message role is unsupported or conflicts with its envelope");
        return None;
    }
    Some(role)
}

fn message_content(raw: &Value) -> Option<&Value> {
    let message = raw.get("message").filter(|v| v.is_object()).unwrap_or(raw);
    message
        .get("content")
        .or_else(|| message.get("text"))
        .or_else(|| raw.get("content"))
        .or_else(|| raw.get("text"))
}

fn valid_image(block: &Value) -> bool {
    let source = &block["source"];
    let key = match label(source, "type") {
        Some("base64") => "data",
        Some("url") => "url",
        Some("file") => "file_id",
        _ => return false,
    };
    source
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn plain_part(part: &Value) -> bool {
    if let Some(text) = part.as_str() {
        return !text.trim().is_empty();
    }
    matches!(
        label(part, "type"),
        None | Some("text" | "input_text" | "output_text")
    ) && label(part, "text").is_some()
}

fn server_text(block: &Value) -> bool {
    let Some(kind) = label(block, "type") else {
        return false;
    };
    let content = &block["content"];
    if kind == "server_tool_use" {
        return label(block, "name").is_some();
    }
    if label(content, "type").is_some_and(|tag| tag.strip_suffix("_error") == Some(kind)) {
        return label(content, "error_code").is_some();
    }
    match (kind, label(content, "type")) {
        ("advisor_tool_result", Some("advisor_result")) => label(content, "text").is_some(),
        ("advisor_tool_result", Some("advisor_redacted_result")) => true,
        ("web_search_tool_result", _) => content.as_array().is_some_and(|rows| {
            rows.is_empty()
                || rows.iter().any(|row| {
                    label(row, "type") == Some("web_search_result")
                        && (label(row, "title").is_some() || label(row, "url").is_some())
                })
        }),
        ("web_fetch_tool_result", Some("web_fetch_result")) => {
            let document = &content["content"];
            label(content, "url").is_some()
                || (label(document, "type") == Some("document")
                    && (label(document, "title").is_some()
                        || (label(&document["source"], "type") == Some("text")
                            && label(&document["source"], "data").is_some())))
        }
        _ => false,
    }
}

fn ordinary_text(content: &Value) -> bool {
    content.as_str().is_some_and(|s| !s.trim().is_empty())
        || content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| plain_part(block) || label(block, "type") == Some("tool_use"))
        })
}

fn claude_text(content: &Value, assistant: bool) -> bool {
    ordinary_text(content)
        || content.as_array().is_some_and(|blocks| {
            blocks.iter().any(|block| {
                (label(block, "type") == Some("thinking") && label(block, "thinking").is_some())
                    || (assistant && server_text(block))
            })
        })
}

fn tool_result_text(content: &Value) -> bool {
    content.as_str().is_some_and(|s| !s.trim().is_empty())
        || content.as_array().is_some_and(|parts| {
            parts.iter().any(|part| match label(part, "type") {
                None | Some("text") => plain_part(part),
                Some("image") => valid_image(part),
                Some("tool_reference") => label(part, "tool_name").is_some(),
                _ => false,
            })
        })
}

fn message_count(raw: &Value, role: &str) -> usize {
    let content = message_content(raw);
    let results = content.and_then(Value::as_array).map_or(0, |blocks| {
        blocks
            .iter()
            .filter(|block| {
                label(block, "type") == Some("tool_result")
                    && block.get("content").is_some_and(tool_result_text)
            })
            .count()
    });
    let parent = content.is_some_and(|content| {
        claude_text(content, role == "assistant")
            || (role == "user"
                && content.as_array().is_some_and(|blocks| {
                    blocks
                        .iter()
                        .any(|block| label(block, "type") == Some("image") && valid_image(block))
                }))
    }) || (role == "assistant" && extract_claude_code_tokens(raw).has_token_data());
    results.saturating_add(usize::from(parent))
}

fn validate_message(raw: &Value, role: &str, out: &mut Projection) {
    match message_content(raw) {
        Some(Value::String(_)) => {}
        Some(Value::Array(blocks)) => {
            for block in blocks {
                validate_block(block, role, false, out);
            }
        }
        None | Some(Value::Null)
            if role == "assistant" && extract_claude_code_tokens(raw).has_token_data() => {}
        _ => out.invalid("Claude message content must be text or content blocks"),
    }
    let message = raw.get("message").unwrap_or(raw);
    if let Some(usage) = message.get("usage").filter(|v| !v.is_null()) {
        if !usage.is_object() {
            out.invalid("Claude usage must be an object");
            return;
        }
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ] {
            if usage
                .get(key)
                .is_some_and(|v| v.as_i64().is_none_or(|n| n < 0))
            {
                out.invalid("Claude usage counters must be nonnegative signed-range integers");
            }
        }
    }
}

fn validate_prompt(content: Option<&Value>, out: &mut Projection) {
    match content {
        Some(Value::String(_)) => {}
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.is_string() {
                    continue;
                }
                if !matches!(
                    label(block, "type"),
                    None | Some("text" | "input_text" | "output_text")
                ) || !block.get("text").is_some_and(Value::is_string)
                {
                    out.unknown("Unsupported content block in a queued human prompt");
                }
            }
        }
        _ => out.invalid("Queued human prompt requires text or content blocks"),
    }
}

fn validate_block(block: &Value, role: &str, nested: bool, out: &mut Projection) {
    if block.is_string() {
        return;
    }
    if !block.is_object() {
        out.invalid("Claude content blocks must be objects or text");
        return;
    }
    if block.get("type").is_some() && label(block, "type").is_none() {
        out.invalid("Claude content block type must be a nonblank string");
    }
    match label(block, "type") {
        None | Some("text" | "input_text" | "output_text") => {
            if !block.get("text").is_some_and(Value::is_string) {
                out.invalid("Claude text block requires a text string");
            } else if nested && !matches!(label(block, "type"), None | Some("text")) {
                out.unknown("Unsupported text block type inside a Claude tool result");
            }
        }
        Some("thinking") if role == "assistant" && !nested => {
            if !block.get("thinking").is_some_and(Value::is_string) {
                out.invalid("Claude thinking block requires a thinking string");
            }
        }
        Some("redacted_thinking") if role == "assistant" && !nested => {
            if !block.get("data").is_some_and(Value::is_string) {
                out.invalid("Redacted Claude thinking requires its opaque data field");
            }
        }
        Some("image") => {
            if !valid_image(block) {
                out.invalid("Claude image block has an unsupported or missing image source");
            }
        }
        Some("tool_reference") if nested => {
            if label(block, "tool_name").is_none() {
                out.invalid("Claude tool reference requires tool_name");
            }
        }
        Some("tool_use" | "server_tool_use") if role == "assistant" && !nested => {
            if label(block, "name").is_none() || label(block, "id").is_none() {
                out.invalid("Claude tool invocation requires a name and call ID");
            }
        }
        Some("tool_result") if !nested => {
            if label(block, "tool_use_id").is_none() {
                out.invalid("Claude tool result requires tool_use_id");
            }
            match block.get("content") {
                Some(Value::String(_)) => {}
                Some(Value::Array(parts)) => {
                    for part in parts {
                        validate_block(part, role, true, out);
                    }
                }
                _ => out.invalid("Claude tool result content must be text or content blocks"),
            }
        }
        Some("advisor_tool_result" | "web_search_tool_result" | "web_fetch_tool_result")
            if role == "assistant" && !nested =>
        {
            validate_server_result(block, out);
        }
        _ => out.unknown("Unsupported Claude content block type"),
    }
}

fn validate_server_result(block: &Value, out: &mut Projection) {
    if label(block, "tool_use_id").is_none() {
        out.invalid("Claude server tool result requires tool_use_id");
    }
    let kind = label(block, "type").unwrap_or_default();
    let content = &block["content"];
    if label(content, "type").is_some_and(|tag| tag.strip_suffix("_error") == Some(kind)) {
        if label(content, "error_code").is_none() {
            out.invalid("Claude server tool error requires error_code");
        }
        return;
    }
    match (kind, label(content, "type")) {
        ("advisor_tool_result", Some("advisor_result"))
            if content.get("text").is_some_and(Value::is_string) => {}
        ("advisor_tool_result", Some("advisor_redacted_result"))
        | ("web_fetch_tool_result", Some("web_fetch_result")) => {}
        ("web_search_tool_result", _)
            if content.as_array().is_some_and(|rows| {
                rows.iter()
                    .all(|row| label(row, "type") == Some("web_search_result"))
            }) => {}
        _ => out.unknown("Unsupported Claude server tool result shape"),
    }
}

fn root_reply_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => Some(
            blocks
                .iter()
                .filter(|block| label(block, "type") == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn result_message_count(raw: &Value, last_text: Option<&Value>) -> usize {
    let last = last_text.and_then(Value::as_str);
    let duplicate = |text: &str| last.is_some_and(|last| text.trim() == last.trim());
    let failed = raw["is_error"] == true
        || label(raw, "subtype").is_some_and(|subtype| subtype.starts_with("error_"));
    let answer = raw
        .get("result")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let mut count = usize::from(answer.is_some_and(|text| failed || !duplicate(text)));
    if let Some(value) = raw.get("structured_output").filter(|v| !v.is_null()) {
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        if !text.trim().is_empty() && Some(text.as_str()) != answer && !duplicate(&text) {
            count += 1;
        }
    }
    if failed
        && raw
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| {
                errors
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|text| !text.trim().is_empty() && Some(text) != answer)
            })
    {
        count += 1;
    }
    if failed && count == 0 && answer.is_none() {
        1
    } else {
        count
    }
}

fn validate_result(raw: &Value, out: &mut Projection) {
    if raw
        .get("result")
        .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        out.invalid("SDK terminal result text must be a string");
    }
    if raw.get("errors").is_some_and(|v| {
        !v.is_null()
            && v.as_array()
                .is_none_or(|errors| errors.iter().any(|e| !e.is_string()))
    }) {
        out.invalid("SDK terminal errors must be an array of strings");
    }
    for key in ["usage", "modelUsage"] {
        if raw.get(key).is_some_and(|v| !v.is_null() && !v.is_object()) {
            out.invalid("SDK terminal usage summaries must be objects");
        }
    }
    if raw
        .get("total_cost_usd")
        .is_some_and(|v| !v.is_null() && !v.is_number())
    {
        out.invalid("SDK terminal cost must be numeric");
    }
}

fn usage_metadata(usage: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "inputTokens",
        "outputTokens",
        "cacheReadInputTokens",
        "cacheCreationInputTokens",
        "webSearchRequests",
        "costUSD",
        "contextWindow",
        "maxOutputTokens",
    ] {
        if let Some(number) = usage.get(key).filter(|v| v.is_number()) {
            out.insert(key.to_owned(), number.clone());
        }
    }
    Value::Object(out)
}

fn result_metadata(raw: &Value, out: &mut Projection) -> Value {
    let mut result = Map::new();
    for key in ["uuid", "subtype", "stop_reason", "terminal_reason"] {
        if let Some(value) = label(raw, key) {
            result.insert(key.to_owned(), Value::from(value));
        }
    }
    for key in [
        "is_error",
        "num_turns",
        "duration_ms",
        "duration_api_ms",
        "total_cost_usd",
    ] {
        if let Some(value) = raw.get(key).filter(|v| v.is_boolean() || v.is_number()) {
            result.insert(key.to_owned(), value.clone());
        }
    }
    if raw.get("usage").is_some_and(Value::is_object) {
        result.insert("usage".to_owned(), usage_metadata(&raw["usage"]));
    }
    if let Some(models) = raw.get("modelUsage").and_then(Value::as_object) {
        let mut summaries = Map::new();
        for (model, usage) in models.iter().take(MAX_MODEL_SUMMARIES) {
            if model.len() > MAX_LABEL_BYTES {
                out.invalid("SDK result model label exceeds 4 KiB");
                continue;
            }
            if !usage.is_object() {
                out.invalid("SDK per-model usage summary must be an object");
                continue;
            }
            summaries.insert(model.clone(), usage_metadata(usage));
        }
        if models.len() > MAX_MODEL_SUMMARIES {
            out.invalid("SDK model usage summary exceeds the metadata entry limit");
        }
        result.insert("modelUsage".to_owned(), Value::Object(summaries));
    }
    Value::Object(result)
}
