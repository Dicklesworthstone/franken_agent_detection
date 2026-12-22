//! Producer contract from earendil-works/pi, packages/coding-agent/docs/session-format.md
//! and test/agent-session-stats.test.ts. Standalone usage
//! operations count once independently of assistant messages and model context.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::PathBuf;

use franken_agent_detection::token_extraction::TokenDataSource;
use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, PiAgentConnector, ScanContext, ScanRoot,
    SourceScanHooks, extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn usage(input: i64, output: i64, cache_read: i64, cache_write: i64) -> Value {
    json!({
        "input": input, "output": output, "cacheRead": cache_read, "cacheWrite": cache_write,
        "totalTokens": input + output + cache_read + cache_write,
        "cost": {"input":0.01,"output":0.02,"cacheRead":0.03,"cacheWrite":0.04,"total":0.1}
    })
}

fn rows() -> Vec<Value> {
    vec![
        json!({"type":"session","version":3,"id":"billing",
            "provider":"openai","modelId":"chat-model","cwd":"/workspace/project",
            "timestamp":"2026-12-01T10:00:00Z"}),
        json!({"type":"message","id":"user","parentId":null,
            "message":{"role":"user","content":"Keep this conversation searchable"}}),
        json!({"type":"message","id":"answer","parentId":"user",
            "message":{"role":"assistant","content":[{"type":"text","text":"Ordinary reply"}],
                "model":"chat-model","provider":"openai","usage":usage(10,2,3,1)}}),
        json!({"type":"usage","id":"warm","parentId":"answer",
            "timestamp":"2026-12-01T10:01:00Z","kind":"cache_warm",
            "provider":"anthropic","model":"cache-model",
            "usage":usage(0,0,50,0),"note":"Only retained in structured metadata"}),
        json!({"type":"message","id":"empty","parentId":"warm",
            "message":{"role":"assistant","content":[],"model":"chat-model","provider":"openai",
                "usage":usage(7,0,0,0)}}),
        json!({"type":"message","id":"aborted","parentId":"empty",
            "message":{"role":"assistant","content":[],"stopReason":"aborted",
                "model":"chat-model","provider":"openai","usage":usage(0,0,0,0)}}),
        json!({"type":"message","id":"empty-unbilled","parentId":"aborted",
            "message":{"role":"assistant","content":[]}}),
        json!({"type":"usage","id":"invalid","parentId":"empty-unbilled",
            "kind":"cache_warm","provider":"anthropic","model":"cache-model",
            "usage":{"input":-1,"output":"ten","cacheRead":null,"cacheWrite":false}}),
    ]
}

struct Fixture {
    _temp: tempfile::TempDir,
    path: PathBuf,
    context: ScanContext,
}

