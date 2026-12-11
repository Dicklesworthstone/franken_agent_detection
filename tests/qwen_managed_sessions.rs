//! Qwen Managed Session histories through public connector APIs.
#![cfg(feature = "qwen-managed")]

#[path = "support/qwen_managed_fixture.rs"]
mod fixture;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use fixture::{COMMIT, EVENT, Fixture, SESSION_ID, message_ids, record, text_record};
use franken_agent_detection::token_extraction::{TokenDataSource, extract_tokens_for_agent};
use franken_agent_detection::{Connector, DiscoveredSourceRole, QwenConnector};
use serde_json::json;

#[test]
fn large_native_engine_ownership_row_does_not_hide_managed_history() {
    let mut fixture = Fixture::new();
    // Legal producer ownership rows can be larger than a small prefix probe.
    fixture.rows[0]["version"] = json!("v".repeat(160 * 1024));
    fixture.add_message(text_record("u", None, "user", "After a large owner row"));
    let conversations = fixture.scan();
    assert_eq!(conversations.len(), 1);
    assert_eq!(message_ids(&conversations[0]), ["u"]);
    assert_eq!(conversations[0].metadata["format"], "managed_jsonl_v1");
}

#[test]
fn managed_history_restores_messages_tools_usage_and_precise_dependencies() {
    let mut fixture = Fixture::new();
    let user = fixture.add_message(text_record("u", None, "user", "Inspect the repository"));
    let mut assistant = record(
        "a",
        Some("u"),
        "assistant",
        &[
            json!({"thought":true,"text":"Check the relevant file"}),
            json!({"text":"Searching"}),
            json!({"functionCall":{"id":"call-1","name":"read_file","args":{"absolute_path":"/home/remote/project/lib.rs"}}}),
        ],
    );
    assistant["model"] = json!("qwen3-coder-plus");
    assistant["usageMetadata"] = json!({
        "promptTokenCount":100,"candidatesTokenCount":20,"totalTokenCount":120,
        "cachedContentTokenCount":5,"thoughtsTokenCount":2,"toolUsePromptTokenCount":0,
    });
    let assistant = fixture.add_message(assistant);
    let tool = fixture.add_message(record(
        "tool",
        Some("a"),
        "tool_result",
        &[json!({"functionResponse":{"id":"call-1","name":"read_file",
            "response":{"output":"pub fn detected() {}","__binary_injection__":"secret-binary"},
            "parts":[{"inlineData":{"data":"secret-binary"}}]}})],
    ));
    let answer = fixture.add_message(text_record(
        "answer",
        Some("tool"),
        "assistant",
        "The source is present",
    ));
    let title = fixture.add_title("Repository inspection");
    let before = fixture.snapshot();
    let connector = QwenConnector::new();
    let context = fixture.context(&fixture.path);
    let sources = connector.discover_source_files(&context).unwrap();
    let expected: BTreeSet<_> = [
        fixture.path.clone(),
        fixture.resource_path(&user),
        fixture.resource_path(&assistant),
        fixture.resource_path(&tool),
        fixture.resource_path(&answer),
        fixture.resource_path(&title),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        sources
            .iter()
            .map(|source| source.source_path.clone())
            .collect::<BTreeSet<_>>(),
        expected
    );
    let primary = sources
        .iter()
        .find(|source| source.source_path == fixture.path)
        .unwrap();
    assert_eq!(primary.role, DiscoveredSourceRole::PrimarySessionLog);
    assert!(primary.required_for_reconstruction);
    for reference in [&user, &assistant, &tool, &answer] {
        let source = sources
            .iter()
            .find(|source| source.source_path == fixture.resource_path(reference))
            .unwrap();
        assert_eq!(source.role, DiscoveredSourceRole::MetadataSidecar);
        assert!(source.required_for_reconstruction);
    }
    let conversations = connector.scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some(SESSION_ID));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/home/remote/project"))
    );
    assert_eq!(conversation.title.as_deref(), Some("Repository inspection"));
    assert_eq!(conversation.metadata["format"], "managed_jsonl_v1");
    assert_eq!(
        conversation.metadata["managed_session"]["committed_sequence"],
        5
    );
    assert_eq!(
        conversation.metadata["managed_session"]["title_source"],
        "manual"
    );
    assert_eq!(message_ids(conversation), ["u", "a", "tool", "answer"]);
    let message = &conversation.messages[1];
    assert_eq!(
        message.content,
        "[Thinking] Check the relevant file\nSearching\n[Tool: read_file]"
    );
    assert_eq!(message.invocations.len(), 1);
    assert_eq!(message.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        message.invocations[0].arguments.as_ref().unwrap()["absolute_path"],
        "/home/remote/project/lib.rs"
    );
    let usage = extract_tokens_for_agent("qwen", &message.extra, &message.content, &message.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(120));
    assert_eq!(message.extra["managedCommit"]["sequence"], 2);
    assert_eq!(conversation.messages[2].role, "tool");
    assert_eq!(
        conversation.messages[2].author.as_deref(),
        Some("read_file")
    );
    assert!(
        conversation.messages[2]
            .content
            .contains("pub fn detected() {}")
    );
    assert!(!conversation.messages[2].content.contains("secret-binary"));
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn uncommitted_and_torn_tail_are_not_history_or_resource_dependencies() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("u", None, "user", "Committed question"));
    let pending = fixture.add_message(text_record(
        "pending",
        Some("u"),
        "assistant",
        "Uncommitted answer",
    ));
    assert_eq!(fixture.rows.last().unwrap()["subtype"], COMMIT);
    fixture.rows.pop();
    fixture.persist();
    fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap()
        .write_all(b"{\"torn\":")
        .unwrap();
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["u"]);
    assert_eq!(
        conversations[0].metadata["managed_session"]["committed_sequence"],
        1
    );
    assert_eq!(
        conversations[0].metadata["managed_session"]["uncommitted_records"],
        2
    );
    let sources = QwenConnector::new()
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap();
    assert!(
        !sources
            .iter()
            .any(|source| source.source_path == fixture.resource_path(&pending))
    );
}

