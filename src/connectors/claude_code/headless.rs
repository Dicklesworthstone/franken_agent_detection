//! Claude's print-mode JSON is a result envelope or, with verbose enabled,
//! the run's SDK envelopes followed by that same result (claude-code#84784).
use std::io;

use serde_json::{Map, Value, json};

use super::{NormalizedMessage, parse_timestamp};

pub(super) struct Output<'a> {
    pub(super) events: &'a [Value],
    pub(super) id: &'a str,
    pub(super) init: Option<&'a Value>,
    result: &'a Value,
}

/// Child messages share the root session_id. The Agent tool call is the
/// owning edge, including for tool results projected out of user envelopes.
pub(super) struct Child<'a> {
    parent_tool_use_id: &'a str,
    agent_id: Option<&'a str>,
}

impl<'a> Child<'a> {
    pub(super) fn from_event(event: &'a Value) -> Option<Self> {
        let parent_tool_use_id = event["parent_tool_use_id"]
            .as_str()
            .filter(|id| !id.is_empty())?;
        Some(Self {
            parent_tool_use_id,
            agent_id: event["agent_id"].as_str().filter(|id| !id.is_empty()),
        })
    }

    pub(super) fn annotate(&self, messages: &mut [NormalizedMessage]) {
        for message in messages {
            message.extra["parent_tool_use_id"] = self.parent_tool_use_id.into();
            if let Some(id) = self.agent_id {
                message.extra["agent_id"] = id.into();
            }
        }
    }
}

impl<'a> Output<'a> {
    pub(super) fn parse(value: &'a Value) -> Option<Self> {
        let events = value.as_array().map_or(&[][..], Vec::as_slice);
        let result = events.last().unwrap_or(value);
        let id = result.get("session_id")?.as_str()?.trim();
        if id.is_empty()
            || result.get("type")?.as_str()? != "result"
            || result.get("subtype")?.as_str()?.is_empty()
            || !result.get("is_error")?.is_boolean()
            || !result.get("num_turns")?.is_u64()
            || !result.get("duration_ms")?.is_u64()
            || !result.get("duration_api_ms")?.is_u64()
        {
            return None;
        }
        let init = events
            .iter()
            .find(|event| is_init(event) && event["session_id"] == id);
        Some(Self {
            events,
            id,
            init,
            result,
        })
    }

    pub(super) fn is_message(&self, event: &Value) -> bool {
        is_message(event, self.id)
    }

    pub(super) fn metadata(&self) -> Value {
        let mut metadata = Map::new();
        // These are run totals. Adding them to the final assistant reply
        // would count usage twice when the verbose messages carry their own.
        for key in [
            "uuid",
            "subtype",
            "is_error",
            "num_turns",
            "duration_ms",
            "duration_api_ms",
            "total_cost_usd",
            "usage",
            "modelUsage",
            "stop_reason",
            "terminal_reason",
        ] {
            if let Some(value) = self.result.get(key).filter(|v| !v.is_null()) {
                metadata.insert(key.to_owned(), value.clone());
            }
        }
        Value::Object(metadata)
    }

    pub(super) fn finish(&self, messages: &mut Vec<NormalizedMessage>) {
        let last_text = self
            .events
            .iter()
            .rev()
            .find(|event| {
                self.is_message(event)
                    && event["type"] == "assistant"
                    && event["parent_tool_use_id"].is_null()
            })
            .and_then(|event| event.pointer("/message/content"));
        self.finish_with_last(messages, last_text);
    }

    pub(super) fn finish_with_last(
        &self,
        messages: &mut Vec<NormalizedMessage>,
        last_text: Option<&Value>,
    ) {
        let subtype = self.result["subtype"].as_str().unwrap_or_default();
        let failed =
            self.result["is_error"].as_bool() == Some(true) || subtype.starts_with("error_");
        let before = messages.len();
        let answer = self.result["result"]
            .as_str()
            .filter(|s| !s.trim().is_empty());
        let duplicates_answer = |answer: &str| match last_text {
            Some(Value::String(text)) => text.trim() == answer.trim(),
            Some(Value::Array(blocks)) => {
                let text = blocks
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>();
                text.join("\n").trim() == answer.trim()
            }
            _ => false,
        };
        let mut append = |kind: &str, content: String| {
            messages.push(NormalizedMessage {
                idx: 0,
                role: if failed { "system" } else { "assistant" }.to_owned(),
                author: if failed {
                    None
                } else {
                    self.init
                        .and_then(|v| v["model"].as_str())
                        .map(str::to_owned)
                },
                created_at: self.result.get("timestamp").and_then(parse_timestamp),
                content,
                extra: json!({"source":kind, "result_uuid":self.result.get("uuid")}),
                invocations: Vec::new(),
                snippets: Vec::new(),
            });
        };
        if let Some(text) = answer.filter(|text| failed || !duplicates_answer(text)) {
            append("claude_headless_result", text.to_owned());
        }
        if let Some(structured) = self
            .result
            .get("structured_output")
            .filter(|v| !v.is_null())
        {
            let text = structured
                .as_str()
                .map_or_else(|| structured.to_string(), str::to_owned);
            if !text.trim().is_empty() && Some(text.as_str()) != answer && !duplicates_answer(&text)
            {
                append("claude_structured_output", text);
            }
        }
        if failed && let Some(errors) = self.result["errors"].as_array() {
            let text = errors
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty() && Some(*s) != answer)
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                append("claude_headless_error", text);
            }
        }
        if failed && messages.len() == before && answer.is_none() {
            messages.push(NormalizedMessage {
                idx: 0,
                role: "system".to_owned(),
                author: None,
                created_at: self.result.get("timestamp").and_then(parse_timestamp),
                content: subtype.to_owned(),
                extra: json!({"source":"claude_headless_error"}),
                invocations: Vec::new(),
                snippets: Vec::new(),
            });
        }
    }
}

