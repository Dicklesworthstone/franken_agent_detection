//! User-visible ACP tool events persisted by the `OpenHands` SDK.
//!
//! Schema and rendering rules are pinned to `OpenHands/software-agent-sdk`
//! b9b1aa1edded6d011d464b5d7fb108eac77a8686, `event/acp_tool_call.py` and
//! `event/resume_transcript.py`. The caller selects the active history and the
//! terminal update of each call before invoking this projection.

use serde_json::{Map, Value, json};

use crate::types::{NormalizedInvocation, NormalizedMessage};

fn nonempty_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value
        .get(field)?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

fn field<'a>(value: &'a Value, snake: &str, camel: &str) -> Option<&'a Value> {
    value.get(snake).or_else(|| value.get(camel))
}

/// ACP persists both direct blocks and {type:"content",content:{...}} wrappers.
/// Media is represented by its presence, never by its encoded payload.
fn content_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(content_text)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(_) => match value.get("type").and_then(Value::as_str) {
            Some("content") => value.get("content").map(content_text).unwrap_or_default(),
            Some("text" | "input_text" | "output_text") => value
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            Some("diff") => {
                let is_patch =
                    field(value, "old_text", "oldText").is_some_and(|text| !text.is_null());
                let kind = if is_patch { "patch" } else { "write" };
                let path = value
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut rendered = format!("[diff {kind}] {path}").trim_end().to_owned();
                if let Some(new_text) = field(value, "new_text", "newText")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    rendered.push('\n');
                    rendered.push_str(new_text);
                }
                rendered
            }
            Some("terminal") => field(value, "terminal_id", "terminalId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map_or_else(|| "[terminal]".to_owned(), |id| format!("[terminal {id}]")),
            Some("image" | "image_url" | "input_image") => "[Image]".to_owned(),
            Some("audio" | "input_audio") => "[Audio]".to_owned(),
            Some("video" | "input_video") => "[Video]".to_owned(),
            Some(kind) if !kind.is_empty() => format!("[{kind}]"),
            _ => value
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| value.get("content").map(content_text))
                .unwrap_or_default(),
        },
        _ => String::new(),
    }
}

fn output_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) if value.get("type").and_then(Value::as_str).is_some() => {
            content_text(value)
        }
        Value::Array(blocks)
            if blocks.iter().all(|block| {
                block.is_string() || block.get("type").and_then(Value::as_str).is_some()
            }) =>
        {
            content_text(value)
        }
        _ => value.to_string(),
    }
}

fn identity(event: &Value) -> Map<String, Value> {
    let mut extra = Map::new();
    for (native, normalized) in [
        ("id", "event_id"),
        ("parent_id", "parent_id"),
        ("tool_kind", "tool_kind"),
        ("status", "status"),
    ] {
        if let Some(value) = event.get(native) {
            extra.insert(normalized.to_owned(), value.clone());
        }
    }
    extra
}

