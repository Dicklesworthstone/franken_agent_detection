//! Long historical Bonsai archives must not disappear at an aggregate file cap.
#![cfg(feature = "connectors")]

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    BonsaiConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const STEM: &str = "2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd";
const CREATED: i64 = 1_767_323_045_678;
const IMAGE_COUNT: usize = 26;
const MIB: u64 = 1024 * 1024;

fn path(root: &Path) -> PathBuf {
    let path = root.join(format!("Bonsai/config/agent/sessions/project/{STEM}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn record(writer: &mut impl Write, value: &Value) {
    serde_json::to_writer(&mut *writer, value).unwrap();
    writer.write_all(b"\n").unwrap();
}

fn header() -> Value {
    json!({"kind":"header","v":4,"storageVersion":1,
        "id":"01234567-89ab-4cde-8f01-23456789abcd","createdAt":CREATED,"cwd":"/large"})
}

fn question() -> Value {
    json!({"kind":"entry","seq":1,"id":"question","parentId":null,"type":"message",
        "timestamp":CREATED,"message":{"role":"user","content":"Review these screenshots"}})
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_path_buf(),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn assert_large(conversation: &NormalizedConversation) {
    assert_eq!(conversation.messages.len(), IMAGE_COUNT + 4);
    assert_eq!(
        conversation.metadata["tree"]["total_entry_count"],
        IMAGE_COUNT + 3
    );
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "tail");
    assert_eq!(conversation.metadata["usage_ledger_rows"], 1);
    assert_eq!(
        conversation.title.as_deref(),
        Some("Review these screenshots")
    );
    assert_eq!(
        conversation.messages.last().unwrap().content,
        "After the former aggregate cap"
    );
    for (index, image) in conversation
        .messages
        .iter()
        .skip(1)
        .take(IMAGE_COUNT)
        .enumerate()
    {
        assert_eq!(image.content, "[image: image/png]");
        assert_eq!(image.extra["cass"]["source_line"], index + 3);
        assert_eq!(image.extra["cass"]["attachments"][0]["content_index"], 0);
    }
    let bills: Vec<_> = conversation
        .messages
        .iter()
        .filter(|message| message.extra["cass"]["entry_kind"] == "usage")
        .collect();
    assert_eq!(bills.len(), 1);
    assert_eq!(bills[0].extra["cass"]["source_line"], IMAGE_COUNT + 3);
    let usage = extract_tokens_for_agent("bonsai", &bills[0].extra, "", "system");
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(15));
    assert_eq!(usage.model_name.as_deref(), Some("vision-model"));
    assert!(serde_json::to_vec(conversation).unwrap().len() < 100_000);
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
    }
}

#[test]
fn complete_archive_over_100_mib_preserves_tail_images_transactions_and_billing() {
    let temp = tempfile::tempdir().unwrap();
    let path = path(temp.path());
    let mut writer = BufWriter::new(File::create(&path).unwrap());
    record(&mut writer, &header());
    record(&mut writer, &question());
    let payload = "A".repeat(4 * 1024 * 1024);
    for index in 0..IMAGE_COUNT {
        let parent = if index == 0 {
            "question".to_owned()
        } else {
            format!("image-{}", index - 1)
        };
        let seq = index + 2;
        write!(writer, "{{\"kind\":\"entry\",\"seq\":{seq},\"id\":\"image-{index}\",\"parentId\":\"{parent}\",\"type\":\"message\",\"timestamp\":{CREATED},\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"image\",\"mimeType\":\"image/png\",\"data\":\"").unwrap();
        writer.write_all(payload.as_bytes()).unwrap();
        writer.write_all(b"\"}]}}\n").unwrap();
    }
    record(
        &mut writer,
        &json!([
            {"kind":"entry","seq":28,"id":"answer","parentId":"image-25","type":"message",
                "timestamp":CREATED + 1,"message":{"role":"assistant","content":"Reviewed",
                    "model":"vision-model","provider":"custom",
                    "usage":{"input":10,"output":3,"cacheRead":2,"cacheWrite":0}}},
            {"kind":"usage","seq":29,"id":"bill","entryId":"answer","adjustment":false,
                "usage":{"input":10,"output":3,"cacheRead":2,"cacheWrite":0}}
        ]),
    );
    record(
        &mut writer,
        &json!({"kind":"entry","seq":30,"id":"tail","parentId":"answer",
        "type":"message","timestamp":CREATED + 2,
        "message":{"role":"user","content":"After the former aggregate cap"}}),
    );
    writer.flush().unwrap();
    drop(writer);
    let before = fs::metadata(&path).unwrap();
    assert!(before.len() > 100 * MIB);

    let connector = BonsaiConnector::new();
    let ctx = context(&path);
    let collected = connector.scan(&ctx).unwrap();
    assert_eq!(collected.len(), 1);
    assert_large(&collected[0]);
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(collected).unwrap()
    );
    let after = fs::metadata(&path).unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

