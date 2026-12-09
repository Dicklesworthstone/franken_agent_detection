//! Factory documents headless output at https://docs.factory.com/droid-exec/overview.
//! These flat events differ from the nested messages in the interactive store.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use super::{message, parse_timestamp, update_time_bounds};
use crate::types::{NormalizedConversation, NormalizedMessage, reindex_messages};

fn usage_metadata(usage: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    usage
        .iter()
        .filter(|(name, count)| match name.as_str() {
            "input_tokens"
            | "output_tokens"
            | "cache_read_input_tokens"
            | "cache_creation_input_tokens"
            | "ttft_ms" => count.as_u64().is_some(),
            "factory_credits" => count.as_f64().is_some_and(|n| n >= 0.0),
            _ => false,
        })
        .map(|(name, count)| (name.clone(), count.clone()))
        .collect()
}

#[derive(serde::Deserialize)]
struct ExecResult {
    #[serde(rename = "type")]
    kind: String,
    subtype: String,
    session_id: String,
    is_error: bool,
    duration_ms: u64,
    num_turns: u64,
    result: Option<String>,
    usage: serde_json::Map<String, Value>,
}

// The producer's one-shot JSON envelope overlaps other CLIs. The metered
// Factory credits in the documented output identify Droid even for BYO models.
pub(super) fn read_result(path: &Path) -> anyhow::Result<Option<NormalizedConversation>> {
    let Some(bytes) = super::super::utils::read_capped_bytes(path)? else {
        return Ok(None);
    };
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let Ok(run) = serde_json::from_slice::<ExecResult>(bytes) else {
        return Ok(None);
    };
    let usage = usage_metadata(&run.usage);
    if run.kind != "result"
        || run.subtype.is_empty()
        || run.session_id.trim().is_empty()
        || !usage.contains_key("factory_credits")
    {
        return Ok(None);
    }
    let answer = run.result.filter(|s| !s.trim().is_empty());
    let Some(content) = answer.or_else(|| run.is_error.then(|| run.subtype.clone())) else {
        return Ok(None);
    };
    Ok(Some(NormalizedConversation {
        agent_slug: "factory".into(),
        external_id: Some(run.session_id.clone()),
        title: None,
        workspace: None,
        source_path: path.to_owned(),
        started_at: None,
        ended_at: None,
        metadata: json!({"source":"factory_exec","sessionId":run.session_id,"subtype":run.subtype,"is_error":run.is_error,
            "duration_ms":run.duration_ms,"num_turns":run.num_turns,"usage":usage}),
        messages: vec![NormalizedMessage {
            idx: 0,
            role: if run.is_error { "system" } else { "assistant" }.into(),
            author: None,
            created_at: None,
            content,
            extra: json!({"source":"factory_exec_result"}),
            invocations: Vec::new(),
            snippets: Vec::new(),
        }],
    }))
}

#[derive(Default)]
pub(super) struct Captures {
    order: Vec<String>,
    sessions: HashMap<String, Capture>,
}

#[derive(Default)]
struct Capture {
    header: bool,
    flat_message: bool,
    droid_event: bool,
    model: Option<String>,
    workspace: Option<PathBuf>,
    start: Option<i64>,
    end: Option<i64>,
    usage: Option<Value>,
    messages: Vec<NormalizedMessage>,
    last_delta: bool,
}

impl Captures {
    pub(super) fn record(&mut self, event: &Value) {
        let Some(id) = event["session_id"]
            .as_str()
            .or_else(|| event["sessionId"].as_str())
            .filter(|id| !id.trim().is_empty())
        else {
            return;
        };
        if !matches!(
            event["type"].as_str(),
            Some("system" | "message" | "tool_call" | "tool_result" | "completion" | "error")
        ) {
            return;
        }
        let session = if let Some(s) = self.sessions.get_mut(id) {
            s
        } else {
            self.order.push(id.to_owned());
            self.sessions.entry(id.to_owned()).or_default()
        };
        let timestamp = parse_timestamp(&event["timestamp"]);
        update_time_bounds(&mut session.start, &mut session.end, timestamp);
        session.record(event, timestamp);
    }

    pub(super) fn finish(mut self, path: &Path) -> Vec<NormalizedConversation> {
        self.order
            .into_iter()
            .filter_map(|id| {
                let mut session = self.sessions.remove(&id)?;
                if session.messages.is_empty()
                    || !(session.droid_event || (session.header && session.flat_message))
                {
                    return None;
                }
                reindex_messages(&mut session.messages);
                let title = session
                    .messages
                    .iter()
                    .find(|row| row.role == "user")
                    .and_then(|row| row.content.lines().next())
                    .map(|line| line.chars().take(100).collect());
                let mut metadata =
                    json!({"source":"factory_exec", "sessionId":id, "model":session.model});
                if let Some(usage) = session.usage {
                    metadata["usage"] = usage;
                }
                Some(NormalizedConversation {
                    agent_slug: "factory".into(),
                    external_id: Some(id),
                    title,
                    workspace: session.workspace,
                    source_path: path.to_owned(),
                    started_at: session.start,
                    ended_at: session.end,
                    metadata,
                    messages: session.messages,
                })
            })
            .collect()
    }
}

