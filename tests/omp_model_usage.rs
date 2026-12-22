//! OMP producer contract: can1357/oh-my-pi@fe7f993516c1bf7dacc11773017a8def35192738,
//! packages/coding-agent/src/session/session-entries.ts (ModelUsageEntry,
//! resolveSessionLeafId), session-manager.ts (appendModelUsage,
//! discardEntryDurably), and packages/catalog/src/types.ts (Usage).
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

fn history() -> Vec<Value> {
    vec![
        json!({"type":"session","version":3,"id":"omp-billing",
            "provider":"openai","modelId":"initial-model","cwd":"/workspace/project",
            "timestamp":"2026-12-01T10:00:00Z"}),
        json!({"type":"message","id":"user","parentId":null,
            "message":{"role":"user","content":"Review the parser"}}),
        json!({"type":"model_change","id":"old-model","parentId":"user",
            "model":"anthropic/old"}),
        json!({"type":"message","id":"archived","parentId":"old-model",
            "message":{"role":"assistant","content":"Old branch reply",
                "provider":"anthropic","model":"old","usage":usage(4,1,0,0)}}),
        json!({"type":"model_change","id":"current-model","parentId":"user",
            "model":"openai/current"}),
        json!({"type":"message","id":"current","parentId":"current-model",
            "message":{"role":"assistant","content":"Current branch reply",
                "provider":"openai","model":"current","usage":usage(10,2,3,1)}}),
    ]
}

fn model_usage(id: &str, purpose: &str, counters: Value) -> Value {
    json!({"type":"model_usage","id":id,"parentId":"archived",
        "activeLeafId":"current","timestamp":"2026-12-01T10:01:00Z",
        "purpose":purpose,"role":"tiny","api":"anthropic-messages",
        "provider":"anthropic","model":"side-channel-model",
        "usage":counters,"stopReason":"stop"})
}

struct Fixture {
    _temp: tempfile::TempDir,
    path: PathBuf,
    context: ScanContext,
}

impl Fixture {
    fn new(slug: &str, records: &[Value]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .join(if slug == "omp" { ".omp" } else { ".pi" })
            .join("agent/sessions/project/2026-12-01T10-00-00_omp-billing.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{text}\n")).unwrap();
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

    fn scan(&self) -> NormalizedConversation {
        let before = fs::read(&self.path).unwrap();
        let mut conversations = OmpConnector::new().scan(&self.context).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(fs::read(&self.path).unwrap(), before);
        conversations.remove(0)
    }
}

#[test]
fn auxiliary_and_discarded_turn_usage_counts_once_and_preserves_details() {
    let mut records = history();
    let mut auxiliary = model_usage("title-charge", "title", usage(8, 2, 1, 0));
    auxiliary["completion"] =
        json!({"prompt":"A user turn", "reply":"Generated title", "offered":true});
    auxiliary["judgment"] = json!({"state":"state-digest", "answers":{"1":true}, "cached":2});
    auxiliary["cacheRefresh"] = json!({"sentAt":1796119260000_i64, "hit":true});
    auxiliary["duration"] = json!(123);
    auxiliary["ttft"] = json!(17);
    records.push(auxiliary.clone());
    // discardEntryDurably removes the billed assistant row and journals only
    // this replacement. It must count alongside the assistant turns still kept.
    let mut discarded = model_usage("discarded-charge", "discarded-turn", usage(7, 1, 0, 0));
    discarded["stopReason"] = json!("aborted");
    discarded["errorMessage"] = json!("Interrupted request");
    records.push(discarded.clone());
    let conversation = Fixture::new("omp", &records).scan();
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(conversation.title.as_deref(), Some("Review the parser"));
    assert_eq!(conversation.metadata["model_id"], "openai/current");
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "current");
    assert_eq!(
        conversation.messages[2].extra["cass"]["in_active_context"],
        true
    );
    let mut total = 0;
    let mut reported = 0;
    for message in &conversation.messages {
        let tokens =
            extract_tokens_for_agent("omp", &message.extra, &message.content, &message.role);
        if tokens.data_source == TokenDataSource::Api {
            reported += 1;
            total += tokens.total_tokens().unwrap();
        }
    }
    assert_eq!(reported, 4);
    assert_eq!(total, 40);
    for (message, original) in conversation.messages[3..]
        .iter()
        .zip([auxiliary, discarded])
    {
        assert_eq!(message.role, "system");
        assert!(message.content.is_empty());
        assert!(message.invocations.is_empty());
        assert_eq!(message.extra["cass"]["usage_only"], true);
        assert_eq!(message.extra["cass"]["source_role"], "model_usage");
        assert_eq!(message.extra["cass"]["usage_kind"], original["purpose"]);
        assert_eq!(message.extra["cass"]["in_active_context"], false);
        assert_eq!(message.extra["cass"]["on_active_branch"], false);
        let mut raw = message.extra.clone();
        raw.as_object_mut().unwrap().remove("cass");
        assert_eq!(raw, original);
        let tokens = extract_tokens_for_agent("omp", &message.extra, "", "system");
        assert_eq!(tokens.provider.as_deref(), Some("anthropic"));
        assert_eq!(tokens.model_name.as_deref(), Some("side-channel-model"));
        assert_eq!(tokens.data_source, TokenDataSource::Api);
    }
}

