//! Content projection must retain structured tool results without copying media.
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
fn structured_result_arrays_keep_their_type_fields_and_scalar_values() {
    let array = json!([
        {"type":"success", "output":"Structured result", "exitCode":0},
        {"type":"file", "path":"src/main.rs", "line":42},
        {"values":[false,0,null], "data":"ordinary data"}
    ]);
    let output = conversation(&[json!({"role":"tool", "content":[
        {"type":"tool-result", "toolCallId":"records", "result":array},
        {"type":"tool-result", "toolCallId":"false", "result":false},
        {"type":"tool-result", "toolCallId":"zero", "result":0},
        {"type":"tool-result", "toolCallId":"empty-array", "result":[]},
        {"type":"tool-result", "toolCallId":"empty-object", "result":{}}
    ]})]);
    let values: Vec<Value> = output
        .messages
        .iter()
        .map(|message| serde_json::from_str(&message.content).unwrap())
        .collect();
    assert_eq!(
        values,
        [array, json!(false), json!(0), json!([]), json!({})]
    );
    assert_eq!(output.messages[0].extra["tool_call_id"], "records");
}

#[test]
fn nested_media_is_removed_without_erasing_wrapper_metadata_or_json_structure() {
    let wrapped = json!({
        "content":[
            {"type":"text", "text":"Visible tool result"},
            {"type":"image", "data":"PRIVATE_IMAGE"},
            {"type":"file", "data":"PRIVATE_FILE", "mimeType":"application/pdf"},
            {"type":"audio", "audio":"PRIVATE_AUDIO"},
            {"record":true, "data":"ordinary data"}
        ],
        "preview":{"type":"image", "source":{"type":"base64", "data":"PRIVATE_PREVIEW"}},
        "nested":{
            "parts":[{"type":"image", "image":"PRIVATE_NESTED_IMAGE"},false,0,null],
            "source":{"data":"keep ordinary source data"}
        },
        "success":false,
        "count":0,
        "extra":null
    });
    let output = conversation(&[json!({"role":"tool", "content":[
        {"type":"tool-result", "toolCallId":"wrapped", "result":wrapped}
    ]})]);
    let restored: Value = serde_json::from_str(&output.messages[0].content).unwrap();
    assert_eq!(
        restored,
        json!({
            "content":[
                {"type":"text", "text":"Visible tool result"},
                {"record":true, "data":"ordinary data"}
            ],
            "nested":{
                "parts":[false,0,null],
                "source":{"data":"keep ordinary source data"}
            },
            "success":false,
            "count":0,
            "extra":null
        })
    );
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn native_rich_parts_remain_text_and_experimental_output_is_not_duplicated() {
    let literal = r#"An authored example: {"type":"image","data":"literal text"}"#;
    let output = conversation(&[json!({"role":"tool", "content":[
        {"type":"tool-result", "toolCallId":"rich", "result":[
            {"type":"text", "text":"first"},
            {"type":"image", "data":"PRIVATE_IMAGE"},
            {"type":"input_text", "text":"second"},
            {"type":"audio", "data":"PRIVATE_AUDIO"},
            {"type":"output_text", "text":"third"}
        ], "experimental_content":[{"type":"text", "text":"extra"}]},
        {"type":"tool-result", "toolCallId":"duplicate", "result":"same text", "experimental_content":[{"type":"text", "text":"same text"}]},
        {"type":"tool-result", "toolCallId":"fallback", "result":null, "experimental_content":[{"type":"text", "text":"fallback text"}]},
        {"type":"tool-result", "toolCallId":"literal", "result":literal}
    ]})]);
    let text: Vec<_> = output
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(
        text,
        [
            "first\nsecond\nthird\nextra",
            "same text",
            "fallback text",
            literal
        ]
    );
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn recorded_message_attribution_survives_without_relabeling_other_turns() {
    let output = conversation(&[
        json!({"role":"user", "content":"<system-reminder>Generated notice</system-reminder>"}),
        json!({"role":"user", "content":"Inspect the build"}),
        json!({"role":"assistant", "id":"historical-reply", "model":"historical-model", "provider":"recorded-provider", "providerOptions":{"private":"PRIVATE_PROVIDER_OPTIONS"}, "content":[
            {"type":"reasoning", "text":"Inspect the configuration"},
            {"type":"tool-call", "toolCallId":"skill-1", "toolName":"skill", "args":"{\"name\":\"inspect-build\"}"},
            {"type":"text", "text":"The build configuration is responsible"}
        ]}),
        json!({"role":"assistant", "model":" ", "provider":null, "content":"Reply without attribution"}),
    ]);
    assert_eq!(output.metadata["model"], "grok-4.7");
    assert_eq!(output.title.as_deref(), Some("Inspect the build"));
    assert_eq!(output.messages[0].role, "system");
    for message in &output.messages[2..5] {
        assert_eq!(message.extra["grok_message_id"], "historical-reply");
        assert_eq!(message.extra["model"], "historical-model");
        assert_eq!(message.extra["provider"], "recorded-provider");
        let usage =
            extract_tokens_for_agent("grok", &message.extra, &message.content, &message.role);
        assert_eq!(usage.model_name.as_deref(), Some("historical-model"));
        assert_eq!(usage.provider.as_deref(), Some("recorded-provider"));
    }
    let invocation = &output.messages[3].invocations[0];
    assert_eq!(invocation.name, "inspect-build");
    assert_eq!(invocation.kind, "skill");
    assert_eq!(invocation.arguments, Some(json!({"name":"inspect-build"})));
    let unattributed = output.messages.last().unwrap();
    assert!(unattributed.extra.get("model").is_none());
    assert!(unattributed.extra.get("provider").is_none());
    assert!(!serde_json::to_string(&output).unwrap().contains("PRIVATE_"));
}

#[test]
fn malformed_native_text_parts_still_fail_the_selected_source() {
    let home = tempfile::tempdir().unwrap();
    fixture::write_session(
        home.path(),
        fixture::SESSION,
        None,
        &[
            json!({"role":"assistant", "content":"Do not publish a partial result"}),
            json!({"role":"tool", "content":[{
                "type":"tool-result", "result":[
                    {"type":"image", "data":"PRIVATE_IMAGE"},
                    {"type":"text", "text":17}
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
