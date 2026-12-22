//! Clawdbot/Vibe source failures stay retryable without losing healthy siblings.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    ClawdbotConnector, Connector, ScanContext, ScanRoot, SourceScanHooks, UnreadSources,
    VibeConnector,
};

const TRANSCRIPT: &[u8] = concat!(
    "{\"role\":\"user\",\"content\":\"complete prompt\"}\n",
    "{\"role\":\"assistant\",\"content\":\"complete answer\"}\n"
)
.as_bytes();

struct Fixture {
    _directory: tempfile::TempDir,
    context: ScanContext,
    files: Vec<PathBuf>,
}

impl Fixture {
    fn new(provider: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join(if provider == "clawdbot" {
            ".clawdbot/sessions"
        } else {
            ".vibe/logs/session"
        });
        let files = ["a-first", "b-second", "c-third"]
            .into_iter()
            .map(|name| {
                let path = if provider == "clawdbot" {
                    root.join(format!("{name}.jsonl"))
                } else {
                    root.join(name).join("messages.jsonl")
                };
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, TRANSCRIPT).unwrap();
                path
            })
            .collect();
        let context = ScanContext::with_roots(
            directory.path().join("state"),
            vec![ScanRoot::local(root)],
            None,
        );
        Self {
            _directory: directory,
            context,
            files,
        }
    }
}

fn cases() -> [(&'static str, Box<dyn Connector>); 2] {
    [
        ("clawdbot", Box::new(ClawdbotConnector::new())),
        ("vibe", Box::new(VibeConnector::new())),
    ]
}

#[test]
fn selected_failures_preserve_healthy_receipts_and_retry_only_failed_sources() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        assert_eq!(
            connector
                .discover_source_files(&fixture.context)
                .unwrap()
                .len(),
            3
        );
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        if source.source_path != fixture.files[2] {
                            fs::rename(
                                &source.source_path,
                                source.source_path.with_extension("moved"),
                            )
                            .unwrap();
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        assert!(completion.required_sidecars.is_empty());
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 2);
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, [fixture.files[2].clone()], "{provider}");
        assert_eq!(completed, delivered, "{provider}");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        let detail = format!("{error:#}");
        assert!(detail.contains("2 source(s)"), "{provider}: {detail}");
        assert!(
            detail.contains(fixture.files[0].to_str().unwrap()),
            "{provider}: {detail}"
        );

        for path in &fixture.files[..2] {
            fs::rename(path.with_extension("moved"), path).unwrap();
        }
        let mut retried = Vec::new();
        connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        !completed.contains(&source.source_path)
                    }),
                    on_source_complete: None,
                },
                &mut |conversation| {
                    retried.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(retried, fixture.files[..2], "{provider}");
    }
}

#[test]
fn collecting_scan_returns_an_error_when_a_selected_source_disappears_during_tick() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        let first = fixture.files[0].clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let context = fixture.context.with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::remove_file(&first).unwrap();
            }
        }));
        let error = connector.scan(&context).unwrap_err();
        assert_eq!(ticks.load(Ordering::SeqCst), 3, "{provider}");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }
}

#[test]
fn callback_cancellation_takes_precedence_over_deferred_source_errors() {
    for (provider, connector) in cases() {
        for cancel_completion in [false, true] {
            let fixture = Fixture::new(provider);
            let mut visited = Vec::new();
            let mut delivered = Vec::new();
            let mut completed = Vec::new();
            let error = connector
                .scan_with_source_boundaries(
                    &fixture.context,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut |source| {
                            visited.push(source.source_path.clone());
                            if source.source_path == fixture.files[0] {
                                fs::remove_file(&source.source_path).unwrap();
                            }
                            true
                        }),
                        on_source_complete: Some(&mut |completion| {
                            completed.push(completion.source.source_path.clone());
                            anyhow::bail!("completion cancelled")
                        }),
                    },
                    &mut |conversation| {
                        delivered.push(conversation.source_path);
                        if !cancel_completion {
                            anyhow::bail!("consumer cancelled");
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(visited, fixture.files[..2], "{provider}");
            assert_eq!(delivered, [fixture.files[1].clone()], "{provider}");
            assert_eq!(
                error.to_string(),
                if cancel_completion {
                    "completion cancelled"
                } else {
                    "consumer cancelled"
                }
            );
            if cancel_completion {
                assert_eq!(completed, delivered);
            } else {
                assert!(completed.is_empty());
            }
        }
    }
}

#[test]
fn changes_during_delivery_withhold_receipts_and_require_retry() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    if conversation.source_path == fixture.files[0] {
                        fs::OpenOptions::new()
                            .append(true)
                            .open(&conversation.source_path)?
                            .write_all(b"\n")?;
                    }
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, fixture.files, "{provider}");
        assert_eq!(completed, fixture.files[1..], "{provider}");
        assert!(
            format!("{error:#}").contains("retry required"),
            "{provider}"
        );
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
    }
}

#[cfg(unix)]
#[test]
fn identical_size_and_mtime_do_not_hide_source_replacement_in_admission_hooks() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        let modified = fs::metadata(&fixture.files[0]).unwrap().modified().unwrap();
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        if source.source_path == fixture.files[0] {
                            let replacement = source.source_path.with_extension("replacement");
                            fs::write(&replacement, TRANSCRIPT).unwrap();
                            fs::OpenOptions::new()
                                .write(true)
                                .open(&replacement)
                                .unwrap()
                                .set_modified(modified)
                                .unwrap();
                            fs::rename(replacement, &source.source_path).unwrap();
                        }
                        true
                    }),
                    on_source_complete: None,
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, fixture.files[1..], "{provider}");
        assert!(
            format!("{error:#}").contains("retry required"),
            "{provider}"
        );
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
    }
}

#[test]
fn explicitly_skipped_sources_do_not_report_failures_or_completion() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        if source.source_path == fixture.files[0] {
                            fs::remove_file(&source.source_path).unwrap();
                            return false;
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered, fixture.files[1..], "{provider}");
        assert_eq!(completed, delivered, "{provider}");
    }
}

#[test]
fn malformed_json_and_invalid_utf8_remain_record_skips() {
    for (provider, connector) in cases() {
        let fixture = Fixture::new(provider);
        let mut bytes = b"not JSON\n\xff\xfe\n".to_vec();
        bytes.extend_from_slice(TRANSCRIPT);
        bytes.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"torn");
        fs::write(&fixture.files[0], bytes).unwrap();
        fs::write(&fixture.files[1], b"\xff\nnot JSON\n").unwrap();
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 2);
                    assert_eq!(conversation.messages[0].content, "complete prompt");
                    assert_eq!(conversation.messages[1].content, "complete answer");
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            delivered,
            [fixture.files[0].clone(), fixture.files[2].clone()],
            "{provider}"
        );
        assert_eq!(completed, delivered, "{provider}");
    }
}
