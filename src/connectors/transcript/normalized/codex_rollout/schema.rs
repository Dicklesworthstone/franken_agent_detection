//! Coverage checks for native rollout rows; the shared reducer owns projection.
//! Diagnostics describe schemas and never copy rejected provider payloads.

use serde_json::Value;

use super::super::NormalizedGapKind;
use crate::connectors::codex::{is_historical_rollout_header, is_historical_rollout_response};

const MAX_DIAGNOSTICS: usize = 8;
const MAX_LABEL_BYTES: usize = 4096;

pub(super) struct Inspection {
    pub accepted: bool,
    pub gaps: Vec<(NormalizedGapKind, String)>,
}

impl Inspection {
    fn gap(&mut self, kind: NormalizedGapKind, detail: &'static str) {
        if self.gaps.len() < MAX_DIAGNOSTICS
            && !self
                .gaps
                .iter()
                .any(|(old, text)| old == &kind && text == detail)
        {
            self.gaps.push((kind, detail.to_owned()));
        }
    }

    fn invalid(&mut self, detail: &'static str) {
        self.gap(NormalizedGapKind::InvalidRecord, detail);
    }

    fn unknown(&mut self, detail: &'static str) {
        self.gap(NormalizedGapKind::UnknownRecord, detail);
    }

    fn require(&mut self, valid: bool, detail: &'static str) -> bool {
        if !valid {
            self.accepted = false;
            self.invalid(detail);
        }
        valid
    }

    fn unsupported(&mut self, detail: &'static str) {
        self.accepted = false;
        self.unknown(detail);
    }
}

fn text(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(Value::is_string)
}

fn label(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty() && s.len() <= MAX_LABEL_BYTES)
}

fn string_array(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|values| values.iter().all(Value::is_string))
}

fn optional_strings(value: &Value, keys: &[&str], out: &mut Inspection) {
    if keys.iter().any(|key| {
        value
            .get(*key)
            .is_some_and(|v| !v.is_null() && !v.is_string())
    }) {
        out.invalid("Codex optional native text field is not a string");
    }
}

fn scope_labels(value: &Value, out: &mut Inspection) {
    for key in [
        "id",
        "thread_id",
        "turn_id",
        "response_id",
        "model",
        "model_provider",
        "session_id",
        "root_turn_id",
        "forked_from_id",
        "parent_thread_id",
        "realtime_session_id",
        "call_id",
    ] {
        if value.get(key).is_some_and(|v| !v.is_null()) {
            out.require(
                value[key]
                    .as_str()
                    .is_some_and(|s| s.len() <= MAX_LABEL_BYTES),
                "Codex native identity and model labels must be bounded strings",
            );
        }
    }
    if let Some(turn) = value
        .pointer("/internal_chat_message_metadata_passthrough/turn_id")
        .filter(|v| !v.is_null())
    {
        out.require(
            turn.as_str().is_some_and(|s| s.len() <= MAX_LABEL_BYTES),
            "Codex passed-through turn identity must be a bounded string",
        );
    }
}

#[derive(Clone, Copy)]
enum Content {
    Native,
    NativeText,
    Response,
    Mail,
}

