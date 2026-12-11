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
