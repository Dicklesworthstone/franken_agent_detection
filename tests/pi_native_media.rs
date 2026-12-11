//! Native audio/video messages must survive even without accompanying text.
//! Producer: Dicklesworthstone/pi_agent_rust@b44e22039aeb164cf0da8dabd03d9308544d2d30,
//! src/model.rs (`MediaContent`, `content_block_media_roundtrip_and_wire_shape`)
//! and src/session/attachments.rs (`BlobRef`, `is_attachment`,
//! `real_save_append_rewrite_deduplicates_images_video_and_audio`).
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::pi_wire::flatten_message_content;
use franken_agent_detection::token_extraction::TokenDataSource;
use franken_agent_detection::{
    Connector, NormalizedConversation, PiAgentConnector, PiDurableConnector, ScanContext, ScanRoot,
    SourceScanHooks, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const PAYLOAD: &str = "OPAQUE_MEDIA_BYTES_NEVER_SEARCHABLE";
const DIGEST: &str = "sha256:4f772cad45a568461aeb93ed8e3451422e5ba92d94c01a3355cb02e75c4b387e";

fn blob(encoding: &str) -> Value {
    json!({"$piBlob":DIGEST, "sizeBytes":70_000, "encoding":encoding})
}

fn media(mime: &str, name: Option<&str>, data: Value) -> Value {
    let mut value = json!({"type":"media", "mimeType":mime, "data":data});
    if let Some(name) = name {
        value["name"] = name.into();
    }
    value
}

fn header() -> Value {
    json!({"type":"session", "version":3,
        "id":"129360b9-2ec8-4438-af01-9ed2bc0cdf72", "cwd":"/work/media",
        "provider":"openai", "modelId":"media-model",
        "timestamp":"2026-12-01T10:00:00Z"})
}

fn entry(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
    json!({"type":"message", "id":id, "parentId":parent,
        "timestamp":"2026-12-01T10:00:01Z",
        "message":{"role":role, "content":content}})
}

fn fixture(root: &Path, records: &[Value]) -> PathBuf {
    let path = root.join(".pi/agent/sessions/project/2026-12-01T10-00-00_media.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    fs::write(&path, text).unwrap();
    path
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.with_file_name("unselected-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn assert_delivery(connector: &dyn Connector, path: &Path) -> NormalizedConversation {
    let before = fs::read(path).unwrap();
    let ctx = context(path);
    let mut collected = connector.scan(&ctx).unwrap();
    assert_eq!(collected.len(), 1);
    let expected = serde_json::to_value(&collected).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(serde_json::to_value(&streamed).unwrap(), expected);
    let mut bounded = Vec::new();
    let mut completed = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    assert_eq!(receipt.conversations_emitted, 1);
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(serde_json::to_value(&bounded).unwrap(), expected);
    assert_eq!(
        completed,
        usize::from(connector.supports_source_boundaries())
    );
    assert_eq!(fs::read(path).unwrap(), before);
    collected.remove(0)
}

#[test]
fn audio_and_video_only_sessions_survive_inline_and_blob_storage_for_native_roles() {
    for role in ["user", "assistant", "toolResult"] {
        for mime in ["audio/wav", "video/mp4"] {
            for data in [json!(PAYLOAD), blob("base64"), blob("base64NoPad")] {
                let external = data.is_object();
                let temp = tempfile::tempdir().unwrap();
                let rows = [
                    header(),
                    entry("media", None, role, json!([media(mime, None, data)])),
                ];
                let path = fixture(temp.path(), &rows);
                let conversation = assert_delivery(&PiAgentConnector::new(), &path);
                assert_eq!(conversation.messages.len(), 1);
                let message = &conversation.messages[0];
                assert_eq!(message.content, format!("[media: {mime}]"));
                assert_eq!(
                    message.role,
                    if role == "toolResult" { "tool" } else { role }
                );
                assert_eq!(message.extra["cass"]["entry_id"], "media");
                assert_eq!(message.extra["cass"]["in_active_context"], true);
                let descriptor = &message.extra["cass"]["attachments"][0];
                assert_eq!(descriptor["type"], "media");
                assert_eq!(descriptor["mimeType"], mime);
                assert_eq!(descriptor["content_index"], 0);
                assert!(descriptor.get("data").is_none());
                if external {
                    assert_eq!(descriptor["storage"], "pi_blob");
                    assert_eq!(descriptor["digest"], DIGEST);
                    assert_eq!(descriptor["size_bytes"], 70_000);
                } else {
                    assert!(descriptor.get("storage").is_none());
                }
                assert!(!message.content.contains(PAYLOAD));
                assert!(!message.extra["cass"].to_string().contains(PAYLOAD));
                assert_eq!(message.extra["message"], rows[1]["message"]);
                // References remain descriptors. Missing sidecars must not be
                // read, hydrated, created, or silently represented as verified.
                assert!(!path.with_extension("jsonl.blobs").exists());
            }
        }
    }
}

#[test]
fn mixed_media_history_keeps_text_tool_identity_branch_state_and_billed_usage() {
    let mut assistant = entry(
        "assistant",
        Some("prompt"),
        "assistant",
        json!([
            media("video/mp4", Some("answer.mp4"), blob("base64")),
            {"type":"toolCall", "id":"listen-1", "name":"read_media", "arguments":{}}
        ]),
    );
    assistant["message"]["usage"] = json!({"input":12,"output":4,"cacheRead":3,"cacheWrite":1});
    let mut result = entry(
        "result",
        Some("assistant"),
        "toolResult",
        json!([media("audio/wav", Some("sample.wav"), blob("base64NoPad"))]),
    );
    result["message"]["toolName"] = "read_media".into();
    result["message"]["toolCallId"] = "listen-1".into();
    result["message"]["isError"] = false.into();
    let rows = [
        header(),
        entry(
            "prompt",
            None,
            "user",
            json!([media("audio/mpeg", Some("question.mp3"), json!(PAYLOAD))]),
        ),
        assistant,
        result,
        entry(
            "abandoned",
            Some("prompt"),
            "user",
            json!([media("video/webm", None, json!(PAYLOAD))]),
        ),
        entry(
            "followup",
            Some("result"),
            "user",
            json!([
                {"type":"text", "text":"Compare this recording"},
                media("Audio/Ogg", Some("clip.ogg"), json!(PAYLOAD)),
                {"type":"text", "text":"with the screenshot"},
                {"type":"image", "mimeType":"image/png", "data":PAYLOAD}
            ]),
        ),
    ];
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), &rows);
    let conversation = assert_delivery(&PiAgentConnector::new(), &path);
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(
        conversation.title.as_deref(),
        Some("[media: question.mp3 (audio/mpeg)]")
    );
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "followup");
    assert_eq!(conversation.metadata["tree"]["off_branch_message_count"], 1);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.extra["cass"]["on_active_branch"], index != 3);
        assert_eq!(message.extra["cass"]["in_active_context"], index != 3);
        assert!(!message.content.contains(PAYLOAD));
        assert!(!message.extra["cass"].to_string().contains(PAYLOAD));
    }
    let assistant = &conversation.messages[1];
    assert_eq!(
        assistant.content,
        "[media: answer.mp4 (video/mp4)]\n[Tool: read_media]"
    );
    assert_eq!(assistant.author.as_deref(), Some("media-model"));
    assert_eq!(assistant.invocations.len(), 1);
    assert_eq!(
        assistant.invocations[0].call_id.as_deref(),
        Some("listen-1")
    );
    let usage = extract_tokens_for_agent(
        "pi_agent",
        &assistant.extra,
        &assistant.content,
        &assistant.role,
    );
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(20));
    let result = &conversation.messages[2];
    assert_eq!(result.role, "tool");
    assert_eq!(result.extra["message"]["toolName"], "read_media");
    assert_eq!(result.extra["message"]["toolCallId"], "listen-1");
    assert!(result.invocations.is_empty());
    let followup = &conversation.messages[4];
    assert_eq!(
        followup.content,
        "Compare this recording\n[media: clip.ogg (Audio/Ogg)]\nwith the screenshot\n[image: image/png]"
    );
    assert_eq!(
        followup.extra["cass"]["attachments"],
        json!([
            {"type":"media","mimeType":"Audio/Ogg","name":"clip.ogg","content_index":1},
            {"type":"image","mimeType":"image/png","content_index":3}
        ])
    );
}