fn content(value: &Value, mode: Content, out: &mut Inspection) {
    if value.is_string() && !matches!(mode, Content::Mail) {
        return;
    }
    let Some(parts) = value.as_array() else {
        out.require(
            false,
            "Codex content requires native text or a content array",
        );
        return;
    };
    for part in parts {
        if part.is_string() && !matches!(mode, Content::Mail) {
            continue;
        }
        if part.get("type").is_some_and(|kind| !kind.is_string()) {
            out.invalid("Codex content block type must be a string");
            continue;
        }
        let kind = part.get("type").and_then(Value::as_str);
        let readable = match mode {
            Content::Native | Content::NativeText => matches!(
                kind,
                Some("Text" | "text" | "input_text" | "output_text" | "inputText")
            ),
            Content::Response => matches!(kind, None | Some("text" | "input_text" | "output_text")),
            Content::Mail => kind == Some("input_text"),
        };
        if readable && part.is_object() {
            if !text(part, "text") {
                out.invalid("Codex text content block has no string text");
            }
            continue;
        }
        if kind == Some("encrypted_content") {
            if !text(part, "encrypted_content") {
                out.invalid("Codex encrypted content block has no opaque string");
            }
            continue;
        }
        match (mode, kind) {
            (
                Content::Native,
                Some(
                    "image" | "audio" | "input_image" | "input_audio" | "inputImage" | "inputAudio",
                ),
            ) => {}
            (Content::Native, Some("local_image" | "local_audio")) => {
                if !text(part, "path") {
                    out.invalid("Codex local media reference has no path string");
                }
            }
            (Content::Native | Content::NativeText, Some("skill" | "mention")) => {
                if !text(part, "name") {
                    out.invalid("Codex native reference has no name string");
                }
            }
            (Content::Native | Content::NativeText, Some("resource")) => {
                if !part["resource"].is_object() {
                    out.invalid("Codex resource block has no resource object");
                }
                optional_strings(&part["resource"], &["text", "uri", "blob"], out);
            }
            (Content::Native | Content::NativeText, Some("resource_link")) => {
                if !text(part, "uri") {
                    out.invalid("Codex resource link has no URI string");
                }
            }
            (Content::Response, Some(kind @ ("input_image" | "input_audio"))) => {
                let field = if kind == "input_image" {
                    "image_url"
                } else {
                    "audio_url"
                };
                if !text(part, field) && !text(part, "file_id") {
                    out.invalid("Codex media content block has no native reference");
                }
            }
            (Content::Response, Some("tool_use")) => {
                if !label(part, "name") {
                    out.invalid("Codex legacy tool content block has no tool name");
                }
            }
            (_, None) => out.invalid("Codex content block has no recognized native type"),
            _ => out.unknown("Unsupported Codex native content block"),
        }
    }
}

fn usage_counts(value: &Value, out: &mut Inspection) -> bool {
    let mut found = false;
    for key in [
        "input_tokens",
        "output_tokens",
        "tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "reasoning_output_tokens",
    ] {
        if let Some(count) = value.get(key).filter(|v| !v.is_null()) {
            if count.as_i64().is_some_and(|n| n >= 0) {
                found = true;
            } else {
                out.invalid("Codex usage counters must be nonnegative native integers");
            }
        }
    }
    found
}

fn status(item: &Value, out: &mut Inspection) {
    match item.get("status").filter(|v| !v.is_null()) {
        None => {}
        Some(Value::String(status))
            if matches!(
                status.as_str(),
                "in_progress" | "inProgress" | "completed" | "failed" | "declined" | "interrupted"
            ) => {}
        Some(Value::String(_)) => out.unknown("Unsupported Codex native tool status"),
        Some(_) => out.invalid("Codex native tool status must be a string"),
    }
    if item
        .get("exit_code")
        .is_some_and(|v| !v.is_null() && v.as_i64().is_none())
    {
        out.invalid("Codex tool exit code must be a native integer");
    }
    if item
        .get("success")
        .is_some_and(|v| !v.is_null() && !v.is_boolean())
    {
        out.invalid("Codex tool success flag must be a boolean");
    }
    if let Some(error) = item.get("error").filter(|v| !v.is_null())
        && !error.is_string()
        && !text(error, "message")
    {
        out.invalid("Codex tool error must contain a string message");
    }
}

fn action(value: &Value, out: &mut Inspection) {
    if value.is_null() {
        return;
    }
    if !out.require(
        value.is_object(),
        "Codex web search action must be an object",
    ) {
        return;
    }
    match value["type"].as_str() {
        Some("search") => {
            if !text(value, "query") && !string_array(&value["queries"]) {
                out.invalid("Codex web search action has no query string or query array");
            }
        }
        Some("open_page") => {
            if !text(value, "url") {
                out.invalid("Codex open-page action has no URL string");
            }
        }
        Some("find_in_page") => {
            if !text(value, "url") || !text(value, "pattern") {
                out.invalid("Codex find-in-page action requires URL and pattern strings");
            }
        }
        Some(_) => out.unknown("Unsupported Codex web search action"),
        None => out.invalid("Codex web search action has no type string"),
    }
}

