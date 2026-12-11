//! `OpenHands` V0 persists one model response on every action from that response.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, ExtractedTokenUsage, NormalizedConversation, NormalizedMessage, OpenHandsConnector,
    ScanContext, ScanRoot, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

fn response(id: &str, prompt: i64, completion: i64) -> Value {
    json!({
        "id":id,"model":"claude-recorded",
        "usage":{"prompt_tokens":prompt,"completion_tokens":completion,"total_tokens":prompt+completion},
        "choices":[{"message":{"content":"PRIVATE_RESPONSE_ENVELOPE"}}],
        "headers":{"private":"PRIVATE_RESPONSE_ENVELOPE"}
    })
}

fn action(id: u64, kind: &str, args: Value, response: Value) -> Value {
    json!({
        "id":id,"timestamp":"2025-08-02T12:00:01","source":"agent","action":kind,"args":args,
        "tool_call_metadata":{
            "function_name":if kind=="run" { "execute_bash" } else { kind },
            "tool_call_id":format!("call-{id}"),"total_calls_in_response":2,"model_response":response
        },
        "llm_metrics":{"accumulated_token_usage":{"prompt_tokens":999_999}}
    })
}

fn run(id: u64, response: Value) -> Value {
    action(
        id,
        "run",
        json!({"command":"true","thought":format!("Action {id}")}),
        response,
    )
}

fn observation(id: u64, cause: u64) -> Value {
    json!({
        "id":id,"timestamp":"2025-08-02T12:00:02","source":"environment",
        "observation":"run","cause":cause,"content":"Tool result",
        "extras":{"metadata":{"exit_code":0}}
    })
}