impl Fixture {
    fn new(slug: &str, records: &[Value]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let marker = if slug == "omp" { ".omp" } else { ".pi" };
        let path = temp
            .path()
            .join(marker)
            .join("agent/sessions/project/2026-12-01T10-00-00_billing.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        fs::write(&path, text).unwrap();
        let context = ScanContext::with_roots(
            temp.path().join("unused-state"),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        Self {
            _temp: temp,
            path,
            context,
        }
    }
}

fn connector(slug: &str) -> Box<dyn Connector> {
    if slug == "omp" {
        Box::new(OmpConnector::new())
    } else {
        Box::new(PiAgentConnector::new())
    }
}

#[test]
fn native_usage_operations_and_empty_assistants_preserve_exact_api_totals() {
    for slug in ["pi_agent", "omp"] {
        let fixture = Fixture::new(slug, &rows());
        let connector = connector(slug);
        let before = fs::read(&fixture.path).unwrap();
        let conversations = connector.scan(&fixture.context).unwrap();
        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        assert_eq!(
            conversation.title.as_deref(),
            Some("Keep this conversation searchable")
        );
        assert_eq!(conversation.metadata["model_id"], "chat-model");
        assert_eq!(conversation.messages.len(), 5);
        let ids: Vec<_> = conversation
            .messages
            .iter()
            .map(|message| message.extra["cass"]["entry_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["user", "answer", "warm", "empty", "aborted"]);
        let mut total = 0;
        let mut api_records = 0;
        for message in &conversation.messages {
            let tokens =
                extract_tokens_for_agent(slug, &message.extra, &message.content, &message.role);
            if tokens.data_source == TokenDataSource::Api {
                total += tokens.total_tokens().unwrap();
                api_records += 1;
            }
        }
        assert_eq!(api_records, 4);
        assert_eq!(total, 73);
        let warm = &conversation.messages[2];
        assert_eq!(warm.role, "system");
        assert!(warm.content.is_empty());
        assert!(warm.invocations.is_empty());
        assert_eq!(warm.extra["cass"]["source_role"], "usage");
        assert_eq!(warm.extra["cass"]["usage_kind"], "cache_warm");
        assert_eq!(warm.extra["cass"]["usage_only"], true);
        assert_eq!(warm.extra["cass"]["in_active_context"], false);
        assert_eq!(warm.extra["cass"]["on_active_branch"], true);
        let warm_tokens = extract_tokens_for_agent(slug, &warm.extra, &warm.content, &warm.role);
        assert_eq!(warm_tokens.model_name.as_deref(), Some("cache-model"));
        assert_eq!(warm_tokens.provider.as_deref(), Some("anthropic"));
        assert_eq!(warm_tokens.cache_read_tokens, Some(50));
        assert_eq!(conversation.messages[3].extra["cass"]["usage_only"], true);
        assert_eq!(
            conversation.messages[4].extra["cass"]["in_active_context"],
            false
        );
        assert_eq!(fs::read(&fixture.path).unwrap(), before);
    }
}

#[test]
fn usage_records_survive_streaming_completion_and_serialization() {
    for slug in ["pi_agent", "omp"] {
        let fixture = Fixture::new(slug, &rows());
        let connector = connector(slug);
        let expected = serde_json::to_value(connector.scan(&fixture.context).unwrap()).unwrap();
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&fixture.context, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(serde_json::to_value(&streamed).unwrap(), expected);
        let mut completed = 0;
        let mut bounded = Vec::new();
        connector
            .scan_with_source_boundaries(
                &fixture.context,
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
        // With SQLite sessions compiled in, no source can be certified complete.
        assert_eq!(
            completed,
            usize::from(connector.supports_source_boundaries())
        );
        assert_eq!(serde_json::to_value(&bounded).unwrap(), expected);
        let restored: Vec<NormalizedConversation> = serde_json::from_value(expected).unwrap();
        assert_eq!(restored[0].messages[2].content, "");
        assert_eq!(restored[0].messages[2].extra["usage"]["cacheRead"], 50);
    }
}

#[test]
fn auxiliary_usage_uses_its_own_model_and_never_becomes_context_or_title() {
    let mut records = rows();
    records.truncate(1);
    records.push(json!({"type":"usage","id":"usage-only","parentId":null,
        "kind":"extension_operation","provider":"anthropic","model":"cache-model",
        "usage":{"cacheRead":21}}));
    let fixture = Fixture::new("pi_agent", &records);
    let conversations = PiAgentConnector::new().scan(&fixture.context).unwrap();
    let conversation = &conversations[0];
    assert!(conversation.title.is_none());
    assert_eq!(conversation.metadata["model_id"], "chat-model");
    assert_eq!(conversation.messages.len(), 1);
    let message = &conversation.messages[0];
    assert!(message.content.is_empty());
    let tokens = extract_tokens_for_agent("pi_agent", &message.extra, "", &message.role);
    assert_eq!(tokens.data_source, TokenDataSource::Api);
    assert_eq!(tokens.cache_read_tokens, Some(21));
    assert_eq!(tokens.model_name.as_deref(), Some("cache-model"));
}

#[test]
fn pi_usage_extractors_ignore_invalid_counts_and_accept_reported_zeroes() {
    for slug in ["pi_agent", "omp"] {
        let extra = json!({"type":"usage","kind":"cache_warm","provider":"anthropic","model":"cache-model",
            "usage":{"input":-7,"output":"5","cacheRead":0,"cacheWrite":false}});
        let tokens = extract_tokens_for_agent(slug, &extra, "", "system");
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.input_tokens, None);
        assert_eq!(tokens.output_tokens, None);
        assert_eq!(tokens.cache_read_tokens, Some(0));
        assert_eq!(tokens.cache_creation_tokens, None);
        assert_eq!(tokens.total_tokens(), Some(0));
    }
}

#[test]
fn durable_assistant_usage_survives_empty_text_and_aborted_replies() {
    let temporary = tempfile::tempdir().unwrap();
    let main = temporary.path().join("main.jsonl");
    let marker = json!({"format":1,"type":"commit","seq":1,"writes":[
        {"type":"conversation","value":{"id":1}},
        {"type":"entry","value":{"id":2,"conversationId":1,"kind":"pi.user",
            "model":[{"role":"user","content":"Durable question"}]}},
        {"type":"entry","value":{"id":3,"conversationId":1,"kind":"pi.assistant",
            "model":[{"role":"assistant","content":[],"provider":"openai","model":"chat-model",
                "usage":usage(12,1,4,0),"stopReason":"aborted"}]}},
        {"type":"entry","value":{"id":4,"conversationId":1,"kind":"pi.assistant",
            "model":[{"role":"assistant","content":[]}]}},
        {"type":"conversation","value":{"id":9}},
        {"type":"entry","value":{"id":10,"conversationId":9,"kind":"pi.assistant",
            "model":[{"role":"assistant","content":[],"provider":"openai","model":"chat-model",
                "usage":usage(3,0,0,0)}]}}
    ]});
    fs::write(&main, format!("{marker}\n")).unwrap();
    let context = ScanContext::with_roots(
        temporary.path().join("unused-state"),
        vec![ScanRoot::local(main)],
        None,
    );
    let connector = franken_agent_detection::PiDurableConnector::new();
    let conversations = connector.scan(&context).unwrap();
    assert_eq!(conversations.len(), 2);
    let conversation = &conversations[0];
    assert_eq!(conversation.messages.len(), 2);
    let reply = &conversation.messages[1];
    assert_eq!(reply.role, "assistant");
    assert!(reply.content.is_empty());
    assert_eq!(reply.extra["cass"]["usage_only"], true);
    assert_eq!(reply.extra["cass"]["in_active_context"], false);
    let tokens = extract_tokens_for_agent("pi_durable", &reply.extra, &reply.content, &reply.role);
    assert_eq!(tokens.data_source, TokenDataSource::Api);
    assert_eq!(tokens.total_tokens(), Some(17));
    assert!(conversations[1].title.is_none());
    assert_eq!(conversations[1].messages.len(), 1);
    assert!(conversations[1].messages[0].content.is_empty());
    let mut delivered = Vec::new();
    connector
        .scan_with_callback(&context, &mut |streamed| {
            delivered.push(streamed);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&delivered).unwrap(),
        serde_json::to_value(&conversations).unwrap()
    );
}
