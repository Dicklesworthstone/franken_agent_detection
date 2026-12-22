//! Native attachment-only turns must survive without retaining image or file bytes.
#![cfg(feature = "grok-sqlite")]

#[path = "support/grok_agent_host_fixture.rs"]
mod fixture;

use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, GrokConnector, NormalizedConversation, ScanContext, ScanRoot,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn context(home: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(home.to_path_buf())],
        None,
    )
}

fn conversation(messages: &[Value]) -> NormalizedConversation {
    let home = tempfile::tempdir().unwrap();
    fixture::write_session(home.path(), fixture::SESSION, None, messages);
    let mut conversations = GrokConnector::new().scan(&context(home.path())).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.remove(0)
}

#[test]
fn attachment_only_turns_retain_session_identity_roles_and_attribution() {
    let output = conversation(&[
        json!({"role":"user", "id":"image-prompt", "content":[
            {"type":"image", "image":"PRIVATE_INLINE_IMAGE", "mimeType":"image/png"}
        ]}),
        json!({"role":"assistant", "id":"file-reply", "model":"recorded-model",
            "provider":"recorded-provider", "content":[
                {"type":"file", "data":"PRIVATE_INLINE_FILE", "mimeType":"application/pdf",
                    "filename":"report.pdf", "providerOptions":{"private":"PRIVATE_OPTIONS"}}
            ]
        }),
    ]);
    assert_eq!(output.external_id.as_deref(), Some(fixture::SESSION));
    assert_eq!(output.workspace.as_deref(), Some(Path::new("/work/demo")));
    assert_eq!(output.metadata["history_complete"], false);
    assert_eq!(output.messages.len(), 2);
    assert_eq!(output.title.as_deref(), Some("[image: image/png]"));
    assert_eq!(output.messages[0].role, "user");
    assert_eq!(output.messages[0].content, "[image: image/png]");
    assert_eq!(output.messages[0].extra["grok_message_id"], "image-prompt");
    assert_eq!(
        output.messages[0].extra["cass"]["attachments"],
        json!([{"type":"image", "mimeType":"image/png", "content_index":0}])
    );
    let reply = &output.messages[1];
    assert_eq!(reply.role, "assistant");
    assert_eq!(reply.content, "[file: report.pdf (application/pdf)]");
    assert_eq!(reply.extra["grok_message_id"], "file-reply");
    assert_eq!(
        reply.extra["cass"]["attachments"],
        json!([{"type":"file", "mimeType":"application/pdf", "filename":"report.pdf", "content_index":0}])
    );
    let usage = extract_tokens_for_agent("grok", &reply.extra, &reply.content, &reply.role);
    assert_eq!(usage.model_name.as_deref(), Some("recorded-model"));
    assert_eq!(usage.provider.as_deref(), Some("recorded-provider"));
    for (index, message) in output.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert!(message.invocations.is_empty());
    }
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn mixed_parts_keep_original_order_content_indexes_and_tool_links() {
    let output = conversation(&[
        json!({"role":"user", "id":"mixed-prompt", "content":[
            {"type":"text", "text":"Before attachment"},
            {"type":"image", "image":"PRIVATE_IMAGE", "mimeType":"image/jpeg"},
            {"type":"text", "text":"<system_reminder>PRIVATE_HARNESS</system_reminder>"},
            {"type":"text", "text":"<timestamp>Monday, Jan 13, 2025, 9:15 AM (UTC+0)</timestamp>\n<user_query>Inspect this image</user_query>"},
            {"type":"file", "data":"PRIVATE_FILE", "mimeType":"text/plain", "filename":"notes.txt"},
            {"type":"text", "text":"After attachment"}
        ]}),
        json!({"role":"assistant", "id":"mixed-reply", "content":[
            {"type":"reasoning", "text":"Inspect the captured output"},
            {"type":"tool-call", "toolName":"capture", "toolCallId":"capture-1", "args":{"page":"home"}},
            {"type":"file", "data":"PRIVATE_OUTPUT", "mimeType":"text/plain", "filename":"report.txt"},
            {"type":"redacted-reasoning", "data":"PRIVATE_REDACTED_REASONING"},
            {"type":"text", "text":"Inspection complete"}
        ]}),
        json!({"role":"tool", "id":"capture-result", "content":[
            {"type":"tool-result", "toolName":"capture", "toolCallId":"capture-1",
                "result":{"type":"image", "data":"PRIVATE_RESULT_IMAGE"}}
        ]}),
    ]);
    let text: Vec<_> = output
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        text,
        [
            "Before attachment",
            "[image: image/jpeg]",
            "Inspect this image",
            "[file: notes.txt (text/plain)]",
            "After attachment",
            "Inspect the captured output",
            "[Tool: capture]",
            "[file: report.txt (text/plain)]",
            "Inspection complete",
            "",
        ]
    );
    assert_eq!(output.title.as_deref(), Some("Before attachment"));
    assert!(output.messages[2].created_at.is_some());
    for (message, content_index) in [(1, 1), (3, 4), (7, 2)] {
        assert_eq!(
            output.messages[message].extra["cass"]["attachments"][0]["content_index"],
            content_index
        );
    }
    assert_eq!(output.messages[5].author.as_deref(), Some("reasoning"));
    let call = &output.messages[6];
    assert_eq!(call.invocations.len(), 1);
    assert_eq!(call.invocations[0].call_id.as_deref(), Some("capture-1"));
    assert_eq!(call.invocations[0].arguments, Some(json!({"page":"home"})));
    assert_eq!(call.extra["cass"]["tool_call_count"], 1);
    let result = &output.messages[9];
    assert_eq!(result.role, "tool");
    assert_eq!(result.author.as_deref(), Some("capture"));
    assert_eq!(result.extra["tool_call_id"], "capture-1");
    assert_eq!(result.extra["grok_message_id"], "capture-result");
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn attachment_descriptors_bound_metadata_and_never_copy_payload_or_url_fields() {
    let filename = format!("\u{202e}\n{}\0", "文".repeat(300));
    let image_payload = "PRIVATE_INLINE_BYTES".repeat(4096);
    let output = conversation(&[json!({"role":"user", "content":[
        {"type":"image", "image":image_payload, "mimeType":"image/png",
            "filename":"PRIVATE_IMAGE_FILENAME", "providerOptions":{"private":"PRIVATE_OPTIONS"}},
        {"type":"image", "image":"https://example.invalid/PRIVATE_SIGNED_URL",
            "mimeType":"data:image/png;base64,PRIVATE_MIME"},
        {"type":"file", "data":{"type":"Buffer", "data":[0,255,17]},
            "mimeType":format!("application/{}", "x".repeat(300)), "filename":filename,
            "url":"PRIVATE_URL", "source":{"data":"PRIVATE_SOURCE"}},
        {"type":"file", "data":"PRIVATE_FILE", "mimeType":"application/json", "filename":42},
        {"type":"image", "image":{"0":255,"1":216}, "mimeType":"application/octet-stream"},
        {"type":"file", "data":"https://example.invalid/PRIVATE_EXTERNAL_FILE",
            "mimeType":"text/plain", "filename":" read\n\u{202e}me.txt "}
    ]})]);
    assert_eq!(output.messages.len(), 6);
    let descriptor = |index: usize| &output.messages[index].extra["cass"]["attachments"][0];
    assert_eq!(
        descriptor(0),
        &json!({"type":"image", "mimeType":"image/png", "content_index":0})
    );
    assert_eq!(descriptor(1), &json!({"type":"image", "content_index":1}));
    assert_eq!(output.messages[1].content, "[image]");
    assert_eq!(descriptor(2)["filename"], "文".repeat(120));
    assert!(descriptor(2).get("mimeType").is_none());
    assert_eq!(descriptor(3)["mimeType"], "application/json");
    assert!(descriptor(3).get("filename").is_none());
    assert_eq!(output.messages[4].content, "[image]");
    assert_eq!(descriptor(5)["filename"], "readme.txt");
    let serialized = serde_json::to_string(&output).unwrap();
    assert!(!serialized.contains("PRIVATE_"));
    assert!(!serialized.contains("example.invalid"));
    assert!(serialized.len() < 5000);
}