#[test]
fn oversized_transaction_discards_its_prefix_and_streams_healthy_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let broken = path(temp.path());
    let mut file = File::create(&broken).unwrap();
    record(&mut file, &header());
    record(&mut file, &question());
    // An oversized physical record must fail before its null bytes are parsed.
    file.set_len(file.metadata().unwrap().len() + 100 * MIB + 1)
        .unwrap();
    drop(file);

    let healthy = path(&temp.path().join("healthy"));
    let mut file = File::create(&healthy).unwrap();
    record(&mut file, &header());
    record(&mut file, &question());
    drop(file);
    let ctx = ScanContext::with_roots(
        temp.path().to_path_buf(),
        vec![ScanRoot::local(broken), ScanRoot::local(healthy.clone())],
        None,
    );
    let mut delivered = Vec::new();
    let error = BonsaiConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].source_path, healthy);
}

#[test]
fn unterminated_invalid_utf8_is_ignored_but_committed_corruption_is_atomic() {
    let temp = tempfile::tempdir().unwrap();
    let path = path(temp.path());
    let mut file = File::create(&path).unwrap();
    record(&mut file, &header());
    record(&mut file, &question());
    file.write_all(b"\xff").unwrap();
    drop(file);

    let connector = BonsaiConnector::new();
    let ctx = context(&path);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages.len(), 1);
    assert_eq!(
        conversations[0].metadata["store_notes"][0]["code"],
        "torn_final_marker"
    );
    File::options()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\n")
        .unwrap();

    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert!(delivered.is_empty());
    assert!(format!("{error:#}").contains("line 3"));
}

// Compact projection and liveness build on the bounded native reader above.
mod compact_projection {
    use std::fs::{self, File};
    use std::io::{self, BufWriter, Write};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use franken_agent_detection::{
        BonsaiConnector, Connector, NormalizedConversation, ScanContext, ScanRoot, SourceScanHooks,
        TokenDataSource, UnreadSources, extract_tokens_for_agent,
    };
    use serde_json::{Value, json};

    const MIB: u64 = 1024 * 1024;
    const CREATED: i64 = 1_796_119_200_000;
    const IMAGE_RECORDS: usize = 26;
    const TAIL: &str = "Searchable committed history beyond the former 100 MiB archive limit";

    fn native_path(root: &Path, index: u32) -> PathBuf {
        let directory = root.join("Bonsai/config/agent/sessions/--project--");
        fs::create_dir_all(&directory).unwrap();
        directory.join(format!(
            "2026-12-01T10-00-00-000Z_00000000-0000-4000-8000-{index:012x}.jsonl"
        ))
    }

    fn context(path: &Path) -> ScanContext {
        ScanContext::with_roots(
            path.to_owned(),
            vec![ScanRoot::local(path.to_owned())],
            None,
        )
    }

    fn header() -> Value {
        json!({"kind":"header","v":4,"storageVersion":1,
            "id":"00000000-0000-4000-8000-000000000001","createdAt":CREATED,
            "cwd":"/work/bonsai","parentSessionId":"origin"})
    }

    fn entry(seq: i64, id: &str, parent: Option<&str>, message: Value) -> Value {
        json!({"kind":"entry","seq":seq,"id":id,"parentId":parent,"type":"message",
            "timestamp":CREATED+seq,"message":message})
    }

    fn counts(input: i64, output: i64, cached: i64, written: i64) -> Value {
        json!({"input":input,"output":output,"cacheRead":cached,"cacheWrite":written})
    }

    fn charge(seq: i64, id: &str, linked: Option<&str>, adjustment: bool, usage: Value) -> Value {
        let mut value =
            json!({"kind":"usage","seq":seq,"id":id,"adjustment":adjustment,"usage":usage});
        if let Some(linked) = linked {
            value["entryId"] = linked.into();
        }
        value
    }

