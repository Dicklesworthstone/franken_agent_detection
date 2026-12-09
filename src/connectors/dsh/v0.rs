//! Transcript-relevant transformations in the producer's released V0 → V1
//! migration (deepseek-harness/packages/session/session-format-v0-to-v1).
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

/// Bring older message envelopes into the shared V1 layout. Leave replacement
/// records alone: they belong to the model's compacted surface, not the archive.
pub(super) fn normalize(event: &mut Value, session_id: &str) -> Result<()> {
    let seq = event["seq"].as_u64();
    let legacy_id = || -> Result<String> {
        Ok(format!(
            "legacy-message:{session_id}:{}",
            seq.context("missing DSH v0 message sequence")?
        ))
    };
    match event["type"].as_str() {
        Some(kind @ ("compact/start" | "compact/summary" | "compact/end" | "compact/prune")) => {
            event["type"] = format!("compaction/{}", kind.trim_start_matches("compact/")).into();
            return Ok(());
        }
        Some("request/header") if event["data"]["reason"] == "fallback" => {
            anyhow::bail!("unsupported DSH v0 request header fallback");
        }
        Some("steering/message") => {
            event["type"] = "user/message".into();
            if let Some(message) = event["data"].get_mut("message") {
                event["data"] = message.take();
            }
        }
        _ => {}
    }
    if event.get("surfaceOp").is_some_and(|op| op != "append") {
        return Ok(());
    }
    if matches!(
        event["type"].as_str(),
        Some("user/message" | "assistant/message" | "tool/result")
    ) {
        ensure!(event["data"].is_object(), "invalid DSH v0 message payload");
    }
    match event["type"].as_str() {
        Some("user/message") => {
            let data = &mut event["data"];
            if data.get("id").is_none()
                && data.get("role").is_none()
                && data.get("content").is_some()
                && data.get("source").is_some()
            {
                data["id"] = legacy_id()?.into();
                data["role"] = "user".into();
            }
        }
        Some("assistant/message") if event["data"].get("message").is_none() => {
            let data = &mut event["data"];
            let mut source = data["provenance"].take();
            ensure!(source.is_object(), "invalid DSH v0 assistant provenance");
            source["kind"] = "model".into();
            data["message"] = json!({"role":"assistant","id":legacy_id()?, "source":source,
                "content":data["content"].take()});
        }
        Some("tool/result") if event["data"].get("message").is_none() => {
            let data = &mut event["data"];
            ensure!(data["content"].is_array(), "invalid DSH v0 result content");
            let call = data["callId"]
                .as_str()
                .context("missing DSH v0 result call id")?
                .to_owned();
            let failed = data["isError"]
                .as_bool()
                .context("missing DSH v0 result status")?;
            data["message"] = json!({"role":"user","id":legacy_id()?, "source":{"kind":"tool","callId":call},
                "content":[{"type":"tool-result","toolCallId":call,"isError":failed,"content":data["content"].take()}]});
        }
        _ => {}
    }
    Ok(())
}
