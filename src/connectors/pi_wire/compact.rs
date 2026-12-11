//! Keep large-session reconstruction state without retaining a second copy of
//! transcript text, encoded media, prompt checkpoints, or extension payloads.
//!
//! Projection runs before this reduction. Searchable content, structured tool
//! arguments, and attachment descriptors already have their own output fields.
//! Small sessions retain their established raw-extra contract.

use serde_json::Value;

pub(super) const THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn entry(value: &mut Value) {
    let Some(entry) = value.as_object_mut() else {
        return;
    };
    let workdir = entry
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "custom")
        && entry
            .get("customType")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.starts_with("pi.session.workdir."));
    entry.retain(|key, _| {
        matches!(
            key.as_str(),
            "type"
                | "id"
                | "parentId"
                | "timestamp"
                | "seq"
                | "activeLeafId"
                | "message"
                | "provider"
                | "model"
                | "modelId"
                | "usage"
                | "kind"
                | "purpose"
                | "customType"
                | "display"
                | "firstKeptEntryId"
                | "firstKeptEntryIndex"
                | "tokensBefore"
                | "fromHook"
                | "fromId"
                | "targetId"
                | "replacement"
        ) || (workdir && key == "data")
    });
    // Context reconstruction needs only the distinction between omission and
    // replacement. The replacement itself must not duplicate archived text.
    if let Some(replacement) = entry.get_mut("replacement")
        && !replacement.is_null()
    {
        *replacement = Value::Bool(true);
    }
    if let Some(message) = entry.get_mut("message").and_then(Value::as_object_mut) {
        message.retain(|key, _| {
            matches!(
                key.as_str(),
                "role"
                    | "timestamp"
                    | "model"
                    | "provider"
                    | "api"
                    | "usage"
                    | "stopReason"
                    | "toolCallId"
                    | "toolName"
                    | "isError"
                    | "exitCode"
                    | "cancelled"
                    | "truncated"
                    | "excludeFromContext"
                    | "customType"
                    | "display"
            )
        });
    }
    if let Some(data) = entry.get_mut("data").and_then(Value::as_object_mut) {
        data.retain(|key, _| matches!(key.as_str(), "originalCwd" | "previousCwd" | "cwd"));
    }
}
