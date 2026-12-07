#![cfg(feature = "connectors")]

use franken_agent_detection::token_extraction::{TokenDataSource, extract_tokens_for_agent};
use serde_json::Value;

#[test]
fn alma_usage_keeps_cache_and_reasoning_subsets_out_of_totals() {
    let mut extra = serde_json::json!({
        "model":"gpt-5", "cass":{"tool_call_count":2},
        "usage":{"inputTokens":100, "outputTokens":15, "totalTokens":115,
            "cachedInputTokens":50, "inputTokenDetails":{"cacheReadTokens":40,"cacheWriteTokens":5},
            "outputTokenDetails":{"reasoningTokens":10}}
    });
    let extract = |v: &Value| extract_tokens_for_agent("alma", v, "reply", "assistant");
    let usage = extract(&extra);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.input_tokens, Some(55));
    assert_eq!(usage.cache_read_tokens, Some(40));
    assert_eq!(usage.cache_creation_tokens, Some(5));
    assert_eq!(usage.thinking_tokens, Some(10));
    assert_eq!(usage.total_tokens(), Some(115));
    assert_eq!(usage.tool_call_count, 2);
    extra["usage"]["inputTokenDetails"]["cacheReadTokens"] = Value::from(150);
    assert_eq!(extract(&extra).total_tokens(), Some(115));
    assert_eq!(extract(&extra).cache_read_tokens, None);
    extra["usage"] =
        serde_json::json!({"promptTokens": 90, "completionTokens": 10, "cachedInputTokens":30});
    let legacy = extract(&extra);
    assert_eq!(legacy.input_tokens, Some(60));
    assert_eq!(legacy.cache_read_tokens, Some(30));
    assert_eq!(legacy.total_tokens(), Some(100));
    let user = extract_tokens_for_agent("alma", &extra, "question", "user");
    assert_eq!(user.data_source, TokenDataSource::Estimated);
    assert!(!user.has_tool_calls);
}
