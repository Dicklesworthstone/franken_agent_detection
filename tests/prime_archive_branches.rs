//! Prime's search archive retains branches while keeping native context explicit.
#![cfg(feature = "connectors")]

use std::fs;

use franken_agent_detection::{
    Connector, NormalizedConversation, PrimeAgentConnector, ScanContext, ScanRoot, SourceScanHooks,
    extract_tokens_for_agent, summarize_conversation_usage,
};
use serde_json::{Value, json};

struct Fixture {
    _temp: tempfile::TempDir,
    ctx: ScanContext,
}

impl Fixture {
    fn new(rows: &[Value]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(".prime/agent/sessions/branches.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let header = json!({"type":"session", "id":"branches", "version":3,
                            "cwd":"/work/prime", "timestamp":"2026-10-01T00:00:00Z"});
        let text = std::iter::once(&header)
            .chain(rows.iter())
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&file, format!("{text}\n")).unwrap();
        let ctx =
            ScanContext::with_roots(temp.path().to_owned(), vec![ScanRoot::local(file)], None);
        Self { _temp: temp, ctx }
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

fn message(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
    entry(
        id,
        parent,
        json!({"type":"message", "message":{"role":role, "content":content}}),
    )
}

fn model(id: &str, parent: Option<&str>, name: &str, provider: &str) -> Value {
    entry(
        id,
        parent,
        json!({"type":"model_change", "modelId":name, "provider":provider}),
    )
}

fn by_id<'a>(
    conversation: &'a NormalizedConversation,
    id: &str,
) -> &'a franken_agent_detection::NormalizedMessage {
    conversation
        .messages
        .iter()
        .find(|message| message.extra["cass"]["entry_id"] == id)
        .unwrap()
}

#[test]
fn archive_keeps_shared_ancestors_once_and_models_follow_their_own_branch() {
    let mut old = message(
        "old",
        Some("old-model"),
        "assistant",
        json!("Discarded alternative"),
    );
    old["message"]["usage"] = json!({"input":12, "output":4, "cacheRead":3, "cacheWrite":1});
    let mut current = message(
        "current",
        Some("root"),
        "assistant",
        json!("Current answer"),
    );
    current["message"]["usage"] = json!({"input":8, "output":2});
    let fixture = Fixture::new(&[
        model("initial-model", None, "claude-sonnet-4-5", "anthropic"),
        message(
            "root",
            Some("initial-model"),
            "user",
            json!("Choose an implementation"),
        ),
        model("old-model", Some("root"), "gpt-5", "openai"),
        old,
        message(
            "call",
            Some("old"),
            "assistant",
            json!([{"type":"toolCall", "id":"read-1", "name":"Read", "arguments":{"path":"src/lib.rs"}}]),
        ),
        message(
            "result",
            Some("call"),
            "toolResult",
            json!("Tool result from the abandoned branch"),
        ),
        current,
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 5);
    assert_eq!(
        conversation
            .messages
            .iter()
            .filter(|m| m.extra["cass"]["entry_id"] == "root")
            .count(),
        1
    );
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
    let old = by_id(&conversation, "old");
    let current = by_id(&conversation, "current");
    assert_eq!(old.extra["cass"]["on_active_branch"], false);
    assert_eq!(old.extra["cass"]["parent_id"], "old-model");
    assert_eq!(old.author.as_deref(), Some("gpt-5"));
    assert_eq!(current.extra["cass"]["on_active_branch"], true);
    assert_eq!(current.extra["cass"]["in_active_context"], true);
    assert_eq!(current.author.as_deref(), Some("claude-sonnet-4-5"));
    let usage = extract_tokens_for_agent(
        "prime-agent",
        &current.extra,
        &current.content,
        &current.role,
    );
    assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(usage.provider.as_deref(), Some("anthropic"));
    assert_eq!(
        by_id(&conversation, "call").invocations[0]
            .call_id
            .as_deref(),
        Some("read-1")
    );
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.api.input_tokens, Some(20));
    assert_eq!(totals.api.output_tokens, Some(6));
    assert_eq!(totals.api_records, 2);
    assert_eq!(conversation.metadata["model"], "claude-sonnet-4-5");
    assert_eq!(conversation.metadata["omitted_branch_entry_count"], 0);
    assert_eq!(conversation.metadata["inactive_branch_entry_count"], 4);
}

