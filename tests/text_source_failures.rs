//! Retryable selected-source reads for Amp snapshots and Aider markdown histories.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    AiderConnector, AmpConnector, Connector, DiscoveredSourceFile, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, UnreadSources,
};
use serde_json::json;

struct Fixture {
    _directory: tempfile::TempDir,
    files: Vec<PathBuf>,
    context: ScanContext,
    contents: String,
}

impl Fixture {
    fn new(provider: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (native_root, file_name, contents) = match provider {
            "amp" => (
                ".local/share/amp",
                "thread.json",
                json!({"messages":[
                    {"role":"user","content":"complete prompt"},
                    {"role":"assistant","content":"complete reply"}
                ]})
                .to_string(),
            ),
            "aider" => (
                "projects",
                ".aider.chat.history.md",
                "> complete prompt\n\ncomplete reply\n".to_string(),
            ),
            other => panic!("unknown provider {other}"),
        };
        let root = directory.path().join(native_root);
        let files: Vec<_> = ["a-first", "b-second", "c-third"]
            .iter()
            .map(|name| root.join(name).join(file_name))
            .collect();
        for file in &files {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, &contents).unwrap();
        }
        let context = ScanContext::with_roots(
            directory.path().join("state"),
            vec![ScanRoot::local(root)],
            None,
        );
        Self {
            _directory: directory,
            files,
            context,
            contents,
        }
    }
}

fn connectors() -> [(&'static str, Box<dyn Connector>); 2] {
    [
        ("amp", Box::new(AmpConnector::new())),
        ("aider", Box::new(AiderConnector::new())),
    ]
}

#[test]
fn selected_failures_preserve_healthy_delivery_and_the_first_error() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        assert_eq!(
            connector
                .discover_source_files(&fixture.context)
                .unwrap()
                .len(),
            3
        );
        assert_eq!(connector.scan(&fixture.context).unwrap().len(), 3);
        let mut visited = Vec::new();
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        visited.push(source.source_path.clone());
                        if source.source_path != fixture.files[2] {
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
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 2);
                    assert_eq!(conversation.messages[0].content, "complete prompt");
                    assert_eq!(conversation.messages[1].content, "complete reply");
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(visited, fixture.files, "{provider}");
        assert_eq!(delivered, [fixture.files[2].clone()], "{provider}");
        assert_eq!(completed, delivered, "{provider}");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(error.to_string().contains("2 source(s)"));
        assert!(format!("{error:#}").contains(fixture.files[0].to_str().unwrap()));
        for path in &fixture.files[..2] {
            assert_eq!(
                fs::read_to_string(path.with_extension("moved")).unwrap(),
                fixture.contents
            );
        }
    }
}

#[test]
fn collecting_scan_cannot_return_a_successful_partial_vector() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let removed = fixture.files[0].clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let context = fixture.context.with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::rename(&removed, removed.with_extension("moved")).unwrap();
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
fn callback_errors_stop_immediately_after_a_deferred_source_failure() {
    for (provider, connector) in connectors() {
        for cancel_completion in [false, true] {
            let fixture = Fixture::new(provider);
            let mut visited = Vec::new();
            let mut delivered = Vec::new();
            let mut completed = Vec::new();
            let error = connector
                .scan_with_source_boundaries(
                    &fixture.context,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                            visited.push(source.source_path.clone());
                            if source.source_path == fixture.files[0] {
                                fs::rename(
                                    &source.source_path,
                                    source.source_path.with_extension("moved"),
                                )
                                .unwrap();
                            }
                            true
                        }),
                        on_source_complete: Some(&mut |completion: &SourceCompletion| {
                            completed.push(completion.source.source_path.clone());
                            anyhow::bail!("completion cancelled")
                        }),
                    },
                    &mut |conversation| {
                        delivered.push(conversation.source_path);
                        if !cancel_completion {
                            anyhow::bail!("conversation cancelled");
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            assert_eq!(visited, fixture.files[..2], "{provider}");
            assert_eq!(delivered, [fixture.files[1].clone()]);
            if cancel_completion {
                assert_eq!(error.to_string(), "completion cancelled");
                assert_eq!(completed, delivered);
            } else {
                assert!(format!("{error:#}").contains("conversation cancelled"));
                assert!(!format!("{error:#}").contains("source(s)"));
                assert!(completed.is_empty());
            }
        }
    }
}