#[test]
fn extension_messages_keep_inline_and_referenced_media() {
    let rows = [
        header(),
        json!({"type":"custom_message", "id":"extension", "parentId":null,
            "customType":"audio-preview", "display":true,
            "content":[media("audio/wav", Some("preview.wav"), blob("base64"))]}),
        entry(
            "custom",
            Some("extension"),
            "custom",
            json!([media("video/mp4", Some("preview.mp4"), json!(PAYLOAD))]),
        ),
    ];
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), &rows);
    let conversation = assert_delivery(&PiAgentConnector::new(), &path);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(
        conversation.messages[0].content,
        "[media: preview.wav (audio/wav)]"
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["custom_type"],
        "audio-preview"
    );
    assert_eq!(conversation.messages[0].extra["cass"]["display"], true);
    assert_eq!(
        conversation.messages[1].content,
        "[media: preview.mp4 (video/mp4)]"
    );
    for message in &conversation.messages {
        assert_eq!(message.role, "user");
        assert_eq!(message.extra["cass"]["source_role"], "custom");
        assert_eq!(
            message.extra["cass"]["attachments"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn names_are_optional_printable_and_bounded_in_text_and_metadata() {
    let long_name = "🦀".repeat(200);
    let rows = [
        header(),
        entry(
            "named",
            None,
            "user",
            json!([
                media("video/mp4", Some("  clip\u{001b}[31m\u{202e}.mp4\n"), json!(PAYLOAD)),
                media("audio/wav", Some(&long_name), blob("base64")),
                media("audio/ogg", Some(" \u{001b}\u{200f}\u{2066}\n "), json!(PAYLOAD)),
                {"type":"media", "mimeType":"audio/mpeg", "name":null, "data":PAYLOAD}
            ]),
        ),
    ];
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), &rows);
    let conversation = assert_delivery(&PiAgentConnector::new(), &path);
    let message = &conversation.messages[0];
    let short_name = "🦀".repeat(120);
    assert_eq!(
        message.content,
        format!(
            "[media: clip[31m.mp4 (video/mp4)]\n[media: {short_name} (audio/wav)]\n[media: audio/ogg]\n[media: audio/mpeg]"
        )
    );
    let descriptors = message.extra["cass"]["attachments"].as_array().unwrap();
    assert_eq!(descriptors.len(), 4);
    assert_eq!(descriptors[0]["name"], "clip[31m.mp4");
    assert_eq!(descriptors[1]["name"], short_name);
    assert!(descriptors[2].get("name").is_none());
    assert!(descriptors[3].get("name").is_none());
    assert!(!message.extra["cass"].to_string().contains(PAYLOAD));
}

#[test]
fn malformed_media_cannot_invent_turns_or_hide_valid_neighboring_text() {
    let invalid = json!([
        {"type":"media"},
        {"type":"media","mimeType":"audio/wav","data":" \n "},
        {"type":"media","mimeType":"audio/wav","data":null},
        {"type":"media","mimeType":"audio/wav","data":42},
        {"type":"media","mimeType":"audio/wav","data":[]},
        {"type":"media","mimeType":"audio/wav","data":PAYLOAD,"name":false},
        {"type":"media","mimeType":"text/plain","data":PAYLOAD},
        {"type":"media","mimeType":"image/png","data":PAYLOAD},
        {"type":"media","mimeType":"video/","data":PAYLOAD},
        {"type":"media","mimeType":"audio/wav\nPRIVATE_LABEL","data":PAYLOAD},
        {"type":"media","mimeType":format!("audio/{}", "x".repeat(256)),"data":PAYLOAD},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":DIGEST}},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":DIGEST,"sizeBytes":0,"encoding":"base64"}},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":DIGEST,"sizeBytes":67_108_865,"encoding":"base64"}},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":DIGEST,"sizeBytes":70_000,"encoding":"unknown"}},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":"sha256:invalid","sizeBytes":70_000,"encoding":"base64"}},
        {"type":"media","mimeType":"audio/wav","data":{"$piBlob":DIGEST,"sizeBytes":70_000,"encoding":"base64","path":"private.wav"}}
    ]);
    assert!(flatten_message_content(&invalid).is_empty());
    let mut mixed = invalid.as_array().unwrap().clone();
    mixed.insert(1, json!({"type":"text","text":"A valid transcript"}));
    mixed.push(json!({"type":"text","text":"still survives"}));
    let rows = [
        header(),
        entry("invalid", None, "user", invalid),
        entry("text", Some("invalid"), "user", mixed.into()),
    ];
    let temp = tempfile::tempdir().unwrap();
    let path = fixture(temp.path(), &rows);
    let conversation = assert_delivery(&PiAgentConnector::new(), &path);
    assert_eq!(conversation.messages.len(), 1);
    assert_eq!(
        conversation.messages[0].content,
        "A valid transcript\nstill survives"
    );
    assert!(
        conversation.messages[0].extra["cass"]
            .get("attachments")
            .is_none()
    );
}