#[test]
fn usage_only_session_with_a_cleared_leaf_remains_indexable() {
    let mut charge = model_usage("discarded", "discarded-turn", usage(3, 0, 0, 0));
    charge["parentId"] = Value::Null;
    charge["activeLeafId"] = Value::Null;
    let records = vec![history().remove(0), charge];
    let conversation = Fixture::new("omp", &records).scan();
    assert!(conversation.title.is_none());
    assert_eq!(conversation.messages.len(), 1);
    assert!(conversation.messages[0].content.is_empty());
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], Value::Null);
    assert_eq!(
        conversation.metadata["tree"]["active_leaf_source"],
        "entry_root"
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["on_active_branch"],
        false
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["in_active_context"],
        false
    );
    let tokens = extract_tokens_for_agent("omp", &conversation.messages[0].extra, "", "system");
    assert_eq!(tokens.total_tokens(), Some(3));
}

#[test]
fn late_usage_replays_selected_leaf_and_falls_back_without_selecting_old_markers() {
    for (selection, expected_leaf, expected_model, expected_source) in [
        (None, json!("latest"), "anthropic/old", "last_entry"),
        (
            Some(json!("current")),
            json!("current"),
            "openai/current",
            "entry_active_leaf_id",
        ),
        (
            Some(Value::Null),
            Value::Null,
            "initial-model",
            "entry_root",
        ),
        (
            Some(json!("latest")),
            json!("latest"),
            "anthropic/old",
            "entry_active_leaf_id",
        ),
        (
            Some(json!("removed")),
            json!("current"),
            "openai/current",
            "last_self_selected_entry",
        ),
        (
            Some(json!(true)),
            json!("current"),
            "openai/current",
            "last_self_selected_entry",
        ),
        (
            Some(json!(23)),
            json!("current"),
            "openai/current",
            "last_self_selected_entry",
        ),
        (
            Some(json!([])),
            json!("current"),
            "openai/current",
            "last_self_selected_entry",
        ),
    ] {
        let mut records = history();
        records.push(model_usage("older-late", "title", usage(1, 0, 0, 0)));
        let mut latest = model_usage("latest", "cache-warm", usage(0, 0, 5, 0));
        match selection {
            Some(value) => latest["activeLeafId"] = value,
            None => {
                latest.as_object_mut().unwrap().remove("activeLeafId");
            }
        }
        records.push(latest);
        // The legacy title slot has no tree identity and cannot replace a leaf.
        records.push(json!({"type":"title","title":"Saved title"}));
        let conversation = Fixture::new("omp", &records).scan();
        assert_eq!(conversation.metadata["tree"]["integrity"], "ok");
        assert_eq!(
            conversation.metadata["tree"]["active_leaf_id"],
            expected_leaf
        );
        assert_eq!(
            conversation.metadata["tree"]["active_leaf_source"],
            expected_source
        );
        assert_eq!(conversation.metadata["model_id"], expected_model);
        assert_eq!(conversation.messages.len(), 5);
        for message in &conversation.messages[3..] {
            assert_eq!(message.extra["cass"]["in_active_context"], false);
        }
    }
}

