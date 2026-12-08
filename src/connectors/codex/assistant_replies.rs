//! Legacy Codex saves the visible answer as event_msg/agent_message. Its
//! model-facing response may also be present immediately before or after it.
//! An event has no general-purpose message ID. Only adjacent compatible plain
//! answer records can be paired, before the next accounting record is read.

use serde_json::{Value, json};

use crate::types::NormalizedMessage;

pub(super) struct Projection {
    event: bool,
    phase: Option<String>,
}

impl Projection {
    pub(super) fn from_record(record: &Value) -> Option<Self> {
        let payload = &record["payload"];
        let (event, item) = match (record["type"].as_str()?, payload["type"].as_str()) {
            ("event_msg", Some("agent_message")) => (true, payload),
            ("response_item", None | Some("message"))
                if payload["role"] == "assistant" && plain_text(&payload["content"]) =>
            {
                (false, payload)
            }
            ("event_msg", Some("item_completed"))
                if payload["item"]["type"] == "AgentMessage"
                    && plain_text(&payload["item"]["content"]) =>
            {
                (false, &payload["item"])
            }
            _ => return None,
        };
        Some(Self {
            event,
            phase: item["phase"].as_str().map(str::to_owned),
        })
    }
}

fn plain_text(content: &Value) -> bool {
    content.is_string()
        || content.as_array().is_some_and(|parts| {
            parts.iter().all(|part| {
                part.is_string()
                    || matches!(part["type"].as_str(), Some("Text" | "text" | "output_text"))
            })
        })
}

pub(super) fn legacy(record: &Value, created_at: Option<i64>) -> Option<NormalizedMessage> {
    let payload = &record["payload"];
    let text = payload["message"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let mut extra = json!({"cass": {"record_type": "agent_message"}});
    for key in ["phase", "delivery"] {
        if let Some(value) = payload[key].as_str() {
            extra["cass"][key] = Value::from(value);
        }
    }
    if let Some(id) = payload
        .pointer("/moderation/item_id")
        .and_then(Value::as_str)
    {
        extra["cass"]["item_id"] = Value::from(id);
    }
    Some(NormalizedMessage {
        idx: 0,
        role: "assistant".into(),
        author: None,
        created_at,
        content: text.to_owned(),
        extra,
        invocations: Vec::new(),
        snippets: Vec::new(),
    })
}

#[derive(Default)]
pub(super) struct Replies {
    previous: Option<(usize, Projection)>,
}

impl Replies {
    /// Return the first new or enriched message needing native ID registration.
    pub(super) fn reconcile(
        &mut self,
        line: usize,
        current: Option<Projection>,
        start: usize,
        messages: &mut Vec<NormalizedMessage>,
    ) -> usize {
        let previous = self.previous.take();
        let Some(current) = current.filter(|_| messages.len() == start + 1) else {
            return start;
        };
        let can_pair = previous.is_some_and(|(index, prev)| {
            index.checked_add(1) == Some(line)
                && prev.event != current.event
                && prev
                    .phase
                    .as_ref()
                    .zip(current.phase.as_ref())
                    .is_none_or(|(a, b)| a == b)
                && start > 0
                && compatible(&messages[start - 1], &messages[start])
        });
        if !can_pair {
            self.previous = Some((line, current));
            return start;
        }
        // Keep the rich response and preserve first source position. No record,
        // including a usage notification, could have intervened between copies.
        let later = messages
            .pop()
            .expect("the candidate reply was just appended");
        let earlier = &mut messages[start - 1];
        let event = if current.event {
            later
        } else {
            std::mem::replace(earlier, later)
        };
        for key in ["phase", "delivery", "item_id"] {
            if earlier.extra["cass"].get(key).is_none()
                && let Some(value) = event.extra["cass"].get(key)
            {
                earlier.extra["cass"][key] = value.clone();
            }
        }
        if current.event { start } else { start - 1 }
    }
}

fn compatible(left: &NormalizedMessage, right: &NormalizedMessage) -> bool {
    let a = &left.extra["cass"];
    let b = &right.extra["cass"];
    left.content == right.content
        && a.get("thread_id") == b.get("thread_id")
        && a.get("turn_id") == b.get("turn_id")
        && a.get("item_id")
            .zip(b.get("item_id"))
            .is_none_or(|(a, b)| a == b)
        && match (left.created_at, right.created_at) {
            (Some(a), Some(b)) => a.abs_diff(b) <= 1_000,
            (None, None) => true,
            _ => false,
        }
}