#[test]
fn forged_commit_content_is_a_retryable_scan_failure_without_delivery() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("u", None, "user", "Verified question"));
    let event = fixture
        .rows
        .iter_mut()
        .find(|row| row["subtype"] == EVENT)
        .unwrap();
    event["managedSession"]["payload"]["messageId"] = json!("forged-message");
    fixture.persist();
    let before = fixture.snapshot();
    let mut delivered = 0;
    let result =
        QwenConnector::new().scan_with_callback(&fixture.context(&fixture.path), &mut |_| {
            delivered += 1;
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(delivered, 0);
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn same_length_resource_corruption_cannot_yield_partial_success() {
    let mut fixture = Fixture::new();
    let reference = fixture.add_message(text_record("u", None, "user", "Authenticated text"));
    let path = fixture.resource_path(&reference);
    let mut bytes = fs::read(&path).unwrap();
    let offset = bytes
        .windows("Authenticated".len())
        .position(|part| part == b"Authenticated")
        .unwrap();
    bytes[offset] = b'X';
    fs::write(path, bytes).unwrap();
    let before = fixture.snapshot();
    assert!(
        QwenConnector::new()
            .scan(&fixture.context(&fixture.path))
            .is_err()
    );
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn chunked_bodies_preserve_split_unicode_and_fractional_resource_metadata() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("u", None, "user", "Explain the implementation"));
    let text = format!("{}🚀 done", "x".repeat(66_000));
    let mut body = text_record("a", Some("u"), "assistant", &text);
    body["usageMetadata"] =
        json!({"promptTokenCount":1,"candidatesTokenCount":2,"totalTokenCount":3,"cost":0.125});
    let bytes = serde_json::to_vec(&body).unwrap();
    let split = bytes
        .windows(4)
        .position(|part| part == "🚀".as_bytes())
        .unwrap()
        + 1;
    let left = fixture.put("part-left", "managed-message-part", &bytes[..split]);
    let right = fixture.put("part-right", "managed-message-part", &bytes[split..]);
    let manifest = fixture.put_json(
        "message-chunks",
        "managed-message-chunks",
        &json!({"parts":[left,right]}),
    );
    fixture.commit(&[(
        "message.committed",
        json!({"messageId":"a","parentMessageId":"u","role":"assistant","contentRef":manifest}),
    )]);
    let before = fixture.snapshot();
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["u", "a"]);
    assert_eq!(conversations[0].messages[1].content, text);
    assert_eq!(
        conversations[0].messages[1].extra["usageMetadata"]["cost"],
        json!(0.125)
    );
    let sources = QwenConnector::new()
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap();
    for reference in [&left, &right, &manifest] {
        assert!(sources.iter().any(|source| source.source_path
            == fixture.resource_path(reference)
            && source.required_for_reconstruction));
    }
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn latest_unreadable_optional_title_keeps_messages_and_does_not_reuse_an_old_title() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record(
        "u",
        None,
        "user",
        "Question supplies the fallback title",
    ));
    fixture.add_title("Old explicit title");
    let latest = fixture.add_title("New title whose resource disappeared");
    fs::remove_file(fixture.resource_path(&latest)).unwrap();
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["u"]);
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("Question supplies the fallback title")
    );
    assert!(conversations[0].metadata["managed_session"]["title_source"].is_null());
}

