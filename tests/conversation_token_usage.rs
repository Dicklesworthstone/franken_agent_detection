//! Conversation accounting must preserve usage quality and native reply identity.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    NormalizedConversation, NormalizedMessage, TokenTotals, canonical_connector_slug,
    summarize_conversation_usage,
};
use serde_json::{Value, json};

fn message(role: &str, content: &str, extra: Value) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: role.into(),
        author: None,
        created_at: None,
        content: content.into(),
        extra,
        snippets: Vec::new(),
        invocations: Vec::new(),
    }
}

fn conversation(slug: &str, messages: Vec<NormalizedMessage>) -> NormalizedConversation {
    NormalizedConversation {
        agent_slug: slug.into(),
        external_id: Some("accounting-test".into()),
        title: None,
        workspace: None,
        source_path: "session.jsonl".into(),
        started_at: None,
        ended_at: None,
        metadata: json!({}),
        messages,
    }
}

fn claude(message_id: &str, request_id: &str, usage: Value) -> Value {
    json!({
        "message": {"id": message_id, "usage": usage},
        "requestId": request_id,
    })
}

fn compact_claude(message_id: &str, request_id: &str, usage: Value) -> Value {
    json!({"cass": {
        "message_id": message_id, "request_id": request_id, "token_usage": usage,
    }})
}

fn bonsai_ledger(input: i64, output: i64, read: i64, written: i64) -> Value {
    json!({
        "type": "usage", "id": "reused-record-id", "adjustment": true,
        "usage": {"input": input, "output": output, "cacheRead": read, "cacheWrite": written},
        "cass": {"token_usage_scope": "bonsai_v4_ledger"},
    })
}

#[test]
fn claude_aliases_merge_raw_and_compact_replies_without_collapsing_distinct_pairs() {
    for slug in ["claude", "claude_code", "claude-code"] {
        assert_eq!(canonical_connector_slug(slug), Some("claude"));
        let rows = vec![
            message(
                "assistant",
                "First block",
                claude(
                    "msg_1",
                    "req_1",
                    json!({"input_tokens": 100, "output_tokens": 50,
                           "cache_read_input_tokens": 20, "cache_creation_input_tokens": 5}),
                ),
            ),
            message(
                "assistant",
                "[Tool: Read]",
                compact_claude(
                    "msg_1",
                    "req_1",
                    json!({"input_tokens": 100, "output_tokens": 50,
                           "cache_read_tokens": 20, "cache_creation_tokens": 5}),
                ),
            ),
            message(
                "assistant",
                "Unmeasured sibling",
                claude("msg_1", "req_1", json!({})),
            ),
            message(
                "assistant",
                "New request",
                claude(
                    "msg_1",
                    "req_2",
                    json!({"input_tokens": 1, "output_tokens": 2}),
                ),
            ),
            message(
                "assistant",
                "New message",
                compact_claude(
                    "msg_2",
                    "req_1",
                    json!({"input_tokens": 4, "output_tokens": 5}),
                ),
            ),
        ];
        let summary = summarize_conversation_usage(&conversation(slug, rows)).unwrap();
        assert_eq!(summary.api.input_tokens, Some(105), "{slug}");
        assert_eq!(summary.api.output_tokens, Some(57), "{slug}");
        assert_eq!(summary.api.cache_read_tokens, Some(20), "{slug}");
        assert_eq!(summary.api.cache_creation_tokens, Some(5), "{slug}");
        assert_eq!(summary.api.total_tokens().unwrap(), Some(187), "{slug}");
        assert_eq!(summary.estimated.total_tokens().unwrap(), None, "{slug}");
        assert_eq!(summary.api_records, 3, "{slug}");
        assert_eq!(summary.duplicate_records, 2, "{slug}");
        assert_eq!(summary.estimated_records, 0, "{slug}");
        assert_eq!(summary.suppressed_records, 0, "{slug}");
        assert_eq!(summary.unmeasured_records, 0, "{slug}");
    }
}