impl Capture {
    fn record(&mut self, event: &Value, timestamp: Option<i64>) {
        match event["type"].as_str() {
            Some("system") if event["cwd"].is_string() && event["model"].is_string() => {
                // Other CLIs also announce a model and cwd. An unfinished
                // capture needs Droid's init shape as well as a flat message.
                self.header |= event["subtype"] == "init"
                    && event["tools"].is_array()
                    && event["sessionId"].is_string();
                self.workspace = event["cwd"].as_str().map(PathBuf::from);
                self.model = event["model"].as_str().map(str::to_owned);
            }
            Some("message") => {
                let Some(role @ ("user" | "assistant")) = event["role"].as_str() else {
                    return;
                };
                let Some(text) = event["text"].as_str().filter(|s| !s.is_empty()) else {
                    return;
                };
                self.flat_message = true;
                let delta = event["subtype"] == "delta";
                if self.last_delta
                    && let Some(last) = self.messages.last_mut().filter(|m| m.role == role)
                {
                    if delta {
                        last.content.push_str(text);
                        if let Value::String(raw) = &mut last.extra["message"]["content"] {
                            raw.push_str(text);
                        }
                        return;
                    }
                    if text.starts_with(&last.content) {
                        self.messages.pop();
                    }
                }
                let before = self.messages.len();
                self.emit(event, role, Value::from(text), timestamp);
                self.last_delta = delta && self.messages.len() > before;
            }
            Some("tool_call")
                if event["toolName"].is_string() && event["parameters"].is_object() =>
            {
                self.droid_event = true;
                self.emit(
                    event,
                    "assistant",
                    json!([{"type":"tool_use","id":call_id(event),
                    "name":event["toolName"],"input":event["parameters"]}]),
                    timestamp,
                );
            }
            Some("tool_result") if event.get("value").is_some() && call_id(event).is_some() => {
                self.droid_event |= event["toolCallId"].is_string() || event["toolId"].is_string();
                let value = &event["value"];
                let content = if value.is_string() || value.is_array() {
                    value.clone()
                } else if value["content"].is_string() || value["content"].is_array() {
                    value["content"].clone()
                } else if let Some(text) =
                    value["output"].as_str().or_else(|| value["text"].as_str())
                {
                    Value::from(text)
                } else {
                    Value::from(
                        ["stdout", "stderr"]
                            .iter()
                            .filter_map(|key| value[*key].as_str())
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                };
                let failed = event["isError"].as_bool().unwrap_or_default()
                    || value["exitCode"].as_i64().is_some_and(|code| code != 0);
                self.emit(
                    event,
                    "user",
                    json!([{"type":"tool_result","tool_use_id":call_id(event),
                    "is_error":failed,"content":content}]),
                    timestamp,
                );
            }
            Some("completion") if event["finalText"].is_string() => {
                self.droid_event = true;
                if let Some(usage) = event["usage"].as_object() {
                    let counts = usage_metadata(usage);
                    if !counts.is_empty() {
                        self.usage = Some(Value::Object(counts));
                    }
                }
                let text = event["finalText"].as_str().unwrap_or_default();
                if !text.trim().is_empty()
                    && !self.messages.last().is_some_and(|m| {
                        m.role == "assistant" && m.content == text && m.invocations.is_empty()
                    })
                {
                    if self.last_delta
                        && self
                            .messages
                            .last()
                            .is_some_and(|m| m.role == "assistant" && text.starts_with(&m.content))
                    {
                        self.messages.pop();
                    }
                    self.emit(event, "assistant", Value::from(text), timestamp);
                }
                self.last_delta = false;
            }
            Some("error") if event["source"] == "cli" && event["message"].is_string() => {
                self.emit(event, "system", event["message"].clone(), timestamp);
            }
            _ => {}
        }
    }

    fn emit(&mut self, event: &Value, role: &str, content: Value, timestamp: Option<i64>) {
        let mut native =
            json!({"type":"message","id":event["id"],"message":{"role":role,"content":content}});
        if role == "assistant"
            && let Some(model) = &self.model
        {
            native["message"]["modelId"] = json!(model);
        }
        message::append(native, timestamp, &mut self.messages);
        self.last_delta = false;
    }
}

fn call_id(event: &Value) -> Option<&str> {
    event["toolCallId"]
        .as_str()
        .or_else(|| event["tool_call_id"].as_str())
        .or_else(|| event["id"].as_str())
}
