//! `OpenHands` V0's local `FileStore` uses a linear stream, independent of SDK heads.
//! Storage paths and envelopes follow OpenHands/OpenHands 0.59.0,
//! `openhands/storage/locations.py` and `openhands/events/serialization/event.py`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value, json};

mod usage;

use super::{
    ConversationSelection, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
    OpenHandsConnector, ScanRoot, attach_observation_to_action, env_path_nonempty,
    parse_event_timestamp, unwrap_skill_invocations, update_time_bounds,
};

pub(super) fn store_base(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == ".openhands" || name == ".openhands-state")
        || (env_path_nonempty("CASS_OPENHANDS_DATA_ROOT").as_deref() == Some(path)
            && (path.join("sessions").is_dir() || path.join("users").is_dir()))
}

pub(super) fn session_dir(directory: &Path) -> bool {
    let Some(parent) = directory.parent() else {
        return false;
    };
    let store = if parent.file_name().is_some_and(|name| name == "sessions") {
        parent
    } else if parent
        .file_name()
        .is_some_and(|name| name == "conversations")
    {
        let Some(users) = parent.parent().and_then(Path::parent) else {
            return false;
        };
        if users.file_name().is_none_or(|name| name != "users") {
            return false;
        }
        users
    } else {
        return false;
    };
    store.parent().is_some_and(store_base)
        || env_path_nonempty("CASS_OPENHANDS_DATA_ROOT")
            .is_some_and(|configured| configured.starts_with(store))
}

pub(super) fn event_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?.strip_suffix(".json")?;
    if name.is_empty()
        || !name.bytes().all(|byte| byte.is_ascii_digit())
        || (name.len() > 1 && name.starts_with('0'))
    {
        return None;
    }
    name.parse().ok()
}

fn text_at<'a>(event: &'a Value, pointer: &str) -> Option<&'a str> {
    event
        .pointer(pointer)?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

fn tool_arguments(kind: &str, args: &Value) -> Option<Value> {
    let fields: &[&str] = match kind {
        "run" => &["command", "cwd", "is_input", "blocking"],
        "run_ipython" => &["code"],
        "read" => &["path", "start", "end", "view_range"],
        "write" => &["path", "content", "start", "end"],
        "edit" => &[
            "path",
            "command",
            "file_text",
            "old_str",
            "new_str",
            "insert_line",
            "content",
            "start",
            "end",
        ],
        "browse" => &["url"],
        "browse_interactive" => &["browser_actions"],
        "call_tool_mcp" => {
            return Some(args.get("arguments").cloned().unwrap_or_else(|| json!({})));
        }
        "delegate" => &["agent", "inputs"],
        "task_tracking" => &["command", "task_list"],
        _ => return None,
    };
    let arguments: Map<String, Value> = fields
        .iter()
        .filter_map(|&field| {
            args.get(field)
                .filter(|value| !value.is_null())
                .map(|value| (field.to_string(), value.clone()))
        })
        .collect();
    Some(Value::Object(arguments))
}

/// These native control actions can finish an API call without authored text.
/// Keep only proven billing evidence, never the runtime's generated message.
fn usage_only_action(event: &Value, id: u64) -> Option<NormalizedMessage> {
    let kind = event["action"].as_str()?;
    if event["source"] != "agent"
        || event.get("observation").is_some()
        || !event["args"].is_object()
        || !matches!(kind, "finish" | "think" | "condensation_request")
        || !usage::has_billable_response(event)
    {
        return None;
    }
    Some(NormalizedMessage {
        idx: 0,
        role: "system".to_owned(),
        author: None,
        created_at: event.get("timestamp").and_then(parse_event_timestamp),
        content: String::new(),
        extra: json!({"event_id":id,"action":kind,"cass":{"usage_only":true,"tool_call_count":0}}),
        invocations: Vec::new(),
        snippets: Vec::new(),
    })
}