#[test]
fn latest_valid_claude_fields_preserve_partial_updates_and_explicit_zero_corrections() {
    let rows = vec![
        // A two-pass summary must not charge an estimate for an early block
        // when a later block carries the same reply's measured usage.
        message(
            "assistant",
            "First streamed block",
            claude("msg", "req", json!({})),
        ),
        message(
            "assistant",
            "Initial counters",
            claude(
                "msg",
                "req",
                json!({"input_tokens": 100, "output_tokens": 9,
                       "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2}),
            ),
        ),
        message(
            "assistant",
            "Output update",
            compact_claude("msg", "req", json!({"output_tokens": 14})),
        ),
        message(
            "assistant",
            "Explicit zero",
            json!({
                "cass": {"message_id": " \t ", "request_id": null},
                "message": {"id": "msg", "usage": {"output_tokens": 0}},
                "requestId": "req",
            }),
        ),
        message(
            "assistant",
            "Corrected input and cache",
            compact_claude(
                "msg",
                "req",
                json!({"input_tokens": 80, "output_tokens": "invalid",
                       "cache_read_tokens": 0}),
            ),
        ),
        // Cancellation does not undo API work that was already reported.
        message(
            "assistant",
            "Interrupted",
            json!({"message": {"id": "msg", "stop_reason": "interrupted"}, "requestId": "req"}),
        ),
    ];
    let summary = summarize_conversation_usage(&conversation("claude_code", rows)).unwrap();
    assert_eq!(summary.api.input_tokens, Some(80));
    assert_eq!(summary.api.output_tokens, Some(0));
    assert_eq!(summary.api.cache_read_tokens, Some(0));
    assert_eq!(summary.api.cache_creation_tokens, Some(2));
    assert_eq!(summary.api.total_tokens().unwrap(), Some(82));
    assert_eq!(summary.estimated.total_tokens().unwrap(), None);
    assert_eq!(summary.api_records, 1);
    assert_eq!(summary.duplicate_records, 5);
    assert_eq!(summary.estimated_records, 0);
    assert_eq!(summary.unmeasured_records, 0);
}

#[test]
fn negative_claude_counters_do_not_erase_usage_or_manufacture_api_totals() {
    let rows = vec![
        message(
            "assistant",
            "Measured",
            claude(
                "msg",
                "req",
                json!({"input_tokens": 5, "output_tokens": 4,
                       "cache_read_input_tokens": 3, "cache_creation_input_tokens": 2}),
            ),
        ),
        message(
            "assistant",
            "Invalid compact update",
            compact_claude(
                "msg",
                "req",
                json!({"input_tokens": -1, "output_tokens": -2,
                       "cache_read_tokens": -3, "cache_creation_tokens": -4,
                       "data_source": "api"}),
            ),
        ),
        message(
            "assistant",
            "Invalid raw update",
            claude(
                "msg",
                "req",
                json!({"input_tokens": -5, "output_tokens": -6,
                       "cache_read_input_tokens": -7, "cache_creation_input_tokens": -8}),
            ),
        ),
        message(
            "assistant",
            "abcdefgh",
            claude(
                "negative-only",
                "req",
                json!({"input_tokens": -1, "output_tokens": -1,
                       "cache_read_input_tokens": -1, "cache_creation_input_tokens": -1}),
            ),
        ),
        message(
            "assistant",
            "Zero is measured",
            claude(
                "zero-only",
                "req",
                json!({"input_tokens": 0, "output_tokens": 0,
                       "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0}),
            ),
        ),
    ];
    let summary = summarize_conversation_usage(&conversation("claude", rows)).unwrap();
    assert_eq!(summary.api.input_tokens, Some(5));
    assert_eq!(summary.api.output_tokens, Some(4));
    assert_eq!(summary.api.cache_read_tokens, Some(3));
    assert_eq!(summary.api.cache_creation_tokens, Some(2));
    assert_eq!(summary.api.total_tokens().unwrap(), Some(14));
    assert_eq!(summary.estimated.output_tokens, Some(2));
    assert_eq!(summary.api_records, 2);
    assert_eq!(summary.duplicate_records, 2);
    assert_eq!(summary.estimated_records, 1);
    assert_eq!(summary.unmeasured_records, 0);
}

#[test]
fn incomplete_invalid_and_blank_claude_identities_remain_independent() {
    let independent = [
        json!({"message": {"id": "message-only", "usage": {"input_tokens": 1}}}),
        json!({"message": {"usage": {"input_tokens": 1}}, "requestId": "request-only"}),
        claude("", "req", json!({"input_tokens": 1})),
        claude("msg", " \t ", json!({"input_tokens": 1})),
        json!({"message": {"id": 7, "usage": {"input_tokens": 1}}, "requestId": "req"}),
        json!({"message": {"id": "msg", "usage": {"input_tokens": 1}}, "requestId": []}),
        json!({"message": {"usage": {"input_tokens": 1}}}),
    ];
    let mut rows = Vec::new();
    for raw in independent {
        rows.push(message("assistant", "First", raw.clone()));
        rows.push(message("assistant", "Second", raw));
    }
    let expected = rows.len();
    let summary = summarize_conversation_usage(&conversation("claude_code", rows)).unwrap();
    assert_eq!(
        summary.api.input_tokens,
        Some(i64::try_from(expected).unwrap())
    );
    assert_eq!(summary.api_records, expected);
    assert_eq!(summary.duplicate_records, 0);
    assert_eq!(summary.estimated_records, 0);
}

#[test]
fn claude_identity_preserves_exact_strings_and_tuple_boundaries() {
    let pairs = [
        ("msg", "req"),
        (" msg", "req"),
        ("msg", "req "),
        ("a:b", "c"),
        ("a", "b:c"),
    ];
    let rows = pairs
        .into_iter()
        .map(|(id, request)| {
            message(
                "assistant",
                "",
                claude(id, request, json!({"output_tokens": 1})),
            )
        })
        .collect();
    let summary = summarize_conversation_usage(&conversation("claude_code", rows)).unwrap();
    assert_eq!(summary.api.output_tokens, Some(5));
    assert_eq!(summary.api_records, 5);
    assert_eq!(summary.duplicate_records, 0);
}

#[test]
fn malformed_compact_identifiers_do_not_hide_valid_raw_aliases() {
    let rows = vec![
        message(
            "assistant",
            "",
            claude("msg", "req", json!({"output_tokens": 10})),
        ),
        message(
            "assistant",
            "",
            json!({
                "cass": {"message_id": {"invalid": true}, "request_id": []},
                "message": {"id": "msg", "usage": {"output_tokens": 2}},
                "requestId": "req",
            }),
        ),
    ];
    let summary = summarize_conversation_usage(&conversation("claude", rows)).unwrap();
    assert_eq!(summary.api.output_tokens, Some(2));
    assert_eq!(summary.api_records, 1);
    assert_eq!(summary.duplicate_records, 1);
}

#[test]
fn all_unmeasured_claude_blocks_keep_their_independent_content_estimates() {
    let rows = vec![
        message(
            "assistant",
            "abcdefgh",
            claude("msg", "req", json!({})),
        ),
        message(
            "assistant",
            "abcdefghijkl",
            compact_claude("msg", "req", json!({})),
        ),
    ];
    let summary = summarize_conversation_usage(&conversation("claude", rows)).unwrap();
    assert_eq!(summary.api.total_tokens().unwrap(), None);
    assert_eq!(summary.estimated.output_tokens, Some(5));
    assert_eq!(summary.api_records, 0);
    assert_eq!(summary.estimated_records, 2);
    assert_eq!(summary.duplicate_records, 0);
}

#[test]
fn api_zero_estimates_and_unknown_records_keep_distinct_quality() {
    let rows = vec![
        message(
            "assistant",
            "Measured zero",
            claude(
                "msg",
                "req",
                json!({"input_tokens": 0, "output_tokens": 0}),
            ),
        ),
        message("user", "12345678", json!({})),
        message("assistant", "abcdefghijkl", json!({})),
        message("assistant", "", json!({})),
    ];
    let summary = summarize_conversation_usage(&conversation("claude_code", rows)).unwrap();
    assert_eq!(summary.api.total_tokens().unwrap(), Some(0));
    assert_eq!(summary.api.cache_read_tokens, None);
    assert_eq!(summary.estimated.input_tokens, Some(2));
    assert_eq!(summary.estimated.output_tokens, Some(3));
    assert_eq!(summary.estimated.total_tokens().unwrap(), Some(5));
    assert_eq!(summary.api_records, 1);
    assert_eq!(summary.estimated_records, 2);
    assert_eq!(summary.unmeasured_records, 1);
}

#[test]
fn cline_finish_and_shelley_fork_rows_are_neither_billed_nor_estimated() {
    for (slug, extra) in [
        (
            "cline",
            json!({"type": "say", "say": "api_req_finished",
                   "text": "{\"tokensIn\":100,\"tokensOut\":20}"}),
        ),
        (
            "shelley",
            json!({"fork_copied": true,
                   "usage": {"input_tokens": 100, "output_tokens": 20}}),
        ),
    ] {
        let rows = vec![message(
            "assistant",
            "Searchable copied or bookkeeping content",
            extra,
        )];
        let summary = summarize_conversation_usage(&conversation(slug, rows)).unwrap();
        assert_eq!(summary.api.total_tokens().unwrap(), None, "{slug}");
        assert_eq!(summary.estimated.total_tokens().unwrap(), None, "{slug}");
        assert_eq!(summary.suppressed_records, 1, "{slug}");
        assert_eq!(summary.api_records, 0, "{slug}");
        assert_eq!(summary.estimated_records, 0, "{slug}");
        assert_eq!(summary.unmeasured_records, 0, "{slug}");
    }
}

#[test]
fn bonsai_display_suppression_and_signed_ledger_adjustments_are_preserved() {
    let rows = vec![
        message(
            "assistant",
            "Inherited answer",
            json!({"type": "message",
                   "message": {"role": "assistant", "usage": {"input": 900, "output": 100}},
                   "cass": {"token_usage_scope": "bonsai_v4_display"}}),
        ),
        message("system", "", bonsai_ledger(100, 20, 30, 10)),
        message("system", "", bonsai_ledger(-10, -2, -3, -1)),
        message("system", "", bonsai_ledger(0, 0, 0, 0)),
    ];
    let summary = summarize_conversation_usage(&conversation("bonsai", rows)).unwrap();
    assert_eq!(summary.api.input_tokens, Some(90));
    assert_eq!(summary.api.output_tokens, Some(18));
    assert_eq!(summary.api.cache_read_tokens, Some(27));
    assert_eq!(summary.api.cache_creation_tokens, Some(9));
    assert_eq!(summary.api.total_tokens().unwrap(), Some(144));
    assert_eq!(summary.estimated.total_tokens().unwrap(), None);
    assert_eq!(summary.api_records, 3);
    assert_eq!(summary.suppressed_records, 1);
    assert_eq!(summary.duplicate_records, 0);
    let negative = conversation(
        "bonsai",
        vec![message("system", "", bonsai_ledger(-5, -2, -3, -1))],
    );
    let negative = summarize_conversation_usage(&negative).unwrap();
    assert_eq!(negative.api.total_tokens().unwrap(), Some(-11));
}

#[test]
fn claude_identity_fields_do_not_deduplicate_other_providers() {
    let raw = json!({
        "message": {"role": "assistant", "usage": {"input": 1, "output": 2}},
        "cass": {"message_id": "same-message", "request_id": "same-request"},
    });
    let rows = vec![
        message("assistant", "", raw.clone()),
        message("assistant", "", raw),
    ];
    let summary = summarize_conversation_usage(&conversation("openclaw/main", rows)).unwrap();
    assert_eq!(summary.api.total_tokens().unwrap(), Some(6));
    assert_eq!(summary.api_records, 2);
    assert_eq!(summary.duplicate_records, 0);
}

#[test]
fn reasoning_is_measured_but_never_added_twice_to_the_additive_total() {
    let rows = vec![message(
        "assistant",
        "Answer",
        json!({"usage": {"input_tokens": 4, "output_tokens": 8, "reasoning_tokens": 3}}),
    )];
    let summary = summarize_conversation_usage(&conversation("antigravity", rows)).unwrap();
    assert_eq!(summary.api.thinking_tokens, Some(3));
    assert_eq!(summary.api.total_tokens().unwrap(), Some(12));
    assert_eq!(summary.estimated.total_tokens().unwrap(), None);

    let reasoning_only = conversation(
        "antigravity",
        vec![message(
            "assistant",
            "Reasoning",
            json!({"usage": {"reasoning_tokens": 7}}),
        )],
    );
    let summary = summarize_conversation_usage(&reasoning_only).unwrap();
    assert_eq!(summary.api.thinking_tokens, Some(7));
    assert_eq!(summary.api.total_tokens().unwrap(), None);
    assert_eq!(summary.api_records, 1);
    assert_eq!(summary.estimated_records, 0);
    assert_eq!(summary.unmeasured_records, 0);
}

#[test]
fn signed_accumulation_allows_intermediate_overflow_when_the_final_total_fits() {
    for input in [[i64::MAX, 1, -1], [-1, i64::MAX, 1]] {
        let rows = input
            .into_iter()
            .map(|value| message("system", "", bonsai_ledger(value, 0, 0, 0)))
            .collect();
        let summary = summarize_conversation_usage(&conversation("bonsai", rows)).unwrap();
        assert_eq!(summary.api.input_tokens, Some(i64::MAX));
        assert_eq!(summary.api.total_tokens().unwrap(), Some(i64::MAX));
        assert_eq!(summary.api_records, 3);
    }
}

#[test]
fn component_overflow_is_reported_instead_of_saturating() {
    for input in [[i64::MAX, 1], [i64::MIN, -1]] {
        let rows = input
            .into_iter()
            .map(|value| message("system", "", bonsai_ledger(value, 0, 0, 0)))
            .collect();
        let error = summarize_conversation_usage(&conversation("bonsai", rows)).unwrap_err();
        assert_eq!(error.scope, "api");
        assert_eq!(error.field, "input_tokens");
    }
    let rows = vec![
        message(
            "assistant",
            "",
            json!({"usage": {"reasoning_tokens": i64::MAX}}),
        ),
        message(
            "assistant",
            "",
            json!({"usage": {"reasoning_tokens": 1}}),
        ),
    ];
    let error = summarize_conversation_usage(&conversation("antigravity", rows)).unwrap_err();
    assert_eq!(error.scope, "api");
    assert_eq!(error.field, "thinking_tokens");
}

#[test]
fn total_overflow_is_separate_from_valid_component_totals() {
    let row = message(
        "assistant",
        "",
        claude(
            "msg",
            "req",
            json!({"input_tokens": i64::MAX, "output_tokens": 1}),
        ),
    );
    let summary = summarize_conversation_usage(&conversation("claude", vec![row])).unwrap();
    assert_eq!(summary.api.input_tokens, Some(i64::MAX));
    assert_eq!(summary.api.output_tokens, Some(1));
    assert_eq!(summary.api.total_tokens().unwrap_err().scope, "total");

    let thinking_only = TokenTotals {
        thinking_tokens: Some(i64::MAX),
        ..Default::default()
    };
    assert_eq!(thinking_only.total_tokens().unwrap(), None);
}

#[test]
fn an_empty_conversation_has_unknown_totals_and_no_records() {
    let summary = summarize_conversation_usage(&conversation("claude_code", Vec::new())).unwrap();
    assert_eq!(summary.api.total_tokens().unwrap(), None);
    assert_eq!(summary.estimated.total_tokens().unwrap(), None);
    assert_eq!(summary.api_records, 0);
    assert_eq!(summary.estimated_records, 0);
    assert_eq!(summary.suppressed_records, 0);
    assert_eq!(summary.duplicate_records, 0);
    assert_eq!(summary.unmeasured_records, 0);
}
