//! Durable `item_completed` records used by Codex's paginated history.
//!
//! Producer contract: openai/codex at c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec,
//! protocol/src/items.rs, core/src/event_mapping.rs, and rollout/src/policy.rs.
//! TurnItem tags (and AgentMessage's Text blocks) are case-sensitive PascalCase.
//! These records can coexist with model-facing ResponseItems. Match identities,
//! never repeated prose, and keep tool results separate from model invocations.

use std::collections::{HashMap, HashSet, VecDeque};

use serde_json::{Map, Value, json};

use crate::types::{NormalizedInvocation, NormalizedMessage};

use super::UsageWindow;

fn label<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

fn cass(message: &mut NormalizedMessage) -> &mut Value {
    if !message.extra.is_object() {
        message.extra = json!({});
    }
    let cass = &mut message.extra["cass"];
    if !cass.is_object() {
        *cass = json!({});
    }
    cass
}

#[derive(Default)]
pub(super) struct NativeHistory {
    thread_id: Option<String>,
    turn_id: Option<String>,
    usage_targets: HashMap<(String, String, String), usize>,
    pending: HashMap<(Key, bool), VecDeque<usize>>,
    paired: HashSet<usize>,
    duplicates: HashSet<usize>,
}

pub(super) struct Identity {
    origin: Option<&'static str>,
    thread_id: Option<String>,
    pub(super) turn_id: Option<String>,
    item_id: Option<String>,
    call_id: Option<String>,
}

impl NativeHistory {
    pub(super) fn close_rollback_scope(&mut self) {
        self.turn_id = None;
        self.pending.clear();
        self.paired.clear();
    }

    pub(super) fn scope(&self) -> (Option<&str>, Option<&str>) {
        (self.thread_id.as_deref(), self.turn_id.as_deref())
    }

    pub(super) fn duplicates(&self) -> &HashSet<usize> {
        &self.duplicates
    }

    /// Record a proven duplicate before accounting sees it. A command's
    /// completed projection often arrives after the model-call usage report;
    /// it must not open another billable response window.
    pub(super) fn observe_message(&mut self, index: usize, message: &NormalizedMessage) {
        let completed = match message
            .extra
            .pointer("/cass/record_type")
            .and_then(Value::as_str)
        {
            Some("response_item") => false,
            Some("item_completed") => true,
            _ => return,
        };
        let identities = keys(message);
        for key in &identities {
            if let Some(queue) = self.pending.get_mut(&(key.clone(), !completed)) {
                while let Some(previous) = queue.pop_front() {
                    if self.paired.insert(previous) {
                        self.paired.insert(index);
                        self.duplicates.insert(index);
                        return;
                    }
                }
            }
        }
        for key in identities {
            self.pending
                .entry((key, completed))
                .or_default()
                .push_back(index);
        }
    }

    pub(super) fn observe(&mut self, record: &Value) -> Identity {
        let kind = label(record, "type");
        let payload = &record["payload"];
        if kind == Some("session_meta") {
            self.thread_id = label(payload, "id").map(str::to_owned);
            self.turn_id = None;
        } else if kind == Some("turn_context")
            || (kind == Some("event_msg")
                && matches!(
                    label(payload, "type"),
                    Some("task_started" | "turn_started")
                ))
        {
            self.turn_id = label(payload, "turn_id").map(str::to_owned);
        }
        let origin = match (kind, label(payload, "type")) {
            (Some("response_item"), _) => Some("response_item"),
            (Some("event_msg"), Some("item_completed")) => Some("item_completed"),
            _ => None,
        };
        let item = if origin == Some("item_completed") {
            &payload["item"]
        } else {
            payload
        };
        Identity {
            origin,
            thread_id: label(payload, "thread_id")
                .map(str::to_owned)
                .or_else(|| self.thread_id.clone()),
            turn_id: label(payload, "turn_id")
                .or_else(|| {
                    payload
                        .pointer("/internal_chat_message_metadata_passthrough/turn_id")
                        .and_then(Value::as_str)
                })
                .map(str::to_owned)
                .or_else(|| self.turn_id.clone()),
            item_id: label(item, "id").map(str::to_owned),
            call_id: (origin == Some("response_item"))
                .then(|| label(item, "call_id").map(str::to_owned))
                .flatten(),
        }
    }