fn tool_definitions(value: &Value, nested: bool, out: &mut Inspection) {
    let Some(tools) = value.as_array() else {
        out.require(false, "Codex tool search output requires a tools array");
        return;
    };
    for tool in tools {
        match tool["type"].as_str() {
            Some("function" | "custom") => {
                if !label(tool, "name") {
                    out.invalid("Codex discovered tool has no name string");
                }
                optional_strings(tool, &["description"], out);
            }
            Some("namespace") if !nested => {
                if !label(tool, "name") {
                    out.invalid("Codex tool namespace has no name string");
                }
                tool_definitions(&tool["tools"], true, out);
            }
            _ if tool.as_str().is_some_and(|text| {
                text.starts_with("failed to serialize tool_search output:")
            }) => {}
            _ => out.unknown("Unsupported Codex discovered tool definition"),
        }
    }
}

fn reasoning(item: &Value, historical: bool, out: &mut Inspection) {
    optional_strings(item, &["encrypted_content"], out);
    for (field, kind) in [("summary", "summary_text"), ("content", "reasoning_text")] {
        if let Some(value) = item.get(field).filter(|v| !v.is_null()) {
            let Some(parts) = value.as_array() else {
                out.require(false, "Codex reasoning text must use a native block array");
                continue;
            };
            for part in parts {
                if part["type"] != kind || !text(part, "text") {
                    out.unknown("Unsupported Codex reasoning content block");
                }
            }
            if !historical && !parts.is_empty() {
                out.unknown("Native Responses reasoning text is not projected by this profile");
            }
        }
    }
}

fn response(item: &Value, historical: bool, out: &mut Inspection) {
    scope_labels(item, out);
    optional_strings(item, &["phase", "status", "execution"], out);
    if item.get("type").is_some_and(|kind| !kind.is_string()) {
        out.require(
            false,
            "Codex Responses item type must be a string when present",
        );
        return;
    }
    match item["type"].as_str() {
        Some("message") | None => {
            if !out.require(
                text(item, "role"),
                "Codex message requires a native role string",
            ) {
                return;
            }
            content(&item["content"], Content::Response, out);
        }
        Some("reasoning") => reasoning(item, historical, out),
        Some("function_call" | "custom_tool_call") => {
            out.require(
                label(item, "name"),
                "Codex tool call requires a nonblank name",
            );
            // Both decoded arguments and freeform custom inputs remain inert.
            if item.get("arguments").is_none() && item.get("input").is_none() {
                out.invalid("Codex tool call has no arguments or input field");
            }
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let output = &item["output"];
            content(
                output.get("content").unwrap_or(output),
                Content::Response,
                out,
            );
        }
        Some("agent_message") => {
            if out.require(
                label(item, "author") && label(item, "recipient"),
                "Codex agent delivery requires sender and recipient strings",
            ) {
                content(&item["content"], Content::Mail, out);
            }
        }
        Some("web_search_call") => action(&item["action"], out),
        Some("image_generation_call") => optional_strings(item, &["revised_prompt"], out),
        Some("local_shell_call") => {
            let native = &item["action"];
            if native.is_null() {
                return;
            }
            if !out.require(
                native.is_object(),
                "Codex local-shell action must be an object",
            ) {
                return;
            }
            if native["type"] == "exec" {
                out.require(
                    string_array(&native["command"]),
                    "Codex local-shell command must be a string array",
                );
            } else {
                out.unknown("Unsupported Codex local-shell action");
            }
        }
        Some("tool_search_call") => {
            out.require(
                item["arguments"].is_object(),
                "Codex tool search requires an arguments object",
            );
            optional_strings(&item["arguments"], &["query"], out);
            if let Some(paths) = item["arguments"].get("paths")
                && !string_array(paths)
            {
                out.invalid("Codex tool search paths must be a string array");
            }
        }
        Some("tool_search_output") => tool_definitions(&item["tools"], false, out),
        Some(_) => out.unsupported("Unsupported Codex Responses item type"),
    }
}

