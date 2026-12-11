//! Readable message projection for Bonsai's native v4 history.
//!
//! Contract: earendil-works/pi@f29ea3deb298280b, packages/ai/src/types.ts
//! and packages/agent/src/harness/session/types.ts. V4 stores inline images
//! in model messages. Keep their positions without retaining encoded bytes,
//! opaque signatures, or unrelated fields from the model envelope.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::connectors::pi_wire::attachments;
use crate::types::NormalizedConversation;

/// V4's compact projection feeds the shared Pi tree reader. Attachment
/// descriptors stay separate until that reader has established entry identity
/// and branch membership; their indices refer to the original content array.
#[derive(Default)]
pub(super) struct Projection {
    images: HashMap<String, Value>,
}

impl Projection {
    pub(super) fn message(&mut self, id: &str, raw: &Value) -> Value {
        let mut message = super::project(
            raw,
            &[
                "role",
                "model",
                "provider",
                "api",
                "timestamp",
                "usage",
                "stopReason",
                "toolName",
                "toolCallId",
                "isError",
                "command",
                "output",
                "exitCode",
                "excludeFromContext",
                "customType",
                "summary",
            ],
        );
        let Some(content) = raw.get("content") else {
            return message;
        };
        if let Some(text) = content.as_str() {
            message["content"] = text.into();
            return message;
        }
        let Some(blocks) = content.as_array() else {
            return message;
        };

        // Shared Pi validation bounds MIME labels and never copies image
        // bytes. Native v4 images are inline; SQLite blob references belong
        // to a different storage format and are not admitted here.
        let mut provenance = Map::new();
        attachments::annotate(Some(content), &mut provenance);
        let mut images = match provenance.remove("attachments") {
            Some(Value::Array(images)) => images,
            _ => Vec::new(),
        };
        images.retain(|image| image["type"] == "image" && image.get("storage").is_none());
        let mut descriptors = images.iter().peekable();
        message["content"] = Value::Array(
            blocks
                .iter()
                .enumerate()
                .filter_map(|(index, block)| {
                    Some(match block["type"].as_str()? {
                        "text" => super::project(block, &["type", "text"]),
                        "thinking" => super::project(block, &["type", "thinking"]),
                        "toolCall" => super::project(block, &["type", "id", "name", "arguments"]),
                        "image" => {
                            let descriptor = descriptors.next_if(|descriptor| {
                                descriptor["content_index"].as_u64() == u64::try_from(index).ok()
                            })?;
                            let mime = descriptor["mimeType"].as_str()?;
                            json!({"type":"text", "text":format!("[image: {mime}]")})
                        }
                        _ => return None,
                    })
                })
                .collect(),
        );
        if !images.is_empty() {
            self.images.insert(id.to_owned(), Value::Array(images));
        }
        message
    }

    pub(super) fn annotate(&mut self, conversation: &mut NormalizedConversation) {
        for message in &mut conversation.messages {
            let Some(id) = message.extra["cass"]["entry_id"].as_str() else {
                continue;
            };
            if let Some(images) = self.images.remove(id) {
                message.extra["cass"]["attachments"] = images;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_projection_drops_payloads_but_retains_readable_native_fields() {
        let payload = "PRIVATE_IMAGE_BYTES".repeat(100_000);
        let raw = json!({
            "role":"assistant", "model":"vision-model", "provider":"custom-provider",
            "usage":{"input":12,"output":4}, "stopReason":"toolUse",
            "providerMetadata":{"private":"PRIVATE_ENVELOPE"},
            "content":[
                {"type":"text","text":"Looking at the image","signature":"PRIVATE_SIGNATURE"},
                {"type":"image","mimeType":"image/png","data":payload},
                {"type":"thinking","thinking":"Visible reasoning","thinkingSignature":"PRIVATE_SIGNATURE"},
                {"type":"toolCall","id":"call-1","name":"screenshot","arguments":{"window":"editor"},"thoughtSignature":"PRIVATE_SIGNATURE"}
            ]
        });
        let mut projection = Projection::default();
        let message = projection.message("entry-1", &raw);
        assert_eq!(message["model"], "vision-model");
        assert_eq!(message["provider"], "custom-provider");
        assert_eq!(message["usage"], raw["usage"]);
        assert_eq!(
            message["content"][1],
            json!({"type":"text","text":"[image: image/png]"})
        );
        assert_eq!(message["content"][2]["thinking"], "Visible reasoning");
        assert_eq!(
            message["content"][3]["arguments"],
            raw["content"][3]["arguments"]
        );
        assert_eq!(
            projection.images["entry-1"],
            json!([
                {"type":"image","mimeType":"image/png","content_index":1}
            ])
        );
        let serialized = serde_json::to_string(&message).unwrap();
        assert!(serialized.len() < 1_024);
        assert!(!serialized.contains("PRIVATE_"));
        assert!(
            !projection.images["entry-1"]
                .to_string()
                .contains("PRIVATE_")
        );
    }

    #[test]
    fn descriptors_keep_original_positions_across_omitted_blocks() {
        let raw = json!({"role":"user", "content":[
            {"type":"unsupported", "text":"Hidden block"},
            {"type":"image", "mimeType":"image/png", "data":""},
            {"type":"image", "mimeType":"image/png", "data":"IMAGE_ONE"},
            {"type":"text", "text":"Compare"},
            {"type":"image", "mimeType":"image/jpeg", "data":"IMAGE_TWO"}
        ]});
        let mut projection = Projection::default();
        let message = projection.message("entry-2", &raw);
        assert_eq!(
            message["content"],
            json!([
                {"type":"text","text":"[image: image/png]"},
                {"type":"text","text":"Compare"},
                {"type":"text","text":"[image: image/jpeg]"}
            ])
        );
        assert_eq!(
            projection.images["entry-2"],
            json!([
                {"type":"image","mimeType":"image/png","content_index":2},
                {"type":"image","mimeType":"image/jpeg","content_index":4}
            ])
        );
    }

    #[test]
    fn invalid_images_and_foreign_storage_references_do_not_invent_content() {
        let raw = json!({"role":"user", "content":[
            {"type":"image","mimeType":"image/png","data":" \n "},
            {"type":"image","mimeType":"image/png\nPRIVATE_LABEL","data":"IMAGE"},
            {"type":"image","mimeType":"text/plain","data":"IMAGE"},
            {"type":"image","mimeType":"image/png","data":{"$piBlob":format!("sha256:{}", "a".repeat(64)),"sizeBytes":5,"encoding":"base64"}},
            {"type":"image","url":"data:image/png;base64,PRIVATE_IMAGE"}
        ]});
        let mut projection = Projection::default();
        let message = projection.message("entry-3", &raw);
        assert!(message["content"].as_array().unwrap().is_empty());
        assert!(projection.images.is_empty());
    }
}
