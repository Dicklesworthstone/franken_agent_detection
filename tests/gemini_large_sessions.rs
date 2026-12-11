//! Native Gemini append logs can exceed 100 MiB while their final history is small.
//!
//! Replacements and controls follow google-gemini/gemini-cli at
//! 9b6e0265d16bbd29ca51e33c9e0c01dc4cec5e83, specifically
//! packages/core/src/services/chatRecordingService.ts (appendRecord, pushMessage,
//! rewindTo and loadConversationRecord). Build real records incrementally;
//! neither fixture creation nor replay should retain every streamed version.
#![cfg(feature = "connectors")]

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, GeminiConnector, NormalizedConversation, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
const PARENT: &str = "7cda8188-6efa-4133-96d5-b88b86e72551";
const AGENT: &str = "5cba9177-50fa-4152-96d5-a85b86e72552";
const SUMMARY: &str = "Final history after a long Gemini session";
const TAIL: &str = "Searchable prompt beyond the former file size cap";

fn write_record(writer: &mut impl Write, record: &Value) {
    serde_json::to_writer(&mut *writer, record).unwrap();
    writer.write_all(b"\n").unwrap();
}

fn header(subagent: bool) -> Value {
    json!({
        "sessionId": if subagent { AGENT } else { PARENT },
        "projectHash": "large-project", "kind": if subagent { "subagent" } else { "main" },
        "startTime": "2026-12-01T10:00:00Z", "lastUpdated": "2026-12-01T10:00:01Z",
    })
}

fn message(id: &str, kind: &str, content: &str) -> Value {
    json!({"id": id, "type": kind, "content": content,
        "timestamp": "2026-12-01T10:00:01Z"})
}

fn native_path(root: &Path, subagent: bool, name: &str) -> PathBuf {
    let chats = root.join(".gemini/tmp/large-project/chats");
    let path = if subagent {
        chats.join(PARENT).join(format!("{AGENT}.jsonl"))
    } else {
        chats.join(name)
    };
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.with_file_name("unused-state"),
        vec![ScanRoot::remote(
            path.to_path_buf(),
            Origin::remote_with_host("large-gemini-source", "fixture-host"),
            Some(Platform::Linux),
        )],
        None,
    )
}

fn final_text() -> String {
    "Complete searchable answer survives compact metadata. ".repeat(4096)
}

fn arguments() -> Value {
    json!({"file_path": "src/parser.rs", "offset": 3, "limit": 25})
}

fn tokens() -> Value {
    json!({"input": 1000, "output": 100, "cached": 600,
        "thoughts": 50, "tool": 20, "total": 1170})
}

fn write_large_source(path: &Path, subagent: bool) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    write_record(&mut writer, &header(subagent));
    write_record(&mut writer, &message("old-prompt", "user", "Before rewind"));
    // The producer appends the complete message every time it is replaced.
    // Keep only a single four-MiB payload in the fixture writer as well.
    let payload = "A".repeat(4 * 1024 * 1024);
    for _ in 0..26 {
        writer
            .write_all(b"{\"id\":\"streamed\",\"type\":\"gemini\",\"content\":\"")
            .unwrap();
        writer.write_all(payload.as_bytes()).unwrap();
        writer
            .write_all(b"\",\"tokens\":{\"input\":9999,\"output\":9999,\"total\":19998}}\n")
            .unwrap();
    }
    write_record(
        &mut writer,
        &message("abandoned", "user", "Discarded branch"),
    );
    write_record(&mut writer, &json!({"$rewindTo": "streamed"}));
    write_record(
        &mut writer,
        &json!({"$set": {"messages": [
            message("prompt", "user", "Question before masking"),
            message("answer", "gemini", "Draft answer"),
        ]}}),
    );
    let mut answer = message("answer", "gemini", "Answer before masking");
    answer["model"] = "gemini-2.5-pro".into();
    answer["tokens"] = tokens();
    answer["toolCalls"] = json!([{
        "id": "read-1", "name": "read_file", "args": arguments(),
        "status": "success", "result": "Unmasked result",
    }]);
    write_record(&mut writer, &answer);
    write_record(
        &mut writer,
        &message("remove-me", "user", "Removed message"),
    );
    write_record(
        &mut writer,
        &message("follow-up", "user", "Follow-up question"),
    );
    write_record(
        &mut writer,
        &json!({"$patch": {
            "id": "answer", "content": [{"text": final_text()}],
            "toolCalls": [{"id": "read-1", "result": [{"functionResponse": {
                "id": "read-1", "name": "read_file", "response": {"output": "Final masked result"}
            }}]}],
            "updates": [{"id": "prompt", "content": "Final question"}],
            "removeIds": ["remove-me"], "orderIds": ["follow-up", "answer"],
        }}),
    );
    write_record(&mut writer, &message("tail", "user", TAIL));
    write_record(
        &mut writer,
        &json!({"$set": {"summary": SUMMARY,
            "directories": ["/work/final-project", "/work/shared"],
            "lastUpdated": "2026-12-01T10:05:00Z"}}),
    );
    writer.flush().unwrap();
    assert!(fs::metadata(path).unwrap().len() > 100 * MIB);
}

