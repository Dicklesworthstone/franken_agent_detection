//! Ordinary tool records may share native rich-text discriminator names.
#![cfg(feature = "grok-sqlite")]

#[path = "support/grok_agent_host_fixture.rs"]
mod fixture;

use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, GrokConnector, NormalizedConversation, ScanContext, ScanRoot,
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
fn text_named_result_records_keep_their_payload_and_metadata() {
    let records = [
        json!({"type":"text", "value":"structured result"}),
        json!({"type":"input_text", "value":{"found":true}}),
        json!({"type":"output_text", "value":false}),
        json!({"type":"text", "text":"body", "record_id":42}),
        json!({"type":"input_text", "text":0, "record_id":43}),
        json!({"type":"output_text", "text":null, "record_id":44}),
    ];
    let parts: Vec<_> = records
        .iter()
        .map(|record| json!({"type":"tool-result", "result":record}))
        .collect();
    let output = conversation(&[json!({"role":"tool", "content":parts})]);
    let restored: Vec<Value> = output
        .messages
        .iter()
        .map(|message| serde_json::from_str(&message.content).unwrap())
        .collect();
    assert_eq!(restored, records);
}

#[test]
fn text_named_record_arrays_keep_their_structure_while_removing_nested_media() {
    let output = conversation(&[json!({"role":"tool", "content":[{
        "type":"tool-result", "result":[
            {"type":"text", "text":"body", "record_id":42},
            {"type":"input_text", "value":"structured result"},
            {"type":"output_text", "text":"output", "preview":{
                "type":"image", "data":"PRIVATE_PREVIEW"
            }},
            {"type":"text", "text":"neighboring text part"},
            {"type":"image", "data":"PRIVATE_IMAGE"}
        ]
    }]})]);
    let restored: Value = serde_json::from_str(&output.messages[0].content).unwrap();
    assert_eq!(
        restored,
        json!([
            {"type":"text", "text":"body", "record_id":42},
            {"type":"input_text", "value":"structured result"},
            {"type":"output_text", "text":"output"},
            {"type":"text", "text":"neighboring text part"}
        ])
    );
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn native_text_objects_and_experimental_fallback_stay_readable() {
    let output = conversation(&[json!({"role":"tool", "content":[
        {"type":"tool-result", "result":{"type":"text", "text":"first"}},
        {"type":"tool-result", "result":{"type":"input_text", "text":"second"}},
        {"type":"tool-result", "result":{"type":"output_text", "text":"third"},
            "experimental_content":[{"type":"text", "text":"third"}]},
        {"type":"tool-result", "result":null,
            "experimental_content":{"type":"text", "text":"fallback"}}
    ]})]);
    let text: Vec<_> = output
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(text, ["first", "second", "third", "fallback"]);
}

#[test]
fn malformed_native_shapes_still_reject_the_entire_selected_conversation() {
    for malformed in [
        json!({"type":"text"}),
        json!({"type":"input_text", "text":false}),
        json!({"type":"output_text", "text":17}),
    ] {
        let home = tempfile::tempdir().unwrap();
        fixture::write_session(
            home.path(),
            fixture::SESSION,
            None,
            &[
                json!({"role":"assistant", "content":"Do not emit partial history"}),
                json!({"role":"tool", "content":[{
                    "type":"tool-result", "result":[
                        {"type":"image", "data":"PRIVATE_IMAGE"},
                        malformed
                    ]
                }]}),
            ],
        );
        let mut delivered = 0;
        let error = GrokConnector::new()
            .scan_with_callback(&context(home.path()), &mut |_| {
                delivered += 1;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, 0);
        assert!(format!("{error:#}").contains("invalid Grok tool result text part"));
    }
}