fn native_item(item: &Value, out: &mut Inspection) {
    if !out.require(
        item.is_object(),
        "Codex item_completed requires an item object",
    ) {
        return;
    }
    scope_labels(item, out);
    optional_strings(item, &["phase", "namespace", "source", "cwd"], out);
    status(item, out);
    match item["type"].as_str() {
        Some("UserMessage") => content(&item["content"], Content::Native, out),
        Some("AgentMessage") => content(&item["content"], Content::NativeText, out),
        Some("Plan") => {
            out.require(text(item, "text"), "Codex plan requires a text string");
        }
        Some("Reasoning") => {
            optional_strings(item, &["encrypted_content"], out);
            for key in ["summary_text", "raw_content"] {
                if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
                    content(value, Content::NativeText, out);
                }
            }
        }
        Some("HookPrompt") => {
            let Some(parts) = item["fragments"].as_array() else {
                out.require(false, "Codex hook prompt requires a fragments array");
                return;
            };
            if parts.iter().any(|part| !text(part, "text")) {
                out.invalid("Codex hook fragment has no text string");
            }
        }
        Some("FunctionCallOutput") => content(&item["output"], Content::Native, out),
        Some("CommandExecution") => {
            out.require(
                string_array(&item["command"]),
                "Codex native command must be a string array",
            );
            optional_strings(item, &["aggregated_output", "interaction_input"], out);
        }
        Some("DynamicToolCall") => {
            out.require(
                label(item, "tool"),
                "Codex dynamic tool requires a tool name",
            );
            if let Some(value) = item.get("content_items").filter(|v| !v.is_null()) {
                content(value, Content::Native, out);
            }
        }
        Some("McpToolCall") => {
            out.require(
                label(item, "server") && label(item, "tool"),
                "Codex MCP tool requires server and tool names",
            );
            if let Some(result) = item.get("result").filter(|v| !v.is_null()) {
                if !out.require(result.is_object(), "Codex MCP result must be an object") {
                    return;
                }
                if let Some(value) = result.get("content").filter(|v| !v.is_null()) {
                    content(value, Content::Native, out);
                    let nonblank = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
                    let readable = nonblank(value)
                        || value.as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                nonblank(part)
                                    || nonblank(&part["text"])
                                    || nonblank(&part["resource"]["text"])
                                    || matches!(
                                        part["type"].as_str(),
                                        Some("resource_link" | "skill" | "mention")
                                    )
                            })
                        });
                    if readable
                        && result
                            .get("structuredContent")
                            .is_some_and(|v| !v.is_null())
                    {
                        out.unknown(
                            "Codex structured MCP content accompanying text is not projected",
                        );
                    }
                }
                if result
                    .get("isError")
                    .is_some_and(|v| !v.is_null() && !v.is_boolean())
                {
                    out.invalid("Codex MCP result error flag must be a boolean");
                }
            }
        }
        Some("FileChange") => {
            let Some(changes) = item["changes"].as_object() else {
                out.require(
                    false,
                    "Codex native file changes must be an object keyed by path",
                );
                return;
            };
            for change in changes.values() {
                if !change.is_object() {
                    out.invalid("Codex native file change must be an object");
                    continue;
                }
                optional_strings(
                    change,
                    &["type", "unified_diff", "content", "move_path"],
                    out,
                );
                if let Some(kind) = change.get("type").and_then(Value::as_str)
                    && !matches!(kind, "add" | "delete" | "update")
                {
                    out.unknown("Unsupported Codex native file change type");
                }
            }
            optional_strings(item, &["stdout", "stderr"], out);
        }
        Some("WebSearch") => {
            optional_strings(item, &["query"], out);
            action(&item["action"], out);
        }
        Some("ImageView") => {
            out.require(
                text(item, "path"),
                "Codex image view requires a path string",
            );
        }
        Some("ImageGeneration") => optional_strings(item, &["revised_prompt"], out),
        Some("CollabAgentToolCall") => collaboration(item, out),
        Some(_) => out.unsupported("Unsupported Codex completed native item type"),
        None => {
            out.require(false, "Codex completed item requires a native type string");
        }
    }
}

fn collaboration(item: &Value, out: &mut Inspection) {
    out.require(
        label(item, "tool"),
        "Codex collaboration requires a tool name",
    );
    optional_strings(item, &["sender_thread_id", "prompt"], out);
    if let Some(ids) = item.get("receiver_thread_ids")
        && !string_array(ids)
    {
        out.invalid("Codex collaboration recipients must be a string array");
    }
    if let Some(states) = item.get("agents_states").filter(|v| !v.is_null()) {
        let Some(states) = states.as_object() else {
            out.require(false, "Codex collaboration agent states must be an object");
            return;
        };
        for state in states.values() {
            let valid = match state {
                Value::String(s) => matches!(
                    s.as_str(),
                    "pending_init" | "running" | "interrupted" | "shutdown" | "not_found"
                ),
                Value::Object(tag) if tag.len() == 1 => {
                    tag.iter().next().is_some_and(|(kind, value)| {
                        (kind == "completed" && (value.is_string() || value.is_null()))
                            || (kind == "errored" && value.is_string())
                    })
                }
                _ => false,
            };
            if !valid {
                out.unknown("Unsupported Codex native collaboration agent state");
            }
        }
    }
}

