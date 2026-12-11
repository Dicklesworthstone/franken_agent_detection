//! Metadata aliases must not let null or structured placeholders erase a
//! model/provider already recovered by the native connector. The fixtures use
//! the Pi v3 branch format and both OpenCode export formats covered by the
//! connector's native ingestion tests.
#![cfg(feature = "connectors")]

use std::fs;

use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, OpenCodeConnector, PiAgentConnector,
    ScanContext, ScanRoot, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

#[test]
fn pi_and_omp_usage_keeps_the_model_inherited_on_each_replys_branch() {
    for slug in ["pi_agent", "omp"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join(if slug == "omp" { ".omp" } else { ".pi" })
            .join("agent/sessions/project/2026-12-01T10-00-00_attribution.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let rows = [
            json!({"type":"session","version":3,"id":"attribution",
                "provider":"header-provider","modelId":"header-model",
                "cwd":"/workspace/project","timestamp":"2026-12-01T10:00:00Z"}),
            json!({"type":"message","id":"user","parentId":null,
                "message":{"role":"user","content":"Compare these branches"}}),
            json!({"type":"model_change","id":"first-model","parentId":"user",
                "provider":"branch-provider","modelId":"branch-model"}),
            json!({"type":"message","id":"first-reply","parentId":"first-model",
                "message":{"role":"assistant","content":"Reply from the first branch",
                    "model":null,"provider":null,
                    "usage":{"input":40,"output":6,"cacheRead":10,"cacheWrite":2}}}),
            json!({"type":"model_change","id":"second-model","parentId":"user",
                "provider":"other-provider","modelId":"other-model"}),
            json!({"type":"message","id":"second-reply","parentId":"second-model",
                "message":{"role":"assistant","content":"Reply with explicit attribution",
                    "model":"explicit-model","provider":"explicit-provider",
                    "usage":{"input":20,"output":4,"cacheRead":0,"cacheWrite":0}}}),
        ];
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{text}\n")).unwrap();
        let context =
            ScanContext::with_roots(dir.path().join("state"), vec![ScanRoot::local(path)], None);
        let connector: Box<dyn Connector> = if slug == "omp" {
            Box::new(OmpConnector::new())
        } else {
            Box::new(PiAgentConnector::new())
        };
        let conversations = connector.scan(&context).unwrap();
        assert_eq!(conversations.len(), 1, "{slug}");
        let messages = &conversations[0].messages;
        assert_eq!(messages.len(), 3, "{slug}");

        let inherited = &messages[1];
        assert!(inherited.extra["message"]["model"].is_null());
        assert_eq!(inherited.author.as_deref(), Some("branch-model"));
        assert_eq!(inherited.extra["cass"]["model"], "branch-model");
        assert_eq!(inherited.extra["cass"]["provider"], "branch-provider");
        let usage =
            extract_tokens_for_agent(slug, &inherited.extra, &inherited.content, &inherited.role);
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.model_name.as_deref(), Some("branch-model"));
        assert_eq!(usage.provider.as_deref(), Some("branch-provider"));
        assert_eq!(usage.total_tokens(), Some(58));

        let explicit = &messages[2];
        let usage =
            extract_tokens_for_agent(slug, &explicit.extra, &explicit.content, &explicit.role);
        assert_eq!(usage.model_name.as_deref(), Some("explicit-model"));
        assert_eq!(usage.provider.as_deref(), Some("explicit-provider"));
        assert_eq!(usage.total_tokens(), Some(24));
    }
}

#[test]
fn pi_family_skips_unusable_aliases_without_overriding_valid_message_metadata() {
    for slug in [
        "pi_agent",
        "omp",
        "pi_durable",
        "bonsai",
        "openclaw",
        "openclaw/work",
        "mcode",
    ] {
        for placeholder in [Value::Null, json!(" \t"), json!({}), json!(false), json!(7)] {
            let mut extra = json!({
                "type":"message",
                "message":{"role":"assistant","model":placeholder,"provider":placeholder,
                    "usage":{"input":20,"output":4,"cacheRead":0,"cacheWrite":0}},
                "cass":{"model":"inherited-model","provider":"inherited-provider"},
                "model":"session-model","provider":"session-provider"
            });
            let usage = extract_tokens_for_agent(slug, &extra, "Reply", "assistant");
            assert_eq!(
                usage.model_name.as_deref(),
                Some("inherited-model"),
                "{slug}"
            );
            assert_eq!(
                usage.provider.as_deref(),
                Some("inherited-provider"),
                "{slug}"
            );
            assert_eq!(usage.data_source, TokenDataSource::Api);
            assert_eq!(usage.input_tokens, Some(20));
            assert_eq!(usage.cache_read_tokens, Some(0));

            extra["message"]["model"] = json!("message-model");
            extra["message"]["provider"] = json!("message-provider");
            let usage = extract_tokens_for_agent(slug, &extra, "Reply", "assistant");
            assert_eq!(usage.model_name.as_deref(), Some("message-model"));
            assert_eq!(usage.provider.as_deref(), Some("message-provider"));
        }
    }
}

