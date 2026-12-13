//! Gemini `PartListUnion` media are searchable without hydrating their bodies.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, GeminiConnector, NormalizedConversation, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::json;

fn scan(file: &Path) -> NormalizedConversation {
    let roots = vec![ScanRoot::local(file.to_path_buf())];
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let mut rows = Vec::new();
    let mut completed = Vec::new();
    GeminiConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    completed.push(done.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |row| {
                rows.push(row);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, [file.to_path_buf()]);
    assert_eq!(rows.len(), 1);
    let row = rows.remove(0);
    let encoded = serde_json::to_string(&row).unwrap();
    for hidden in ["PRIVATE", "inlineData", "fileUri", "data:image/"] {
        assert!(!encoded.contains(hidden), "leaked {hidden}");
    }
    row
}

#[test]
fn image_only_jsonl_keeps_the_final_version_and_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let chats = temp.path().join("chats");
    fs::create_dir(&chats).unwrap();
    let file = chats.join("session-image.jsonl");
    let records = [
        json!({"kind":"main", "sessionId":"photos", "projectHash":"project"}),
        json!({"id":"u1","type":"user","timestamp":"2026-01-01T00:00:00Z",
               "content":"PRIVATE superseded input"}),
        json!({"$patch":{"id":"u1","content":[
            {"inlineData":{"mimeType":"image/png","data":"PRIVATE"}},
            {"fileData":{"mimeType":"image/jpeg","fileUri":"gs://PRIVATE"}}
        ]}}),
    ];
    fs::write(&file, records.map(|v| v.to_string()).join("\n")).unwrap();
    let row = scan(&file);
    assert_eq!(row.external_id.as_deref(), Some("photos"));
    assert_eq!(row.title.as_deref(), Some("[image: image/png]"));
    assert_eq!(row.messages.len(), 1);
    let prompt = &row.messages[0];
    assert_eq!(prompt.role, "user");
    assert_eq!(prompt.created_at, Some(1_767_225_600_000));
    assert_eq!(prompt.content, "[image: image/png]\n[image: image/jpeg]");
    assert_eq!(prompt.extra["id"], "u1");
    assert_eq!(
        prompt.extra["cass"]["attachments"],
        json!([
            {"type":"image","mimeType":"image/png","content_index":0},
            {"type":"image","mimeType":"image/jpeg","content_index":1}
        ])
    );
}

#[test]
fn exported_media_respects_display_content_and_preserves_usage_and_calls() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("export.json");
    let export = json!({
        "sessionId":"exported", "projectHash":"a".repeat(64),
        "startTime":"2026-01-01T00:00:00Z", "lastUpdated":"2026-01-01T00:00:05Z",
        "messages":[
            {"id":"u1","type":"user","displayContent":"Summarize @video","content":[
                {"text":"PRIVATE expanded context"},
                {"fileData":{"fileUri":"file:///PRIVATE","mimeType":"video/mp4"}}
            ]},
            {"id":"a1","type":"gemini","model":"gemini-2.5-pro","tokens":{"input":45,"output":8},
             "content":{"inlineData":{"data":"PRIVATE","mimeType":"audio/wav"}}},
            {"id":"u2","type":"user","content":[
                {"functionResponse":{"id":"hidden","name":"lookup","response":{"output":"PRIVATE"}}},
                {"text":"PRIVATE expansion"}
            ],"displayContent":[{"fileData":{"fileUri":"gs://PRIVATE","mimeType":"application/pdf"}}]},
            {"id":"a2","type":"model","content":[
                {"inlineData":{"data":"PRIVATE","mimeType":"image/png"}},
                {"functionCall":{"id":"r","name":"read_file","args":{"path":"note.txt"}}}
            ]},
            {"id":"r1","type":"user","content":[
                {"functionResponse":{"id":"r","name":"read_file","response":{"output":"done"},
                    "parts":[{"inlineData":{"data":"PRIVATE","mimeType":"image/png"}}]}}
            ]}
        ]
    });
    fs::write(&file, export.to_string()).unwrap();
    let row = scan(&file);
    assert_eq!(row.metadata["format"], "session-export");
    assert_eq!(row.title.as_deref(), Some("Summarize @video"));
    let m = row.messages;
    assert_eq!(m.len(), 5);
    assert_eq!(m[0].content, "Summarize @video");
    assert!(m[0].extra.pointer("/cass/attachments").is_none());
    assert_eq!(m[1].content, "[audio: audio/wav]");
    assert_eq!(m[1].role, "assistant");
    assert_eq!(m[1].extra["model"], "gemini-2.5-pro");
    assert_eq!(m[1].extra["tokens"], json!({"input":45,"output":8}));
    assert_eq!(m[2].role, "user");
    assert_eq!(m[2].content, "[document: application/pdf]");
    assert_eq!(m[3].invocations[0].name, "read_file");
    assert_eq!(m[3].extra["cass"]["tool_call_count"], 1);
    assert_eq!(m[4].role, "tool");
    assert!(m[4].content.contains("done"));
    assert_eq!(m[4].extra["cass"]["referenced_tool_call_ids"], json!(["r"]));
}

#[test]
fn mixed_turns_keep_authored_text_without_projecting_unrelated_or_malformed_media() {
    let temp = tempfile::tempdir().unwrap();
    let chats = temp.path().join("chats");
    fs::create_dir(&chats).unwrap();
    let file = chats.join("session-mixed.json");
    let session = json!({"sessionId":"media","messages":[
        {"type":"user","content":[{"inlineData":{"mimeType":"image/png","data":" "}}]},
        {"type":"user","content":[{"fileData":{"mimeType":"audio/wav","fileUri":null}}]},
        {"type":"model","content":[{"thought":true,"inlineData":{"mimeType":"image/png","data":"PRIVATE"}}]},
        {"type":"user","content":[{"fileData":{"mimeType":"image/PRIVATE;bad","fileUri":"PRIVATE"}}]},
        {"type":"info","content":[{"inlineData":{"mimeType":"image/png","data":"PRIVATE"}}]},
        {"type":"user","content":[{"text":"Which frame?"},{"fileData":{"fileUri":"PRIVATE","mimeType":"video/mp4"}}],
            "attachments":[{"uri":"PRIVATE"}],"internal":"PRIVATE"},
        {"type":"user","content":[{"text":"Photo"},{"type":"image_url","url":"data:image/png;base64,PRIVATE"}]}
    ]});
    fs::write(&file, session.to_string()).unwrap();
    let row = scan(&file);
    assert_eq!(row.messages.len(), 2);
    assert_eq!(row.messages[0].content, "Which frame?");
    let attachment = &row.messages[0].extra["cass"]["attachments"][0];
    assert_eq!(attachment["type"], "video");
    assert_eq!(attachment["content_index"], 1);
    assert_eq!(row.messages[1].content, "Photo");
    assert_eq!(row.messages[1].idx, 1);
}
