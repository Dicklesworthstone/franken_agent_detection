//! Droid stores tool output inside user messages, including mixed messages with
//! tool results followed by the user's next instruction.

use serde_json::{Value, json};

use super::super::utils::{
    extract_content_part, extract_invocations_from_content_blocks, unwrap_skill_invocations,
};
use crate::types::NormalizedMessage;

pub(super) fn append(
    mut envelope: Value,
    created_at: Option<i64>,
    messages: &mut Vec<NormalizedMessage>,
) {
    if envelope.pointer("/message/role").and_then(Value::as_str) == Some("user")
        && envelope
            .pointer("/message/visibility")
            .and_then(Value::as_str)
            == Some("llm_only")
    {
        return;
    }
    let Some(content) = envelope.pointer_mut("/message/content").map(Value::take) else {
        return;
    };
    if let Value::Array(blocks) = content {
        let mut ordinary = Vec::new();
        for block in blocks {
            if block["type"] == "tool_result" {
                if !ordinary.is_empty() {
                    push_authored(
                        &envelope,
                        Value::Array(std::mem::take(&mut ordinary)),
                        created_at,
                        messages,
                    );
                }
                push_result(&block, created_at, messages);
            } else {
                ordinary.push(block);
            }
        }
        if !ordinary.is_empty() {
            push_authored(&envelope, Value::Array(ordinary), created_at, messages);
        }
    } else {
        push_authored(&envelope, content, created_at, messages);
    }
}

fn visible_block(block: &mut Value) -> Option<String> {
    match block["type"].as_str() {
        Some("thinking") => {
            let text = block["thinking"].as_str()?.to_string();
            if text.trim().is_empty() {
                return None;
            }
            *block = json!({"type": "thinking", "thinking": text});
            Some(format!("[Thinking] {text}"))
        }
        Some("image") => {
            *block = json!({"type": "image"});
            Some("[Image]".into())
        }
        _ => extract_content_part(block),
    }
}

fn push_authored(
    envelope: &Value,
    mut content: Value,
    created_at: Option<i64>,
    messages: &mut Vec<NormalizedMessage>,
) {
    let text = match &mut content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            blocks.retain_mut(|block| {
                if let Some(text) = visible_block(block).filter(|text| !text.is_empty()) {
                    parts.push(text);
                    true
                } else {
                    false
                }
            });
            parts.join("\n")
        }
        _ => return,
    };
    if text.trim().is_empty() {
        return;
    }
    let mut invocations = extract_invocations_from_content_blocks(&content);
    unwrap_skill_invocations(&mut invocations);
    let native = &envelope["message"];
    let role = native["role"].as_str().unwrap_or("assistant");
    let role = if role == "user" && native["visibility"] == "user_only" && invocations.is_empty() {
        "system"
    } else {
        role
    };
    let author = native["modelId"]
        .as_str()
        .or_else(|| native["model"].as_str())
        .map(str::to_owned);
    let mut extra = envelope.clone();
    extra["message"]["content"] = content;
    let mut cass = envelope["cass"].as_object().cloned().unwrap_or_default();
    if let Some(model) = &author {
        cass.insert("model".into(), json!(model));
    }
    if let Some(provider) = native["apiProvider"].as_str() {
        cass.insert("provider".into(), json!(provider));
    }
    if !invocations.is_empty() {
        cass.insert("tool_call_count".into(), json!(invocations.len()));
    }
    if !cass.is_empty() {
        extra["cass"] = Value::Object(cass);
    }
    messages.push(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author,
        created_at,
        content: text,
        extra,
        invocations,
        snippets: Vec::new(),
    });
}

fn push_result(block: &Value, created_at: Option<i64>, messages: &mut Vec<NormalizedMessage>) {
    let content = match &block["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part["type"].as_str() {
                Some("image") => Some("[Image]".to_owned()),
                Some("text") | None => extract_content_part(part),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let call_id = block["tool_use_id"].as_str();
    let is_error = block["is_error"].as_bool();
    let content = if content.trim().is_empty() {
        if call_id.is_none() && is_error.is_none() {
            return;
        }
        if is_error == Some(true) {
            "[Tool Error]".into()
        } else {
            "[Tool Result]".into()
        }
    } else {
        content
    };
    let mut extra = json!({"source": "tool_result"});
    if let Some(id) = call_id {
        extra["tool_use_id"] = id.into();
    }
    if let Some(error) = is_error {
        extra["is_error"] = error.into();
    }
    messages.push(NormalizedMessage {
        idx: 0,
        role: "tool".into(),
        author: None,
        created_at,
        content,
        extra,
        invocations: Vec::new(),
        snippets: Vec::new(),
    });
}
