//! Aggregate transcript size must not discard a long-running Pi/OMP session.
//! Real native records stay below the per-record bound; encoded media is
//! written incrementally so constructing a fixture does not retain its log.
#![cfg(feature = "connectors")]

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::token_extraction::TokenDataSource;
use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, PiAgentConnector, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, UnreadSources, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
const PAYLOAD_COUNT: usize = 26;
const LARGE_NAME: &str = "Long session after many media turns";
const TAIL_TEXT: &str = "This searchable turn is beyond the former 100 MiB file cap";

fn connector(slug: &str) -> Box<dyn Connector> {
    match slug {
        "pi_agent" => Box::new(PiAgentConnector::new()),
        "omp" => Box::new(OmpConnector::new()),
        _ => panic!("unexpected provider {slug}"),
    }
}

fn header() -> Value {
    json!({"type":"session","version":3,"id":"large-session",
        "cwd":"/work/original","provider":"openai","modelId":"initial-model",
        "timestamp":"2026-12-01T10:00:00Z"})
}

fn message(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
    json!({"type":"message","id":id,"parentId":parent,
        "timestamp":"2026-12-01T10:00:01Z","message":{"role":role,"content":content}})
}

fn write_record(writer: &mut impl Write, value: &Value) {
    serde_json::to_writer(&mut *writer, value).unwrap();
    writer.write_all(b"\n").unwrap();
}

fn full_text() -> String {
    "Full searchable transcript text must survive. ".repeat(4096)
}

fn arguments() -> Value {
    json!({"path":"/work/recording.wav","limit":7,"filters":["audio","recent"]})
}

fn write_large_source(path: &Path) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    write_record(&mut writer, &header());
    write_record(
        &mut writer,
        &message("prompt", None, "user", json!("Original request")),
    );
    write_record(
        &mut writer,
        &json!({"type":"model_change","id":"model","parentId":"prompt",
        "provider":"anthropic","modelId":"long-session-model","model":"long-session-model"}),
    );
    let payload = "A".repeat(4 * 1024 * 1024);
    for index in 0..PAYLOAD_COUNT {
        let parent = if index == 0 {
            "model".to_string()
        } else {
            format!("payload-{}", index - 1)
        };
        let (kind, mime) = if index % 2 == 0 {
            ("image", "image/png")
        } else {
            ("media", "video/mp4")
        };
        write!(writer, "{{\"type\":\"message\",\"id\":\"payload-{index}\",\"parentId\":\"{parent}\",\"timestamp\":\"2026-12-01T10:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"{kind}\",\"mimeType\":\"{mime}\",\"data\":\"").unwrap();
        writer.write_all(payload.as_bytes()).unwrap();
        writer.write_all(b"\"}]}}\n").unwrap();
    }
    let mut assistant = message(
        "assistant",
        Some("payload-25"),
        "assistant",
        json!([
            {"type":"text","text":full_text()},
            {"type":"toolCall","id":"read-1","name":"read_media","arguments":arguments()}
        ]),
    );
    assistant["message"]["usage"] = json!({"input":12,"output":4,"cacheRead":3,"cacheWrite":1});
    write_record(&mut writer, &assistant);
    let mut tool = message(
        "tool",
        Some("assistant"),
        "toolResult",
        json!([
            {"type":"text","text":"Complete tool output survives projection"}
        ]),
    );
    tool["message"]["toolCallId"] = "read-1".into();
    tool["message"]["toolName"] = "read_media".into();
    tool["message"]["isError"] = false.into();
    write_record(&mut writer, &tool);
    write_record(
        &mut writer,
        &message(
            "abandoned",
            Some("prompt"),
            "user",
            json!("Archived alternative"),
        ),
    );
    write_record(
        &mut writer,
        &json!({"type":"compaction","id":"compaction","parentId":"tool",
        "summary":"Earlier media was summarized","firstKeptEntryId":"assistant","tokensBefore":9000,
        "systemMessage":{"content":"Private system checkpoint must not enter searchable history"}}),
    );
    write_record(
        &mut writer,
        &json!({"type":"context_edit","id":"edit","parentId":"compaction",
        "targetId":"tool","replacement":null}),
    );
    write_record(
        &mut writer,
        &json!({"type":"session_info","id":"name","parentId":"edit","name":LARGE_NAME}),
    );
    write_record(
        &mut writer,
        &json!({"type":"custom","id":"binding","parentId":"abandoned",
        "customType":"pi.session.workdir.v1","data":{"originalCwd":"/work/original",
            "previousCwd":"/work/original","cwd":"/work/relocated","ignored":"opaque extension metadata"}}),
    );
    write_record(
        &mut writer,
        &json!({"type":"label","id":"label","parentId":"name",
        "targetId":"assistant","label":"Retained tool call"}),
    );
    write_record(
        &mut writer,
        &message("tail", Some("label"), "user", json!(TAIL_TEXT)),
    );
    writer.flush().unwrap();
    assert!(fs::metadata(path).unwrap().len() > 100 * MIB);
}