    /// Native usage identifies one response. Never use the cumulative turn or
    /// thread totals, borrow another turn's reply, or attribute usage to a tool.
    pub(super) fn attach_usage(
        &mut self,
        record: &Value,
        created_at: Option<i64>,
        compact: bool,
        window: &mut UsageWindow,
        messages: &mut Vec<NormalizedMessage>,
    ) -> Option<usize> {
        let payload = &record["payload"];
        let (Some(thread), Some(turn), Some(response)) = (
            label(payload, "thread_id"),
            label(payload, "turn_id"),
            label(payload, "response_id"),
        ) else {
            return None;
        };
        if self.thread_id.as_deref().is_some_and(|id| id != thread) {
            return None;
        }
        let Some(counts) =
            super::super::token_extraction::CodexTokenCounts::from_block(&payload["usage"])
        else {
            return None;
        };
        let key = (thread.to_owned(), turn.to_owned(), response.to_owned());
        let compatible = |message: &NormalizedMessage| {
            message.role == "assistant"
                && message
                    .extra
                    .pointer("/cass/thread_id")
                    .and_then(Value::as_str)
                    == Some(thread)
                && message
                    .extra
                    .pointer("/cass/turn_id")
                    .and_then(Value::as_str)
                    == Some(turn)
                && message
                    .extra
                    .pointer("/cass/usage_response_id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id == response)
        };
        let start = window.start;
        let active_turn = self.turn_id.as_deref().is_none_or(|id| id == turn);
        let target = self
            .usage_targets
            .get(&key)
            .copied()
            .or_else(|| {
                if !active_turn {
                    return None;
                }
                window
                    .target(messages, &self.duplicates, (Some(thread), Some(turn)))
                    .filter(|&index| compatible(&messages[index]))
            })
            .or_else(|| {
                if !active_turn {
                    return None;
                }
                // Reasoning-only responses have billable native usage even though
                // legacy reasoning notifications deliberately cannot own a count.
                (start..messages.len()).rev().find(|&index| {
                    !self.duplicates.contains(&index)
                        && compatible(&messages[index])
                        && messages[index]
                            .extra
                            .pointer("/cass/record_type")
                            .and_then(Value::as_str)
                            == Some("item_completed")
                        && matches!(
                            messages[index].author.as_deref(),
                            Some("reasoning" | "plan")
                        )
                })
            });
        let index = target.unwrap_or_else(|| {
            let index = messages.len();
            messages.push(NormalizedMessage {
                idx: 0,
                role: "assistant".to_owned(),
                author: None,
                created_at,
                content: String::new(),
                extra: if compact { json!({}) } else { record.clone() },
                invocations: Vec::new(),
                snippets: Vec::new(),
            });
            cass(&mut messages[index])["usage_only"] = Value::from(true);
            index
        });
        let extra = cass(&mut messages[index]);
        extra["thread_id"] = Value::from(thread);
        extra["turn_id"] = Value::from(turn);
        extra["usage_response_id"] = Value::from(response);
        extra["token_usage"] = counts.attachment();
        if let Some(model) = label(payload, "model") {
            extra["model"] = Value::from(model);
        }
        self.usage_targets.insert(key, index);
        Some(index)
    }
}

impl Identity {
    pub(super) fn annotate(&self, message: &mut NormalizedMessage) {
        let extra = cass(message);
        for (key, value) in [
            ("thread_id", self.thread_id.as_deref()),
            ("turn_id", self.turn_id.as_deref()),
            ("item_id", self.item_id.as_deref()),
            ("call_id", self.call_id.as_deref()),
            ("record_type", self.origin),
        ] {
            if let Some(value) = value {
                extra[key] = Value::from(value);
            }
        }
    }
}

/// Extract native text and explicit resource references without serializing
/// image/audio data, encrypted contents, or unsupported future variants.
fn text_blocks(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| {
            if let Some(text) = part.as_str() {
                return Some(text.to_owned());
            }
            match label(part, "type") {
                Some("Text" | "text" | "input_text" | "output_text" | "inputText") => {
                    part.get("text").and_then(Value::as_str).map(str::to_owned)
                }
                Some("resource") => part
                    .pointer("/resource/text")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                Some("resource_link") => Some(reference("Resource", label(part, "uri"))),
                Some("skill") => label(part, "name").map(|name| reference("Skill", Some(name))),
                Some("mention") => label(part, "name").map(|name| reference("Mention", Some(name))),
                _ => None,
            }
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn reference(kind: &str, value: Option<&str>) -> String {
    // Resource URIs can themselves be data URLs. Keep the reference visible
    // without placing an encoded body into searchable content.
    value
        .filter(|value| !value.trim_start().starts_with("data:"))
        .map_or_else(|| format!("[{kind}]"), |value| format!("[{kind}: {value}]"))
}

/// Preserve media-only turns while keeping existing mixed text/media previews
/// unchanged. Paths and URLs are descriptions only; no attachment is opened.
fn content_blocks(value: &Value) -> String {
    let text = text_blocks(value);
    if !text.trim().is_empty() {
        return text;
    }
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| match label(part, "type") {
            Some("image" | "input_image" | "inputImage") => Some("[Image]".to_owned()),
            Some("audio" | "input_audio" | "inputAudio") => Some("[Audio]".to_owned()),
            Some("local_image") => Some(reference("Image", label(part, "path"))),
            Some("local_audio") => Some(reference("Audio", label(part, "path"))),
            Some("resource") => Some(reference("Resource", label(&part["resource"], "uri"))),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn mcp_output(result: &Value) -> String {
    let text = text_blocks(&result["content"]);
    if !text.trim().is_empty() {
        return text;
    }
    if let Some(structured) = result
        .get("structuredContent")
        .filter(|value| !value.is_null())
    {
        let text = structured
            .as_str()
            .map_or_else(|| structured.to_string(), str::to_owned);
        if !text.trim().is_empty() {
            return text;
        }
    }
    content_blocks(&result["content"])
}

fn tool_outcome(item: &Value, text: &str) -> String {
    let error = item
        .get("error")
        .and_then(|error| error.as_str().or_else(|| label(error, "message")))
        .unwrap_or_default();
    let text = merged_text(text, error);
    if !text.trim().is_empty() {
        return text;
    }
    let status = label(item, "status");
    let exit_code = item.get("exit_code").and_then(Value::as_i64);
    let outcome = match status {
        Some("in_progress" | "inProgress") => return String::new(),
        Some("declined") => "declined",
        Some("failed") => "failed",
        _ if item.get("success").and_then(Value::as_bool) == Some(false)
            || item.pointer("/result/isError").and_then(Value::as_bool) == Some(true)
            || exit_code.is_some_and(|code| code != 0) =>
        {
            "failed"
        }
        Some("completed") => "completed",
        _ => return String::new(),
    };
    exit_code.map_or_else(
        || format!("[Tool execution {outcome}]"),
        |code| format!("[Tool execution {outcome} (exit code {code})]"),
    )
}

/// AgentStatus is an externally tagged enum. Completed and errored are the
/// only states that carry prose; the other variants are plain strings.
fn agent_outcome(state: &Value) -> Option<(&str, Option<&str>)> {
    match state {
        Value::String(status)
            if matches!(
                status.as_str(),
                "pending_init" | "running" | "interrupted" | "shutdown" | "not_found"
            ) =>
        {
            Some((status, None))
        }
        Value::Object(tag) if tag.len() == 1 => {
            let (status, value) = tag.iter().next()?;
            match (status.as_str(), value) {
                ("completed", Value::Null) => Some(("completed", None)),
                ("completed" | "errored", Value::String(text)) => Some((status, Some(text))),
                _ => None,
            }
        }
        _ => None,
    }
}

fn metadata(record: &Value, compact: bool) -> Value {
    let payload = &record["payload"];
    let item = &payload["item"];
    let mut completion = Map::new();
    for key in [
        "id",
        "type",
        "status",
        "phase",
        "source",
        "cwd",
        "exit_code",
        "success",
        "namespace",
        "server",
        "tool",
        "name",
        "path",
        "saved_path",
    ] {
        if let Some(value) = item
            .get(key)
            .filter(|value| value.is_string() || value.is_boolean() || value.is_number())
        {
            completion.insert(key.to_owned(), value.clone());
        }
    }
    for key in [
        "thread_id",
        "turn_id",
        "started_at_ms",
        "completed_at_ms",
        "content_token_count",
    ] {
        if let Some(value) = payload
            .get(key)
            .filter(|value| value.is_string() || value.is_boolean() || value.is_number())
        {
            completion.insert(key.to_owned(), value.clone());
        }
    }
    let mut extra = if compact { json!({}) } else { record.clone() };
    extra["cass"] = json!({"completed_item": completion});
    extra
}

struct Builder {
    extra: Value,
    id: Option<String>,
    started: Option<i64>,
    completed: Option<i64>,
    messages: Vec<NormalizedMessage>,
}

impl Builder {
    fn message(&mut self, role: &str, author: Option<String>, text: String) {
        if text.trim().is_empty() {
            return;
        }
        let mut extra = self.extra.clone();
        extra["cass"]["tool_call_count"] = Value::from(0);
        self.messages.push(NormalizedMessage {
            idx: 0,
            role: role.to_owned(),
            author,
            created_at: self.completed,
            content: text,
            extra,
            invocations: Vec::new(),
            snippets: Vec::new(),
        });
    }

    fn call(&mut self, name: &str, arguments: Value, detail: &str) {
        let mut extra = self.extra.clone();
        extra["cass"]["tool_call_count"] = Value::from(1);
        if let Some(id) = &self.id {
            extra["cass"]["call_id"] = Value::from(id.as_str());
        }
        let mut invocations = vec![NormalizedInvocation {
            kind: "tool".to_owned(),
            name: name.to_owned(),
            raw_name: None,
            call_id: self.id.clone(),
            arguments: Some(arguments),
        }];
        super::unwrap_skill_invocations(&mut invocations);
        self.messages.push(NormalizedMessage {
            idx: 0,
            role: "assistant".to_owned(),
            author: None,
            created_at: self.started.or(self.completed),
            content: if detail.is_empty() {
                format!("[Tool: {name}]")
            } else {
                format!("[Tool: {name}]\n{detail}")
            },
            extra,
            invocations,
            snippets: Vec::new(),
        });
    }

    fn result(&mut self, name: &str, text: String) {
        let start = self.messages.len();
        self.message("tool", Some(name.to_owned()), text);
        if let Some(message) = self.messages.get_mut(start)
            && let Some(id) = &self.id
        {
            cass(message)["call_id"] = Value::from(id.as_str());
        }
    }
}

/// Parse the native completed projection; one tool item may yield both the
/// model's invocation and its returned output in source order.
#[allow(clippy::too_many_lines)]
pub(super) fn parse(record: &Value, created: Option<i64>, compact: bool) -> Vec<NormalizedMessage> {
    let payload = &record["payload"];
    let item = &payload["item"];
    let native_time = |key| {
        payload
            .get(key)
            .and_then(Value::as_i64)
            .filter(|time| *time > 0)
    };
    let mut out = Builder {
        extra: metadata(record, compact),
        id: label(item, "id").map(str::to_owned),
        started: native_time("started_at_ms"),
        completed: native_time("completed_at_ms").or(created),
        messages: Vec::new(),
    };
    match label(item, "type") {
        Some("UserMessage") => out.message("user", None, content_blocks(&item["content"])),
        Some("AgentMessage") => out.message("assistant", None, text_blocks(&item["content"])),
        Some("Plan") => out.message(
            "assistant",
            Some("plan".to_owned()),
            label(item, "text").unwrap_or_default().to_owned(),
        ),
        Some("Reasoning") => {
            let summary = text_blocks(&item["summary_text"]);
            let raw = text_blocks(&item["raw_content"]);
            out.message(
                "assistant",
                Some("reasoning".to_owned()),
                merged_text(&summary, &raw),
            );
        }
        Some("HookPrompt") => {
            let text = item["fragments"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| label(part, "text"))
                .collect::<Vec<_>>()
                .join("\n");
            out.message("system", Some("hook".to_owned()), text);
        }
        Some("FunctionCallOutput") => {
            // This ID belongs to the input ResponseItem, not a tool call.
            out.message(
                "tool",
                label(item, "name").map(str::to_owned),
                content_blocks(&item["output"]),
            );
        }
        Some("CommandExecution") => {
            let command = item["command"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            let name = if label(item, "source") == Some("unified_exec_interaction") {
                "write_stdin"
            } else {
                "exec_command"
            };
            if label(item, "source") == Some("user_shell") {
                out.message("user", Some("shell".to_owned()), command);
            } else {
                let mut arguments = json!({"command": item["command"], "cwd": item["cwd"]});
                if let Some(input) = item.get("interaction_input") {
                    arguments["input"] = input.clone();
                }
                out.call(name, arguments, &command);
            }
            out.result(
                name,
                tool_outcome(item, label(item, "aggregated_output").unwrap_or_default()),
            );
        }
        Some("DynamicToolCall" | "McpToolCall") => {
            let tool = label(item, "tool").unwrap_or("unknown");
            let name = if let Some(server) = label(item, "server") {
                format!("mcp__{server}__{tool}")
            } else if let Some(namespace) = label(item, "namespace") {
                format!("{namespace}.{tool}")
            } else {
                tool.to_owned()
            };
            out.call(&name, item["arguments"].clone(), "");
            let content = if label(item, "type") == Some("McpToolCall") {
                mcp_output(&item["result"])
            } else {
                content_blocks(&item["content_items"])
            };
            out.result(&name, tool_outcome(item, &content));
        }
        Some("FileChange") => {
            let changes = item["changes"]
                .as_object()
                .map(|changes| {
                    changes
                        .iter()
                        .map(|(path, change)| {
                            let text = label(change, "unified_diff")
                                .or_else(|| label(change, "content"))
                                .unwrap_or_default();
                            format!("{path}\n{text}")
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            out.call("apply_patch", item["changes"].clone(), &changes);
            out.result(
                "apply_patch",
                tool_outcome(
                    item,
                    &merged_text(
                        label(item, "stdout").unwrap_or_default(),
                        label(item, "stderr").unwrap_or_default(),
                    ),
                ),
            );
        }
        Some("WebSearch") => {
            out.call(
                "web_search",
                item["action"].clone(),
                label(item, "query").unwrap_or_default(),
            );
        }
        Some("ImageView") => {
            out.call(
                "view_image",
                json!({"path": item["path"]}),
                label(item, "path").unwrap_or_default(),
            );
        }
        Some("ImageGeneration") => {
            // The result is an encoded image, never prose.
            out.call(
                "image_generation",
                json!({"revised_prompt": item["revised_prompt"]}),
                label(item, "revised_prompt").unwrap_or_default(),
            );
        }
        Some("CollabAgentToolCall") => {
            let name = label(item, "tool").unwrap_or("unknown");
            if let Some(sender) = label(item, "sender_thread_id") {
                out.extra["cass"]["completed_item"]["sender_thread_id"] = sender.into();
            }
            out.call(
                name,
                json!({"prompt": item["prompt"], "receiver_thread_ids": item["receiver_thread_ids"], "model": item["model"]}),
                label(item, "prompt").unwrap_or_default(),
            );
            // A wait can return several workers' final answers. Keep them in
            // one tool row so its call ID still pairs with a raw Responses result.
            let mut results = Vec::new();
            let mut states = Map::new();
            for (thread, value) in item["agents_states"].as_object().into_iter().flatten() {
                let Some((status, text)) = agent_outcome(value) else {
                    continue;
                };
                states.insert(thread.clone(), status.into());
                let heading = format!("[{thread}] {status}");
                results.push(match text.filter(|s| !s.trim().is_empty()) {
                    Some(text) => format!("{heading}\n{text}"),
                    None => heading,
                });
            }
            if !states.is_empty() {
                out.extra["cass"]["completed_item"]["agents_states"] = Value::Object(states);
            }
            let text = if results.is_empty() && label(item, "status") == Some("interrupted") {
                "[Tool execution interrupted]".to_owned()
            } else {
                tool_outcome(item, &results.join("\n\n"))
            };
            out.result(name, text);
        }
        _ => {}
    }
    out.messages
}

fn merged_text(first: &str, second: &str) -> String {
    if first.is_empty() || second.contains(first) {
        second.to_owned()
    } else if second.is_empty() || first.contains(second) {
        first.to_owned()
    } else {
        format!("{first}\n{second}")
    }
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct Key {
    generation: u64,
    thread: Option<String>,
    turn: Option<String>,
    role: String,
    kind: &'static str,
    author: Option<String>,
    id_kind: &'static str,
    id: String,
}

fn keys(message: &NormalizedMessage) -> Vec<Key> {
    if super::response_items::is_agent_message(message) {
        return Vec::new();
    }
    let extra = &message.extra["cass"];
    let call = !message.invocations.is_empty() || message.role == "tool";
    // Hosted web and image generation completion IDs are the original ResponseItem IDs, even
    // though the legacy display protocol also calls them call_id.
    let hosted = label(extra, "record_type") == Some("item_completed")
        && matches!(
            label(&extra["completed_item"], "type"),
            Some("WebSearch" | "ImageGeneration")
        );
    let projected_call = label(extra, "record_type") == Some("item_completed")
        && label(extra, "call_id").is_some()
        && !hosted;
    ["item_id", "call_id"]
        .into_iter()
        .filter_map(|kind| {
            if kind == "call_id" && (!call || hosted) {
                return None;
            }
            // Command/tool lifecycle IDs occupy the call namespace even
            // though TurnItem calls the field `id`.
            if kind == "item_id" && projected_call {
                return None;
            }
            Some(Key {
                generation: extra
                    .get("rollback_generation")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                thread: label(extra, "thread_id").map(str::to_owned),
                turn: label(extra, "turn_id").map(str::to_owned),
                role: message.role.clone(),
                kind: if message.invocations.is_empty() {
                    "message"
                } else {
                    "invocation"
                },
                // Raw results have no author; the call ID still identifies them.
                author: (message.role == "assistant" && message.invocations.is_empty())
                    .then(|| message.author.clone())
                    .flatten(),
                id_kind: kind,
                id: label(extra, kind)?.to_owned(),
            })
        })
        .collect()
}

fn merge(earlier: &mut NormalizedMessage, mut later: NormalizedMessage) {
    let content = merged_text(&earlier.content, &later.content);
    let timestamp = earlier.created_at.or(later.created_at);
    let usage_source = if earlier.extra.pointer("/cass/usage_response_id").is_some()
        && later.extra.pointer("/cass/usage_response_id").is_none()
    {
        &*earlier
    } else if later.extra.pointer("/cass/token_usage").is_some() {
        &later
    } else {
        &*earlier
    };
    // Counts and their model/provider attribution are one attachment. A raw
    // projection may only carry the turn's default model, which must not
    // replace the actual model reported for the sampled response.
    let usage_metadata: Vec<_> = usage_source
        .extra
        .pointer("/cass/token_usage")
        .into_iter()
        .flat_map(|_| ["token_usage", "usage_response_id", "model", "provider"])
        .filter_map(|key| Some((key, usage_source.extra["cass"].get(key)?.clone())))
        .collect();
    // Raw calls retain exact model arguments and tool names. The completed
    // projection enriches those rows with native lifecycle/output metadata.
    if later
        .extra
        .pointer("/cass/record_type")
        .and_then(Value::as_str)
        == Some("response_item")
    {
        std::mem::swap(earlier, &mut later);
    }
    let other = later.extra.get("cass").and_then(Value::as_object);
    if let Some(other) = other {
        let target = cass(earlier).as_object_mut().expect("cass is an object");
        for (key, value) in other {
            target.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    for (key, value) in usage_metadata {
        cass(earlier)[key] = value;
    }
    if earlier.author.is_none() {
        earlier.author = later.author;
    }
    earlier.content = content;
    earlier.created_at = timestamp;
}

/// Pair opposite representations once, retaining the first source position.
/// Same-stream repetitions, missing IDs, and different turn/thread scopes are
/// preserved. Native item IDs and call IDs are distinct namespaces.
pub(super) fn coalesce(messages: &mut Vec<NormalizedMessage>) {
    coalesce_traced(messages, |_, _| {});
}

/// Report every input message's retained output position, including merges.
/// The first source position survives; later representations can enrich it.
pub(super) fn coalesce_traced(
    messages: &mut Vec<NormalizedMessage>,
    mut trace: impl FnMut(usize, usize),
) {
    let mut pending: HashMap<(Key, bool), VecDeque<usize>> = HashMap::new();
    let mut paired = Vec::new();
    let mut output: Vec<NormalizedMessage> = Vec::with_capacity(messages.len());
    for (input, message) in std::mem::take(messages).into_iter().enumerate() {
        let origin = message
            .extra
            .pointer("/cass/record_type")
            .and_then(Value::as_str);
        let Some(completed) = (match origin {
            Some("response_item") => Some(false),
            Some("item_completed") => Some(true),
            _ => None,
        }) else {
            let index = output.len();
            output.push(message);
            paired.push(false);
            trace(input, index);
            continue;
        };
        let identities = keys(&message);
        let mut partner = None;
        for key in &identities {
            if let Some(queue) = pending.get_mut(&(key.clone(), !completed)) {
                while let Some(&index) = queue.front() {
                    if paired[index] {
                        queue.pop_front();
                        continue;
                    }
                    let previous = output[index]
                        .extra
                        .pointer("/cass/usage_response_id")
                        .and_then(Value::as_str);
                    let current = message
                        .extra
                        .pointer("/cass/usage_response_id")
                        .and_then(Value::as_str);
                    if matches!((previous, current), (Some(a), Some(b)) if a != b) {
                        break;
                    }
                    partner = queue.pop_front();
                    break;
                }
            }
            if partner.is_some() {
                break;
            }
        }
        if let Some(index) = partner {
            paired[index] = true;
            merge(&mut output[index], message);
            trace(input, index);
        } else {
            let index = output.len();
            for key in identities {
                pending
                    .entry((key, completed))
                    .or_default()
                    .push_back(index);
            }
            output.push(message);
            paired.push(false);
            trace(input, index);
        }
    }
    *messages = output;
}
