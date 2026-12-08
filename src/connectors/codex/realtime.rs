//! Speech sealed by Codex's realtime history writer. A frame can carry other
//! channels. Only the speaker and readable transcript belong in a message.

use serde_json::{Value, json};

use crate::types::NormalizedMessage;

pub(super) fn is_speech(message: &NormalizedMessage) -> bool {
    message.extra["cass"]["record_type"] == "realtime_item"
}

pub(super) fn speech(
    payload: &Value,
    recorded_at: Option<i64>,
    thread_id: Option<&str>,
) -> Option<NormalizedMessage> {
    let kind = payload["type"].as_str()?;
    let transcript = match kind {
        "transcript_segment" => payload,
        "frame" => payload.pointer("/channels/voice_transcript")?,
        _ => return None,
    };
    let role = transcript["role"].as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let text = transcript["text"].as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    let id = payload["id"].as_str().filter(|s| !s.trim().is_empty())?;
    let session_id = payload["realtime_session_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let mut extra = json!({"cass":{
        "record_type": "realtime_item", "realtime_type": kind,
        "item_id": id, "realtime_session_id": session_id, "tool_call_count": 0,
    }});
    if let Some(thread_id) = thread_id {
        extra["cass"]["thread_id"] = Value::from(thread_id);
    }
    Some(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: None,
        created_at: payload["observed_at_ms"].as_i64().or(recorded_at),
        content: text.to_owned(),
        extra,
        invocations: Vec::new(),
        snippets: Vec::new(),
    })
}
