//! Prime's independently billed calls retain their own provenance and model.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::PathBuf;

use franken_agent_detection::{
    Connector, NormalizedConversation, NormalizedMessage, PrimeAgentConnector, ScanContext,
    ScanRoot, TokenDataSource, extract_tokens_for_agent, summarize_conversation_usage,
};
use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    dir: PathBuf,
    ctx: ScanContext,
}

impl Fixture {
    fn new(rows: &[Value]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(".prime/agent/sessions");
        fs::create_dir_all(&dir).unwrap();
        let ctx = ScanContext::with_roots(
            temp.path().to_owned(),
            vec![ScanRoot::local(dir.clone())],
            None,
        );
        let fixture = Self {
            _temp: temp,
            dir,
            ctx,
        };
        fixture.write("usage", rows);
        fixture
    }

    fn write(&self, id: &str, rows: &[Value]) {
        let header = json!({"type":"session", "id":id, "version":3});
        let text = std::iter::once(&header)
            .chain(rows.iter())
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(self.dir.join(format!("{id}.jsonl")), format!("{text}\n")).unwrap();
    }

    fn scan(&self) -> NormalizedConversation {
        let mut found = PrimeAgentConnector::new().scan(&self.ctx).unwrap();
        assert_eq!(found.len(), 1);
        found.remove(0)
    }
}

fn entry(id: &str, parent: Option<&str>, mut value: Value) -> Value {
    value["id"] = json!(id);
    value["parentId"] = json!(parent);
    value
}

fn model() -> Value {
    entry(
        "model",
        None,
        json!({"type":"model_change", "provider":"openai", "modelId":"gpt-5"}),
    )
}

fn assistant(id: &str, parent: &str, content: Value, usage: Value) -> Value {
    entry(
        id,
        Some(parent),
        json!({"type":"message", "message":{
            "role":"assistant", "content":content, "usage":usage
        }}),
    )
}

fn operation(id: &str, parent: &str, source: &str, usage: Value) -> Value {
    entry(
        id,
        Some(parent),
        json!({"type":"custom", "customType":"model_usage", "data":{
            "source":source, "provider":"anthropic", "modelId":"claude-haiku-4-5", "usage":usage
        }}),
    )
}

fn by_id<'a>(conversation: &'a NormalizedConversation, id: &str) -> &'a NormalizedMessage {
    conversation
        .messages
        .iter()
        .find(|message| message.extra["cass"]["entry_id"] == id)
        .unwrap()
}

#[test]
fn empty_aborted_and_opaque_replies_keep_measured_usage_without_synthetic_text() {
    let mut aborted = assistant(
        "aborted",
        "model",
        json!([]),
        json!({"input":10, "output":2, "cacheRead":3}),
    );
    aborted["message"]["stopReason"] = json!("error");
    aborted["message"]["errorMessage"] = json!("request interrupted after billing");
    let fixture = Fixture::new(&[
        model(),
        aborted,
        assistant(
            "opaque",
            "aborted",
            json!([{"type":"redacted_thinking", "data":"opaque payload"}]),
            json!({"cacheWrite":5}),
        ),
        assistant("zero", "opaque", json!("\n \t "), json!({"output":0})),
        assistant(
            "invalid",
            "zero",
            json!([]),
            json!({"input":-1, "output":"12", "cacheRead":1.5}),
        ),
        assistant(
            "unknown",
            "invalid",
            json!([]),
            json!({"opaque_metric":1000}),
        ),
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 3);
    for message in &conversation.messages {
        assert_eq!(message.role, "assistant");
        assert!(message.content.is_empty());
        assert_eq!(message.author.as_deref(), Some("gpt-5"));
        assert_eq!(message.extra["cass"]["usage_only"], true);
        assert_eq!(message.extra["cass"]["on_active_branch"], true);
        assert_eq!(message.extra["cass"]["in_active_context"], false);
        assert_eq!(
            extract_tokens_for_agent(
                "prime-agent",
                &message.extra,
                &message.content,
                &message.role
            )
            .data_source,
            TokenDataSource::Api
        );
    }
    assert_eq!(by_id(&conversation, "aborted").extra["stopReason"], "error");
    assert_eq!(
        by_id(&conversation, "opaque").extra["cass"]["parent_id"],
        "aborted"
    );
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.api_records, 3);
    assert_eq!(totals.api.input_tokens, Some(10));
    assert_eq!(totals.api.output_tokens, Some(2));
    assert_eq!(totals.api.cache_read_tokens, Some(3));
    assert_eq!(totals.api.cache_creation_tokens, Some(5));
    assert_eq!(totals.api.total_tokens().unwrap(), Some(20));
    assert_eq!(totals.estimated_records, 0);
}