fn native_path(root: &Path, slug: &str, name: &str) -> PathBuf {
    let marker = if slug == "omp" { ".omp" } else { ".pi" };
    let path = root.join(marker).join("agent/sessions/project").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn link_large(source: &Path, path: &Path) {
    if fs::hard_link(source, path).is_err() {
        fs::copy(source, path).unwrap();
    }
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.with_file_name("unused-state"),
        vec![ScanRoot::local(root.to_path_buf())],
        None,
    )
}

#[allow(clippy::too_many_lines)]
fn assert_large_history(conversation: &NormalizedConversation, slug: &str) {
    assert_eq!(conversation.agent_slug, slug);
    assert_eq!(conversation.title.as_deref(), Some(LARGE_NAME));
    assert_eq!(conversation.messages.len(), PAYLOAD_COUNT + 6);
    assert_eq!(conversation.metadata["tree"]["integrity"], "ok");
    assert_eq!(
        conversation.metadata["tree"]["total_entry_count"],
        PAYLOAD_COUNT + 11
    );
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "tail");
    assert_eq!(conversation.metadata["tree"]["off_branch_message_count"], 1);
    assert_eq!(conversation.metadata["model_id"], "long-session-model");
    assert_eq!(conversation.metadata["provider"], "anthropic");
    if slug == "pi_agent" {
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/work/relocated"))
        );
        assert_eq!(
            conversation.metadata["workspace_binding"]["entry_id"],
            "binding"
        );
    } else {
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/work/original"))
        );
    }
    let mut extra_bytes = 0;
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.extra["cass"]["compact_extra"], true);
        assert!(message.extra.pointer("/message/content").is_none());
        assert!(message.extra.get("content").is_none());
        assert!(message.extra.get("summary").is_none());
        assert_eq!(
            message.extra["cass"]["on_active_branch"],
            index != PAYLOAD_COUNT + 3
        );
        extra_bytes += serde_json::to_vec(&message.extra).unwrap().len();
    }
    assert!(
        extra_bytes < 32 * 1024,
        "compact metadata retained large payloads: {extra_bytes}"
    );
    for index in 0..PAYLOAD_COUNT {
        let message = &conversation.messages[index + 1];
        assert_eq!(
            message.extra["cass"]["entry_id"],
            format!("payload-{index}")
        );
        assert_eq!(message.extra["cass"]["source_line"], index + 4);
        assert_eq!(message.extra["cass"]["in_active_context"], false);
        let (kind, mime) = if index % 2 == 0 {
            ("image", "image/png")
        } else {
            ("media", "video/mp4")
        };
        assert_eq!(message.content, format!("[{kind}: {mime}]"));
        assert_eq!(
            message.extra["cass"]["attachments"],
            json!([
                {"type":kind,"mimeType":mime,"content_index":0}
            ])
        );
    }
    let assistant = &conversation.messages[PAYLOAD_COUNT + 1];
    assert_eq!(assistant.extra["cass"]["entry_id"], "assistant");
    assert_eq!(
        assistant.content,
        format!(
            "{}\n[Tool: read_media] path=/work/recording.wav",
            full_text()
        )
    );
    assert_eq!(assistant.author.as_deref(), Some("long-session-model"));
    assert_eq!(assistant.invocations.len(), 1);
    assert_eq!(assistant.invocations[0].call_id.as_deref(), Some("read-1"));
    assert_eq!(assistant.invocations[0].arguments, Some(arguments()));
    assert_eq!(assistant.extra["cass"]["label"], "Retained tool call");
    assert_eq!(assistant.extra["cass"]["in_active_context"], true);
    let usage =
        extract_tokens_for_agent(slug, &assistant.extra, &assistant.content, &assistant.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(20));
    assert_eq!(usage.tool_call_count, 1);
    assert_eq!(usage.model_name.as_deref(), Some("long-session-model"));
    let tool = &conversation.messages[PAYLOAD_COUNT + 2];
    assert_eq!(tool.content, "Complete tool output survives projection");
    assert_eq!(tool.extra["message"]["toolCallId"], "read-1");
    assert_eq!(tool.extra["message"]["toolName"], "read_media");
    assert_eq!(tool.extra["message"]["isError"], false);
    assert_eq!(tool.extra["cass"]["in_active_context"], false);
    assert_eq!(tool.extra["cass"]["context_edit"], "omitted");
    let compaction = &conversation.messages[PAYLOAD_COUNT + 4];
    assert_eq!(
        compaction.content,
        "[compaction] Earlier media was summarized"
    );
    assert_eq!(compaction.extra["cass"]["in_active_context"], true);
    assert!(compaction.extra.get("systemMessage").is_none());
    let tail = conversation.messages.last().unwrap();
    assert_eq!(tail.extra["cass"]["entry_id"], "tail");
    assert_eq!(tail.extra["cass"]["source_line"], PAYLOAD_COUNT + 12);
    assert_eq!(tail.content, TAIL_TEXT);
    assert_eq!(tail.extra["cass"]["in_active_context"], true);
}

