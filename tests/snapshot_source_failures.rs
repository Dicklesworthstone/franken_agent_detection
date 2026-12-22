//! Retryable snapshot failures must not become successful incremental scans.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::{
    Connector, ContinueConnector, CraftAgentConnector, DiscoveredSourceFile, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, UnreadSources,
};
use serde_json::json;

struct Corpus {
    _directory: tempfile::TempDir,
    files: Vec<PathBuf>,
    ctx: ScanContext,
}

impl Corpus {
    fn new(craft: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for id in ["a", "b", "c"] {
            let (path, bytes) = if craft {
                let session = directory.path().join("sessions").join(id);
                fs::create_dir_all(&session).unwrap();
                (
                    session.join("session.jsonl"),
                    format!(
                        "{}\n{}\n",
                        json!({"id":id,"workspaceRootPath":"/work","createdAt":1,"lastUsedAt":2}),
                        json!({"id":"m1","type":"user","content":"hello"}),
                    ),
                )
            } else {
                (
                    directory.path().join(format!("{id}.json")),
                    json!({"sessionId":id,"title":"Title","workspaceDirectory":"/work",
                        "history":[{"message":{"role":"user","content":"hello"}}]})
                    .to_string(),
                )
            };
            fs::write(&path, bytes).unwrap();
            files.push(path);
        }
        let ctx = ScanContext::with_roots(
            directory.path().join("state"),
            files.iter().cloned().map(ScanRoot::local).collect(),
            Some(0),
        );
        Self {
            _directory: directory,
            files,
            ctx,
        }
    }
}

fn connectors() -> [(bool, Box<dyn Connector>); 2] {
    [
        (false, Box::new(ContinueConnector::new())),
        (true, Box::new(CraftAgentConnector::new())),
    ]
}

#[test]
fn missing_sources_stream_healthy_siblings_then_report_the_first_error() {
    for (craft, connector) in connectors() {
        let corpus = Corpus::new(craft);
        let sources = connector.discover_source_files(&corpus.ctx).unwrap();
        assert_eq!(sources.len(), 3);
        let mut seen = Vec::new();
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &corpus.ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        seen.push(source.clone());
                        if source.source_path != corpus.files[2] {
                            fs::rename(
                                &source.source_path,
                                source.source_path.with_extension("moved"),
                            )
                            .unwrap();
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        completed.push(completion.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages[0].content, "hello");
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(seen, sources);
        assert_eq!(emitted, [corpus.files[2].clone()]);
        assert_eq!(completed, [sources[2].clone()]);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(error.to_string().contains("2 source(s)"));
        assert!(format!("{error:#}").contains(corpus.files[0].to_str().unwrap()));
    }
}

#[test]
fn collecting_scan_never_returns_a_partial_success() {
    for (craft, connector) in connectors() {
        let corpus = Corpus::new(craft);
        let moved = corpus.files[0].clone();
        let first = AtomicBool::new(true);
        let ctx = corpus.ctx.clone().with_progress_tick(Arc::new(move || {
            if first.swap(false, Ordering::SeqCst) {
                fs::rename(&moved, moved.with_extension("moved")).unwrap();
            }
        }));
        let error = connector.scan(&ctx).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }
}

#[test]
fn callback_and_completion_errors_stop_even_after_a_deferred_source_error() {
    for (craft, connector) in connectors() {
        for cancel_at_completion in [false, true] {
            let corpus = Corpus::new(craft);
            let mut seen = 0;
            let mut emitted = 0;
            let mut completed = 0;
            let error = connector
                .scan_with_source_boundaries(
                    &corpus.ctx,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                            seen += 1;
                            if source.source_path == corpus.files[0] {
                                fs::rename(
                                    &source.source_path,
                                    source.source_path.with_extension("moved"),
                                )
                                .unwrap();
                            }
                            true
                        }),
                        on_source_complete: Some(&mut |_: &SourceCompletion| {
                            completed += 1;
                            anyhow::bail!("completion cancelled")
                        }),
                    },
                    &mut |_| {
                        emitted += 1;
                        if cancel_at_completion {
                            Ok(())
                        } else {
                            anyhow::bail!("consumer cancelled")
                        }
                    },
                )
                .unwrap_err();
            assert_eq!(seen, 2);
            assert_eq!(emitted, 1);
            assert_eq!(completed, usize::from(cancel_at_completion));
            assert_eq!(
                error.to_string(),
                if cancel_at_completion {
                    "completion cancelled"
                } else {
                    "consumer cancelled"
                }
            );
        }
    }
}

#[test]
fn snapshots_changed_during_delivery_require_retry_without_receipts() {
    for (craft, connector) in connectors() {
        let corpus = Corpus::new(craft);
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &corpus.ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    if conversation.source_path == corpus.files[0] {
                        fs::write(&conversation.source_path, "changed snapshot")?;
                    }
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(emitted, corpus.files);
        assert_eq!(completed, corpus.files[1..]);
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&corpus.files[..1], 0)
        );
    }
}

#[cfg(unix)]
#[test]
fn same_size_and_mtime_replacements_are_detected_before_delivery() {
    for (craft, connector) in connectors() {
        let corpus = Corpus::new(craft);
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &corpus.ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        if source.source_path == corpus.files[0] {
                            let modified = fs::metadata(&source.source_path)
                                .unwrap()
                                .modified()
                                .unwrap();
                            let replacement = source.source_path.with_extension("replacement");
                            fs::write(&replacement, fs::read(&source.source_path).unwrap())
                                .unwrap();
                            fs::File::open(&replacement)
                                .unwrap()
                                .set_modified(modified)
                                .unwrap();
                            fs::rename(&replacement, &source.source_path).unwrap();
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(emitted, corpus.files[1..]);
        assert_eq!(completed, emitted);
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&corpus.files[..1], 0)
        );
    }
}

#[test]
fn skipped_sources_remain_noops_even_when_the_predicate_removes_them() {
    for (craft, connector) in connectors() {
        let corpus = Corpus::new(craft);
        let mut visited = 0;
        connector
            .scan_with_source_boundaries(
                &corpus.ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        visited += 1;
                        fs::rename(
                            &source.source_path,
                            source.source_path.with_extension("moved"),
                        )
                        .unwrap();
                        false
                    }),
                    on_source_complete: Some(&mut |_| panic!("skipped source must not complete")),
                },
                &mut |_| panic!("skipped source must not emit"),
            )
            .unwrap();
        assert_eq!(visited, 3);
    }
}