#[derive(Default)]
pub(super) struct Timeline {
    messages: Vec<NormalizedMessage>,
    action_index: HashMap<String, usize>,
    action_calls: HashMap<u64, String>,
    usage: usage::Projection,
    workspace: Option<PathBuf>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
}

impl Timeline {
    fn action(
        &mut self,
        event: &Value,
        kind: &str,
        id: u64,
        role: &str,
    ) -> Option<NormalizedMessage> {
        let args = event.get("args")?;
        let thought = text_at(args, "/thought");
        let mut invocations = Vec::new();
        let content = match kind {
            "message" => text_at(args, "/content")?.to_owned(),
            "think" => thought?.to_owned(),
            "finish" | "reject" => {
                let answer = text_at(args, "/final_thought")
                    .or_else(|| text_at(args, "/outputs/content"))
                    .or_else(|| text_at(args, "/outputs/reason"));
                match (thought, answer) {
                    (Some(prefix), Some(text)) if prefix != text => format!("{prefix}\n\n{text}"),
                    (_, Some(text)) | (Some(text), None) => text.to_owned(),
                    (None, None) => return None,
                }
            }
            _ => {
                let arguments = tool_arguments(kind, args)?;
                let name = text_at(event, "/tool_call_metadata/function_name")
                    .or_else(|| {
                        (kind == "call_tool_mcp")
                            .then(|| text_at(args, "/name"))
                            .flatten()
                    })
                    .unwrap_or(kind);
                let call_id = text_at(event, "/tool_call_metadata/tool_call_id")
                    .map_or_else(|| format!("v0-event-{id}"), str::to_owned);
                self.action_index
                    .insert(call_id.clone(), self.messages.len());
                self.action_calls.insert(id, call_id.clone());
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_owned(),
                    name: name.to_owned(),
                    raw_name: None,
                    call_id: Some(call_id),
                    arguments: Some(arguments),
                });
                unwrap_skill_invocations(&mut invocations);
                thought
                    .or_else(|| text_at(event, "/message"))
                    .map_or_else(|| format!("[Tool: {name}]"), str::to_owned)
            }
        };
        let mut extra = json!({"event_id": id, "action": kind});
        if !invocations.is_empty() {
            extra["cass"] = json!({"tool_call_count": 1});
        }
        Some(NormalizedMessage {
            idx: 0,
            role: role.to_owned(),
            author: None,
            created_at: event.get("timestamp").and_then(parse_event_timestamp),
            content,
            extra,
            invocations,
            snippets: Vec::new(),
        })
    }

    fn observation(&mut self, event: &Value, kind: &str, id: u64) -> Option<NormalizedMessage> {
        // State transitions, recall material and condenser output are runtime artifacts.
        if !matches!(
            kind,
            "run"
                | "run_ipython"
                | "read"
                | "write"
                | "edit"
                | "browse"
                | "delegate"
                | "error"
                | "success"
                | "user_rejected"
                | "mcp"
                | "download"
                | "task_tracking"
        ) {
            return None;
        }
        let content = event.get("content")?.as_str()?;
        let cause = event.get("cause").and_then(Value::as_u64);
        let call_id = cause
            .and_then(|cause| self.action_calls.get(&cause).cloned())
            .or_else(|| text_at(event, "/tool_call_metadata/tool_call_id").map(str::to_owned))
            .or_else(|| cause.map(|cause| format!("v0-event-{cause}")));
        let is_error = matches!(kind, "error" | "user_rejected")
            || event["success"] == false
            || (kind == "run"
                && event
                    .pointer("/extras/metadata/exit_code")
                    .or_else(|| event.pointer("/extras/exit_code"))
                    .and_then(Value::as_i64)
                    .is_some_and(|code| code > 0));
        if let Some(cwd) = text_at(event, "/extras/metadata/working_dir") {
            self.workspace.get_or_insert_with(|| PathBuf::from(cwd));
        }
        let mut extra = json!({"event_id": id, "observation": kind, "is_error": is_error});
        if let Some(call_id) = call_id {
            attach_observation_to_action(
                &mut self.messages,
                &self.action_index,
                &call_id,
                content,
                is_error,
            );
            extra["tool_call_id"] = Value::String(call_id);
        }
        if let Some(cause) = cause {
            extra["cause"] = json!(cause);
        }
        if content.trim().is_empty() {
            return None;
        }
        Some(NormalizedMessage {
            idx: 0,
            role: "tool".to_owned(),
            author: Some("environment".to_owned()),
            created_at: event.get("timestamp").and_then(parse_event_timestamp),
            content: content.to_owned(),
            extra,
            invocations: Vec::new(),
            snippets: Vec::new(),
        })
    }

    pub(super) fn push(&mut self, event: &Value, id: u64) {
        if event.get("id").and_then(Value::as_u64) != Some(id)
            || event.pointer("/args/hidden").and_then(Value::as_bool) == Some(true)
            || event.pointer("/extras/hidden").and_then(Value::as_bool) == Some(true)
        {
            return;
        }
        let source = event.get("source").and_then(Value::as_str);
        let message = match (
            event["action"].as_str(),
            event["observation"].as_str(),
            source,
        ) {
            (Some(kind), None, Some("agent")) => self.action(event, kind, id, "assistant"),
            (Some(kind), None, Some("user")) => self.action(event, kind, id, "user"),
            (None, Some(kind), Some("agent" | "user" | "environment")) => {
                self.observation(event, kind, id)
            }
            _ => None,
        };
        if let Some(mut message) = message.or_else(|| usage_only_action(event, id)) {
            if source == Some("agent") && event["action"].is_string() {
                for index in self
                    .usage
                    .annotate(event, self.messages.len(), &mut message.extra)
                {
                    usage::invalidate(&mut self.messages[index].extra);
                }
                if let Some(model) = message.extra["model"].as_str() {
                    message.author = Some(model.to_owned());
                }
            }
            update_time_bounds(&mut self.started_at, &mut self.ended_at, message.created_at);
            self.messages.push(message);
        }
    }
}

