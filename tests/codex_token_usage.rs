//! Codex records inclusive input/output counts and their cached/reasoning subsets.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;

use franken_agent_detection::{
    CodexConnector, Connector, ScanContext, ScanRoot, TokenDataSource, extract_codex_tokens,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn event(last: Value) -> Value {
    json!({"type":"event_msg","payload":{"type":"token_count","info":{
        "last_token_usage":last,
        "total_token_usage":{"input_tokens":90000,"output_tokens":80000}
    }}})
}

#[test]
fn rollout_and_raw_usage_split_cache_once_and_preserve_reasoning() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("rollout-usage.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    let assistant = json!({"type":"response_item","payload":{
        "type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]
    }});
    writeln!(file, "{assistant}").unwrap();
    let turn = event(json!({
        "input_tokens":42187,"cached_input_tokens":5504,"output_tokens":733,
        "reasoning_output_tokens":516,"total_tokens":42920
    }));
    writeln!(file, "{turn}").unwrap();
    drop(file);

    let ctx = ScanContext::with_roots(temp.path().join("cass"), vec![ScanRoot::local(path)], None);
    let conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 1);
    let extra = &messages[0].extra;
    assert_eq!(extra["cass"]["token_usage"]["input_tokens"], 42187);
    assert_eq!(extra["cass"]["token_usage"]["reasoning_output_tokens"], 516);
    for usage in [
        extract_codex_tokens(&turn),
        extract_tokens_for_agent("codex", extra, &messages[0].content, &messages[0].role),
    ] {
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.input_tokens, Some(36683));
        assert_eq!(usage.cache_read_tokens, Some(5504));
        assert_eq!(usage.output_tokens, Some(733));
        assert_eq!(usage.thinking_tokens, Some(516));
        assert_eq!(usage.total_tokens(), Some(42920));
    }
}

#[test]
fn incomplete_and_invalid_counters_do_not_inflate_totals() {
    let impossible = extract_codex_tokens(&event(json!({
        "input_tokens":10,"cached_input_tokens":11,"output_tokens":5,"reasoning_output_tokens":6
    })));
    assert_eq!(impossible.total_tokens(), Some(15));
    assert_eq!(impossible.cache_read_tokens, None);
    assert_eq!(impossible.thinking_tokens, None);

    let partial = extract_tokens_for_agent(
        "codex",
        &event(json!({"reasoning_output_tokens":7})),
        "some text",
        "assistant",
    );
    assert_eq!(partial.data_source, TokenDataSource::Api);
    assert_eq!(partial.thinking_tokens, Some(7));
    assert_eq!(partial.total_tokens(), None);

    let cached = extract_codex_tokens(&event(json!({"cached_input_tokens":5,"output_tokens":0})));
    assert_eq!(cached.input_tokens, None);
    assert_eq!(cached.total_tokens(), Some(5));
    assert_eq!(cached.output_tokens, Some(0));

    for last in [
        Value::Null,
        json!({"input_tokens":-1,"output_tokens":"wrong","total_tokens":8}),
    ] {
        let usage = extract_codex_tokens(&event(last));
        assert_eq!(usage.total_tokens(), None);
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
    }
}
