//! Continue's Python backend saved a visible step transcript. The earliest
//! snapshots wrapped each step in a timeline node; later snapshots stored the
//! steps directly in session_state.history.
//! See continuedev/continue b2d81516 (server/session_manager.py) and 47e390d2
//! (server/sessions.py and core/sdk.py), all below server/continuedev.

use std::{fmt, path::Path};

use anyhow::Result;
use serde::de::{
    MapAccess, SeqAccess, Visitor,
    value::{MapAccessDeserializer, SeqAccessDeserializer},
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::{HistoryItem, NormalizedConversation, check_session_id, push_message};
use crate::connectors::utils::parse_timestamp;

pub(super) enum History {
    Messages(Vec<HistoryItem>),
    Timeline(Timeline),
}

// Dispatch on the container before reading the history. Untagged deserialization
// would buffer whole editor states, tool logs, and model context before deciding.
impl<'de> Deserialize<'de> for History {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct HistoryVisitor;

        impl<'de> Visitor<'de> for HistoryVisitor {
            type Value = History;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("Continue messages or a Python step timeline")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<History, A::Error> {
                Vec::deserialize(SeqAccessDeserializer::new(seq)).map(History::Messages)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<History, A::Error> {
                Timeline::deserialize(MapAccessDeserializer::new(map)).map(History::Timeline)
            }
        }
        deserializer.deserialize_any(HistoryVisitor)
    }
}

#[derive(Deserialize)]
pub(super) struct SessionInfo {
    pub(super) session_id: String,
    pub(super) title: String,
    pub(super) workspace_directory: Option<String>,
    pub(super) date_created: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct StepState {
    pub(super) history: Vec<Step>,
}

#[derive(Deserialize)]
pub(super) struct Timeline {
    timeline: Vec<Node>,
}

impl Timeline {
    pub(super) fn steps(self) -> impl Iterator<Item = Option<Step>> {
        self.timeline
            .into_iter()
            .map(|node| (!node.deleted).then_some(node.step))
    }
}

#[derive(Deserialize)]
struct Node {
    step: Step,
    #[serde(default)]
    deleted: bool,
}

#[derive(Deserialize)]
pub(super) struct Step {
    #[serde(alias = "class_name")]
    step_type: Option<String>,
    name: String,
    description: Option<String>,
    user_input: Option<String>,
    params: Option<StepParams>,
    hide: bool,
    error: Option<StepError>,
}

#[derive(Deserialize)]
struct StepParams {
    user_input: Option<String>,
}

#[derive(Deserialize)]
struct StepError {
    title: String,
    message: String,
}

pub(super) fn conversation(
    path: &Path,
    info: SessionInfo,
    steps: impl Iterator<Item = Option<Step>>,
) -> Result<Option<NormalizedConversation>> {
    check_session_id(path, &info.session_id)?;
    let mut messages = Vec::new();
    for (index, step) in steps.enumerate() {
        let Some(step) = step.filter(|s| !s.hide) else {
            continue;
        };
        // Before class_name existed, the GUI recognized the input step by name.
        let kind = step.step_type.as_deref().unwrap_or(&step.name);
        let role = if kind == "UserInputStep" {
            "user"
        } else {
            "assistant"
        };
        let mut content = step.description.unwrap_or_default();
        if role == "user" && content.trim().is_empty() {
            content = step
                .user_input
                .or_else(|| step.params.and_then(|p| p.user_input))
                .unwrap_or_default();
        }
        if let Some(error) = step.error {
            super::append_text(&mut content, &error.title);
            super::append_text(&mut content, &error.message);
        }
        if content.trim().is_empty() {
            continue;
        }
        push_message(
            &mut messages,
            role,
            content,
            json!({"cass":{"source_format":"continue_python_steps","history_index":index,"step_name":step.name,"step_type":step.step_type}}),
            Vec::new(),
        );
    }
    if messages.is_empty() {
        return Ok(None);
    }
    Ok(Some(NormalizedConversation {
        agent_slug: "continue".into(),
        external_id: Some(info.session_id),
        title: (!info.title.trim().is_empty()).then_some(info.title),
        workspace: info
            .workspace_directory
            .filter(|path| !path.trim().is_empty())
            .map(Into::into),
        source_path: path.to_path_buf(),
        started_at: info
            .date_created
            .and_then(|ts| parse_timestamp(&Value::String(ts))),
        ended_at: None,
        metadata: json!({"source_format":"continue_python_steps"}),
        messages,
    }))
}