pub(super) fn parse(
    selected: &ConversationSelection,
    files: &[PathBuf],
    metadata: Option<&Value>,
) -> Result<Option<NormalizedConversation>> {
    let mut timeline = Timeline::default();
    for path in files {
        if let Some(id) = event_id(path)
            && let Some(event) = OpenHandsConnector::read_json_file(path)?
        {
            timeline.push(&event, id);
        }
    }
    let external_id = OpenHandsConnector::conversation_id(
        &selected.directory,
        None,
        selected.original_id.as_deref(),
    );
    Ok(timeline.conversation(
        &selected.root,
        files[0].clone(),
        external_id,
        metadata.and_then(|value| text_at(value, "/title")),
        "openhands-v0",
    ))
}

impl Timeline {
    pub(super) fn conversation(
        mut self,
        root: &ScanRoot,
        source_path: PathBuf,
        external_id: Option<String>,
        title: Option<&str>,
        format: &str,
    ) -> Option<NormalizedConversation> {
        if self.messages.is_empty() {
            return None;
        }
        crate::types::reindex_messages(&mut self.messages);
        let title = title.map(str::to_owned).or_else(|| {
            self.messages
                .iter()
                .find(|message| message.role == "user")
                .or_else(|| {
                    self.messages
                        .iter()
                        .find(|message| !message.content.trim().is_empty())
                })?
                .content
                .lines()
                .next()
                .map(|line| line.chars().take(100).collect())
        });
        let mut conversation = NormalizedConversation {
            agent_slug: "openhands".to_owned(),
            external_id,
            title,
            workspace: self.workspace,
            source_path,
            started_at: self.started_at,
            ended_at: self.ended_at,
            metadata: json!({"source":"openhands", "format":format}),
            messages: self.messages,
        };
        root.apply_workspace_rewrite(&mut conversation);
        Some(conversation)
    }
}