#[test]
fn summarizer_usage_belongs_to_its_own_call_and_does_not_change_reply_model() {
    let fixture = Fixture::new(&[
        model(),
        assistant(
            "before",
            "model",
            json!("Before compaction"),
            json!({"input":20, "output":10}),
        ),
        entry(
            "compact",
            Some("before"),
            json!({"type":"compaction", "summary":"Working state", "firstKeptEntryId":"before", "tokensBefore":999,
            "provider":"anthropic", "modelId":"claude-haiku-4-5", "usage":{"input":7, "output":3}}),
        ),
        entry(
            "branch",
            Some("compact"),
            json!({"type":"branch_summary", "summary":"", "fromId":"old-branch", "usage":{"cacheRead":4}}),
        ),
        assistant(
            "after",
            "branch",
            json!("After compaction"),
            json!({"input":11, "output":2}),
        ),
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 4);
    let compact = by_id(&conversation, "compact");
    assert_eq!(compact.role, "system");
    assert_eq!(compact.content, "[compaction] Working state");
    assert_eq!(compact.extra["tokensBefore"], 999);
    assert_eq!(compact.extra["model"], "claude-haiku-4-5");
    assert_eq!(compact.extra["provider"], "anthropic");
    assert_eq!(compact.extra["cass"]["usage_kind"], "compaction");
    assert_eq!(compact.extra["cass"]["in_active_context"], true);
    let branch = by_id(&conversation, "branch");
    assert!(branch.content.is_empty());
    assert_eq!(branch.extra["fromId"], "old-branch");
    assert_eq!(branch.extra["cass"]["usage_kind"], "branch_summary");
    assert_eq!(branch.extra["cass"]["in_active_context"], false);
    let branch_usage =
        extract_tokens_for_agent("prime_agent", &branch.extra, &branch.content, &branch.role);
    assert_eq!(branch_usage.model_name, None);
    assert_eq!(branch_usage.provider, None);
    assert_eq!(branch_usage.input_tokens, None);
    assert_eq!(
        by_id(&conversation, "after").author.as_deref(),
        Some("gpt-5")
    );
    assert_eq!(conversation.metadata["model"], "gpt-5");
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.api_records, 4);
    assert_eq!(totals.api.input_tokens, Some(38));
    assert_eq!(totals.api.output_tokens, Some(15));
    assert_eq!(totals.api.cache_read_tokens, Some(4));
}

#[test]
fn standalone_calls_retain_branch_lineage_and_latest_revision_once() {
    let mut opaque = operation("opaque", "side", "ignored", json!({"input":9000}));
    opaque["customType"] = json!("extension_state");
    let mut invalid = operation("invalid", "model", "missing model", json!({"input":9000}));
    invalid["data"].as_object_mut().unwrap().remove("modelId");
    let mut unattributed = operation(
        "unattributed",
        "model",
        "refine_review",
        json!({"input":3, "output":1}),
    );
    unattributed["data"]["provider"] = json!("  ");
    let fixture = Fixture::new(&[
        model(),
        operation(
            "review",
            "model",
            "refine_review",
            json!({"input":100, "output":50}),
        ),
        operation(
            "side",
            "model",
            "side_question",
            json!({"cacheRead":9, "totalTokens":9, "cost":{"total":0.001}}),
        ),
        opaque,
        operation(
            "review",
            "model",
            "refine_review",
            json!({"input":6, "output":2}),
        ),
        invalid,
        unattributed,
        assistant(
            "current",
            "model",
            json!("Current answer"),
            json!({"input":5, "output":1}),
        ),
    ]);
    let conversation = fixture.scan();
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.extra["cass"]["entry_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["side", "review", "unattributed", "current"]
    );
    for id in ["side", "review"] {
        let message = by_id(&conversation, id);
        assert_eq!(message.role, "system");
        assert!(message.content.is_empty());
        assert_eq!(message.extra["cass"]["entry_type"], "custom");
        assert_eq!(message.extra["cass"]["parent_id"], "model");
        assert_eq!(message.extra["cass"]["usage_kind"], "model_usage");
        assert_eq!(message.extra["cass"]["usage_only"], true);
        assert_eq!(message.extra["cass"]["on_active_branch"], false);
        assert_eq!(message.extra["cass"]["in_active_context"], false);
        assert_eq!(message.extra["provider"], "anthropic");
        assert_eq!(message.extra["model"], "claude-haiku-4-5");
    }
    assert_eq!(
        by_id(&conversation, "side").extra["usage_source"],
        "side_question"
    );
    assert_eq!(
        by_id(&conversation, "side").extra["usage"]["cost"]["total"],
        0.001
    );
    assert_eq!(
        by_id(&conversation, "current").author.as_deref(),
        Some("gpt-5")
    );
    assert_eq!(conversation.metadata["duplicate_entry_count"], 1);
    let unattributed = by_id(&conversation, "unattributed");
    let usage = extract_tokens_for_agent(
        "prime_agent",
        &unattributed.extra,
        &unattributed.content,
        &unattributed.role,
    );
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.model_name, None);
    assert_eq!(usage.provider, None);
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.api_records, 4);
    assert_eq!(totals.api.total_tokens().unwrap(), Some(27));
}