fn write_session(root: &Path, events: &[Value]) -> PathBuf {
    let path = root.join(".openhands/sessions/billed/events");
    fs::create_dir_all(&path).unwrap();
    for event in events {
        let id = event["id"].as_u64().unwrap();
        fs::write(path.join(format!("{id}.json")), event.to_string()).unwrap();
    }
    path.parent().unwrap().to_owned()
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_owned(),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

fn scan(path: &Path) -> NormalizedConversation {
    let connector = OpenHandsConnector::new();
    let sources = connector.discover_source_files(&context(path)).unwrap();
    let before: Vec<_> = sources
        .iter()
        .map(|source| {
            (
                source.source_path.clone(),
                fs::read(&source.source_path).unwrap(),
            )
        })
        .collect();
    let mut conversations = connector.scan(&context(path)).unwrap();
    assert_eq!(conversations.len(), 1);
    for (path, bytes) in before {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
    conversations.remove(0)
}

fn usage(message: &NormalizedMessage) -> ExtractedTokenUsage {
    extract_tokens_for_agent("openhands", &message.extra, &message.content, &message.role)
}

fn api_total(conversation: &NormalizedConversation) -> i64 {
    conversation
        .messages
        .iter()
        .map(usage)
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .filter_map(|usage| usage.total_tokens())
        .sum()
}

#[test]
fn native_sibling_actions_share_one_api_bill_and_retain_both_tool_calls() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = response("response-1", 100, 20);
    native["usage"]["prompt_tokens_details"] =
        json!({"cached_tokens":30,"cache_creation_tokens":10});
    native["usage"]["completion_tokens_details"] = json!({"reasoning_tokens":5});
    let first = run(1, native.clone());
    let mut result = observation(2, 1);
    result["tool_call_metadata"] = first["tool_call_metadata"].clone();
    let events = vec![first, result, run(3, native), observation(4, 3)];
    let path = write_session(temp.path(), &events);
    let conversation = scan(&path);
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(api_total(&conversation), 120);
    let first = &conversation.messages[0];
    let second = &conversation.messages[2];
    let billed = usage(first);
    assert_eq!(billed.data_source, TokenDataSource::Api);
    assert_eq!(billed.input_tokens, Some(60));
    assert_eq!(billed.output_tokens, Some(20));
    assert_eq!(billed.cache_read_tokens, Some(30));
    assert_eq!(billed.cache_creation_tokens, Some(10));
    assert_eq!(billed.thinking_tokens, Some(5));
    assert_eq!(usage(second).data_source, TokenDataSource::Suppressed);
    for message in [first, second] {
        assert_eq!(message.author.as_deref(), Some("claude-recorded"));
        assert_eq!(
            usage(message).model_name.as_deref(),
            Some("claude-recorded")
        );
        assert_eq!(usage(message).tool_call_count, 1);
        assert_eq!(message.invocations.len(), 1);
        assert_eq!(message.invocations[0].name, "execute_bash");
        assert_eq!(
            message.extra["cass"]["tool_result"]["content"],
            "Tool result"
        );
    }
    assert_eq!(first.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(second.invocations[0].call_id.as_deref(), Some("call-3"));
    assert_ne!(
        usage(&conversation.messages[1]).data_source,
        TokenDataSource::Api
    );
    let serialized = serde_json::to_string(&conversation).unwrap();
    assert!(!serialized.contains("PRIVATE_RESPONSE_ENVELOPE"));
    assert!(!serialized.contains("999999"));

    // The same native Timeline serves complete save_trajectory_path exports.
    let export = temp.path().join("trajectory.json");
    fs::write(&export, serde_json::to_vec(&events).unwrap()).unwrap();
    let exported = scan(&export);
    assert_eq!(api_total(&exported), 120);
    assert_eq!(
        serde_json::to_value(&exported.messages).unwrap(),
        serde_json::to_value(&conversation.messages).unwrap()
    );
    let mut streamed = Vec::new();
    OpenHandsConnector::new()
        .scan_with_callback(&context(&path), &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        json!([conversation])
    );
}

#[test]
fn equal_counts_from_different_native_responses_are_not_deduplicated() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_session(
        temp.path(),
        &[
            run(1, response("first-response", 100, 20)),
            run(2, response("second-response", 100, 20)),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(api_total(&conversation), 240);
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| usage(message).data_source == TokenDataSource::Api)
    );
}

#[test]
fn late_conflict_revokes_prior_api_counts_without_erasing_tool_results_or_model() {
    for conflict in ["count", "model", "malformed"] {
        let temp = tempfile::tempdir().unwrap();
        let native = response("same-response", 100, 20);
        let mut changed = native.clone();
        match conflict {
            "count" => changed["usage"]["prompt_tokens"] = 101.into(),
            "model" => changed["model"] = "other-recorded-model".into(),
            _ => changed["usage"]["prompt_tokens"] = "not a count".into(),
        }
        let path = write_session(
            temp.path(),
            &[
                run(1, native.clone()),
                observation(2, 1),
                run(3, native),
                observation(4, 3),
                run(5, changed),
            ],
        );
        let conversation = scan(&path);
        assert_eq!(api_total(&conversation), 0, "{conflict}");
        assert_eq!(
            usage(&conversation.messages[0]).data_source,
            TokenDataSource::Estimated
        );
        for index in [0, 2, 4] {
            let message = &conversation.messages[index];
            assert_eq!(
                message.extra["cass"]["openhands_usage"]["status"],
                "conflicting_response_metadata"
            );
            assert!(
                message.extra["cass"]["openhands_usage"]
                    .get("input_tokens")
                    .is_none()
            );
            assert_eq!(message.invocations.len(), 1);
            assert_eq!(usage(message).tool_call_count, 1);
        }
        assert_eq!(
            usage(&conversation.messages[2]).data_source,
            TokenDataSource::Suppressed
        );
        assert_eq!(
            usage(&conversation.messages[4]).data_source,
            TokenDataSource::Suppressed
        );
        assert_eq!(
            conversation.messages[0].extra["cass"]["tool_result"]["content"],
            "Tool result"
        );
        assert_eq!(
            conversation.messages[2].extra["cass"]["tool_result"]["content"],
            "Tool result"
        );
        assert_eq!(
            conversation.messages[0].author.as_deref(),
            Some("claude-recorded")
        );
    }
}

#[test]
fn missing_native_ids_and_unmatched_cumulative_metrics_keep_estimation() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = response("", 100, 20);
    native.as_object_mut().unwrap().remove("id");
    let mut first = run(1, native.clone());
    first["response_id"] = "not-native-persisted-identity".into();
    first["args"]["response_id"] = "also-not-native-persisted-identity".into();
    let path = write_session(
        temp.path(),
        &[
            first,
            run(2, native),
            json!({"id":3,"source":"agent","action":"message","args":{"content":"Message-only answer"},
            "llm_metrics":{"accumulated_token_usage":{"prompt_tokens":5000,"completion_tokens":500}}}),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(api_total(&conversation), 0);
    for message in &conversation.messages {
        assert_eq!(usage(message).data_source, TokenDataSource::Estimated);
    }
    for message in &conversation.messages[..2] {
        assert_eq!(
            message.extra["cass"]["openhands_usage"]["status"],
            "missing_response_id"
        );
        assert!(
            message.extra["cass"]["openhands_usage"]
                .get("input_tokens")
                .is_none()
        );
        assert_eq!(message.author.as_deref(), Some("claude-recorded"));
    }
    assert!(conversation.messages[2].extra["cass"].is_null());
}

#[test]
#[allow(clippy::too_many_lines)]
fn billing_only_native_controls_preserve_zero_counts_and_share_the_response_group() {
    let temp = tempfile::tempdir().unwrap();
    let native = response("condense-call", 8, 2);
    let mut condense = action(1, "condensation_request", json!({}), native.clone());
    condense["message"] = "PRIVATE_RUNTIME_CONTROL_TEXT".into();
    let mut hidden = action(
        5,
        "finish",
        json!({"hidden":true}),
        response("hidden", 100, 20),
    );
    hidden["message"] = "PRIVATE_RUNTIME_CONTROL_TEXT".into();
    let mut malformed = response("bad-control", 30, 5);
    malformed["usage"]["completion_tokens"] = Value::Null;
    let path = write_session(
        temp.path(),
        &[
            condense,
            action(
                2,
                "finish",
                json!({"final_thought":""}),
                response("zero-call", 0, 0),
            ),
            action(
                3,
                "think",
                json!({"thought":""}),
                response("think-call", 5, 1),
            ),
            run(4, native),
            hidden,
            action(
                6,
                "change_agent_state",
                json!({}),
                response("unknown", 100, 20),
            ),
            action(
                7,
                "finish",
                json!({"final_thought":""}),
                response("", 100, 20),
            ),
            action(8, "think", json!({"thought":""}), malformed),
            json!({"id":9,"source":"user","action":"finish","args":{"final_thought":""},
            "tool_call_metadata":{"model_response":response("user-not-billed", 100, 20)}}),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(api_total(&conversation), 16);
    assert_eq!(conversation.title.as_deref(), Some("Action 4"));
    for (index, message) in conversation.messages[..3].iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.role, "system");
        assert!(message.content.is_empty());
        assert!(message.invocations.is_empty());
        assert_eq!(message.extra["cass"]["usage_only"], true);
        assert_eq!(usage(message).data_source, TokenDataSource::Api);
        assert_eq!(usage(message).tool_call_count, 0);
        assert!(message.created_at.is_some());
    }
    assert_eq!(usage(&conversation.messages[1]).total_tokens(), Some(0));
    assert_eq!(
        usage(&conversation.messages[3]).data_source,
        TokenDataSource::Suppressed
    );
    assert_eq!(conversation.messages[3].invocations.len(), 1);
    assert!(
        !serde_json::to_string(&conversation)
            .unwrap()
            .contains("PRIVATE_RUNTIME_CONTROL_TEXT")
    );
}

#[test]
fn legacy_creation_metadata_is_not_guessed_into_an_input_bucket() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = response("old-litellm", 100, 20);
    native["usage"]["cache_creation_input_tokens"] = 10.into();
    native["usage"]["prompt_tokens_details"] = json!({"cached_tokens":30});
    let path = write_session(temp.path(), &[run(1, native)]);
    let conversation = scan(&path);
    let message = &conversation.messages[0];
    let tokens = usage(message);
    assert_eq!(tokens.input_tokens, Some(70));
    assert_eq!(tokens.cache_read_tokens, Some(30));
    assert_eq!(tokens.cache_creation_tokens, None);
    assert_eq!(tokens.total_tokens(), Some(120));
    assert_eq!(
        message.extra["cass"]["openhands_usage"]["reported"]["cache_creation_input_tokens"],
        10
    );
}

#[test]
fn invalid_cache_subsets_keep_reported_inclusive_prompt_and_completion() {
    let temp = tempfile::tempdir().unwrap();
    let mut native = response("bad-cache", 100, 20);
    native["usage"]["prompt_tokens_details"] =
        json!({"cached_tokens":90,"cache_creation_tokens":20});
    let path = write_session(temp.path(), &[run(1, native)]);
    let conversation = scan(&path);
    let message = &conversation.messages[0];
    let tokens = usage(message);
    assert_eq!(tokens.data_source, TokenDataSource::Api);
    assert_eq!(tokens.input_tokens, Some(100));
    assert_eq!(tokens.output_tokens, Some(20));
    assert_eq!(tokens.cache_read_tokens, None);
    assert_eq!(tokens.cache_creation_tokens, None);
    assert_eq!(tokens.total_tokens(), Some(120));
    assert_eq!(
        message.extra["cass"]["openhands_usage"]["status"],
        "invalid_cache_breakdown"
    );
}

#[test]
fn normalization_marker_does_not_change_other_connectors_or_unmarked_sdk_messages() {
    let extra = json!({"model":"claude-recorded","cass":{"tool_call_count":1,
        "openhands_usage":{"source":"openhands_v0_model_response","data_source":"api",
            "input_tokens":60,"output_tokens":20,"cache_read_tokens":30,"cache_creation_tokens":10}}});
    let carrier = extract_tokens_for_agent("openhands", &extra, "", "system");
    assert_eq!(carrier.data_source, TokenDataSource::Api);
    assert_eq!(carrier.total_tokens(), Some(120));
    assert_eq!(carrier.tool_call_count, 1);
    let factory = extract_tokens_for_agent("factory", &extra, "Visible action", "assistant");
    assert_eq!(factory.data_source, TokenDataSource::Estimated);
    let unmarked =
        json!({"model":"claude-recorded","usage":{"prompt_tokens":100,"completion_tokens":20}});
    let sdk = extract_tokens_for_agent("openhands", &unmarked, "Visible message", "assistant");
    assert_eq!(sdk.data_source, TokenDataSource::Estimated);
}

#[test]
fn observation_copies_with_null_action_do_not_own_or_revoke_response_billing() {
    let temp = tempfile::tempdir().unwrap();
    let native = response("response-1", 100, 20);
    let mut before = observation(0, 1);
    before["source"] = "agent".into();
    before["action"] = Value::Null;
    before["tool_call_metadata"] =
        run(1, response("response-1", 500, 200))["tool_call_metadata"].clone();
    let mut after = observation(2, 1);
    after["source"] = "agent".into();
    after["action"] = Value::Null;
    after["tool_call_metadata"] = before["tool_call_metadata"].clone();
    let path = write_session(temp.path(), &[before, run(1, native), after]);
    let conversation = scan(&path);
    assert_eq!(api_total(&conversation), 120);
    assert_eq!(
        usage(&conversation.messages[1]).data_source,
        TokenDataSource::Api
    );
    for index in [0, 2] {
        let message = &conversation.messages[index];
        assert_eq!(message.role, "tool");
        assert!(message.extra.pointer("/cass/openhands_usage").is_none());
        assert_ne!(usage(message).data_source, TokenDataSource::Api);
    }
}

#[test]
fn positive_total_only_evidence_is_estimated_while_default_zero_total_keeps_components() {
    let temp = tempfile::tempdir().unwrap();
    let mut total_only = response("total-only", 0, 0);
    total_only["usage"]["total_tokens"] = 120.into();
    let mut default_total = response("components", 100, 20);
    default_total["usage"]["total_tokens"] = 0.into();
    let path = write_session(
        temp.path(),
        &[
            run(1, total_only.clone()),
            action(2, "finish", json!({"final_thought":""}), total_only),
            run(3, response("genuine-zero", 0, 0)),
            run(4, default_total),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(
        usage(&conversation.messages[0]).data_source,
        TokenDataSource::Estimated
    );
    assert_eq!(
        conversation.messages[0].extra["cass"]["openhands_usage"]["status"],
        "invalid_usage"
    );
    assert_eq!(
        usage(&conversation.messages[1]).data_source,
        TokenDataSource::Api
    );
    assert_eq!(usage(&conversation.messages[1]).total_tokens(), Some(0));
    assert_eq!(
        usage(&conversation.messages[2]).data_source,
        TokenDataSource::Api
    );
    assert_eq!(usage(&conversation.messages[2]).total_tokens(), Some(120));
    assert_eq!(api_total(&conversation), 120);
}
