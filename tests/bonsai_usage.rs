//! Native format-4 billing is an independent ledger, including imported and
//! forked histories and API work that never becomes a transcript entry.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    BonsaiConnector, Connector, ExtractedTokenUsage, NormalizedConversation, NormalizedMessage,
    ScanContext, ScanRoot, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const STEM: &str = "2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd";
const CREATED: i64 = 1_767_323_045_678;

fn counts(input: i64, output: i64, cached: i64, written: i64) -> Value {
    json!({"input":input,"output":output,"cacheRead":cached,"cacheWrite":written})
}

fn entry(seq: i64, id: &str, parent: Option<&str>, message: Value) -> Value {
    json!({"kind":"entry","seq":seq,"id":id,"parentId":parent,"type":"message",
        "timestamp":CREATED + seq,"message":message})
}

fn assistant(seq: i64, id: &str, parent: Option<&str>, usage: Value) -> Value {
    entry(
        seq,
        id,
        parent,
        json!({"role":"assistant","content":"Answer",
        "model":"claude-native","provider":"explicit-gateway","usage":usage}),
    )
}

fn ledger(seq: i64, id: &str, linked: Option<&str>, adjustment: bool, usage: Value) -> Value {
    let mut row = json!({"kind":"usage","seq":seq,"id":id,"adjustment":adjustment,"usage":usage});
    if let Some(linked) = linked {
        row["entryId"] = linked.into();
    }
    row
}

