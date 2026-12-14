//! Accumulated native histories remain readable beyond the old whole-file cap.
#![cfg(feature = "connectors")]

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{AiderConnector, Connector, ScanContext, ScanRoot, SourceScanHooks};

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_owned(),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

#[test]
fn accumulated_history_over_one_hundred_mib_streams_distinct_launches() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(".aider.chat.history.md");
    let mut file = File::create(&path).unwrap();
    file.write_all(b"\xef\xbb\xbf\r\n").unwrap();
    let mut padding = vec![b' '; 64 * 1024];
    *padding.last_mut().unwrap() = b'\n';
    for run in 0..8 {
        write!(
            file,
            "# aider chat started at 2026-01-09 12:30:00\r\n\r\n> Model: model-{run}\r\n"
        )
        .unwrap();
        // Whitespace is native Markdown and does not inflate normalized text.
        // Each launch is 14 MiB, while the complete archive exceeds 100 MiB.
        for _ in 0..224 {
            file.write_all(&padding).unwrap();
        }
        write!(file, "#### Task {run}\r\n\r\nReply {run}\r\n").unwrap();
    }
    drop(file);
    assert!(fs::metadata(&path).unwrap().len() > 100 * 1024 * 1024);
    let progress = Arc::new(AtomicUsize::new(0));
    let ticks = Arc::clone(&progress);
    let ctx = context(&path).with_progress_tick(Arc::new(move || {
        ticks.fetch_add(1, Ordering::SeqCst);
    }));
    let mut delivered = 0;
    let mut completions = 0;
    AiderConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completions += 1;
                    assert_eq!(receipt.conversations_emitted, 8);
                    assert_eq!(receipt.source.source_path, path);
                    Ok(())
                }),
            },
            &mut |run| {
                let expected_id = if delivered == 0 {
                    path.display().to_string()
                } else {
                    format!("{}#aider-run-{}", path.display(), delivered + 1)
                };
                assert_eq!(run.external_id.as_deref(), Some(expected_id.as_str()));
                assert_eq!(
                    run.title.as_deref(),
                    Some(format!("Task {delivered}").as_str())
                );
                assert_eq!(run.messages.len(), 3);
                assert_eq!(run.messages[1].content, format!("Task {delivered}"));
                assert_eq!(run.messages[2].content, format!("Reply {delivered}"));
                assert_eq!(run.messages[2].extra["model"], format!("model-{delivered}"));
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 8);
    assert_eq!(completions, 1);
    assert!(progress.load(Ordering::SeqCst) > 20);
}

#[test]
fn changes_during_inventory_suppress_delivery_and_keep_healthy_sources() {
    let temp = tempfile::tempdir().unwrap();
    let bad = temp.path().join("a/.aider.chat.history.md");
    let good = temp.path().join("z/.aider.chat.history.md");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::create_dir_all(good.parent().unwrap()).unwrap();
    let mut file = File::create(&bad).unwrap();
    file.write_all(b"#### prompt\nreply\n").unwrap();
    file.write_all(&vec![b' '; 5 * 1024 * 1024]).unwrap();
    drop(file);
    fs::write(&good, "#### healthy\nkept\n").unwrap();
    let count = AtomicUsize::new(0);
    let changed = bad.clone();
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if count.fetch_add(1, Ordering::SeqCst) == 1 {
            File::options()
                .append(true)
                .open(&changed)
                .unwrap()
                .write_all(b"\nchanged\n")
                .unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    let error = AiderConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |run| {
                delivered.push(run.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("could not be read completely"));
    assert_eq!(delivered, [good.clone()]);
    assert_eq!(completed, [good]);
}

#[test]
fn late_corrupt_text_does_not_publish_an_earlier_valid_launch() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(".aider.chat.history.md");
    fs::write(&path, b"# aider chat started at 2026-01-09 12:30:00\n#### first\nreply\n# aider chat started at 2026-01-09 12:30:01\n\xff\n").unwrap();
    AiderConnector::new()
        .scan_with_source_boundaries(
            &context(&path),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| panic!("completed corrupt history")),
            },
            &mut |_| panic!("delivered a partial history"),
        )
        .unwrap();
}

#[test]
fn cancellation_and_source_replacement_stop_before_the_next_launch() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join(".aider.chat.history.md");
    let launch = "# aider chat started at 2026-01-09 12:30:00\n#### prompt\nreply\n";
    fs::write(&path, launch.repeat(3)).unwrap();
    let ctx = context(&path);
    let mut count = 0;
    let error = AiderConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| panic!("completed cancelled history")),
            },
            &mut |_| {
                count += 1;
                fs::remove_file(&path).unwrap();
                anyhow::bail!("consumer stopped")
            },
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "consumer stopped");
    assert_eq!(count, 1);

    fs::write(&path, launch.repeat(3)).unwrap();
    let mut count = 0;
    let error = AiderConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| panic!("completed replaced history")),
            },
            &mut |_| {
                count += 1;
                fs::rename(&path, path.with_extension("old")).unwrap();
                fs::write(&path, launch.repeat(3)).unwrap();
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("could not be read completely"));
    assert_eq!(count, 1);
}
