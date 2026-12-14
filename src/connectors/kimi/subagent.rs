//! Python Kimi relays complete child events into its parent's wire stream.
//!
//! Native contract: MoonshotAI/kimi-cli@9ab1286b8fe4e6bcd116949a27ce5e0ac3389c82,
//! `wire/{types,file,__init__}.py` and `subagents/{runner,store}.py`. The runner
//! records each child independently under `subagents/<id>/wire.jsonl` and also
//! sends its merged events to the parent as a `SubagentEvent` envelope. Relays
//! remain searchable here; their usage is informational, not a second bill.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use super::legacy_wire_message;
use super::usage::StepUsage;
use crate::connectors::ScanRoot;
use crate::types::{NormalizedConversation, NormalizedMessage};

const MAX_DEPTH: usize = 16;
const MAX_ID_BYTES: usize = 1024;
const MAX_ACTIVE_STREAMS: usize = 1024;

/// Only the native Python child layout inherits the owning session's identity
/// and optional state. A generic directory named after an agent is not enough.
pub(super) struct Layout {
    pub(super) session_root: PathBuf,
    pub(super) session_id: String,
    pub(super) agent_id: String,
}

impl Layout {
    pub(super) fn of(path: &Path) -> Option<Self> {
        if path.file_name()? != "wire.jsonl" {
            return None;
        }
        let agent = path.parent()?;
        let container = agent.parent()?;
        if container.file_name()? != "subagents" {
            return None;
        }
        let session = container.parent()?;
        Some(Self {
            session_root: session.to_path_buf(),
            session_id: session.file_name()?.to_str()?.to_owned(),
            agent_id: agent.file_name()?.to_str()?.to_owned(),
        })
    }

    pub(super) fn external_id(&self) -> String {
        format!("{}:{}", self.session_id, self.agent_id)
    }
}

/// A copied child subtree may no longer have its native parent directories.
/// The remote source supplies names only; it never becomes a filesystem path.
pub(super) fn apply_mirror_identity(root: &ScanRoot, conversation: &mut NormalizedConversation) {
    for store in [&[".kimi", "sessions"][..], &[".kimi-code", "sessions"][..]] {
        let Some(suffix) = root.mirrored_source_suffix(store) else {
            continue;
        };
        if suffix.get(2) != Some(&"subagents") {
            continue;
        }
        let direct_child = match suffix.len() {
            3 => {
                conversation.source_path.parent().and_then(Path::parent)
                    == Some(root.path.as_path())
            }
            4 => conversation.source_path.parent() == Some(root.path.as_path()),
            _ => false,
        };
        if !direct_child {
            continue;
        }
        let Some(session_id) = suffix.get(1) else {
            continue;
        };
        let Some(agent_id) = suffix
            .get(3)
            .copied()
            .or_else(|| conversation.source_path.parent()?.file_name()?.to_str())
        else {
            continue;
        };
        conversation.external_id = Some(format!("{session_id}:{agent_id}"));
        conversation.metadata["sessionId"] = Value::from(*session_id);
        conversation.metadata["agentId"] = Value::from(agent_id);
        conversation.metadata["source_format"] = Value::from("kimi_python_subagent");
        break;
    }
}

#[derive(Serialize)]
struct Frame {
    #[serde(skip_serializing_if = "Option::is_none")]
    agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent_type: Option<String>,
}

type StreamKey = Vec<(Option<String>, Option<String>)>;

struct Trace {
    frames: Vec<Frame>,
}

impl Trace {
    fn key(&self) -> Option<StreamKey> {
        self.frames
            .iter()
            .map(|frame| {
                (frame.agent_id.is_some() || frame.parent_tool_call_id.is_some())
                    .then(|| (frame.agent_id.clone(), frame.parent_tool_call_id.clone()))
            })
            .collect()
    }

    fn annotate(self, message: &mut NormalizedMessage) {
        let mut metadata = Map::new();
        metadata.insert("relayed".into(), Value::Bool(true));
        if let Some(leaf) = self.frames.last() {
            for (name, value) in [
                ("agent_id", &leaf.agent_id),
                ("parent_tool_call_id", &leaf.parent_tool_call_id),
                ("subagent_type", &leaf.subagent_type),
            ] {
                if let Some(value) = value {
                    metadata.insert(name.into(), Value::String(value.clone()));
                }
            }
            // Preserve the existing reasoning author, while giving ordinary
            // relayed messages a visible agent attribution.
            if message.author.is_none() {
                let identity = leaf
                    .agent_id
                    .as_deref()
                    .or(leaf.parent_tool_call_id.as_deref());
                message.author = Some(
                    identity.map_or_else(|| "subagent".to_owned(), |id| format!("subagent:{id}")),
                );
            }
        }
        metadata.insert(
            "lineage".into(),
            // Frame contains only strings and options; serialization cannot
            // fail, and neither the event nor inline media is copied here.
            serde_json::to_value(self.frames).expect("serializable subagent lineage"),
        );
        if !message.extra["cass"].is_object() {
            message.extra["cass"] = Value::Object(Map::new());
        }
        message.extra["cass"]["subagent"] = Value::Object(metadata);
    }
}

fn field(payload: &Map<String, Value>, name: &str) -> Result<Option<String>, &'static str> {
    match payload.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.len() <= MAX_ID_BYTES => {
            Ok((!value.trim().is_empty()).then(|| value.clone()))
        }
        Some(Value::String(_)) => Err("subagent identity exceeds the size limit"),
        _ => Err("subagent identity is not a string"),
    }
}

