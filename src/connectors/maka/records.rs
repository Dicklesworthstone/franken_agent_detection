use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{NormalizedInvocation, NormalizedMessage};

#[derive(Default)]
pub(super) struct Transcript {
    messages: Vec<NormalizedMessage>,
    last_assistant: HashMap<String, usize>,
    // Replayed turn summaries replace earlier copies of the same counters.
    usage: HashMap<String, Value>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
}

fn searchable(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn result_content(value: &Value) -> Option<String> {
    let content = &value["content"];
    match content["kind"].as_str()? {
        "shell" => text(content, "output"),
        "text" => text(content, "text"),
        "json" => searchable(&content["value"]),
        _ => None,
    }
}

impl Transcript {
    fn record_usage(&mut self, turn: &str, record: &Value) {
        let mut counts = serde_json::Map::new();
        for key in [
            "input",
            "output",
            "cacheRead",
            "cacheHitInput",
            "cacheCreation",
            "cacheWriteInput",
            "reasoning",
            "total",
        ] {
            if let Some(n) = record[key].as_u64() {
                counts.insert(key.into(), n.into());
            }
        }
        if !counts.is_empty() {
            self.usage.insert(turn.into(), Value::Object(counts));
        }
    }

    pub(super) fn push(&mut self, kind: &str, id: &str, ts: i64, record: &Value, model: &str) {
        let turn = record["turnId"].as_str();
        if kind == "token_usage" {
            if let Some(turn) = turn {
                self.record_usage(turn, record);
            }
            return;
        }
        let mut invocations = Vec::new();
        let mut extra = json!({"message_id": id, "turn_id": turn});
        let (role, content) = match kind {
            "user" => {
                // An intentionally empty displayText must not reveal expanded prompt context.
                let visible = record["displayText"]
                    .as_str()
                    .or_else(|| record["text"].as_str());
                ("user", visible.map(str::to_owned))
            }
            "assistant" => {
                let parts: Vec<_> = text(&record["thinking"], "text")
                    .into_iter()
                    .chain(text(record, "text"))
                    .collect();
                ("assistant", Some(parts.join("\n\n")))
            }
            "tool_call" => {
                let Some(name) = text(record, "toolName") else {
                    return;
                };
                let args = record.get("args").cloned();
                let content = match args.as_ref().and_then(searchable) {
                    Some(args) => format!("{name} {args}"),
                    None => name.clone(),
                };
                invocations.push(NormalizedInvocation {
                    kind: "tool".into(),
                    name,
                    raw_name: None,
                    call_id: Some(id.into()),
                    arguments: args,
                });
                extra["cass"] = json!({"tool_call_count": 1});
                ("assistant", Some(content))
            }
            "tool_result" => {
                extra["tool_call_id"] = record["toolUseId"].clone();
                extra["is_error"] = record["isError"].clone();
                ("tool", result_content(record))
            }
            _ => return,
        };
        let Some(content) = content.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        if role == "assistant" {
            extra["model"] = json!(record["modelId"].as_str().unwrap_or(model));
            if let Some(turn) = turn {
                // Preserve billing for tool-only turns. An authored reply always wins.
                let owner = self
                    .last_assistant
                    .entry(turn.into())
                    .or_insert(self.messages.len());
                if kind == "assistant" {
                    *owner = self.messages.len();
                }
            }
        }
        self.messages.push(NormalizedMessage {
            idx: i64::try_from(self.messages.len()).unwrap_or(i64::MAX),
            role: role.into(),
            author: None,
            content,
            created_at: Some(ts),
            extra,
            snippets: Vec::new(),
            invocations,
        });
    }

    pub(super) fn finish(mut self) -> Vec<NormalizedMessage> {
        for (turn, usage) in self.usage {
            if let Some(&i) = self.last_assistant.get(&turn) {
                self.messages[i].extra["usage"] = usage;
            }
        }
        self.messages
    }
}