#[test]
fn active_branch_uses_original_record_parents_and_global_title_metadata() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("u", None, "user", "Root question"));
    fixture.add_message(text_record(
        "discarded",
        Some("u"),
        "assistant",
        "Abandoned answer",
    ));
    fixture.add_title("Title survives branch selection");
    fixture.add_message(text_record(
        "revision",
        Some("u"),
        "user",
        "Try another approach",
    ));
    fixture.add_message(text_record(
        "kept",
        Some("revision"),
        "assistant",
        "Revised answer",
    ));
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["u", "revision", "kept"]);
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("Title survives branch selection")
    );
    assert!(
        !conversations[0]
            .messages
            .iter()
            .any(|message| message.content.contains("Abandoned"))
    );
}

#[test]
fn managed_callback_cancellation_propagates_without_mutating_sources() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("u", None, "user", "Stop after delivery"));
    let before = fixture.snapshot();
    let connector = QwenConnector::new();
    assert!(connector.supports_streaming_scan());
    let mut delivered = 0;
    let result = connector.scan_with_callback(&fixture.context(&fixture.path), &mut |_| {
        delivered += 1;
        anyhow::bail!("cancel managed scan")
    });
    assert_eq!(delivered, 1);
    assert_eq!(result.unwrap_err().to_string(), "cancel managed scan");
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn resource_changes_during_progress_prevent_delivery() {
    let mut fixture = Fixture::new();
    let reference = fixture.add_message(text_record("u", None, "user", "Stable at discovery"));
    let path = fixture.resource_path(&reference);
    let context = fixture
        .context(&fixture.path)
        .with_progress_tick(Arc::new(move || {
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b" ")
                .unwrap();
        }));
    let mut delivered = 0;
    let result = QwenConnector::new().scan_with_callback(&context, &mut |_| {
        delivered += 1;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(delivered, 0);
}

#[test]
fn resource_changes_during_delivery_require_retry() {
    let mut fixture = Fixture::new();
    let reference = fixture.add_message(text_record("u", None, "user", "Stable until delivered"));
    let path = fixture.resource_path(&reference);
    let mut delivered = 0;
    let result =
        QwenConnector::new().scan_with_callback(&fixture.context(&fixture.path), &mut |_| {
            delivered += 1;
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b" ")
                .unwrap();
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(delivered, 1);
}

#[test]
fn managed_support_preserves_ordinary_native_sessions_in_the_same_runtime() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("managed", None, "user", "Managed history"));
    let other_id = "07c09e1e-9b87-401c-bdeb-6c357ab925f9";
    let other = fixture.path.with_file_name(format!("{other_id}.jsonl"));
    let mut native = text_record("native", None, "user", "Ordinary native history");
    native["sessionId"] = json!(other_id);
    fs::write(other, format!("{native}\n")).unwrap();
    let before = fixture.snapshot();
    let conversations = QwenConnector::new()
        .scan(&fixture.context(&fixture.runtime))
        .unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .any(|conversation| conversation.metadata["format"] == "jsonl"
                && conversation.messages[0].content == "Ordinary native history")
    );
    assert!(
        conversations
            .iter()
            .any(|conversation| conversation.metadata["format"] == "managed_jsonl_v1")
    );
    assert_eq!(fixture.snapshot(), before);
}
