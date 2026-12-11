//! Native Pi images are turns even when there is no accompanying text.
//! `ImageContent`: earendil-works/pi@c4c99adbc7e6b61546c921d7a2a41b74db125555,
//! packages/ai/src/types.ts. SQLite references: `pi_agent_rust`
//! e48fb1079fe2bc0d283092f76eac3f657be5a2b4, src/session_sqlite/attachments.rs.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::pi_wire::flatten_message_content;
use franken_agent_detection::token_extraction::TokenDataSource;
use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, PiAgentConnector, PiDurableConnector,
    ScanContext, ScanRoot, SourceScanHooks, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const PAYLOAD: &str = "OPAQUE_IMAGE_BYTES_NEVER_SEARCHABLE";
const DIGEST: &str = "sha256:4f772cad45a568461aeb93ed8e3451422e5ba92d94c01a3355cb02e75c4b387e";

fn image(mime: &str) -> Value {
    json!({"type":"image", "data":PAYLOAD, "mimeType":mime})
}

#[cfg(feature = "pi-sqlite")]
fn blob() -> Value {
    json!({"$piBlob":DIGEST, "sizeBytes":70_000, "encoding":"base64"})
}

fn entry(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
    json!({"type":"message", "id":id, "parentId":parent,
        "timestamp":"2026-12-01T10:00:01Z",
        "message":{"role":role, "content":content}})
}