fn is_message(event: &Value, id: &str) -> bool {
    matches!(event["type"].as_str(), Some("user" | "assistant"))
        && event["session_id"] == id
        && event["message"].is_object()
}

fn is_init(event: &Value) -> bool {
    event["type"] == "system" && event["subtype"] == "init"
}

/// The stream-json format emits the same SDK envelopes as the verbose
/// array. Keep only the init, the final root reply's content for deduplication,
/// and the terminal result in addition to projected messages.
pub(super) struct Stream {
    pub(super) id: String,
    pub(super) init: Option<Value>,
    pub(super) metadata: Value,
    pub(super) messages: Vec<NormalizedMessage>,
    pub(super) started_at: Option<i64>,
    pub(super) ended_at: Option<i64>,
}

impl Stream {
    /// Session-start hooks can precede init. They are telemetry and do not
    /// supply the session identity, a working directory or searchable text.
    pub(super) fn prelude(event: &Value) -> bool {
        event.get("sessionId").is_none()
            && event["type"] == "system"
            && matches!(
                event["subtype"].as_str(),
                Some("hook_started" | "hook_response")
            )
    }

    /// Native project transcripts use camelCase sessionId and can contain
    /// unrelated system events. Only claim the start of a capture.
    pub(super) fn starts(event: &Value) -> bool {
        event.get("sessionId").is_none()
            && event.get("session_id").is_some()
            && (is_init(event) || event["type"] == "result")
    }

    pub(super) fn read(
        first: Value,
        lines: impl Iterator<Item = io::Result<String>>,
        skip_children: bool,
        compact: bool,
    ) -> io::Result<Option<Self>> {
        let Some(id) = first["session_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(None);
        };
        let id = id.to_owned();
        let (init, mut result) = if is_init(&first) {
            (Some(first), None)
        } else {
            (None, Some(first))
        };
        let mut last_text = None;
        let mut messages = Vec::new();
        let mut started_at = None;
        let mut ended_at = None;
        for line in lines {
            let line = line?;
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                continue;
            }
            // A second run or any torn record after the terminal envelope
            // precludes certifying this file as one completed capture.
            if result.is_some() {
                return Ok(None);
            }
            let Ok(mut event) = serde_json::from_str::<Value>(trimmed) else {
                return Ok(None);
            };
            if !event.is_object() || is_init(&event) {
                return Ok(None);
            }
            if event["type"] == "result" {
                result = Some(event);
                continue;
            }
            if !is_message(&event, &id) {
                continue;
            }
            let created =
                super::push_json_message(&event, true, skip_children, compact, &mut messages);
            super::widen_time_bounds(&mut started_at, &mut ended_at, created);
            if event["type"] == "assistant" && event["parent_tool_use_id"].is_null() {
                last_text = event.pointer_mut("/message/content").map(Value::take);
            }
        }

        // A live stream may already contain useful text, but only the
        // matching result proves this capture has finished.
        let Some(result) = result else {
            return Ok(None);
        };
        let Some(mut run) = Output::parse(&result).filter(|run| run.id == id) else {
            return Ok(None);
        };
        run.init = init.as_ref();
        run.finish_with_last(&mut messages, last_text.as_ref());
        let metadata = run.metadata();
        let result_time = result.get("timestamp").and_then(parse_timestamp);
        super::widen_time_bounds(&mut started_at, &mut ended_at, result_time);
        Ok(Some(Self {
            id,
            init,
            metadata,
            messages,
            started_at,
            ended_at,
        }))
    }
}