#[test]
fn missing_or_empty_native_payloads_do_not_invent_attachment_turns() {
    let output = conversation(&[json!({"role":"assistant", "content":[
        {"type":"text", "text":"Visible reply"},
        {"type":"image"},
        {"type":"image", "image":null},
        {"type":"image", "image":" \n"},
        {"type":"image", "image":{}},
        {"type":"image", "image":[]},
        {"type":"file", "data":false},
        {"type":"file", "mimeType":"text/plain", "filename":"not-a-recorded-file"}
    ]})]);
    assert_eq!(output.messages.len(), 1);
    assert_eq!(output.messages[0].content, "Visible reply");
    assert!(output.messages[0].extra.get("cass").is_none());
}

#[test]
fn malformed_text_and_unknown_parts_still_discard_the_source_after_attachments() {
    for (role, invalid, expected) in [
        (
            "user",
            json!({"type":"text", "text":17}),
            "invalid Grok user text part",
        ),
        (
            "assistant",
            json!({"type":"future-part", "payload":"PRIVATE_UNKNOWN"}),
            "unsupported Grok assistant part",
        ),
    ] {
        let home = tempfile::tempdir().unwrap();
        fixture::write_session(
            home.path(),
            fixture::SESSION,
            None,
            &[json!({"role":role, "content":[
                {"type":"image", "image":"PRIVATE_IMAGE", "mimeType":"image/png"},
                invalid
            ]})],
        );
        fixture::create(home.path(), fixture::OTHER, "Healthy sibling");
        let mut delivered = Vec::new();
        let error = GrokConnector::new()
            .scan_with_callback(&context(home.path()), &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains(expected));
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].external_id.as_deref(), Some(fixture::OTHER));
    }
}