#[test]
fn auxiliary_calls_do_not_rebill_child_attribution_or_change_active_model() {
    let fixture = Fixture::new(&[
        model(),
        assistant(
            "parent",
            "model",
            json!("Delegated work"),
            json!({"input":10, "output":5}),
        ),
        operation(
            "review",
            "parent",
            "refine_review",
            json!({"input":7, "output":2}),
        ),
        entry(
            "attribution",
            Some("review"),
            json!({"type":"child_usage_attributed", "targetId":"parent", "childSessionId":"child",
            "childUsage":{"input":100, "output":40}, "aggregateUsage":{"input":110, "output":45}}),
        ),
    ]);
    fixture.write(
        "child",
        &[
            model(),
            assistant(
                "child-answer",
                "model",
                json!("Child result"),
                json!({"input":100, "output":40}),
            ),
        ],
    );
    let conversations = PrimeAgentConnector::new().scan(&fixture.ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    let parent = conversations
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some("usage"))
        .unwrap();
    let child = conversations
        .iter()
        .find(|conversation| conversation.external_id.as_deref() == Some("child"))
        .unwrap();
    assert_eq!(parent.messages.len(), 2);
    assert_eq!(parent.metadata["model"], "gpt-5");
    assert_eq!(parent.metadata["child_usage_attributed"]["count"], 1);
    assert_eq!(
        by_id(parent, "review").extra["cass"]["on_active_branch"],
        true
    );
    assert_eq!(
        by_id(parent, "review").extra["cass"]["in_active_context"],
        false
    );
    let parent_usage = summarize_conversation_usage(parent).unwrap();
    let child_usage = summarize_conversation_usage(child).unwrap();
    assert_eq!(parent_usage.api.input_tokens, Some(17));
    assert_eq!(parent_usage.api.output_tokens, Some(7));
    assert_eq!(parent_usage.api_records, 2);
    assert_eq!(child_usage.api.input_tokens, Some(100));
    assert_eq!(child_usage.api.output_tokens, Some(40));
    assert_eq!(child_usage.api_records, 1);
}

#[test]
fn totals_and_cost_only_calls_survive_without_inventing_additive_buckets() {
    let fixture = Fixture::new(&[
        model(),
        assistant(
            "total",
            "model",
            json!([]),
            json!({"totalTokens":17, "debug":"x".repeat(5000), "cost":{"total":0.001, "metadata":"x".repeat(5000)}}),
        ),
        operation(
            "cost",
            "total",
            "refine_review",
            json!({"cost":{"total":0.004}}),
        ),
        entry(
            "invalid",
            Some("cost"),
            json!({"type":"compaction", "usage":{"input":-1, "totalTokens":-2, "cost":{"total":-0.2}}}),
        ),
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 2);
    let total = by_id(&conversation, "total");
    assert_eq!(
        total.extra["usage"],
        json!({"totalTokens":17, "cost":{"total":0.001}})
    );
    assert_eq!(
        by_id(&conversation, "cost").extra["usage"],
        json!({"cost":{"total":0.004}})
    );
    for message in &conversation.messages {
        assert!(message.content.is_empty());
        assert!(message.extra["usage"].to_string().len() < 2048);
        let usage = extract_tokens_for_agent(
            "prime_agent",
            &message.extra,
            &message.content,
            &message.role,
        );
        assert_eq!(usage.total_tokens(), None);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
    }
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.unmeasured_records, 2);
    assert_eq!(totals.api_records, 0);
    assert_eq!(totals.estimated_records, 0);
}

#[test]
fn cache_only_counts_and_explicit_zero_are_api_data_even_in_older_normalized_rows() {
    let usage = extract_tokens_for_agent(
        "prime_agent",
        &json!({"usage":{
            "input":-10, "output":"20", "cacheRead":0, "cacheWrite":5
        }}),
        "",
        "system",
    );
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.input_tokens, None);
    assert_eq!(usage.output_tokens, None);
    assert_eq!(usage.cache_read_tokens, Some(0));
    assert_eq!(usage.cache_creation_tokens, Some(5));
    assert_eq!(usage.total_tokens(), Some(5));
    let invalid = extract_tokens_for_agent(
        "prime_agent",
        &json!({"usage":{
            "input":-10, "output":1.5, "cacheRead":u64::MAX, "cacheWrite":"5"
        }}),
        "",
        "assistant",
    );
    assert_eq!(invalid.data_source, TokenDataSource::Estimated);
    assert_eq!(invalid.total_tokens(), None);
}