    fn record(writer: &mut impl Write, value: &Value) {
        serde_json::to_writer(&mut *writer, value).unwrap();
        writer.write_all(b"\n").unwrap();
    }

    fn full_text() -> String {
        "All searchable text survives streaming and compact projection. ".repeat(4096)
    }

    fn arguments() -> Value {
        json!({"path":"/work/bonsai/screenshot.png","limit":7,"options":["image","latest"]})
    }

    fn write_large_archive(path: &Path) {
        let mut writer = BufWriter::new(File::create(path).unwrap());
        record(&mut writer, &header());
        record(
            &mut writer,
            &entry(
                1,
                "question",
                None,
                json!({"role":"user","content":"Inspect the long archive"}),
            ),
        );
        let payload = "A".repeat(4 * 1024 * 1024);
        for index in 0..IMAGE_RECORDS {
            let seq = index + 2;
            let parent = if index == 0 {
                "question".to_owned()
            } else {
                format!("image-{}", index - 1)
            };
            let (kind, mime) = match index % 3 {
                0 => ("image", "image/png"),
                1 => ("image", "image/jpeg"),
                _ => ("image", "image/webp"),
            };
            write!(writer, "{{\"kind\":\"entry\",\"seq\":{seq},\"id\":\"image-{index}\",\"parentId\":\"{parent}\",\"type\":\"message\",\"timestamp\":{CREATED},\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"{kind}\",\"mimeType\":\"{mime}\",\"data\":\"").unwrap();
            writer.write_all(payload.as_bytes()).unwrap();
            writer.write_all(b"\"}]}}\n").unwrap();
        }
        record(
            &mut writer,
            &json!([
                entry(
                    28,
                    "answer",
                    Some("image-25"),
                    json!({"role":"assistant",
                    "model":"archive-model","provider":"explicit-gateway","usage":counts(12,4,3,1),
                    "content":[{"type":"text","text":full_text()},
                        {"type":"toolCall","id":"read-1","name":"inspect_image","arguments":arguments()}]})
                ),
                charge(29, "charge", Some("answer"), false, counts(12, 4, 3, 1)),
                entry(
                    30,
                    "result",
                    Some("answer"),
                    json!({"role":"toolResult","toolName":"inspect_image",
                    "toolCallId":"read-1","isError":false,"content":[
                        {"type":"text","text":"Complete tool result"},
                        {"type":"image","mimeType":"image/jpeg","data":"PRIVATE_RESULT_BYTES"}]})
                )
            ]),
        );
        record(
            &mut writer,
            &entry(
                31,
                "alternative",
                Some("question"),
                json!({"role":"assistant","content":"Abandoned branch"}),
            ),
        );
        record(
            &mut writer,
            &json!({"kind":"entry","seq":32,"id":"summary","parentId":"result","timestamp":CREATED+32,
                "type":"compaction","summary":"Earlier images summarized","tokensBefore":9000,
                "retainedTail":[{"role":"system","content":"PRIVATE_CHECKPOINT"}]}),
        );
        record(
            &mut writer,
            &json!([
                entry(33,"tail",Some("summary"),json!({"role":"user","content":TAIL})),
                {"kind":"value","seq":34,"op":"set","namespace":"pi.session.name","key":"","value":"Late archive title"},
                {"kind":"value","seq":35,"op":"set","namespace":"pi.branch.tip","key":"main","value":"tail"},
                charge(36,"adjustment",Some("answer"),true,counts(-1,-1,0,0)),
                charge(37,"cache-only",None,false,counts(0,0,4,0))
            ]),
        );
        writer.flush().unwrap();
        assert!(fs::metadata(path).unwrap().len() > 100 * MIB);
    }