#[test]
fn attachment_only_histories_stream_without_changing_native_sources() {
    let home = tempfile::tempdir().unwrap();
    let session = fixture::write_session(
        home.path(),
        fixture::SESSION,
        None,
        &[json!({"role":"user", "content":[
            {"type":"file", "data":"https://example.invalid/unread-attachment",
                "mimeType":"application/pdf", "filename":"design.pdf"}
        ]})],
    );
    let database = session.join("session.sqlite");
    let before = std::fs::read(&database).unwrap();
    let ctx = context(home.path());
    let connector = GrokConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert!(discovered.iter().any(|source| source.source_path == database));
    let collected = connector.scan(&ctx).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&streamed).unwrap()
    );
    assert_eq!(streamed.len(), 1);
    assert_eq!(
        streamed[0].messages[0].content,
        "[file: design.pdf (application/pdf)]"
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
}

#[test]
fn attachment_placeholders_do_not_replace_authored_or_explicit_titles() {
    for title in [None, Some("Renamed session")] {
        let home = tempfile::tempdir().unwrap();
        fixture::write_session(
            home.path(),
            fixture::SESSION,
            title,
            &[json!({"role":"user", "content":[
                {"type":"image", "image":"PRIVATE_IMAGE", "mimeType":"image/png"},
                {"type":"text", "text":"<user_query>Describe this diagram</user_query>"}
            ]})],
        );
        let output = GrokConnector::new().scan(&context(home.path())).unwrap();
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].messages[0].content, "[image: image/png]");
        assert_eq!(output[0].messages[1].content, "Describe this diagram");
        assert_eq!(
            output[0].title.as_deref(),
            Some(title.unwrap_or("Describe this diagram"))
        );
    }
}

#[test]
fn empty_files_keep_attachment_only_prompts_without_fabricating_bytes() {
    let output = conversation(&[json!({"role":"user", "content":[
        {"type":"file", "data":"", "mimeType":"text/plain", "filename":"empty.txt"},
        {"type":"file", "data":[], "mimeType":"application/octet-stream"}
    ]})]);
    assert_eq!(output.messages.len(), 2);
    assert_eq!(output.messages[0].content, "[file: empty.txt (text/plain)]");
    assert_eq!(output.messages[1].content, "[file: application/octet-stream]");
    for message in &output.messages {
        assert_eq!(message.role, "user");
        assert_eq!(message.extra["cass"]["attachments"][0]["type"], "file");
        assert!(message.extra["cass"]["attachments"][0].get("data").is_none());
    }
}