#[test]
fn latest_compaction_marks_context_without_erasing_earlier_content() {
    let fixture = Fixture::new(&[
        message(
            "early",
            None,
            "user",
            json!("Keep this historical prompt searchable"),
        ),
        entry(
            "summary-old",
            Some("early"),
            json!({"type":"compaction", "summary":"Old summary", "firstKeptEntryId":"early"}),
        ),
        model("cut", Some("summary-old"), "gpt-5", "openai"),
        message(
            "retained",
            Some("cut"),
            "assistant",
            json!("Retained suffix"),
        ),
        entry(
            "shell",
            Some("retained"),
            json!({"type":"message", "message":{"role":"bashExecution", "command":"pwd", "output":"/work/prime", "excludeFromContext":true}}),
        ),
        entry(
            "summary",
            Some("shell"),
            json!({"type":"compaction", "summary":"Current summary", "firstKeptEntryId":"cut"}),
        ),
        message(
            "recent",
            Some("summary"),
            "assistant",
            json!("After compaction"),
        ),
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 6);
    for message in &conversation.messages {
        assert_eq!(message.extra["cass"]["on_active_branch"], true);
    }
    for id in ["early", "summary-old", "shell"] {
        assert_eq!(
            by_id(&conversation, id).extra["cass"]["in_active_context"],
            false,
            "{id}"
        );
    }
    for id in ["retained", "summary", "recent"] {
        assert_eq!(
            by_id(&conversation, id).extra["cass"]["in_active_context"],
            true,
            "{id}"
        );
    }
    assert_eq!(by_id(&conversation, "shell").content, "$ pwd\n/work/prime");
    assert_eq!(
        conversation.title.as_deref(),
        Some("Keep this historical prompt searchable")
    );
}

#[test]
fn repeated_entry_ids_use_the_latest_saved_revision_without_duplicate_usage() {
    let mut first = message(
        "answer",
        Some("prompt"),
        "assistant",
        json!("Old reply revision"),
    );
    first["message"]["usage"] = json!({"input":100, "output":50});
    let mut revised = first.clone();
    revised["message"]["content"] = json!("Corrected reply");
    revised["message"]["usage"] = json!({"input":10, "output":5});
    let fixture = Fixture::new(&[
        message("prompt", None, "user", json!("Question")),
        first,
        revised,
    ]);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[1].content, "Corrected reply");
    assert_eq!(conversation.metadata["duplicate_entry_count"], 1);
    assert_eq!(conversation.metadata["archive_entry_count"], 2);
    let totals = summarize_conversation_usage(&conversation).unwrap();
    assert_eq!(totals.api.input_tokens, Some(10));
    assert_eq!(totals.api.output_tokens, Some(5));
    assert_eq!(totals.api_records, 1);
}

#[test]
fn partial_model_changes_do_not_inherit_a_different_providers_identity() {
    let fixture = Fixture::new(&[
        model("initial", None, "claude-sonnet-4-5", "anthropic"),
        entry(
            "model-only",
            Some("initial"),
            json!({"type":"model_change", "modelId":"gpt-5"}),
        ),
        message("reply", Some("model-only"), "assistant", json!("New model")),
        entry(
            "provider-only",
            Some("reply"),
            json!({"type":"model_change", "provider":"custom-host"}),
        ),
        message(
            "unidentified",
            Some("provider-only"),
            "assistant",
            json!("Unidentified model"),
        ),
    ]);
    let conversation = fixture.scan();
    let reply = by_id(&conversation, "reply");
    let usage = extract_tokens_for_agent("prime_agent", &reply.extra, &reply.content, &reply.role);
    assert_eq!(usage.model_name.as_deref(), Some("gpt-5"));
    assert_eq!(usage.provider.as_deref(), Some("openai"));
    let unidentified = by_id(&conversation, "unidentified");
    assert!(unidentified.extra.get("model").is_none());
    assert_eq!(unidentified.extra["provider"], "custom-host");
}

#[test]
fn broken_ancestry_retains_the_archive_without_guessing_membership_or_models() {
    for parent in ["missing", "orphan"] {
        let fixture = Fixture::new(&[
            model("unrelated", None, "unrelated-model", "unrelated-provider"),
            message(
                "kept",
                Some("unrelated"),
                "user",
                json!("Historical prompt"),
            ),
            message(
                "orphan",
                Some(parent),
                "assistant",
                json!("Orphaned answer"),
            ),
        ]);
        let conversation = fixture.scan();
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.metadata["branch_membership_known"], false);
        assert_eq!(
            conversation.metadata["tree_integrity"],
            "broken_fallback_file_order"
        );
        for message in &conversation.messages {
            assert_eq!(message.extra["cass"]["branch_membership_known"], false);
            assert_eq!(message.extra["cass"]["on_active_branch"], false);
            assert_eq!(message.extra["cass"]["in_active_context"], false);
        }
        assert_eq!(by_id(&conversation, "orphan").author, None);
        assert!(by_id(&conversation, "orphan").extra.get("model").is_none());
    }
}

#[test]
fn collecting_streaming_and_resumable_scans_deliver_the_same_archive() {
    let fixture = Fixture::new(&[
        message("root", None, "user", json!("Root")),
        message("old", Some("root"), "assistant", json!("Old branch")),
        message("new", Some("root"), "assistant", json!("New branch")),
    ]);
    let expected = serde_json::to_value(fixture.scan()).unwrap();
    let connector = PrimeAgentConnector::new();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&fixture.ctx, &mut |conversation| {
            streamed.push(serde_json::to_value(conversation).unwrap());
            Ok(())
        })
        .unwrap();
    assert_eq!(streamed, [expected.clone()]);
    let mut completions = Vec::new();
    let mut on_complete = |completion: &franken_agent_detection::SourceCompletion| {
        completions.push(completion.conversations_emitted);
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        on_source_complete: Some(&mut on_complete),
        ..SourceScanHooks::default()
    };
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(&fixture.ctx, &mut hooks, &mut |conversation| {
            bounded.push(serde_json::to_value(conversation).unwrap());
            Ok(())
        })
        .unwrap();
    assert_eq!(bounded, [expected]);
    assert_eq!(completions, [1]);
}

#[test]
fn deep_history_resolves_ancestry_without_recursion() {
    let mut rows = vec![model("model", None, "gpt-5", "openai")];
    let mut parent = "model".to_owned();
    for index in 0..10_000 {
        let id = format!("entry-{index}");
        rows.push(message(
            &id,
            Some(&parent),
            "assistant",
            json!("Saved reply"),
        ));
        parent = id;
    }
    let fixture = Fixture::new(&rows);
    let conversation = fixture.scan();
    assert_eq!(conversation.messages.len(), 10_000);
    assert!(
        conversation
            .messages
            .iter()
            .all(|m| m.author.as_deref() == Some("gpt-5"))
    );
    assert_eq!(conversation.metadata["active_branch_entry_count"], 10_001);
}
