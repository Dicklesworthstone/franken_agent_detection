//! Native message metadata and cache semantics follow Goose at
//! 60ff58bfce225d74828bf45834d1f8a4e221e67c:
//! <https://github.com/aaif-goose/goose/blob/60ff58bfce225d74828bf45834d1f8a4e221e67c/crates/oi-kit-provider-types/src/conversation/token_usage.rs>
//! and message.rs. agents/state_machine/usage.rs attaches per-message usage
//! only to assistant replies, separately from session/compaction ledgers.
#![cfg(feature = "connectors")]

use franken_agent_detection::{TokenDataSource, token_extraction::extract_tokens_for_agent};
use serde_json::{Value, json};

fn reply(usage: Value) -> Value {
    json!({
        "model":"old-session-model", "provider":"old-session-provider",
        "metadata": {
            "inference": {"provider":"anthropic", "requestedModel":"claude-sonnet-latest",
                "resolvedModel":"claude-sonnet-4-6"},
            "usage": usage,
        },
        "cass":{"tool_call_count":2},
    })
}

#[test]
fn native_cache_inclusive_input_becomes_disjoint_buckets() {
    let raw = reply(
        json!({"inputTokens":500,"outputTokens":40,"totalTokens":540,
        "cacheReadTokens":300,"cacheWriteTokens":50}),
    );
    let usage = extract_tokens_for_agent("goose", &raw, "reply", "assistant");
    assert_eq!(usage.input_tokens, Some(150));
    assert_eq!(usage.output_tokens, Some(40));
    assert_eq!(usage.cache_read_tokens, Some(300));
    assert_eq!(usage.cache_creation_tokens, Some(50));
    assert_eq!(usage.total_tokens(), Some(540));
    assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-4-6"));
    assert_eq!(usage.provider.as_deref(), Some("anthropic"));
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.tool_call_count, 2);
}

#[test]
fn zero_and_partial_recorded_usage_are_not_replaced_with_estimates() {
    for value in [
        json!({"inputTokens":0,"outputTokens":0}),
        json!({"outputTokens":0}),
    ] {
        let usage = extract_tokens_for_agent(
            "goose",
            &reply(value),
            "long enough to estimate",
            "assistant",
        );
        assert_eq!(usage.output_tokens, Some(0));
        assert_eq!(usage.total_tokens(), Some(0));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }
    let usage = extract_tokens_for_agent(
        "goose",
        &reply(json!({"cacheReadTokens":7})),
        "",
        "assistant",
    );
    assert_eq!(usage.input_tokens, None);
    assert_eq!(usage.cache_read_tokens, Some(7));
    assert_eq!(usage.data_source, TokenDataSource::Api);
}

#[test]
fn impossible_cache_breakdowns_do_not_inflate_recorded_input() {
    for (input, read, write) in [(20, 40, 1), (i64::MAX, i64::MAX, i64::MAX)] {
        let usage = extract_tokens_for_agent(
            "goose",
            &reply(json!({
                "inputTokens":input,"cacheReadTokens":read,"cacheWriteTokens":write,
            })),
            "reply",
            "assistant",
        );
        assert_eq!(usage.input_tokens, Some(input));
        assert_eq!(usage.total_tokens(), Some(input));
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_creation_tokens, None);
    }
    let usage = extract_tokens_for_agent(
        "goose",
        &reply(json!({"inputTokens":20,
        "outputTokens":-1,"cacheReadTokens":"17","cacheWriteTokens":-3})),
        "reply",
        "assistant",
    );
    assert_eq!(usage.input_tokens, Some(20));
    assert_eq!(usage.output_tokens, None);
    assert_eq!(usage.total_tokens(), Some(20));
}

#[test]
fn inference_fallback_and_legacy_model_metadata_remain_available() {
    let mut raw = reply(json!({"outputTokens":3}));
    raw["metadata"]["inference"]["resolvedModel"] = json!(" ");
    let usage = extract_tokens_for_agent("goose", &raw, "", "assistant");
    assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-latest"));
    raw["metadata"]["inference"] =
        json!({"resolvedModel":"", "requestedModel":null, "provider":""});
    let usage = extract_tokens_for_agent("goose", &raw, "", "assistant");
    assert_eq!(usage.model_name.as_deref(), Some("old-session-model"));
    assert_eq!(usage.provider.as_deref(), Some("old-session-provider"));
    let legacy = extract_tokens_for_agent(
        "goose",
        &json!({"modelConfig":{"modelName":"gpt-4o"}}),
        "reply",
        "assistant",
    );
    assert_eq!(legacy.model_name.as_deref(), Some("gpt-4o"));
    assert_eq!(legacy.provider.as_deref(), Some("openai"));
    assert_eq!(legacy.data_source, TokenDataSource::Estimated);
}

#[test]
fn only_assistant_replies_own_api_usage_and_tool_request_counts() {
    let raw = reply(json!({"inputTokens":999,"outputTokens":999}));
    for role in ["user", "tool", "system"] {
        let usage = extract_tokens_for_agent("goose", &raw, "four", role);
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert_eq!(usage.total_tokens(), Some(1));
        assert_eq!(usage.tool_call_count, 0);
        assert!(!usage.has_tool_calls);
    }
}

#[test]
fn native_requests_are_counted_once_and_results_are_not_invocations() {
    let mut raw = json!({"content":[
        {"type":"toolRequest","id":"call-1","toolCall":{"status":"success","value":{"name":"shell"}}},
        {"type":"toolResponse","id":"call-1","toolResult":{"status":"success","value":[]}},
        {"type":"toolRequest","id":"failed","toolCall":{"status":"error","value":{"name":"not-executable"},"error":{}}},
    ]});
    let usage = extract_tokens_for_agent("goose", &raw, "request", "assistant");
    assert_eq!(usage.tool_call_count, 1);
    raw["cass"] = json!({"tool_call_count":0});
    assert_eq!(
        extract_tokens_for_agent("goose", &raw, "request", "assistant").tool_call_count,
        0
    );
}

#[test]
fn session_and_total_only_counters_are_not_repeated_on_every_message() {
    let mut raw = reply(json!({"totalTokens":150}));
    raw["total_tokens"] = json!(10000);
    raw["usage"] = json!({"inputTokens":5000,"outputTokens":5000});
    let usage = extract_tokens_for_agent("goose", &raw, "four", "assistant");
    assert_eq!(usage.data_source, TokenDataSource::Estimated);
    assert_eq!(usage.input_tokens, None);
    assert_eq!(usage.output_tokens, Some(1));
}