#[test]
fn malformed_model_usage_cannot_redirect_or_break_an_intact_branch() {
    let mut records = history();
    records.push(model_usage("kept-late", "title", usage(1, 0, 0, 0)));
    let expected = Fixture::new("omp", &records).scan();
    for (field, value) in [
        ("purpose", Value::Null),
        ("purpose", json!(" ")),
        ("provider", json!(false)),
        ("model", json!("")),
        ("usage", Value::Null),
        (
            "usage",
            json!({"input":-1,"output":"5","cacheRead":null,"cacheWrite":false}),
        ),
    ] {
        let mut malformed = model_usage("current", "invalid", usage(1, 0, 0, 0));
        // An invalid row must not shadow a real id, inject a missing parent,
        // or move the active leaf to an abandoned branch.
        malformed["parentId"] = json!("missing-parent");
        malformed["activeLeafId"] = json!("archived");
        malformed[field] = value;
        let mut input = records.clone();
        input.push(malformed);
        let conversation = Fixture::new("omp", &input).scan();
        assert_eq!(conversation.metadata["tree"], expected.metadata["tree"]);
        assert_eq!(conversation.metadata["model_id"], "openai/current");
        assert_eq!(
            serde_json::to_value(&conversation.messages).unwrap(),
            serde_json::to_value(&expected.messages).unwrap()
        );
    }
}

#[test]
fn partial_usage_keeps_reported_zeroes_and_ignores_invalid_counters() {
    let mut records = history();
    records.push(model_usage(
        "partial",
        "cache-warm",
        json!({
            "input":-7,"output":"5","cacheRead":0,"cacheWrite":false
        }),
    ));
    let conversation = Fixture::new("omp", &records).scan();
    let message = conversation.messages.last().unwrap();
    assert_eq!(message.extra["cass"]["entry_id"], "partial");
    let tokens = extract_tokens_for_agent("omp", &message.extra, "", "system");
    assert_eq!(tokens.data_source, TokenDataSource::Api);
    assert_eq!(tokens.input_tokens, None);
    assert_eq!(tokens.output_tokens, None);
    assert_eq!(tokens.cache_read_tokens, Some(0));
    assert_eq!(tokens.cache_creation_tokens, None);
    assert_eq!(tokens.total_tokens(), Some(0));
}

#[test]
fn late_usage_and_leaf_selection_survive_streaming_and_serialization() {
    let mut records = history();
    let mut charge = model_usage("late", "title", usage(2, 1, 0, 0));
    charge["completion"] = json!({"prompt":"Original request","reply":"A generated title"});
    records.push(charge);
    let fixture = Fixture::new("omp", &records);
    let expected = fixture.scan();
    let connector = OmpConnector::new();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&fixture.context, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    let mut bounded = Vec::new();
    let mut completed = 0;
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
    let expected_json = serde_json::to_value(vec![expected]).unwrap();
    assert_eq!(serde_json::to_value(streamed).unwrap(), expected_json);
    assert_eq!(serde_json::to_value(bounded).unwrap(), expected_json);
    let restored: Vec<NormalizedConversation> = serde_json::from_value(expected_json).unwrap();
    assert_eq!(restored[0].metadata["tree"]["active_leaf_id"], "current");
    assert_eq!(
        restored[0].messages[3].extra["completion"]["reply"],
        "A generated title"
    );

    // A subsequent ordinary entry resumes last-entry behavior. An old late
    // usage record must not pin future turns to its captured leaf forever.
    records.push(json!({"type":"message","id":"next","parentId":"current",
        "message":{"role":"user","content":"Continue"}}));
    let continued = Fixture::new("omp", &records).scan();
    assert_eq!(continued.metadata["tree"]["active_leaf_id"], "next");
    assert_eq!(
        continued.metadata["tree"]["active_leaf_source"],
        "last_entry"
    );
}

#[test]
fn omp_entry_selection_does_not_override_a_pi_saved_header_leaf() {
    let mut records = history();
    records[0]["leafId"] = json!("archived");
    records.push(model_usage("late", "cache-warm", usage(0, 0, 3, 0)));
    let fixture = Fixture::new("pi_agent", &records);
    let conversations = PiAgentConnector::new().scan(&fixture.context).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].metadata["tree"]["active_leaf_id"],
        "archived"
    );
    assert_eq!(
        conversations[0].metadata["tree"]["active_leaf_source"],
        "header_leaf_id"
    );
    assert_eq!(conversations[0].metadata["model_id"], "anthropic/old");
}