fn assert_history(conversation: &NormalizedConversation, path: &Path, subagent: bool) {
    assert_eq!(conversation.agent_slug, "gemini");
    assert_eq!(conversation.source_path, path);
    let expected_id = if subagent {
        format!(
            "subagent:{}",
            serde_json::to_string(&(PARENT, AGENT)).unwrap()
        )
    } else {
        PARENT.to_owned()
    };
    assert_eq!(
        conversation.external_id.as_deref(),
        Some(expected_id.as_str())
    );
    assert_eq!(conversation.title.as_deref(), Some(SUMMARY));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/work/final-project"))
    );
    assert_eq!(conversation.metadata["project_hash"], "large-project");
    assert_eq!(
        conversation.metadata["directories"],
        json!(["/work/final-project", "/work/shared"])
    );
    if subagent {
        assert_eq!(conversation.metadata["kind"], "subagent");
        assert_eq!(conversation.metadata["parent_session_id"], PARENT);
        assert_eq!(conversation.metadata["agent_id"], AGENT);
    }
    assert_eq!(conversation.messages.len(), 4);
    assert_eq!(conversation.messages[0].content, "Final question");
    assert_eq!(conversation.messages[1].content, "Follow-up question");
    assert_eq!(conversation.messages[3].content, TAIL);
    let answer = &conversation.messages[2];
    assert_eq!(answer.role, "assistant");
    assert_eq!(
        answer.content,
        format!(
            "{}\n[Tool: read_file]\n[Tool result: read_file] Final masked result",
            final_text()
        )
    );
    assert_eq!(answer.invocations.len(), 1);
    assert_eq!(answer.invocations[0].call_id.as_deref(), Some("read-1"));
    assert_eq!(answer.invocations[0].arguments, Some(arguments()));
    assert_eq!(answer.extra["tokens"], tokens());
    let usage = extract_tokens_for_agent("gemini", &answer.extra, &answer.content, &answer.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(1170));
    assert_eq!(usage.model_name.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(usage.tool_call_count, 1);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert!(message.extra.get("content").is_none());
        assert!(message.extra.get("toolCalls").is_none());
        assert!(serde_json::to_vec(&message.extra).unwrap().len() < 1024);
    }
}

#[test]
fn large_main_and_subagent_journals_replay_final_history_usage_and_source_receipts() {
    let temp = tempfile::tempdir().unwrap();
    for subagent in [false, true] {
        let path = native_path(temp.path(), subagent, "session-large.jsonl");
        write_large_source(&path, subagent);
        let connector = GeminiConnector::new();
        let ctx = context(&path);
        let before = fs::metadata(&path).unwrap();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].size_bytes, Some(before.len()));
        assert_eq!(discovered[0].origin, ctx.scan_roots[0].origin);
        assert_eq!(discovered[0].platform, Some(Platform::Linux));
        let collected = connector.scan(&ctx).unwrap();
        assert_eq!(collected.len(), 1);
        assert_history(&collected[0], &path, subagent);
        let mut streamed = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt: &SourceCompletion| {
                        assert_eq!(receipt.conversations_emitted, 1);
                        assert!(receipt.required_sidecars.is_empty());
                        completed.push(receipt.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    streamed.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(streamed).unwrap(),
            serde_json::to_value(collected).unwrap()
        );
        assert_eq!(completed, discovered);
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }
}

fn write_small(path: &Path) -> Value {
    let original = message("small", "user", "Healthy small source");
    let mut writer = BufWriter::new(File::create(path).unwrap());
    write_record(&mut writer, &header(false));
    write_record(&mut writer, &original);
    writer.flush().unwrap();
    original
}

#[test]
fn oversized_record_fails_without_partial_history_and_healthy_siblings_keep_raw_extras() {
    let temp = tempfile::tempdir().unwrap();
    let failed = native_path(temp.path(), false, "session-a-oversized.jsonl");
    let mut file = File::create(&failed).unwrap();
    write_record(&mut file, &header(false));
    write_record(
        &mut file,
        &message("prefix", "user", "Must not emit partial history"),
    );
    file.set_len(file.metadata().unwrap().len() + 100 * MIB + 1)
        .unwrap();
    drop(file);
    let healthy = failed.with_file_name("session-b-healthy.jsonl");
    let original = write_small(&healthy);
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let error = GeminiConnector::new()
        .scan_with_source_boundaries(
            &context(failed.parent().unwrap()),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(format!("{error:#}").contains("JSONL line"));
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].source_path, healthy);
    assert_eq!(emitted[0].messages[0].extra, original);
    assert_eq!(completed, [healthy]);
}

#[test]
fn legacy_whole_json_sessions_keep_the_file_size_cap() {
    let temp = tempfile::tempdir().unwrap();
    let oversized = native_path(temp.path(), false, "session-a-legacy.json");
    let mut session = header(false);
    session["messages"] = json!([message("legacy", "user", "Whole JSON remains capped")]);
    let mut writer = BufWriter::new(File::create(&oversized).unwrap());
    write_record(&mut writer, &session);
    let padding = vec![b' '; 1024 * 1024];
    for _ in 0..100 {
        writer.write_all(&padding).unwrap();
    }
    writer.flush().unwrap();
    assert!(fs::metadata(&oversized).unwrap().len() > 100 * MIB);
    let healthy = oversized.with_file_name("session-b-healthy.jsonl");
    let original = write_small(&healthy);
    let conversations = GeminiConnector::new()
        .scan(&context(oversized.parent().unwrap()))
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, healthy);
    assert_eq!(conversations[0].messages[0].extra, original);
}