#[test]
fn durable_media_only_user_and_tool_messages_share_the_native_projection() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("main.jsonl");
    let commit = json!({"format":1,"type":"commit","seq":1,"writes":[
        {"type":"conversation","value":{"id":1}},
        {"type":"entry","value":{"id":10,"conversationId":1,"kind":"pi.user",
            "model":[{"role":"user","content":[media("audio/wav",None,json!(PAYLOAD))],"timestamp":1_795_867_201_000_i64}]}},
        {"type":"entry","value":{"id":11,"conversationId":1,"kind":"pi.tool_result",
            "model":[{"role":"toolResult","toolName":"read_media","toolCallId":"listen-1",
                "content":[media("video/mp4",Some("result.mp4"),blob("base64"))],"timestamp":1_795_867_202_000_i64}]}}
    ]});
    fs::write(&path, format!("{commit}\n")).unwrap();
    let conversation = assert_delivery(&PiDurableConnector::new(), &path);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[0].content, "[media: audio/wav]");
    let tool = &conversation.messages[1];
    assert_eq!(tool.content, "[media: result.mp4 (video/mp4)]");
    assert_eq!(tool.role, "tool");
    assert_eq!(tool.author.as_deref(), Some("read_media"));
    assert_eq!(tool.extra["message"]["toolCallId"], "listen-1");
    assert_eq!(tool.extra["cass"]["attachments"][0]["storage"], "pi_blob");
    assert!(!tool.content.contains(PAYLOAD));
}
