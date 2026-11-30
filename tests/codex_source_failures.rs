#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::{
    CodexConnector, Connector, DiscoveredSourceFile, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use serde_json::json;

fn record(text: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"response_item","payload":{"role":"user","content":text}})
    )
}

struct Corpus {
    _directory: tempfile::TempDir,
    paths: Vec<PathBuf>,
    context: ScanContext,
}

impl Corpus {
    fn new(contents: &[(&str, &[u8])]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths: Vec<_> = contents
            .iter()
            .map(|(name, bytes)| {
                let path = directory.path().join(name);
                fs::write(&path, bytes).unwrap();
                path
            })
            .collect();
        let context = ScanContext::with_roots(
            directory.path().join("cass"),
            vec![ScanRoot::local(directory.path().to_path_buf())],
            None,
        );
        Self {
            _directory: directory,
            paths,
            context,
        }
    }
}

fn assert_failure(error: &anyhow::Error, kind: io::ErrorKind, path: &std::path::Path) {
    assert_eq!(
        error.downcast_ref::<io::Error>().map(io::Error::kind),
        Some(kind),
        "{error:#}"
    );
    assert!(format!("{error:#}").contains(path.to_str().unwrap()));
}

#[test]
fn incomplete_and_corrupt_sources_do_not_block_healthy_sessions_or_receipts() {
    let first = record("healthy before");
    let failed = format!("{}{{\"type\":", record("never emit this prefix"));
    let last = record("healthy after");
    let mut corpus = Corpus::new(&[
        ("rollout-a.jsonl", first.as_bytes()),
        ("rollout-b.jsonl", failed.as_bytes()),
        ("rollout-c.jsonl", b"\xff\n"),
        ("rollout-d.jsonl", last.as_bytes()),
    ]);
    for since in [None, Some(0)] {
        corpus.context.since_ts = since;
        let discovered = CodexConnector::new()
            .discover_source_files(&corpus.context)
            .unwrap();
        let mut observed = Vec::new();
        let mut completed = Vec::new();
        let mut emitted = Vec::new();
        let mut predicate = |source: &DiscoveredSourceFile| {
            observed.push(source.clone());
            true
        };
        let mut complete = |completion: &SourceCompletion| {
            assert_eq!(completion.conversations_emitted, 1);
            assert!(completion.required_sidecars.is_empty());
            completed.push(completion.source.clone());
            Ok(())
        };
        let error = CodexConnector::new()
            .scan_with_source_boundaries(
                &corpus.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut predicate),
                    on_source_complete: Some(&mut complete),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 1);
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(emitted, [corpus.paths[0].clone(), corpus.paths[3].clone()]);
        assert_eq!(observed, discovered);
        assert_eq!(completed, [discovered[0].clone(), discovered[3].clone()]);
        assert_failure(&error, io::ErrorKind::UnexpectedEof, &corpus.paths[1]);
        assert!(error.to_string().contains("2 source(s)"), "{error:#}");

        let mut callback_paths = Vec::new();
        let error = CodexConnector::new()
            .scan_with_callback(&corpus.context, &mut |conversation| {
                callback_paths.push(conversation.source_path);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(callback_paths, emitted);
        assert_failure(&error, io::ErrorKind::UnexpectedEof, &corpus.paths[1]);
        // The collecting API must still report that its result is incomplete.
        assert_failure(
            &CodexConnector::new().scan(&corpus.context).unwrap_err(),
            io::ErrorKind::UnexpectedEof,
            &corpus.paths[1],
        );
        assert_eq!(fs::read(&corpus.paths[1]).unwrap(), failed.as_bytes());
        assert_eq!(fs::read(&corpus.paths[2]).unwrap(), b"\xff\n");
    }
    fs::write(&corpus.paths[1], record("repaired tail")).unwrap();
    fs::write(&corpus.paths[2], record("repaired encoding")).unwrap();
    assert_eq!(
        CodexConnector::new().scan(&corpus.context).unwrap().len(),
        4
    );
}

#[test]
fn disappeared_source_reports_its_open_error_after_healthy_delivery() {
    let bytes = record("healthy");
    let corpus = Corpus::new(&[
        ("rollout-a.jsonl", bytes.as_bytes()),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    let mut predicate = |source: &DiscoveredSourceFile| {
        if source.source_path == corpus.paths[0] {
            fs::remove_file(&source.source_path).unwrap();
        }
        true
    };
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let mut complete = |completion: &SourceCompletion| {
        completed.push(completion.source.source_path.clone());
        Ok(())
    };
    let error = CodexConnector::new()
        .scan_with_source_boundaries(
            &corpus.context,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut predicate),
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                emitted.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_eq!(completed, emitted);
    assert_failure(&error, io::ErrorKind::NotFound, &corpus.paths[0]);
}

#[test]
fn changing_rollout_does_not_hide_a_later_stable_session() {
    let bytes = record("opened snapshot");
    let mut corpus = Corpus::new(&[
        ("rollout-a.jsonl", bytes.as_bytes()),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    let changed = AtomicBool::new(false);
    let changing = corpus.paths[0].clone();
    let replacement = format!("{bytes}{}", record("appended after admission"));
    corpus.context.progress_tick = Some(Arc::new(move || {
        if !changed.swap(true, Ordering::Relaxed) {
            fs::write(&changing, &replacement).unwrap();
        }
    }));
    let mut emitted = Vec::new();
    let error = CodexConnector::new()
        .scan_with_callback(&corpus.context, &mut |conversation| {
            emitted.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_failure(&error, io::ErrorKind::Interrupted, &corpus.paths[0]);
}

#[test]
fn sink_and_completion_failures_stop_immediately_even_after_a_source_error() {
    let bytes = record("healthy");
    for completion_fails in [false, true] {
        let corpus = Corpus::new(&[
            ("rollout-a.jsonl", b"{\"type\":"),
            ("rollout-b.jsonl", bytes.as_bytes()),
            ("rollout-c.jsonl", bytes.as_bytes()),
        ]);
        let mut visited = Vec::new();
        let mut predicate = |source: &DiscoveredSourceFile| {
            visited.push(source.source_path.clone());
            true
        };
        let mut completed = Vec::new();
        let mut complete = |completion: &SourceCompletion| {
            completed.push(completion.source.source_path.clone());
            anyhow::bail!("completion cancelled")
        };
        let mut emitted = Vec::new();
        let error = CodexConnector::new()
            .scan_with_source_boundaries(
                &corpus.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut predicate),
                    on_source_complete: Some(&mut complete),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    if completion_fails {
                        Ok(())
                    } else {
                        anyhow::bail!("sink cancelled")
                    }
                },
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            if completion_fails {
                "completion cancelled"
            } else {
                "sink cancelled"
            }
        );
        assert_eq!(visited, corpus.paths[..2]);
        assert_eq!(emitted, [corpus.paths[1].clone()]);
        assert_eq!(completed.len(), usize::from(completion_fails));
    }
}

#[test]
fn skipped_unhealthy_source_has_no_failure_or_completion() {
    let bytes = record("healthy");
    let corpus = Corpus::new(&[
        ("rollout-a.jsonl", b"{\"type\":"),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    let mut predicate = |source: &DiscoveredSourceFile| source.source_path != corpus.paths[0];
    let mut completed = Vec::new();
    let mut complete = |completion: &SourceCompletion| {
        completed.push(completion.source.source_path.clone());
        Ok(())
    };
    let mut emitted = Vec::new();
    CodexConnector::new()
        .scan_with_source_boundaries(
            &corpus.context,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut predicate),
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                emitted.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_eq!(completed, emitted);
}

#[test]
fn unreadable_legacy_sources_report_failure_without_blocking_jsonl() {
    let bytes = record("healthy");
    let corpus = Corpus::new(&[
        ("rollout-a.json", b"\xff"),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    let mut emitted = Vec::new();
    let error = CodexConnector::new()
        .scan_with_callback(&corpus.context, &mut |conversation| {
            emitted.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_failure(&error, io::ErrorKind::InvalidData, &corpus.paths[0]);
}

#[test]
#[cfg(feature = "codex-zstd")]
fn truncated_compressed_rollout_does_not_block_healthy_sources() {
    let bytes = record("healthy");
    let frame = zstd::stream::encode_all(bytes.as_bytes(), 0).unwrap();
    let corpus = Corpus::new(&[
        ("rollout-a.jsonl.zst", &frame[..frame.len() - 1]),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    let mut emitted = Vec::new();
    let error = CodexConnector::new()
        .scan_with_callback(&corpus.context, &mut |conversation| {
            emitted.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_failure(&error, io::ErrorKind::UnexpectedEof, &corpus.paths[0]);
}

#[test]
fn oversized_rollout_reports_admission_failure_then_scans_healthy_source() {
    let bytes = record("healthy");
    let corpus = Corpus::new(&[
        ("rollout-a.jsonl", b""),
        ("rollout-b.jsonl", bytes.as_bytes()),
    ]);
    fs::OpenOptions::new()
        .write(true)
        .open(&corpus.paths[0])
        .unwrap()
        .set_len(100 * 1024 * 1024 + 1)
        .unwrap();
    let mut emitted = Vec::new();
    let error = CodexConnector::new()
        .scan_with_callback(&corpus.context, &mut |conversation| {
            emitted.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, [corpus.paths[1].clone()]);
    assert_failure(&error, io::ErrorKind::InvalidData, &corpus.paths[0]);
}