fn event(payload: &Value, out: &mut Inspection) {
    scope_labels(payload, out);
    match payload["type"].as_str() {
        Some("item_completed") => native_item(&payload["item"], out),
        Some("user_message" | "agent_message") => {
            out.require(
                text(payload, "message"),
                "Codex message event requires a message string",
            );
        }
        Some("agent_reasoning") => {
            out.require(
                text(payload, "text"),
                "Codex reasoning event requires a text string",
            );
        }
        Some("tool_call") => {
            out.require(
                label(payload, "name"),
                "Codex tool event requires a nonblank tool name",
            );
        }
        Some("token_count") => {
            if let Some(info) = payload.get("info").filter(|v| !v.is_null())
                && !info.is_object()
            {
                out.require(false, "Codex token-count info must be an object");
                return;
            }
            if let Some(counts) = payload
                .pointer("/info/last_token_usage")
                .filter(|v| !v.is_null())
            {
                out.require(
                    counts.is_object(),
                    "Codex per-response token usage must be an object",
                );
                usage_counts(counts, out);
            }
            usage_counts(payload, out);
            // Cumulative-only and rate-limit notifications are observations,
            // not independently billable responses.
        }
        Some("task_started" | "turn_started" | "task_complete" | "turn_complete") => {
            // Older native logs can omit a turn ID; the reducer then treats
            // this as an unscoped control rather than inventing an identity.
        }
        Some("turn_aborted") => {}
        Some("thread_rolled_back") => {
            out.require(
                payload["num_turns"]
                    .as_u64()
                    .is_some_and(|n| u32::try_from(n).is_ok()),
                "Codex rollback requires a nonnegative 32-bit turn count",
            );
        }
        Some(_) => out.unsupported("Unsupported Codex native event type"),
        None => {
            out.require(false, "Codex event requires a native type string");
        }
    }
}

fn realtime(payload: &Value, out: &mut Inspection) {
    let transcript = match payload["type"].as_str() {
        Some("realtime_session_started" | "session_input_saved" | "bem_item_promoted") => return,
        Some("transcript_segment") => payload,
        Some("frame") => {
            if !out.require(
                payload["channels"].is_object(),
                "Codex realtime frame requires a channels object",
            ) {
                return;
            }
            if payload["channels"]
                .as_object()
                .is_some_and(|channels| channels.keys().any(|key| key != "voice_transcript"))
            {
                out.unknown(
                    "Codex realtime channels other than voice transcripts are not projected",
                );
            }
            let Some(voice) = payload.pointer("/channels/voice_transcript") else {
                return;
            };
            voice
        }
        Some(_) => {
            out.unsupported("Unsupported Codex realtime item type");
            return;
        }
        None => {
            out.require(false, "Codex realtime item requires a native type string");
            return;
        }
    };
    out.require(
        label(payload, "id") && label(payload, "realtime_session_id"),
        "Codex realtime transcript requires item and session IDs",
    );
    out.require(
        matches!(transcript["role"].as_str(), Some("user" | "assistant"))
            && text(transcript, "text"),
        "Codex realtime transcript requires a user or assistant role and text",
    );
    if payload
        .get("observed_at_ms")
        .is_some_and(|v| !v.is_null() && v.as_i64().is_none())
    {
        out.invalid("Codex realtime observation time must be a native integer");
    }
}