pub(super) fn acp_messages(
    event: &Value,
    created: Option<i64>,
    model: Option<String>,
) -> Vec<NormalizedMessage> {
    let input = event.get("raw_input").filter(|value| !value.is_null());
    let output = event.get("raw_output").filter(|value| !value.is_null());
    let content = event.get("content").map(content_text).unwrap_or_default();
    let has_content = !content.trim().is_empty();
    let is_error = event
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Python's producer distinguishes None from false/0/"" here: an empty
    // but present output records completed work, not an early placeholder.
    if input.is_none() && output.is_none() && !has_content && !is_error {
        return Vec::new();
    }
    let name = nonempty_string(event, "title")
        .or_else(|| nonempty_string(event, "tool_kind"))
        .unwrap_or("tool");
    let call_id = nonempty_string(event, "tool_call_id").map(str::to_owned);
    let arguments = input.map(|value| {
        value
            .as_str()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_else(|| value.clone())
    });
    let mut assistant_extra = identity(event);
    assistant_extra.insert("cass".to_owned(), json!({"tool_call_count":1}));
    if let Some(model) = &model {
        assistant_extra.insert("model".to_owned(), Value::String(model.clone()));
    }
    let mut messages = vec![NormalizedMessage {
        idx: 0,
        role: "assistant".to_owned(),
        author: model,
        created_at: created,
        content: format!("[Tool: {name}]"),
        extra: Value::Object(assistant_extra),
        invocations: vec![NormalizedInvocation {
            kind: "tool".to_owned(),
            name: name.to_owned(),
            raw_name: None,
            call_id: call_id.clone(),
            arguments,
        }],
        snippets: Vec::new(),
    }];
    if output.is_some() || has_content || is_error {
        let mut result = content;
        if let Some(output) = output {
            let rendered = output_text(output);
            if !rendered.is_empty() && rendered != result {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str(&rendered);
            }
        }
        if result.trim().is_empty() && is_error {
            result.clear();
            result.push_str("[Tool execution failed]");
        } else if result.trim().is_empty() && output.is_some() {
            // Keep an explicitly empty result visible to consumers that omit
            // blank messages; the original value remains exact in metadata.
            result.clear();
            result.push_str("[Empty tool result]");
        }
        let mut extra = identity(event);
        extra.insert("cass".to_owned(), json!({"tool_call_count":0}));
        extra.insert("is_error".to_owned(), Value::Bool(is_error));
        if let Some(call_id) = call_id {
            extra.insert("tool_call_id".to_owned(), Value::String(call_id));
        }
        if let Some(output) = event.get("raw_output") {
            extra.insert("raw_output".to_owned(), output.clone());
        }
        messages.push(NormalizedMessage {
            idx: 1,
            role: "tool".to_owned(),
            author: Some("environment".to_owned()),
            created_at: created,
            content: result,
            extra: Value::Object(extra),
            invocations: Vec::new(),
            snippets: Vec::new(),
        });
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_skipped_but_false_zero_and_empty_results_survive() {
        for content in [Value::Null, json!([]), json!([{"type":"text","text":"  "}])] {
            assert!(
                acp_messages(
                    &json!({"title":"pending", "raw_input":null,
                "raw_output":null,"content":content}),
                    None,
                    None
                )
                .is_empty()
            );
        }
        for output in [json!(false), json!(0), json!(""), json!({}), json!([])] {
            let messages = acp_messages(
                &json!({"tool_call_id":"call-1", "title":"run",
                "status":"completed","raw_output":output}),
                Some(10),
                None,
            );
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].invocations.len(), 1);
            assert!(messages[1].invocations.is_empty());
            assert_eq!(messages[1].extra["raw_output"], output);
            assert_eq!(messages[1].extra["cass"]["tool_call_count"], 0);
            assert!(!messages[1].content.trim().is_empty());
        }
    }

    #[test]
    fn acp_content_and_raw_output_preserve_results_without_rendering_media_payloads() {
        let event = json!({"id":"event-1", "parent_id":"parent-1", "title":"",
            "tool_kind":"edit", "tool_call_id":"edit-1", "status":"completed",
            "raw_input":"{\"path\":\"main.rs\"}", "raw_output":{"exit_code":0},
            "content":[{"type":"text","text":"direct text"},
                {"type":"content","content":{"type":"text","text":"wrapped text"}},
                {"type":"diff","path":"main.rs","old_text":"before","new_text":"after"},
                {"type":"diff","path":"new.rs","oldText":null,"newText":"new file"},
                {"type":"terminal","terminalId":"term-1"},
                {"type":"image","data":"ENCODED_IMAGE"},
                {"type":"content","content":{"type":"audio","data":"ENCODED_AUDIO"}}]});
        let messages = acp_messages(&event, Some(42), Some("model-1".to_owned()));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].invocations[0].name, "edit");
        assert_eq!(
            messages[0].invocations[0].arguments,
            Some(json!({"path":"main.rs"}))
        );
        assert_eq!(messages[0].extra["event_id"], "event-1");
        assert_eq!(messages[0].extra["parent_id"], "parent-1");
        assert_eq!(messages[0].extra["model"], "model-1");
        assert_eq!(messages[0].extra["cass"]["tool_call_count"], 1);
        assert_eq!(messages[1].extra["tool_call_id"], "edit-1");
        for text in [
            "direct text",
            "wrapped text",
            "[diff patch] main.rs\nafter",
            "[diff write] new.rs\nnew file",
            "[terminal term-1]",
            "[Image]",
            "[Audio]",
            "\"exit_code\":0",
        ] {
            assert!(messages[1].content.contains(text), "{text}");
        }
        assert!(
            !serde_json::to_string(&messages)
                .unwrap()
                .contains("ENCODED_")
        );
    }

    #[test]
    fn input_only_and_error_events_have_one_invocation_and_correct_result_presence() {
        let input = acp_messages(&json!({"raw_input":{"command":"pwd"}}), None, None);
        assert_eq!(input.len(), 1);
        assert_eq!(input[0].invocations[0].name, "tool");
        assert_eq!(
            input[0].invocations[0].arguments,
            Some(json!({"command":"pwd"}))
        );
        let error = acp_messages(
            &json!({"title":"Shell", "is_error":true,
            "raw_input":"not JSON", "status":"failed"}),
            None,
            None,
        );
        assert_eq!(error.len(), 2);
        assert_eq!(error[0].invocations[0].name, "Shell");
        assert_eq!(error[0].invocations[0].arguments, Some(json!("not JSON")));
        assert_eq!(error[1].content, "[Tool execution failed]");
        assert_eq!(error[1].extra["is_error"], true);
        assert!(error[1].invocations.is_empty());
    }
}