/// Move the leaf envelope out of its wrappers; retaining each wrapper would
/// duplicate large tool output, reasoning and inline attachments in `extra`.
fn unwrap(record: &mut Value) -> Result<Option<Trace>, &'static str> {
    if record.pointer("/message/type").and_then(Value::as_str) != Some("SubagentEvent") {
        return Ok(None);
    }
    let mut envelope = record["message"].take();
    let mut frames = Vec::new();
    while envelope["type"] == "SubagentEvent" {
        if frames.len() == MAX_DEPTH {
            return Err("subagent envelope exceeds the nesting limit");
        }
        let payload = envelope["payload"]
            .as_object_mut()
            .ok_or("subagent payload is not an object")?;
        let parent_field = if payload.contains_key("parent_tool_call_id") {
            "parent_tool_call_id"
        } else {
            // Upstream only uses the old spelling when the new field is
            // absent. An explicit null in the new field stays anonymous.
            "task_tool_call_id"
        };
        frames.push(Frame {
            agent_id: field(payload, "agent_id")?,
            parent_tool_call_id: field(payload, parent_field)?,
            subagent_type: field(payload, "subagent_type")?,
        });
        envelope = payload.remove("event").ok_or("subagent event is missing")?;
        if !envelope.is_object()
            || envelope.get("type").and_then(Value::as_str).is_none()
            || !envelope.get("payload").is_some_and(Value::is_object)
        {
            return Err("subagent event is not a native wire envelope");
        }
    }
    record["message"] = envelope;
    Ok(Some(Trace { frames }))
}

#[derive(Default)]
struct Step {
    usage: StepUsage,
    last_assistant: Option<usize>,
    last_seen: usize,
}

impl Step {
    fn finish(&mut self, messages: &mut [NormalizedMessage], relayed: bool) {
        let owner = self
            .last_assistant
            .take()
            .and_then(|index| messages.get_mut(index));
        if let Some(owner) = owner {
            self.usage.finish_owner(Some(&mut *owner));
            if relayed {
                // Keep the provider's report with its own child step. The
                // native child log is the additive accounting source.
                if let Some(usage) = owner.extra["cass"]
                    .as_object_mut()
                    .and_then(|cass| cass.remove("token_usage"))
                {
                    owner.extra["cass"]["subagent"]["token_usage"] = usage;
                }
            }
        } else {
            self.usage.finish_owner(None);
        }
    }
}

#[derive(Default)]
pub(super) struct Transcript {
    messages: Vec<NormalizedMessage>,
    main: Step,
    streams: HashMap<StreamKey, Step>,
    capacity_reported: bool,
}

impl Transcript {
    pub(super) fn push(
        &mut self,
        mut record: Value,
        created: Option<i64>,
        path: &Path,
        line: usize,
    ) {
        let trace = match unwrap(&mut record) {
            Ok(trace) => trace,
            Err(reason) => {
                tracing::warn!(source = %path.display(), line, reason,
                    "kimi: skipping malformed subagent event");
                return;
            }
        };
        let key = trace.as_ref().and_then(Trace::key);
        let relayed = trace.is_some();
        let mut step = if relayed {
            key.as_ref()
                .and_then(|key| self.streams.remove(key))
                .unwrap_or_default()
        } else {
            std::mem::take(&mut self.main)
        };
        step.last_seen = line;
        let kind = record.pointer("/message/type").and_then(Value::as_str);
        let ended = kind == Some("TurnEnd");
        if matches!(
            kind,
            Some(
                "StepBegin"
                    | "StepRetry"
                    | "StepInterrupted"
                    | "TurnBegin"
                    | "SteerInput"
                    | "TurnEnd"
            )
        ) {
            step.finish(&mut self.messages, relayed);
        }
        if kind == Some("StatusUpdate") {
            if let Some(usage) = record.pointer("/message/payload/token_usage") {
                step.usage.record(usage, None);
            }
        } else if let Some(mut message) = legacy_wire_message(record, created) {
            if let Some(trace) = trace {
                trace.annotate(&mut message);
            }
            if message.role == "assistant" {
                step.last_assistant = Some(self.messages.len());
            }
            self.messages.push(message);
        }
        if !relayed {
            self.main = step;
        } else if let Some(key) = key.filter(|_| !ended) {
            if self.streams.len() == MAX_ACTIVE_STREAMS {
                let oldest = self
                    .streams
                    .iter()
                    .min_by_key(|(_, step)| step.last_seen)
                    .map(|(key, _)| key.clone());
                if let Some(oldest) = oldest
                    && let Some(mut retired) = self.streams.remove(&oldest)
                {
                    retired.finish(&mut self.messages, true);
                }
                if !self.capacity_reported {
                    tracing::warn!(source = %path.display(), line,
                        "kimi: active subagent limit reached; retiring oldest usage scope");
                    self.capacity_reported = true;
                }
            }
            self.streams.insert(key, step);
        }
        // Anonymous relays remain searchable, but cannot borrow another
        // unidentified agent's assistant message to attach a usage report.
    }

    pub(super) fn finish(mut self) -> Vec<NormalizedMessage> {
        self.main.finish(&mut self.messages, false);
        for step in self.streams.values_mut() {
            step.finish(&mut self.messages, true);
        }
        self.messages
    }
}
