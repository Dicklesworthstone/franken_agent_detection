//! Exercise opt-in streaming with real loose files and compressed ZIP members.
#![cfg(feature = "chatgpt-zip")]

use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    ChatGptConnector, Connector, ScanContext, ScanRoot, SourceScanHooks,
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.to_owned())], None)
}

#[test]
fn large_accounts_stream_loose_and_zipped_with_atomic_validation() {
    const CHILD: &str = "FAD_TEST_CHATGPT_LARGE_EXPORT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // Environment configuration is process-wide. Isolate it from concurrent scans.
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "large_accounts_stream_loose_and_zipped_with_atomic_validation",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("CASS_CHATGPT_EXPORT_MAX_BYTES", "110000000")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let loose = dir.path().join("conversations.json");
    let zip = dir.path().join("download.zip");
    let mut out = BufWriter::new(File::create(&loose).unwrap());
    out.write_all(br#"[{"id":"early","messages":[{"role":"user","content":"one"}]},"#)
        .unwrap();
    let spaces = [b' '; 65536];
    for _ in 0..1600 {
        out.write_all(&spaces).unwrap();
    }
    out.write_all(br#"{"id":"late","messages":[{"role":"assistant","content":"two"}]}]"#)
        .unwrap();
    drop(out.into_inner().unwrap());
    assert!(fs::metadata(&loose).unwrap().len() > 100 * 1024 * 1024);

    let mut archive = ZipWriter::new(File::create(&zip).unwrap());
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    archive.start_file("index.html", options).unwrap();
    archive.start_file("conversations.json", options).unwrap();
    io::copy(&mut File::open(&loose).unwrap(), &mut archive).unwrap();
    archive.finish().unwrap();
    let connector = ChatGptConnector::new();
    for path in [&loose, &zip] {
        let mut rows = Vec::new();
        let mut receipts = Vec::new();
        connector
            .scan_with_source_boundaries(
                &context(path),
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |done| {
                        receipts.push(done.conversations_emitted);
                        Ok(())
                    }),
                    ..Default::default()
                },
                &mut |conversation| {
                    rows.push((
                        conversation.external_id.unwrap(),
                        conversation.messages[0].content.clone(),
                    ));
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            rows,
            [
                ("early".into(), "one".into()),
                ("late".into(), "two".into())
            ]
        );
        assert_eq!(receipts, [2]);
    }
    let sink_error = connector
        .scan_with_source_boundaries(
            &context(&loose),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("sink failure completed the source")),
                ..Default::default()
            },
            &mut |_| Err(io::Error::other("indexer stopped").into()),
        )
        .unwrap_err();
    assert_eq!(
        sink_error.downcast_ref::<io::Error>().unwrap().to_string(),
        "indexer stopped"
    );

    let original_size = fs::metadata(&loose).unwrap().len();
    let mut deliveries = 0;
    connector
        .scan_with_source_boundaries(
            &context(&loose),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("updated source completed")),
                ..Default::default()
            },
            &mut |_| {
                deliveries += 1;
                File::options().append(true).open(&loose)?.write_all(b" ")?;
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(deliveries, 1);

    let mut file = File::options().write(true).open(&loose).unwrap();
    file.set_len(original_size).unwrap();
    file.seek(SeekFrom::End(-1)).unwrap();
    file.write_all(b",").unwrap();
    connector
        .scan_with_source_boundaries(
            &context(&loose),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("corrupt source completed")),
                ..Default::default()
            },
            &mut |_| panic!("a valid early conversation escaped before the bad tail was found"),
        )
        .unwrap_err();
}