fn header() -> Value {
    json!({"type":"session", "version":3, "id":"image-session",
        "cwd":"/work/images", "provider":"anthropic", "modelId":"initial-model",
        "timestamp":"2026-12-01T10:00:00Z"})
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.with_file_name("unselected-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn connector(slug: &str) -> Box<dyn Connector> {
    match slug {
        "pi_agent" => Box::new(PiAgentConnector::new()),
        "omp" => Box::new(OmpConnector::new()),
        _ => panic!("unexpected provider {slug}"),
    }
}

fn fixture(root: &Path, slug: &str, records: &[Value]) -> PathBuf {
    let marker = if slug == "omp" { ".omp" } else { ".pi" };
    let path = root
        .join(marker)
        .join("agent/sessions/project/2026-12-01T10-00-00_images.jsonl");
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
#[allow(clippy::too_many_lines)]
fn image_only_turns_keep_order_branches_tool_identity_and_exact_assistant_usage() {
    let mut answer = entry(
        "call",
        Some("model"),
        "assistant",
        json!([
            {"type":"toolCall", "id":"screen-1", "name":"screenshot", "arguments":{"window":"editor"}}
        ]),
    );
    answer["message"]["usage"] = json!({"input":12, "output":4, "cacheRead":3, "cacheWrite":1});
    let mut result = entry(
        "result",
        Some("call"),
        "toolResult",
        json!([image("image/png")]),
    );
    result["message"]["toolName"] = "screenshot".into();
    result["message"]["toolCallId"] = "screen-1".into();
    result["message"]["isError"] = false.into();
    let records = vec![
        header(),
        entry("prompt", None, "user", json!([image("image/png")])),
        json!({"type":"model_change", "id":"model", "parentId":"prompt",
            "provider":"openai", "modelId":"vision-model"}),
        answer,
        result,
        entry(
            "abandoned",
            Some("prompt"),
            "user",
            json!([image("image/gif")]),
        ),
        entry(
            "followup",
            Some("result"),
            "user",
            json!([
                {"type":"text", "text":"Compare these images"}, image("image/jpeg"),
                {"type":"text", "text":"Second perspective"}, image("image/webp")
            ]),
        ),
    ];
    for slug in ["pi_agent", "omp"] {
        let temp = tempfile::tempdir().unwrap();
        let path = fixture(temp.path(), slug, &records);
        let conversation = assert_delivery(connector(slug).as_ref(), &path);
        assert_eq!(conversation.messages.len(), 5);
        assert_eq!(conversation.title.as_deref(), Some("[image: image/png]"));
        assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "followup");
        assert_eq!(conversation.metadata["tree"]["off_branch_message_count"], 1);
        assert_eq!(conversation.metadata["model_id"], "vision-model");
        let ids: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| message.extra["cass"]["entry_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["prompt", "call", "result", "abandoned", "followup"]);
        for (index, message) in conversation.messages.iter().enumerate() {
            assert_eq!(message.idx, i64::try_from(index).unwrap());
            assert_eq!(message.extra["cass"]["on_active_branch"], index != 3);
            assert_eq!(message.extra["cass"]["in_active_context"], index != 3);
            assert!(!message.content.contains(PAYLOAD));
            assert!(!message.extra["cass"].to_string().contains(PAYLOAD));
        }
        let prompt = &conversation.messages[0];
        assert_eq!(prompt.role, "user");
        assert_eq!(prompt.content, "[image: image/png]");
        assert_eq!(
            prompt.extra["cass"]["attachments"],
            json!([
                {"type":"image", "mimeType":"image/png", "content_index":0}
            ])
        );
        // Preserve the established raw-extra contract, including the original
        // content, while descriptors and searchable text stay payload-free.
        assert_eq!(prompt.extra["message"], records[1]["message"]);
        let call = &conversation.messages[1];
        assert_eq!(call.author.as_deref(), Some("vision-model"));
        assert_eq!(call.invocations.len(), 1);
        assert_eq!(call.invocations[0].call_id.as_deref(), Some("screen-1"));
        let result = &conversation.messages[2];
        assert_eq!(result.role, "tool");
        assert_eq!(result.content, "[image: image/png]");
        assert_eq!(result.extra["message"]["toolName"], "screenshot");
        assert_eq!(result.extra["message"]["toolCallId"], "screen-1");
        assert_eq!(result.extra["message"]["isError"], false);
        assert!(result.invocations.is_empty());
        assert_eq!(
            conversation.messages[4].content,
            "Compare these images\n[image: image/jpeg]\nSecond perspective\n[image: image/webp]"
        );
        assert_eq!(
            conversation.messages[4].extra["cass"]["attachments"],
            json!([
                {"type":"image", "mimeType":"image/jpeg", "content_index":1},
                {"type":"image", "mimeType":"image/webp", "content_index":3}
            ])
        );
        let usage: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| {
                extract_tokens_for_agent(slug, &message.extra, &message.content, &message.role)
            })
            .collect();
        let billed: Vec<_> = usage
            .iter()
            .filter(|usage| usage.data_source == TokenDataSource::Api)
            .collect();
        assert_eq!(billed.len(), 1);
        assert_eq!(billed[0].total_tokens(), Some(20));
        assert_eq!(billed[0].model_name.as_deref(), Some("vision-model"));
        assert_eq!(billed[0].provider.as_deref(), Some("openai"));
        assert_eq!(
            usage.iter().map(|usage| usage.tool_call_count).sum::<u32>(),
            1
        );
    }
}

#[test]
fn a_session_containing_only_an_image_is_retained() {
    for slug in ["pi_agent", "omp"] {
        for role in ["user", "toolResult"] {
            let temp = tempfile::tempdir().unwrap();
            let rows = [
                header(),
                entry("image", None, role, json!([image("image/png")])),
            ];
            let path = fixture(temp.path(), slug, &rows);
            let conversation = assert_delivery(connector(slug).as_ref(), &path);
            assert_eq!(conversation.messages.len(), 1);
            assert_eq!(conversation.messages[0].content, "[image: image/png]");
            assert_eq!(conversation.messages[0].extra["cass"]["entry_id"], "image");
        }
    }
}

#[test]
fn invalid_or_empty_image_blocks_do_not_invent_turns_or_expose_payloads() {
    let invalid = json!([
        null, false, {"type":"image"},
        {"type":"image", "mimeType":"image/png", "data":""},
        {"type":"image", "mimeType":"image/png", "data":" \n "},
        {"type":"image", "mimeType":"image/png", "data":4},
        {"type":"image", "data":PAYLOAD},
        {"type":"image", "mimeType":"text/plain", "data":PAYLOAD},
        {"type":"image", "mimeType":"image/", "data":PAYLOAD},
        {"type":"image", "mimeType":format!("image/{}", "x".repeat(256)), "data":PAYLOAD},
        {"type":"image", "mimeType":"image/png\nPRIVATE_LABEL", "data":PAYLOAD},
        {"type":"image", "mimeType":"image/png", "data":{"$piBlob":DIGEST}},
        {"type":"image", "mimeType":"image/png", "data":{"$piBlob":DIGEST,"sizeBytes":0,"encoding":"base64"}},
        {"type":"image", "mimeType":"image/png", "data":{"$piBlob":DIGEST,"sizeBytes":70_000,"encoding":"unknown"}},
        {"type":"image", "mimeType":"image/png", "data":{"$piBlob":"sha256:invalid","sizeBytes":70_000,"encoding":"base64"}},
        {"type":"unknown", "mimeType":"image/png", "data":PAYLOAD}
    ]);
    assert!(flatten_message_content(&invalid).is_empty());
    for slug in ["pi_agent", "omp"] {
        let temp = tempfile::tempdir().unwrap();
        let mut billed = entry("billed", Some("invalid"), "assistant", invalid.clone());
        billed["message"]["usage"] = json!({"input":7, "output":0});
        let rows = [
            header(),
            entry("invalid", None, "user", invalid.clone()),
            billed,
        ];
        let path = fixture(temp.path(), slug, &rows);
        let conversation = assert_delivery(connector(slug).as_ref(), &path);
        assert_eq!(conversation.messages.len(), 1);
        assert!(conversation.messages[0].content.is_empty());
        assert_eq!(conversation.messages[0].extra["cass"]["usage_only"], true);
        assert!(
            conversation.messages[0].extra["cass"]
                .get("attachments")
                .is_none()
        );
    }
}

#[test]
fn custom_messages_and_injected_content_keep_their_image_descriptors() {
    for slug in ["pi_agent", "omp"] {
        let temp = tempfile::tempdir().unwrap();
        let rows = [
            header(),
            json!({"type":"custom_message", "id":"extension", "parentId":null,
                "customType":"screenshot", "display":true, "content":[image("image/png")]}),
            entry(
                "custom",
                Some("extension"),
                "custom",
                json!([image("image/jpeg")]),
            ),
        ];
        let path = fixture(temp.path(), slug, &rows);
        let conversation = assert_delivery(connector(slug).as_ref(), &path);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(
            conversation.messages[0].extra["cass"]["source_role"],
            "custom"
        );
        assert_eq!(
            conversation.messages[0].extra["cass"]["custom_type"],
            "screenshot"
        );
        for message in &conversation.messages {
            assert_eq!(message.role, "user");
            assert_eq!(
                message.extra["cass"]["attachments"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
    }
}

#[test]
fn durable_image_only_model_messages_use_the_same_projection() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("main.jsonl");
    let commit = json!({"format":1, "type":"commit", "seq":1, "writes":[
        {"type":"conversation", "value":{"id":1}},
        {"type":"entry", "value":{"id":10,"conversationId":1,"kind":"pi.user",
            "model":[{"role":"user","content":[image("image/png")],"timestamp":1_795_867_201_000_i64}]}},
        {"type":"entry", "value":{"id":11,"conversationId":1,"kind":"pi.tool_result",
            "model":[{"role":"toolResult","toolName":"screenshot","toolCallId":"screen-1",
                "content":[image("image/jpeg")],"timestamp":1_795_867_202_000_i64}]}}
    ]});
    fs::write(&path, format!("{commit}\n")).unwrap();
    let conversation = assert_delivery(&PiDurableConnector::new(), &path);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[0].content, "[image: image/png]");
    let tool = &conversation.messages[1];
    assert_eq!(tool.role, "tool");
    assert_eq!(tool.author.as_deref(), Some("screenshot"));
    assert_eq!(tool.extra["message"]["toolCallId"], "screen-1");
    assert_eq!(
        tool.extra["cass"]["attachments"],
        json!([
            {"type":"image", "mimeType":"image/jpeg", "content_index":0}
        ])
    );
    assert!(!tool.content.contains(PAYLOAD));
}

#[cfg(feature = "pi-sqlite")]
#[test]
fn externalized_images_preserve_sqlite_turns_without_hydrating_blob_payloads() {
    use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
    use frankensqlite::params;

    let temp = tempfile::tempdir().unwrap();
    let path = temp
        .path()
        .join(".pi/agent/sessions/project/2026-12-01T10-00-00_images.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut image = image("image/png");
    image["data"] = blob();
    let rows = [
        entry("prompt", None, "user", json!([image.clone()])),
        entry("result", Some("prompt"), "toolResult", json!([image])),
    ];
    {
        let writer = Connection::open(path.to_str().unwrap()).unwrap();
        writer.execute_batch(
            "CREATE TABLE pi_session_header (id TEXT PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE pi_session_entries (seq INTEGER PRIMARY KEY, json TEXT NOT NULL);
             CREATE TABLE pi_session_blobs (digest TEXT PRIMARY KEY NOT NULL, byte_length INTEGER NOT NULL, data BLOB NOT NULL);"
        ).unwrap();
        writer
            .execute_compat(
                "INSERT INTO pi_session_header (id,json) VALUES (?,?)",
                params!["image-session", header().to_string()],
            )
            .unwrap();
        for (index, row) in rows.iter().enumerate() {
            writer
                .execute_compat(
                    "INSERT INTO pi_session_entries (seq,json) VALUES (?,?)",
                    params![i64::try_from(index).unwrap(), row.to_string()],
                )
                .unwrap();
        }
        let payload = vec![7_u8; 70_000];
        writer
            .execute_compat(
                "INSERT INTO pi_session_blobs (digest,byte_length,data) VALUES (?,?,?)",
                params![DIGEST, 70_000_i64, payload.as_slice()],
            )
            .unwrap();
    }
    let conversation = assert_delivery(&PiAgentConnector::new(), &path);
    assert_eq!(conversation.metadata["storage"], "sqlite");
    assert_eq!(conversation.messages.len(), 2);
    for message in &conversation.messages {
        assert_eq!(message.content, "[image: image/png]");
        assert_eq!(message.extra["message"]["content"][0]["data"], blob());
        assert_eq!(
            message.extra["cass"]["attachments"],
            json!([
                {"type":"image", "mimeType":"image/png", "content_index":0,
                    "storage":"sqlite_blob", "digest":DIGEST, "size_bytes":70_000}
            ])
        );
    }
}
