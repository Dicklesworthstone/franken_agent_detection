//! Per-response accounting in modern Codex rollouts.
//! Producer contract: openai/codex@c32c14c4a745f1cfe5ff4b654ceb051f71eab5ec,
//! protocol/src/protocol.rs and codex-api/src/sse/responses.rs.
#![cfg(feature = "connectors")]

use franken_agent_detection::{TokenDataSource, extract_codex_tokens};
use serde_json::{Value, json};

fn record(usage: Value) -> Value {
    json!({"type":"token_usage_record", "payload":{
        "thread_id":"thread", "turn_id":"turn", "session_id":"session",
        "root_turn_id":"root", "response_id":"response", "model":"gpt-5.4",
        "usage":usage,
        "turn_token_usage":{"input_tokens":9000,"output_tokens":8000},
        "thread_token_usage":{"input_tokens":90000,"output_tokens":80000}
    }})
}

#[test]
fn native_response_usage_splits_cache_subsets_without_counting_cumulative_totals() {
    let usage = extract_codex_tokens(&record(json!({
        "input_tokens":100,"cached_input_tokens":40,"cache_write_input_tokens":50,
        "output_tokens":10,"reasoning_output_tokens":5,"total_tokens":110
    })));
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.model_name.as_deref(), Some("gpt-5.4"));
    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.cache_read_tokens, Some(40));
    assert_eq!(usage.cache_creation_tokens, Some(50));
    assert_eq!(usage.output_tokens, Some(10));
    assert_eq!(usage.thinking_tokens, Some(5));
    assert_eq!(usage.total_tokens(), Some(110));
}

#[test]
fn cumulative_only_and_invalid_observations_do_not_become_api_usage() {
    for block in [
        Value::Null,
        json!({"total_tokens":12345}),
        json!({"input_tokens":-1,"output_tokens":"10","cache_write_input_tokens":-5}),
    ] {
        let usage = extract_codex_tokens(&record(block));
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert_eq!(usage.total_tokens(), None);
    }
    let mut tool_result = record(json!({"input_tokens":100,"output_tokens":10}));
    tool_result["type"] = "response_item".into();
    let usage = extract_codex_tokens(&tool_result);
    assert_eq!(usage.data_source, TokenDataSource::Estimated);
    assert_eq!(usage.model_name, None);
    assert_eq!(usage.total_tokens(), None);
}

#[test]
fn native_cache_write_counts_survive_compact_attachments_and_legacy_events() {
    let block = json!({"input_tokens":100,"cached_input_tokens":40,
        "cache_write_input_tokens":60,"output_tokens":10});
    for extra in [
        record(block.clone()),
        json!({"cass":{"token_usage":block.clone(),"model":"gpt-5.4"}}),
        json!({"type":"event_msg","payload":{"type":"token_count",
            "info":{"last_token_usage":block}}}),
    ] {
        let usage = extract_codex_tokens(&extra);
        assert_eq!(usage.input_tokens, Some(0));
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.cache_creation_tokens, Some(60));
        assert_eq!(usage.total_tokens(), Some(110));
    }
}

#[test]
fn inconsistent_cache_subsets_do_not_inflate_input_or_overflow() {
    for (input, read, written, expected_write) in [
        (100, 40, 70, None),
        (100, 101, 60, Some(60)),
        (i64::MAX, i64::MAX, i64::MAX, None),
    ] {
        let usage = extract_codex_tokens(&record(json!({
            "input_tokens":input,"cached_input_tokens":read,
            "cache_write_input_tokens":written,"output_tokens":0
        })));
        assert_eq!(usage.cache_creation_tokens, expected_write);
        assert_eq!(usage.total_tokens(), Some(input));
        assert!(usage.input_tokens.unwrap() >= 0);
    }
}

#[test]
fn explicit_zero_and_partial_cache_writes_remain_api_measurements() {
    let zero = extract_codex_tokens(&record(json!({"cache_write_input_tokens":0})));
    assert_eq!(zero.data_source, TokenDataSource::Api);
    assert_eq!(zero.cache_creation_tokens, Some(0));
    assert_eq!(zero.total_tokens(), Some(0));
    let partial = extract_codex_tokens(&record(json!({"cache_write_input_tokens":12})));
    assert_eq!(partial.input_tokens, None);
    assert_eq!(partial.cache_creation_tokens, Some(12));
    assert_eq!(partial.total_tokens(), Some(12));
}
