//! Metadata retained after a large journal record has been projected.
//!
//! Text and tool arguments already live in normalized output fields. Keep
//! identities, attribution, usage, decisions and attachment descriptors without
//! retaining duplicate conversation or encoded attachment payloads.

use serde_json::Value;

fn fields(value: &mut Value, allowed: &[&str]) {
    if let Some(object) = value.as_object_mut() {
        object.retain(|key, _| allowed.contains(&key.as_str()));
    } else {
        *value = Value::Null;
    }
}

pub(super) fn extra(value: &mut Value) {
    const KEYS: &[&str] = &[
        "type",
        "id",
        "parentId",
        "timestamp",
        "created_at",
        "createdAt",
        "time",
        "agentId",
        "sessionId",
        "session_id",
        "role",
        "author",
        "sender",
        "model",
        "provider",
        "provider_name",
        "model_name",
        "modelType",
        "modelID",
        "usage",
        "tokenUsage",
        "messageId",
        "apiCallId",
        "toolCallId",
        "tool_call_id",
        "call_id",
        "toolName",
        "success",
        "requestId",
        "actor",
        "stopReason",
        "finishReason",
        "data",
        "payload",
        "message",
        "attachments",
        "reasoningText",
        "response",
        "cass",
        "modelConfig",
        "modelInfo",
        "_meta",
        "metadata",
        "session_state",
    ];
    fields(value, KEYS);
    for key in ["data", "payload", "message"] {
        if let Some(wrapper) = value.get_mut(key) {
            fields(wrapper, KEYS);
            if let Some(attachments) = wrapper.get_mut("attachments").and_then(Value::as_array_mut)
            {
                for attachment in attachments {
                    fields(
                        attachment,
                        &[
                            "type",
                            "displayName",
                            "path",
                            "filePath",
                            "mimeType",
                            "sessionId",
                            "title",
                            "url",
                            "startLine",
                            "endLine",
                        ],
                    );
                }
            }
            if let Some(response) = wrapper.get_mut("response") {
                fields(
                    response,
                    &[
                        "responseKind",
                        "action",
                        "approved",
                        "selectedAction",
                        "dismissed",
                    ],
                );
            }
        }
    }
    for (key, names) in [
        ("modelConfig", &["modelName"][..]),
        ("modelInfo", &["modelName", "provider"][..]),
        ("_meta", &["modelId"][..]),
        ("metadata", &["model_slug"][..]),
    ] {
        if let Some(metadata) = value.get_mut(key) {
            fields(metadata, names);
        }
    }
    if let Some(state) = value.get_mut("session_state") {
        fields(state, &["model_info"]);
        if let Some(model) = state.get_mut("model_info") {
            fields(model, &["model_id"]);
        }
    }
}
