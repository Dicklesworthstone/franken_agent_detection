//! Selected Pi/OMP read failures must remain retryable without hiding siblings.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, OmpConnector, PiAgentConnector, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, UnreadSources,
};
use tempfile::TempDir;

const TRANSCRIPT: &str = concat!(
    "{\"type\":\"session\",\"id\":\"session\",\"cwd\":\"/work/project\"}\n",
    "{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,",
    "\"message\":{\"role\":\"user\",\"content\":\"complete prompt\"}}\n",
    "{\"type\":\"message\",\"id\":\"a1\",\"parentId\":\"u1\",",
    "\"message\":{\"role\":\"assistant\",\"content\":\"complete reply\"}}\n",
);

struct Fixture {
    _directory: TempDir,
    files: Vec<PathBuf>,
    context: ScanContext,
}

impl Fixture {
    fn new(slug: &str, names: &[&str]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join(if slug == "omp" {
            ".omp/agent"
        } else {
            ".pi/agent"
        });
        let sessions = home.join("sessions/workspace");
        fs::create_dir_all(&sessions).unwrap();
        let files: Vec<_> = names.iter().map(|name| sessions.join(name)).collect();
        for file in &files {
            fs::write(file, TRANSCRIPT).unwrap();
        }
        let context = ScanContext::with_roots(
            directory.path().join("state"),
            vec![ScanRoot::local(home)],
            None,
        );
        Self {
            _directory: directory,
            files,
            context,
        }
    }

    fn move_first_sources_on_tick(&mut self, count: usize) -> Arc<AtomicUsize> {
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let files = self.files.clone();
        self.context = self.context.clone().with_progress_tick(Arc::new(move || {
            let index = observed.fetch_add(1, Ordering::SeqCst);
            if index < count {
                fs::rename(&files[index], files[index].with_extension("moved")).unwrap();
            }
        }));
        ticks
    }
}

fn connectors() -> [(&'static str, Box<dyn Connector>); 2] {
    [
        ("pi_agent", Box::new(PiAgentConnector::new())),
        ("omp", Box::new(OmpConnector::new())),
    ]
}

#[test]
fn failed_sources_stream_healthy_siblings_and_preserve_the_first_error() {
    for (slug, connector) in connectors() {
        let mut fixture = Fixture::new(
            slug,
            &["a_first.jsonl", "b_second.jsonl", "c_healthy.jsonl"],
        );
        assert_eq!(
            connector
                .discover_source_files(&fixture.context)
                .unwrap()
                .len(),
            3
        );
        let ticks = fixture.move_first_sources_on_tick(2);
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 2);
                    assert_eq!(conversation.messages[0].content, "complete prompt");
                    assert_eq!(conversation.messages[1].content, "complete reply");
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(ticks.load(Ordering::SeqCst), 3, "{slug}");
        assert_eq!(emitted, [fixture.files[2].clone()], "{slug}");
        if connector.supports_source_boundaries() {
            assert_eq!(completed, emitted, "{slug}");
        } else {
            assert!(completed.is_empty());
        }
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound,
            "{slug}"
        );
        assert!(error.to_string().contains("2 source(s)"), "{error:#}");
        assert!(format!("{error:#}").contains(fixture.files[0].to_str().unwrap()));
        for file in &fixture.files[..2] {
            assert_eq!(
                fs::read_to_string(file.with_extension("moved")).unwrap(),
                TRANSCRIPT
            );
        }
        assert_eq!(fs::read_to_string(&fixture.files[2]).unwrap(), TRANSCRIPT);
    }
}

#[test]
fn collecting_scan_returns_error_instead_of_a_partial_vector() {
    for (slug, connector) in connectors() {
        let mut fixture = Fixture::new(slug, &["a_failed.jsonl", "b_healthy.jsonl"]);
        let ticks = fixture.move_first_sources_on_tick(1);
        let error = connector.scan(&fixture.context).unwrap_err();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(error.to_string().starts_with(slug));
    }
}

#[test]
fn consumer_cancellation_takes_precedence_over_deferred_source_errors() {
    for (slug, connector) in connectors() {
        let mut fixture = Fixture::new(
            slug,
            &["a_failed.jsonl", "b_healthy.jsonl", "c_unvisited.jsonl"],
        );
        let ticks = fixture.move_first_sources_on_tick(1);
        let mut completed = 0;
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        completed += 1;
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.source_path, fixture.files[1]);
                    anyhow::bail!("consumer cancelled")
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "consumer cancelled");
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        assert_eq!(completed, 0);
        assert_eq!(fs::read_to_string(&fixture.files[2]).unwrap(), TRANSCRIPT);
    }
}

#[test]
#[cfg(not(feature = "pi-sqlite"))]
fn completion_cancellation_stops_before_reading_the_next_source() {
    for (slug, connector) in connectors() {
        let mut fixture = Fixture::new(
            slug,
            &["a_failed.jsonl", "b_healthy.jsonl", "c_unvisited.jsonl"],
        );
        let ticks = fixture.move_first_sources_on_tick(1);
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        assert_eq!(completion.source.source_path, fixture.files[1]);
                        anyhow::bail!("completion cancelled")
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "completion cancelled");
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
        assert_eq!(delivered, [fixture.files[1].clone()]);
    }
}