fn archive(root: &Path, writes: &[Value]) -> PathBuf {
    let path = root.join(format!(
        "Bonsai/config/agent/sessions/--project--/{STEM}.jsonl"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let header = json!({"kind":"header","v":4,"storageVersion":1,
        "id":"01234567-89ab-4cde-8f01-23456789abcd","createdAt":CREATED,
        "cwd":"/project","parentSessionId":"parent"});
    let mut file = fs::File::create(&path).unwrap();
    writeln!(file, "{header}").unwrap();
    for write in writes {
        writeln!(file, "{write}").unwrap();
    }
    path
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_owned(),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

fn scan(path: &Path) -> NormalizedConversation {
    let before = fs::read(path).unwrap();
    let mut conversations = BonsaiConnector::new().scan(&context(path)).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(fs::read(path).unwrap(), before);
    conversations.remove(0)
}

fn extracted(message: &NormalizedMessage) -> ExtractedTokenUsage {
    extract_tokens_for_agent("bonsai", &message.extra, &message.content, &message.role)
}

fn billed_total(conversation: &NormalizedConversation) -> i64 {
    conversation
        .messages
        .iter()
        .filter_map(|m| extracted(m).total_tokens())
        .sum()
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_ledger_counts_linked_tools_summary_attempts_adjustments_and_cache_only_work() {
    let temp = tempfile::tempdir().unwrap();
    let mut call = assistant(2, "call", Some("question"), counts(100, 20, 30, 10));
    call["message"]["content"] =
        json!([{"type":"toolCall","id":"tc","name":"read","arguments":{}}]);
    let path = archive(
        temp.path(),
        &[
            entry(
                1,
                "question",
                None,
                json!({"role":"user","content":"Inspect this"}),
            ),
            call,
            ledger(
                3,
                "assistant-charge",
                Some("call"),
                false,
                counts(100, 20, 30, 10),
            ),
            entry(
                4,
                "result",
                Some("call"),
                json!({"role":"toolResult","toolName":"read",
            "toolCallId":"tc","content":"Result","usage":counts(5, 3, 0, 0)}),
            ),
            ledger(5, "tool-charge", Some("result"), false, counts(5, 3, 0, 0)),
            json!({"kind":"entry","seq":6,"id":"summary","parentId":"result","timestamp":CREATED+6,
            "type":"compaction","summary":"Kept summary","usage":counts(20, 4, 0, 0)}),
            ledger(7, "summary-attempt", None, false, counts(20, 4, 0, 0)),
            ledger(8, "correction", Some("call"), true, counts(-10, -2, -3, -1)),
            ledger(9, "cache-only", None, false, counts(0, 0, 7, 2)),
            json!({"kind":"value","op":"set","seq":10,"namespace":"pi.branch.tip","key":"main","value":"summary"}),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(billed_total(&conversation), 185);
    assert_eq!(
        conversation.metadata["usage_accounting"],
        "bonsai_v4_ledger"
    );
    assert_eq!(conversation.metadata["usage_ledger_rows"], 5);
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "summary");
    assert_eq!(conversation.metadata["tree"]["total_entry_count"], 4);
    let calls: usize = conversation
        .messages
        .iter()
        .map(|m| m.invocations.len())
        .sum();
    assert_eq!(calls, 1);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        let usage = extracted(message);
        if message.extra["type"] == "usage" {
            assert_eq!(usage.data_source, TokenDataSource::Api);
            assert_eq!(message.role, "system");
            assert!(message.content.is_empty());
            assert!(message.created_at.is_none());
            assert_eq!(message.extra["cass"]["usage_only"], true);
            assert_eq!(message.extra["cass"]["on_active_branch"], false);
            assert!(message.invocations.is_empty());
            if message.extra["id"] == "assistant-charge" {
                assert_eq!(usage.model_name.as_deref(), Some("claude-native"));
                assert_eq!(usage.provider.as_deref(), Some("explicit-gateway"));
                assert_eq!(message.extra["cass"]["source_line"], 4);
            } else {
                assert!(usage.model_name.is_none());
                assert!(usage.provider.is_none());
            }
        } else {
            assert_eq!(usage.data_source, TokenDataSource::Suppressed);
            assert!(!usage.has_token_data());
            if message.extra["id"] == "call" {
                assert_eq!(usage.tool_call_count, 1);
                assert_eq!(usage.model_name.as_deref(), Some("claude-native"));
                assert_eq!(usage.provider.as_deref(), Some("explicit-gateway"));
            }
        }
    }
    let mut streamed = Vec::new();
    BonsaiConnector::new()
        .scan_with_callback(&context(&path), &mut |c| {
            streamed.push(c);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        json!([conversation])
    );
}

#[test]
fn copied_fork_history_is_searchable_but_only_new_ledger_rows_charge_the_fork() {
    let temp = tempfile::tempdir().unwrap();
    let mut writes = vec![
        entry(
            1,
            "question",
            None,
            json!({"role":"user","content":"Inherited question"}),
        ),
        assistant(2, "inherited", Some("question"), counts(900, 100, 50, 20)),
    ];
    let path = archive(temp.path(), &writes);
    let fork = scan(&path);
    assert_eq!(fork.messages.len(), 2);
    assert_eq!(fork.messages[0].content, "Inherited question");
    assert_eq!(fork.metadata["usage_ledger_rows"], 0);
    assert!(
        fork.messages
            .iter()
            .all(|m| extracted(m).data_source == TokenDataSource::Suppressed)
    );
    writes.push(assistant(3, "new", Some("inherited"), counts(5, 1, 0, 0)));
    writes.push(ledger(
        4,
        "new-charge",
        Some("new"),
        false,
        counts(5, 1, 0, 0),
    ));
    archive(temp.path(), &writes);
    let updated = scan(&path);
    assert_eq!(billed_total(&updated), 6);
    assert_eq!(updated.metadata["tree"]["active_leaf_id"], "new");
    assert_eq!(updated.metadata["tree"]["total_entry_count"], 3);
}

#[test]
fn legacy_import_aggregate_is_counted_once_despite_repeated_display_counters() {
    let temp = tempfile::tempdir().unwrap();
    let mut imported = ledger(1, "import", None, true, counts(18, 4, 0, 0));
    imported["details"] = json!({"source":"v3-import","private":"PRIVATE_STATE"});
    let path = archive(
        temp.path(),
        &[
            imported,
            assistant(2, "old-answer", None, counts(10, 2, 0, 0)),
            entry(
                3,
                "old-tool",
                Some("old-answer"),
                json!({"role":"toolResult","content":"Old tool",
            "usage":counts(3, 1, 0, 0)}),
            ),
            json!({"kind":"entry","seq":4,"id":"old-summary","parentId":"old-tool","timestamp":CREATED+4,
            "type":"branch_summary","summary":"Old summary","usage":counts(5, 1, 0, 0)}),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(billed_total(&conversation), 22);
    assert_eq!(conversation.messages.len(), 4);
    let charge = &conversation.messages[0];
    assert_eq!(charge.extra["cass"]["usage_kind"], "adjustment");
    assert!(extracted(charge).model_name.is_none());
    assert!(charge.created_at.is_none());
    assert!(
        !serde_json::to_string(&conversation)
            .unwrap()
            .contains("PRIVATE_STATE")
    );
}

#[test]
fn ledger_only_session_keeps_zero_records_and_native_session_time_without_fake_turns() {
    let temp = tempfile::tempdir().unwrap();
    let path = archive(
        temp.path(),
        &[
            ledger(1, "zero", None, false, counts(0, 0, 0, 0)),
            ledger(2, "cache", Some("unknown-entry"), false, counts(0, 0, 7, 0)),
            json!({"kind":"value","op":"set","seq":3,"namespace":"pi.session.name","key":"","value":"Summary attempts"}),
        ],
    );
    let conversation = scan(&path);
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.started_at, Some(CREATED));
    assert!(conversation.ended_at.is_none());
    assert_eq!(conversation.title.as_deref(), Some("Summary attempts"));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/project"))
    );
    assert_eq!(
        conversation.external_id.as_deref(),
        Some(format!("bonsai:{STEM}:1").as_str())
    );
    assert_eq!(conversation.metadata["parent_session"], "parent");
    assert!(conversation.metadata.get("tree").is_none());
    assert_eq!(extracted(&conversation.messages[0]).total_tokens(), Some(0));
    assert_eq!(billed_total(&conversation), 7);
    assert!(
        conversation
            .messages
            .iter()
            .all(|m| m.created_at.is_none() && extracted(m).model_name.is_none())
    );
}

#[test]
fn malformed_committed_billing_rejects_whole_source_and_preserves_healthy_streaming() {
    let temp = tempfile::tempdir().unwrap();
    let mut invalid = ledger(3, "bad", None, false, counts(2, 1, 0, 0));
    invalid["usage"]["cacheRead"] = "not a counter".into();
    let path = archive(
        temp.path(),
        &[
            assistant(1, "answer", None, counts(20, 3, 0, 0)),
            json!([
                ledger(
                    2,
                    "good-but-atomic",
                    Some("answer"),
                    false,
                    counts(20, 3, 0, 0)
                ),
                invalid
            ]),
        ],
    );
    let mut delivered = Vec::new();
    let result = BonsaiConnector::new().scan_with_callback(&context(&path), &mut |c| {
        delivered.push(c);
        Ok(())
    });
    assert!(result.is_err());
    assert!(delivered.is_empty());

    let healthy_root = temp.path().join("healthy");
    let healthy = archive(
        &healthy_root,
        &[ledger(1, "bill", None, false, counts(3, 1, 0, 0))],
    );
    let ctx = ScanContext::with_roots(
        temp.path().to_owned(),
        vec![ScanRoot::local(path), ScanRoot::local(healthy.clone())],
        None,
    );
    let result = BonsaiConnector::new().scan_with_callback(&ctx, &mut |c| {
        delivered.push(c);
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].source_path, healthy);
    assert_eq!(billed_total(&delivered[0]), 4);
}

#[test]
fn torn_final_ledger_does_not_authorize_a_charge_until_committed() {
    let temp = tempfile::tempdir().unwrap();
    let path = archive(
        temp.path(),
        &[assistant(1, "answer", None, counts(8, 2, 0, 0))],
    );
    let charge = ledger(2, "bill", Some("answer"), false, counts(8, 2, 0, 0));
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(file, "{charge}").unwrap();
    let torn = scan(&path);
    assert_eq!(billed_total(&torn), 0);
    assert_eq!(torn.metadata["store_notes"][0]["code"], "torn_final_marker");
    writeln!(file).unwrap();
    let committed = scan(&path);
    assert_eq!(billed_total(&committed), 10);
    assert_eq!(committed.messages[1].extra["cass"]["source_line"], 3);
    assert!(committed.metadata.get("store_notes").is_none());
}

#[test]
fn signed_adjustments_and_display_suppression_are_scoped_to_bonsai_v4() {
    let adjustment = json!({"type":"usage","adjustment":true,"usage":counts(-5, -2, -3, -1),
        "cass":{"token_usage_scope":"bonsai_v4_ledger"}});
    let bonsai = extract_tokens_for_agent("bonsai", &adjustment, "", "system");
    assert_eq!(bonsai.data_source, TokenDataSource::Api);
    assert_eq!(bonsai.total_tokens(), Some(-11));
    for slug in ["pi_agent", "omp", "pi_durable", "openclaw", "mcode"] {
        let usage = extract_tokens_for_agent(slug, &adjustment, "", "system");
        assert_eq!(usage.total_tokens(), None, "{slug}");
        assert_eq!(usage.data_source, TokenDataSource::Estimated, "{slug}");
    }
    let display = json!({"type":"message","message":{"role":"assistant","usage":counts(8, 2, 0, 0)},
        "cass":{"token_usage_scope":"bonsai_v4_display"}});
    assert_eq!(
        extract_tokens_for_agent("bonsai", &display, "Answer", "assistant").data_source,
        TokenDataSource::Suppressed
    );
    assert_eq!(
        extract_tokens_for_agent("pi_agent", &display, "Answer", "assistant").total_tokens(),
        Some(10)
    );
}