#[test]
fn pi_and_omp_index_complete_large_histories_with_compact_extras_and_source_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("large_source.jsonl");
    write_large_source(&source);
    for slug in ["pi_agent", "omp"] {
        let path = native_path(temp.path(), slug, "2026-12-01T10-00-00_large.jsonl");
        link_large(&source, &path);
        let connector = connector(slug);
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = context(&path).with_progress_tick(Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        let before = fs::metadata(&path).unwrap();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].size_bytes, Some(before.len()));
        let collected = connector.scan(&ctx).unwrap();
        assert!(
            ticks.load(Ordering::SeqCst) > 1,
            "large source must report progress while reading"
        );
        assert_eq!(collected.len(), 1);
        assert_large_history(&collected[0], slug);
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
            serde_json::to_value(&streamed).unwrap(),
            serde_json::to_value(&collected).unwrap()
        );
        if connector.supports_source_boundaries() {
            assert_eq!(completed, discovered);
        } else {
            assert!(completed.is_empty());
        }
        let after = fs::metadata(&path).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        let mut stale = ctx;
        stale.since_ts = Some(i64::MAX);
        assert!(connector.scan(&stale).unwrap().is_empty());
    }
}

fn write_small(path: &Path) -> Value {
    let record = message(
        "small",
        None,
        "user",
        json!([
            {"type":"text","text":"Healthy small session"},
            {"type":"image","mimeType":"image/png","data":"RAW_SMALL_MEDIA"}
        ]),
    );
    let mut file = File::create(path).unwrap();
    write_record(&mut file, &header());
    write_record(&mut file, &record);
    record
}

#[test]
fn a_large_source_replaced_by_the_consumer_never_receives_a_completion_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let path = native_path(temp.path(), "pi_agent", "a_large.jsonl");
    write_large_source(&path);
    let healthy = path.with_file_name("b_healthy.jsonl");
    write_small(&healthy);
    let connector = PiAgentConnector::new();
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    let error = connector
        .scan_with_source_boundaries(
            &context(path.parent().unwrap()),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                if conversation.source_path == path {
                    assert_large_history(&conversation, "pi_agent");
                    let replacement = path.with_extension("replacement");
                    write_small(&replacement);
                    fs::rename(replacement, &path).unwrap();
                }
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert_eq!(delivered, [path.clone(), healthy.clone()]);
    if connector.supports_source_boundaries() {
        assert_eq!(completed, [healthy]);
    } else {
        assert!(completed.is_empty());
    }
    assert!(fs::metadata(&path).unwrap().len() < MIB);
}

#[test]
fn oversized_records_fail_without_partial_history_and_healthy_small_siblings_remain_raw() {
    let temp = tempfile::tempdir().unwrap();
    for slug in ["pi_agent", "omp"] {
        let failed = native_path(temp.path(), slug, "a_oversized.jsonl");
        let mut file = File::create(&failed).unwrap();
        write_record(&mut file, &header());
        write_record(
            &mut file,
            &message(
                "prefix",
                None,
                "user",
                json!("Must not emit a partial session"),
            ),
        );
        // Sparse zeroes form one oversized physical record after a valid prefix.
        // It must fail at the byte bound before JSON recovery can skip it.
        file.set_len(file.metadata().unwrap().len() + 100 * MIB + 1)
            .unwrap();
        drop(file);
        let healthy = failed.with_file_name("b_healthy.jsonl");
        let original = write_small(&healthy);
        let connector = connector(slug);
        let ctx = context(failed.parent().unwrap());
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &ctx,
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
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].source_path, healthy);
        assert_eq!(emitted[0].messages.len(), 1);
        assert_eq!(emitted[0].messages[0].extra["message"], original["message"]);
        assert!(
            emitted[0].messages[0].extra["cass"]
                .get("compact_extra")
                .is_none()
        );
        if connector.supports_source_boundaries() {
            assert_eq!(completed, [healthy]);
        } else {
            assert!(completed.is_empty());
        }
        assert!(
            connector.scan(&ctx).is_err(),
            "collecting must not return a partial vector"
        );
    }
}