    #[allow(clippy::too_many_lines)]
    fn assert_large_archive(conversation: &NormalizedConversation) {
        assert_eq!(conversation.agent_slug, "bonsai");
        assert_eq!(conversation.title.as_deref(), Some("Late archive title"));
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/work/bonsai"))
        );
        assert_eq!(conversation.metadata["parent_session"], "origin");
        assert_eq!(conversation.metadata["store"]["format_version"], 4);
        assert_eq!(conversation.metadata["tree"]["integrity"], "ok");
        assert_eq!(conversation.metadata["tree"]["total_entry_count"], 32);
        assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "tail");
        assert!(
            conversation.metadata["tree"]
                .get("active_context")
                .is_none()
        );
        assert_eq!(
            conversation.metadata["usage_accounting"],
            "bonsai_v4_ledger"
        );
        assert_eq!(conversation.metadata["usage_ledger_rows"], 3);
        assert_eq!(conversation.messages.len(), 35);
        let expected: Vec<u64> = (1..=33).chain([36, 37]).collect();
        assert_eq!(
            conversation
                .messages
                .iter()
                .map(|m| m.extra["seq"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        let mut billed = 0;
        let mut extra_bytes = 0;
        for (index, message) in conversation.messages.iter().enumerate() {
            assert_eq!(message.idx, i64::try_from(index).unwrap());
            extra_bytes += serde_json::to_vec(&message.extra).unwrap().len();
            let usage =
                extract_tokens_for_agent("bonsai", &message.extra, &message.content, &message.role);
            if message.extra["type"] == "usage" {
                assert_eq!(usage.data_source, TokenDataSource::Api);
                billed += usage.total_tokens().unwrap();
                assert!(message.created_at.is_none());
                assert!(message.content.is_empty());
                assert_eq!(message.extra["cass"]["on_active_branch"], false);
            } else {
                assert_eq!(message.extra["cass"]["compact_extra"], true);
                assert_eq!(usage.data_source, TokenDataSource::Suppressed);
                assert!(message.extra.pointer("/message/content").is_none());
                assert!(message.extra.get("summary").is_none());
                assert!(message.extra["cass"].get("in_active_context").is_none());
            }
        }
        assert_eq!(billed, 22);
        assert!(
            extra_bytes < 40 * 1024,
            "raw payloads retained: {extra_bytes}"
        );
        for index in 0..IMAGE_RECORDS {
            let image = &conversation.messages[index + 1];
            let (kind, mime) = match index % 3 {
                0 => ("image", "image/png"),
                1 => ("image", "image/jpeg"),
                _ => ("image", "image/webp"),
            };
            assert_eq!(image.content, format!("[{kind}: {mime}]"));
            assert_eq!(image.extra["cass"]["source_line"], index + 3);
            assert_eq!(image.extra["cass"]["attachments"][0]["mimeType"], mime);
            assert_eq!(image.extra["cass"]["on_active_branch"], true);
        }
        let answer = &conversation.messages[27];
        assert!(answer.content.starts_with(&full_text()));
        assert_eq!(answer.invocations.len(), 1);
        assert_eq!(answer.invocations[0].name, "inspect_image");
        assert_eq!(answer.invocations[0].arguments, Some(arguments()));
        assert_eq!(answer.extra["cass"]["source_line"], 29);
        assert_eq!(answer.extra["message"]["usage"], counts(12, 4, 3, 1));
        let display_usage =
            extract_tokens_for_agent("bonsai", &answer.extra, &answer.content, &answer.role);
        assert_eq!(display_usage.tool_call_count, 1);
        let billed_answer = &conversation.messages[28];
        assert_eq!(billed_answer.extra["cass"]["source_line"], 29);
        let usage = extract_tokens_for_agent("bonsai", &billed_answer.extra, "", "system");
        assert_eq!(usage.model_name.as_deref(), Some("archive-model"));
        assert_eq!(usage.provider.as_deref(), Some("explicit-gateway"));
        let result = &conversation.messages[29];
        assert_eq!(result.role, "tool");
        assert_eq!(result.extra["message"]["toolCallId"], "read-1");
        assert!(result.content.contains("[image: image/jpeg]"));
        assert_eq!(result.extra["cass"]["attachments"][0]["content_index"], 1);
        assert_eq!(
            conversation.messages[30].extra["cass"]["on_active_branch"],
            false
        );
        assert_eq!(conversation.messages[32].content, TAIL);
        assert_eq!(conversation.messages[32].extra["cass"]["source_line"], 32);
        for ledger in &conversation.messages[33..] {
            let usage = extract_tokens_for_agent("bonsai", &ledger.extra, "", "system");
            assert!(usage.model_name.is_none());
            assert!(usage.provider.is_none());
            assert_eq!(ledger.extra["cass"]["source_line"], 32);
        }
        let serialized = serde_json::to_string(conversation).unwrap();
        assert!(!serialized.contains("PRIVATE_CHECKPOINT"));
        assert!(!serialized.contains("PRIVATE_RESULT_BYTES"));
        assert!(!serialized.contains(&"A".repeat(1024)));
    }

    fn write_small(path: &Path) {
        let mut file = File::create(path).unwrap();
        record(&mut file, &header());
        record(
            &mut file,
            &entry(
                1,
                "small",
                None,
                json!({"role":"user","content":"Healthy sibling"}),
            ),
        );
    }

    #[test]
    fn large_archive_keeps_tail_images_branches_and_ledger_and_detects_delivery_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let path = native_path(temp.path(), 1);
        write_large_archive(&path);
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = context(&path).with_progress_tick(Arc::new(move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        let connector = BonsaiConnector::new();
        let before = fs::metadata(&path).unwrap();
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].size_bytes, Some(before.len()));
        let collected = connector.scan(&ctx).unwrap();
        assert_eq!(collected.len(), 1);
        assert_large_archive(&collected[0]);
        assert!(ticks.load(Ordering::SeqCst) > 1);
        let after = fs::metadata(&path).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        let stale = ScanContext {
            since_ts: Some(i64::MAX),
            ..ctx
        };
        assert!(connector.scan(&stale).unwrap().is_empty());

        let healthy = native_path(temp.path(), 2);
        write_small(&healthy);
        let mut streamed = Vec::new();
        let mut receipts = 0;
        let error = connector
            .scan_with_source_boundaries(
                &context(path.parent().unwrap()),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        receipts += 1;
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    if conversation.source_path == path {
                        let replacement = path.with_extension("replacement");
                        write_small(&replacement);
                        fs::rename(replacement, &path).unwrap();
                    }
                    streamed.push(conversation);
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        assert_eq!(streamed.len(), 2);
        assert_eq!(
            serde_json::to_value(&streamed[0]).unwrap(),
            serde_json::to_value(&collected[0]).unwrap()
        );
        assert_eq!(streamed[1].source_path, healthy);
        assert_eq!(streamed[1].messages[0].content, "Healthy sibling");
        assert_eq!(
            streamed[1].messages[0].extra["message"]["content"],
            "Healthy sibling"
        );
        assert!(
            streamed[1].messages[0].extra["cass"]
                .get("compact_extra")
                .is_none()
        );
        // Bonsai intentionally has no durable receipts while a SQLite migration
        // can introduce a new source authority without changing the old archive.
        assert!(!connector.supports_source_boundaries());
        assert_eq!(receipts, 0);
    }

    #[test]
    fn torn_array_transactions_remain_atomic_when_a_later_ledger_write_is_invalid() {
        let temp = tempfile::tempdir().unwrap();
        let invalid = native_path(temp.path(), 1);
        write_small(&invalid);
        let mut file = fs::OpenOptions::new().append(true).open(&invalid).unwrap();
        let transaction = json!([
            entry(2,"uncommitted",Some("small"),json!({"role":"user","content":"Must not survive"})),
            {"kind":"usage","seq":3,"id":"invalid-charge","adjustment":false,"usage":{"input":5}}
        ]);
        write!(file, "{transaction}").unwrap();
        let before = fs::read(&invalid).unwrap();
        let connector = BonsaiConnector::new();
        let recovered = connector.scan(&context(&invalid)).unwrap();
        assert_eq!(recovered[0].messages.len(), 1);
        assert_eq!(
            recovered[0].metadata["store_notes"][0]["code"],
            "torn_final_marker"
        );
        assert_eq!(fs::read(&invalid).unwrap(), before);
        // A newline makes the entire array committed. A valid first write cannot
        // rescue a transaction whose later ledger write is invalid.
        writeln!(file).unwrap();
        record(
            &mut file,
            &entry(
                4,
                "later",
                Some("uncommitted"),
                json!({"role":"user","content":"Also forbidden"}),
            ),
        );
        drop(file);
        assert!(connector.scan(&context(&invalid)).is_err());

        let healthy = native_path(temp.path(), 2);
        write_small(&healthy);
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&context(healthy.parent().unwrap()), &mut |c| {
                delivered.push(c);
                Ok(())
            })
            .unwrap_err();
        assert!(format!("{error:#}").contains("1 source(s) could not be read completely"));
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].source_path, healthy);
        assert_eq!(delivered[0].messages[0].content, "Healthy sibling");
    }
}