pub(super) fn inspect(value: &Value, historical: bool) -> Inspection {
    let mut out = Inspection {
        accepted: true,
        gaps: Vec::new(),
    };
    if !out.require(
        value.is_object(),
        "Codex rollout row must be a native object",
    ) {
        return out;
    }
    scope_labels(value, &mut out);
    if value
        .get("ordinal")
        .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
    {
        out.invalid("Codex producer ordinal must be a nonnegative native integer");
    }
    if is_historical_rollout_header(value) {
        optional_strings(value, &["cwd"], &mut out);
        return out;
    }
    if historical && is_historical_rollout_response(value) {
        response(value, true, &mut out);
        return out;
    }
    // Older writers append a private state snapshot after display history.
    // It is a control observation, never an additional authored message.
    if historical && value["record_type"] == "state" && value.get("type").is_none() {
        return out;
    }
    let Some(kind) = value["type"].as_str() else {
        out.require(
            false,
            "Codex rollout envelope requires a native type string",
        );
        return out;
    };
    if !matches!(
        kind,
        "session_meta"
            | "turn_context"
            | "token_usage_record"
            | "response_item"
            | "event_msg"
            | "compacted"
            | "realtime_item"
            | "inter_agent_communication"
            | "inter_agent_communication_metadata"
    ) {
        out.unsupported("Unsupported Codex native rollout envelope");
        return out;
    }
    let payload = &value["payload"];
    if !out.require(
        payload.is_object(),
        "Codex rollout envelope requires a payload object",
    ) {
        return out;
    }
    scope_labels(payload, &mut out);
    match kind {
        "session_meta" => {
            scope_labels(&payload["source"]["subagent"]["thread_spawn"], &mut out);
            optional_strings(payload, &["cwd", "history_mode"], &mut out);
            if payload
                .get("subagent_history_start_ordinal")
                .is_some_and(|v| !v.is_null() && v.as_u64().is_none())
            {
                out.invalid("Codex inherited-history boundary must be a nonnegative ordinal");
            }
        }
        "turn_context" => {}
        "token_usage_record" => {
            out.require(
                label(payload, "thread_id")
                    && label(payload, "turn_id")
                    && label(payload, "response_id"),
                "Codex native response usage requires thread, turn and response IDs",
            );
            if out.require(
                payload["usage"].is_object(),
                "Codex native response usage requires a usage object",
            ) {
                let found = usage_counts(&payload["usage"], &mut out);
                out.require(
                    found,
                    "Codex native response usage has no supported per-response counter",
                );
            }
        }
        "response_item" => response(payload, false, &mut out),
        "event_msg" => event(payload, &mut out),
        "compacted" => optional_strings(payload, &["message"], &mut out),
        "realtime_item" => realtime(payload, &mut out),
        "inter_agent_communication_metadata" => {
            out.require(
                payload["trigger_turn"].is_boolean(),
                "Codex delivery metadata requires a trigger flag",
            );
        }
        "inter_agent_communication" => {
            out.require(
                label(payload, "author") && label(payload, "recipient"),
                "Codex agent delivery requires sender and recipient strings",
            );
            out.require(
                text(payload, "content") || text(payload, "encrypted_content"),
                "Codex agent delivery requires plaintext or opaque encrypted content",
            );
            optional_strings(payload, &["content", "encrypted_content"], &mut out);
            if let Some(others) = payload.get("other_recipients")
                && !string_array(others)
            {
                out.invalid("Codex other recipients must be a string array");
            }
        }
        _ => unreachable!("validated native rollout envelope"),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn completed(item: Value) -> Value {
        json!({"type":"event_msg","payload":{"type":"item_completed","item":item}})
    }

    #[test]
    fn native_shapes_accept_media_tools_and_externally_tagged_agent_states() {
        for item in [
            json!({"type":"UserMessage","content":[{"type":"image","image_url":"opaque"}]}),
            json!({"type":"AgentMessage","content":[{"type":"Text","text":"answer"}]}),
            json!({"type":"Reasoning","summary_text":["summary"],"raw_content":[],"encrypted_content":"opaque"}),
            json!({"type":"CommandExecution","command":["true"],"status":"declined"}),
            json!({"type":"DynamicToolCall","tool":"lookup","content_items":[{"type":"inputText","text":"found"}]}),
            json!({"type":"McpToolCall","server":"docs","tool":"read","result":{"content":[],"structuredContent":false}}),
            json!({"type":"FileChange","changes":{"a.rs":{"type":"update","unified_diff":"- a\n+ b"}}}),
            json!({"type":"CollabAgentToolCall","tool":"wait","agents_states":{"a":{"completed":"done"},"b":{"completed":null},"c":{"errored":"failure"},"d":"running"}}),
        ] {
            let result = inspect(&completed(item), false);
            assert!(
                result.accepted && result.gaps.is_empty(),
                "{:?}",
                result.gaps
            );
        }
        for item in [
            json!({"type":"CommandExecution","command":"true"}),
            json!({"type":"FileChange","changes":[]}),
        ] {
            assert!(!inspect(&completed(item), false).accepted);
        }
    }

    #[test]
    fn optional_empty_identity_and_model_labels_remain_legacy_compatible() {
        for id in [Value::Null, json!("")] {
            let row = json!({"type":"response_item","payload":{"type":"message","id":id,"role":"assistant","content":"reply"}});
            let result = inspect(&row, false);
            assert!(result.accepted && result.gaps.is_empty());
        }
        for row in [
            json!({"type":"session_meta","payload":{"model_provider":""}}),
            json!({"type":"turn_context","payload":{"model":"","turn_id":null}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
        ] {
            let result = inspect(&row, false);
            assert!(result.accepted && result.gaps.is_empty());
        }
    }

    #[test]
    fn sticky_labels_are_bounded_by_utf8_bytes_without_copying_diagnostics() {
        for path in ["model", "turn_id"] {
            let mut row = json!({"type":"turn_context","payload":{}});
            row["payload"][path] = json!("λ".repeat(2048));
            assert!(inspect(&row, false).accepted);
            row["payload"][path] = json!("λ".repeat(2049));
            let result = inspect(&row, false);
            assert!(!result.accepted);
            assert!(
                result
                    .gaps
                    .iter()
                    .all(|(_, text)| text.len() < 512 && !text.contains('λ'))
            );
        }
        let row = json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":"ok","internal_chat_message_metadata_passthrough":{"turn_id":"x".repeat(4097)}}});
        assert!(!inspect(&row, false).accepted);
    }

    #[test]
    fn unknown_content_is_partial_and_unknown_rows_are_rejected_without_payload_echo() {
        let row = completed(
            json!({"type":"AgentMessage","content":[{"type":"Text","text":"known"},{"type":"PRIVATE_MARKER","text":"PRIVATE_BODY"}]}),
        );
        let result = inspect(&row, false);
        assert!(result.accepted);
        assert_eq!(result.gaps[0].0, NormalizedGapKind::UnknownRecord);
        assert!(
            result
                .gaps
                .iter()
                .all(|(_, text)| !text.contains("PRIVATE"))
        );
        let result = inspect(
            &json!({"type":"PRIVATE_MARKER","payload":{"text":"PRIVATE_BODY"}}),
            false,
        );
        assert!(!result.accepted && result.gaps.len() <= MAX_DIAGNOSTICS);
        let invalid = json!({"type":"response_item","payload":{"type":42,"role":"assistant","content":"not a native type"}});
        assert!(!inspect(&invalid, false).accepted);
    }

    #[test]
    fn encrypted_reasoning_and_historical_state_are_known_observations() {
        for row in [
            json!({"type":"response_item","payload":{"type":"reasoning","encrypted_content":"opaque","summary":[]}}),
            completed(json!({"type":"Reasoning","encrypted_content":"opaque"})),
        ] {
            let result = inspect(&row, false);
            assert!(result.accepted && result.gaps.is_empty());
        }
        let state = json!({"record_type":"state","content":"private producer state"});
        assert!(inspect(&state, true).accepted);
        assert!(!inspect(&state, false).accepted);
        let reasoning =
            json!({"type":"reasoning","summary":[{"type":"summary_text","text":"visible"}]});
        let result = inspect(&reasoning, true);
        assert!(result.accepted && result.gaps.is_empty());
        assert!(!inspect(&reasoning, false).accepted);
    }

    #[test]
    fn usage_requires_real_response_identity_and_individual_counters() {
        let mut row = json!({"type":"token_usage_record","payload":{"thread_id":"t","turn_id":"u","response_id":"r","usage":{"input_tokens":0,"output_tokens":1}}});
        let result = inspect(&row, false);
        assert!(result.accepted && result.gaps.is_empty());
        row["payload"]["response_id"] = json!("");
        assert!(!inspect(&row, false).accepted);
        row["payload"]["response_id"] = json!("r");
        row["payload"]["usage"] = json!({"total_tokens":1000});
        assert!(!inspect(&row, false).accepted);
    }
}