#[test]
fn changed_sources_require_retry_and_never_receive_a_completion_receipt() {
    for (slug, connector) in connectors() {
        for change_during_callback in [false, true] {
            let mut fixture = Fixture::new(slug, &["a_changed.jsonl", "b_healthy.jsonl"]);
            if !change_during_callback {
                let changed = fixture.files[0].clone();
                let ticks = AtomicUsize::new(0);
                fixture.context = fixture
                    .context
                    .clone()
                    .with_progress_tick(Arc::new(move || {
                        if ticks.fetch_add(1, Ordering::SeqCst) == 0 {
                            fs::OpenOptions::new()
                                .append(true)
                                .open(&changed)
                                .unwrap()
                                .write_all(b"\n")
                                .unwrap();
                        }
                    }));
            }
            let mut emitted = Vec::new();
            let mut completed = Vec::new();
            let error = connector
                .scan_with_source_boundaries(
                    &fixture.context,
                    &mut SourceScanHooks {
                        should_scan_source: None,
                        on_source_complete: Some(&mut |completion: &SourceCompletion| {
                            completed.push(completion.source.source_path.clone());
                            Ok(())
                        }),
                    },
                    &mut |conversation| {
                        if change_during_callback && conversation.source_path == fixture.files[0] {
                            fs::OpenOptions::new()
                                .append(true)
                                .open(&conversation.source_path)
                                .unwrap()
                                .write_all(b"\n")
                                .unwrap();
                        }
                        emitted.push(conversation.source_path);
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(format!("{error:#}").contains("retry required"));
            let unread = error.downcast_ref::<UnreadSources>().unwrap();
            assert_eq!(
                (&unread.changed[..], unread.failed),
                (&fixture.files[..1], 0)
            );
            let expected = if change_during_callback {
                fixture.files.clone()
            } else {
                vec![fixture.files[1].clone()]
            };
            assert_eq!(emitted, expected);
            if connector.supports_source_boundaries() {
                assert_eq!(completed, [fixture.files[1].clone()]);
            } else {
                assert!(completed.is_empty());
            }
        }
    }
}

#[test]
fn malformed_records_remain_recoverable_and_empty_sources_remain_skippable() {
    for (slug, connector) in connectors() {
        let fixture = Fixture::new(slug, &["a_empty.jsonl", "b_recoverable.jsonl"]);
        fs::write(&fixture.files[0], b"{incomplete\n").unwrap();
        let mut recoverable = TRANSCRIPT.as_bytes().to_vec();
        recoverable.extend_from_slice(b"{bad\n\xff\n");
        recoverable.extend_from_slice(
            b"{\"type\":\"message\",\"id\":\"u2\",\"parentId\":\"a1\",\"message\":{\"role\":\"user\",\"content\":\"later valid turn\"}}\n",
        );
        fs::write(&fixture.files[1], &recoverable).unwrap();
        let conversations = connector.scan(&fixture.context).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages.len(), 3);
        assert_eq!(conversations[0].messages[2].content, "later valid turn");
        assert_eq!(fs::read(&fixture.files[1]).unwrap(), recoverable);
    }
}

#[cfg(unix)]
#[test]
fn atomic_mirror_replacements_with_old_mtime_never_complete_stale_history() {
    for (slug, connector) in connectors() {
        for replace_after_delivery in [false, true] {
            let mut fixture = Fixture::new(slug, &["a_swapped.jsonl", "b_healthy.jsonl"]);
            let first = fixture.files[0].clone();
            let swap = move || {
                let mtime = fs::metadata(&first).unwrap().modified().unwrap();
                let replacement = first.with_extension("incoming");
                let bytes = TRANSCRIPT.replace("complete reply", "archived reply");
                assert_eq!(TRANSCRIPT.len(), bytes.len());
                fs::write(&replacement, bytes).unwrap();
                fs::File::options()
                    .write(true)
                    .open(&replacement)
                    .unwrap()
                    .set_modified(mtime)
                    .unwrap();
                fs::rename(replacement, &first).unwrap();
            };
            if !replace_after_delivery {
                let before = swap.clone();
                let n = AtomicUsize::new(0);
                fixture.context = fixture.context.with_progress_tick(Arc::new(move || {
                    if n.fetch_add(1, Ordering::SeqCst) == 0 {
                        before();
                    }
                }));
            }
            let mut completed = Vec::new();
            let mut delivered = Vec::new();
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
                        if replace_after_delivery && conversation.source_path == fixture.files[0] {
                            assert_eq!(conversation.messages[1].content, "complete reply");
                            swap();
                        }
                        delivered.push(conversation.source_path);
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(format!("{error:#}").contains("retry required"));
            let unread = error.downcast_ref::<UnreadSources>().unwrap();
            assert_eq!((unread.changed.len(), unread.failed), (1, 0));
            if connector.supports_source_boundaries() {
                assert_eq!(completed, fixture.files[1..]);
            } else {
                assert!(completed.is_empty());
            }
            let expected = if replace_after_delivery {
                &fixture.files[..]
            } else {
                &fixture.files[1..]
            };
            assert_eq!(delivered, expected);
            fixture.context.progress_tick = None;
            let retried = connector.scan(&fixture.context).unwrap();
            assert_eq!(retried[0].messages[1].content, "archived reply");
        }
    }
}