#[test]
fn sources_changed_during_delivery_require_retry_without_receipts() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let mut delivered = Vec::new();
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
        assert_eq!(delivered, fixture.files);
        assert_eq!(completed, fixture.files[1..]);
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
    }
}

#[test]
#[cfg(unix)]
fn same_size_replacement_with_preserved_mtime_is_not_a_stable_source() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let original = &fixture.files[0];
        let modified = fs::metadata(original).unwrap().modified().unwrap();
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        if source.source_path == *original {
                            let replacement = original.with_extension("replacement");
                            fs::write(&replacement, &fixture.contents).unwrap();
                            fs::File::options()
                                .write(true)
                                .open(&replacement)
                                .unwrap()
                                .set_times(fs::FileTimes::new().set_modified(modified))
                                .unwrap();
                            fs::rename(&replacement, original).unwrap();
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, fixture.files[1..]);
        assert_eq!(completed, delivered);
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
    }
}

#[test]
fn explicitly_skipped_sources_do_not_produce_retry_errors() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                        if source.source_path == fixture.files[0] {
                            fs::rename(
                                &source.source_path,
                                source.source_path.with_extension("moved"),
                            )
                            .unwrap();
                            return false;
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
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
        assert_eq!(delivered, fixture.files[1..]);
        assert_eq!(completed, delivered);
    }
}

#[test]
fn oversized_and_invalid_utf8_sources_remain_tolerated_format_skips() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        fs::File::options()
            .write(true)
            .open(&fixture.files[0])
            .unwrap()
            .set_len(100 * 1024 * 1024 + 1)
            .unwrap();
        fs::write(&fixture.files[1], b"\xff invalid text").unwrap();
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        connector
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
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered, [fixture.files[2].clone()], "{provider}");
        assert_eq!(completed, delivered, "{provider}");
        assert_eq!(
            connector.scan(&fixture.context).unwrap().len(),
            1,
            "{provider}"
        );
    }
}

#[test]
fn amp_keeps_format_tolerance_and_rereads_threads_with_old_mtimes() {
    let fixture = Fixture::new("amp");
    fs::write(&fixture.files[0], b"{\"messages\":[").unwrap();
    let mut context = fixture.context;
    context.since_ts = Some(i64::MAX);
    let connector = AmpConnector::new();
    assert_eq!(connector.discover_source_files(&context).unwrap().len(), 3);
    let conversations = connector.scan(&context).unwrap();
    let files: Vec<_> = conversations
        .into_iter()
        .map(|conversation| conversation.source_path)
        .collect();
    assert_eq!(files, fixture.files[1..]);
}

#[cfg(unix)]
#[test]
fn same_size_replacement_during_delivery_never_receives_completion() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let changed = &fixture.files[0];
        let modified = fs::metadata(changed).unwrap().modified().unwrap();
        let mut delivered = Vec::new();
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
                    if conversation.source_path == *changed {
                        let replacement = changed.with_extension("replacement");
                        fs::write(&replacement, &fixture.contents)?;
                        fs::File::options()
                            .write(true)
                            .open(&replacement)?
                            .set_times(fs::FileTimes::new().set_modified(modified))?;
                        fs::rename(&replacement, changed)?;
                    }
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, fixture.files, "{provider}");
        assert_eq!(completed, fixture.files[1..], "{provider}");
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    }
}

#[test]
fn headerless_aider_status_keeps_the_reply_and_model_before_the_next_launch() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join(".aider.chat.history.md");
    fs::write(
        &file,
        "\n> Model: first-model with diff edit format\n> Applied edit to example.rs\n\n\
         Here is the reply.\n\n# aider chat started at 2026-01-01 10:00:00\n\
         > Aider v0.86.1\n#### Next prompt\nNext reply\n",
    )
    .unwrap();
    let rows = AiderConnector::new()
        .scan(&ScanContext::local_default(file, None))
        .unwrap();
    assert_eq!(rows.len(), 2);
    let first = &rows[0].messages;
    assert_eq!(first.len(), 2);
    assert_eq!(first[0].role, "system");
    assert_eq!(first[1].role, "assistant");
    assert_eq!(first[1].content, "Here is the reply.");
    assert_eq!(first[1].extra["model"], "first-model");
    let next = &rows[1].messages;
    assert_eq!(next.len(), 3);
    assert_eq!(next[0].role, "system");
    assert_eq!(next[1].role, "user");
    assert_eq!(next[2].role, "assistant");
    assert!(next[2].extra.get("model").is_none());
}