#[test]
fn generic_and_kimi_metadata_keep_resolved_models_and_custom_providers() {
    for slug in [
        "cursor", "chatgpt", "kiro", "hermes", "factory", "devin", "kimi",
    ] {
        for placeholder in [Value::Null, json!(" "), json!({}), json!(false)] {
            let mut extra = json!({
                "model":placeholder,"provider":placeholder,
                "cass":{"model":"resolved-model","provider":"custom-gateway",
                    "token_usage":{"input_other":20,"output_tokens":4}}
            });
            let usage = extract_tokens_for_agent(slug, &extra, "Reply", "assistant");
            assert_eq!(
                usage.model_name.as_deref(),
                Some("resolved-model"),
                "{slug}"
            );
            assert_eq!(usage.provider.as_deref(), Some("custom-gateway"), "{slug}");
            if slug == "kimi" {
                assert_eq!(usage.data_source, TokenDataSource::Api);
                assert_eq!(usage.input_tokens, Some(20));
            }

            extra["model"] = json!("explicit-model");
            extra["provider"] = json!("explicit-provider");
            let usage = extract_tokens_for_agent(slug, &extra, "Reply", "assistant");
            assert_eq!(usage.model_name.as_deref(), Some("explicit-model"));
            assert_eq!(usage.provider.as_deref(), Some("explicit-provider"));
        }
    }
}

#[test]
fn persisted_opencode_model_objects_keep_nested_attribution_and_usage() {
    let mut extra = json!({
        "model":{"id":"nested-model","providerID":null,"provider":"custom-gateway"},
        "tokens":null,"usage":{"input":31,"output":7,"cache":{"read":11,"write":2}}
    });
    let usage = extract_tokens_for_agent("opencode", &extra, "Reply", "assistant");
    assert_eq!(usage.model_name.as_deref(), Some("nested-model"));
    assert_eq!(usage.provider.as_deref(), Some("custom-gateway"));
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(51));

    extra["modelID"] = json!("scalar-model");
    extra["providerID"] = json!("scalar-provider");
    let usage = extract_tokens_for_agent("opencode", &extra, "Reply", "assistant");
    assert_eq!(usage.model_name.as_deref(), Some("scalar-model"));
    assert_eq!(usage.provider.as_deref(), Some("scalar-provider"));
}

fn scan_opencode_export(export: Value) -> NormalizedConversation {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("export.json");
    fs::write(&path, serde_json::to_vec(&export).unwrap()).unwrap();
    let context =
        ScanContext::with_roots(dir.path().join("state"), vec![ScanRoot::local(path)], None);
    let mut conversations = OpenCodeConnector::new().scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.remove(0)
}

#[test]
fn opencode_v1_export_resolves_each_nested_metadata_alias_before_extraction() {
    let conversation = scan_opencode_export(json!({
        "info":{"id":"ses_v1","projectID":"global","time":{"created":1}},
        "messages":[{
            "info":{"id":"msg_v1","role":"assistant","sessionID":"ses_v1",
                "modelID":null,"providerID":null,
                "model":{"modelID":" \t","id":"native-v1-model",
                    "providerID":null,"provider":"custom-v1-provider"},
                "tokens":{"input":30,"output":5}},
            "parts":[{"messageID":"msg_v1","sessionID":"ses_v1","type":"text",
                "text":"Recovered legacy answer"}]
        }]
    }));
    assert_eq!(conversation.messages.len(), 1);
    let message = &conversation.messages[0];
    assert_eq!(message.author.as_deref(), Some("native-v1-model"));
    let usage =
        extract_tokens_for_agent("opencode", &message.extra, &message.content, &message.role);
    assert_eq!(usage.model_name.as_deref(), Some("native-v1-model"));
    assert_eq!(usage.provider.as_deref(), Some("custom-v1-provider"));
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(35));
}

#[test]
fn opencode_v2_export_preserves_metadata_and_usage_after_empty_primary_aliases() {
    let conversation = scan_opencode_export(json!({
        "info":{"id":"ses_v2","projectID":"global","time":{"created":1}},
        "messages":[
            {"id":"msg_nested","type":"assistant",
                "model":{"id":" \t","modelID":"native-v2-model",
                    "providerID":null,"provider":"custom-v2-provider"},
                "modelID":"lower-priority-model","providerID":"lower-priority-provider",
                "tokens":null,"usage":{"input":19,"output":4},
                "content":[{"type":"text","text":"Recovered current answer"}]},
            {"id":"msg_flat","type":"assistant",
                "model":{"id":{},"modelID":null,"providerID":" "},
                "modelID":"flat-model","providerID":"flat-provider",
                "tokens":{"input":0,"output":3},
                "content":[{"type":"text","text":"Reply with scalar metadata"}]}
        ]
    }));
    assert_eq!(conversation.messages.len(), 2);
    for (message, model, provider, total) in [
        (
            &conversation.messages[0],
            "native-v2-model",
            "custom-v2-provider",
            23,
        ),
        (&conversation.messages[1], "flat-model", "flat-provider", 3),
    ] {
        assert_eq!(message.author.as_deref(), Some(model));
        let usage =
            extract_tokens_for_agent("opencode", &message.extra, &message.content, &message.role);
        assert_eq!(usage.model_name.as_deref(), Some(model));
        assert_eq!(usage.provider.as_deref(), Some(provider));
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.total_tokens(), Some(total));
    }
    assert_eq!(conversation.messages[1].extra["tokens"]["input"], 0);
}

#[test]
fn opencode_token_objects_stay_authoritative_over_usage_aliases() {
    for (tokens, input, output, source) in [
        (
            json!({"input":0,"output":3}),
            Some(0),
            Some(3),
            TokenDataSource::Api,
        ),
        (
            json!({"input":-1,"output":3}),
            None,
            Some(3),
            TokenDataSource::Api,
        ),
        (
            json!({"input":0,"output":0}),
            None,
            None,
            TokenDataSource::Estimated,
        ),
        (json!({}), None, None, TokenDataSource::Estimated),
    ] {
        let extra = json!({"tokens":tokens,"usage":{"input":900,"output":800}});
        let usage = extract_tokens_for_agent("opencode", &extra, "", "assistant");
        assert_eq!(usage.input_tokens, input);
        assert_eq!(usage.output_tokens, output);
        assert_eq!(usage.data_source, source);
    }
}
