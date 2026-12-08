//! Account downloads are one resumable source, even when exported in shards.
#![cfg(feature = "chatgpt-zip")]

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    ChatGptConnector, Connector, Origin, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::json;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn bundle(path: &Path, files: &[(&str, &[u8])]) {
    let mut writer = ZipWriter::new(File::create(path).unwrap());
    for (name, bytes) in files {
        writer
            .start_file(
                *name,
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.to_owned())], None)
}

fn entry(text: &str) -> Vec<u8> {
    serde_json::to_vec(&json!([{"messages":[{"role":"user","content":text}]}])).unwrap()
}

#[test]
fn exact_local_and_copied_downloads_stream_only_conversations_with_one_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("download.ZIP");
    bundle(
        &file,
        &[
            ("index.html", b"viewer"),
            ("conversations-001.json", &entry("Second")),
            ("conversations-000.json", &entry("First")),
            ("account.json", b"private"),
            (
                "attachments/conversations.json",
                b"not a conversation shard",
            ),
        ],
    );
    let connector = ChatGptConnector::new();
    let remote = ScanRoot::remote(temp.path().to_owned(), Origin::remote("host"), None)
        .with_mirrored_source_path("/downloads/download.ZIP");
    let local = context(&file);
    for ctx in [
        local,
        ScanContext::with_roots(PathBuf::new(), vec![remote], None),
    ] {
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        let mut rows = Vec::new();
        let mut receipts = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |done| {
                        receipts.push((done.source.clone(), done.conversations_emitted));
                        Ok(())
                    }),
                    ..Default::default()
                },
                &mut |conversation| {
                    rows.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(receipts, [(sources[0].clone(), 2)]);
        assert_eq!(rows[0].messages[0].content, "First");
        assert_eq!(rows[1].messages[0].content, "Second");
        assert_eq!(rows[0].source_path, file);
        assert_eq!(rows[0].metadata["export_member"], "conversations-000.json");
        assert_ne!(rows[0].external_id, rows[1].external_id);
        assert_eq!(
            connector.scan(&ctx).unwrap()[0].external_id,
            rows[0].external_id
        );
    }
    assert!(connector.scan(&context(temp.path())).unwrap().is_empty());
}

#[test]
fn unrelated_archives_and_invalid_later_shards_never_emit_partial_history() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("download.zip");
    let connector = ChatGptConnector::new();
    std::fs::write(&file, b"unrelated ZIP candidate").unwrap();
    assert!(
        connector
            .discover_source_files(&context(&file))
            .unwrap()
            .is_empty()
    );
    for files in [
        vec![("conversations.json", b"[]".as_slice())],
        vec![
            ("index.html", b"".as_slice()),
            ("../conversations.json", b"[]"),
        ],
    ] {
        bundle(&file, &files);
        assert!(
            connector
                .discover_source_files(&context(&file))
                .unwrap()
                .is_empty()
        );
    }
    bundle(
        &file,
        &[
            ("chat.html", b""),
            ("conversations-000.json", &entry("valid")),
            ("conversations-001.json", b"not JSON"),
        ],
    );
    let err = connector
        .scan_with_source_boundaries(
            &context(&file),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("corrupt archive completed")),
                ..Default::default()
            },
            &mut |_| panic!("validated only the first shard"),
        )
        .unwrap_err();
    assert!(format!("{err:#}").contains("conversations-001.json"));
}

#[test]
fn callback_errors_stop_and_changed_or_skipped_downloads_do_not_complete() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("download.zip");
    let entries = entry("prompt");
    let files = [
        ("chat.html", b"".as_slice()),
        ("conversations.json", entries.as_slice()),
    ];
    bundle(&file, &files);
    let connector = ChatGptConnector::new();
    let ctx = context(&file);
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| false),
                on_source_complete: Some(&mut |_| panic!("skipped archive completed")),
            },
            &mut |_| panic!("skipped archive delivered"),
        )
        .unwrap();
    let error = connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("sink failure completed")),
                ..Default::default()
            },
            &mut |_| Err(std::io::Error::other("consumer stopped").into()),
        )
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().to_string(),
        "consumer stopped"
    );
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("changed archive completed")),
                ..Default::default()
            },
            &mut |_| {
                delivered += 1;
                File::options().append(true).open(&file)?.write_all(b"x")?;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 1);
}

#[test]
fn duplicate_conversation_members_fail_before_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("download.zip");
    bundle(
        &path,
        &[
            ("chat.html", b""),
            ("conversations-000.json", &entry("First")),
            ("conversations-001.json", &entry("Second")),
        ],
    );
    // ZIP names occur in both the local file header and the central directory.
    let mut bytes = std::fs::read(&path).unwrap();
    let name = b"conversations-001.json";
    let offsets: Vec<_> = bytes
        .windows(name.len())
        .enumerate()
        .filter_map(|(i, window)| (window == name).then_some(i))
        .collect();
    assert_eq!(offsets.len(), 2);
    for i in offsets {
        bytes[i..i + name.len()].copy_from_slice(b"conversations-000.json");
    }
    std::fs::write(&path, bytes).unwrap();
    let connector = ChatGptConnector::new();
    let ctx = context(&path);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    let error = connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("ambiguous download completed")),
                ..Default::default()
            },
            &mut |_| panic!("ambiguous download emitted a conversation"),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("duplicate file names"));
}
