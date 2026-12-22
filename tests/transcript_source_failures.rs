//! Retryable source failures across Copilot CLI, Prime Agent and Muse.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, CopilotCliConnector, DiscoveredSourceFile, MuseConnector, PrimeAgentConnector,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks, UnreadSources,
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
        let (native_root, file_name, records) = match provider {
            "copilot_cli" => (
                ".copilot/session-state",
                "events.jsonl",
                vec![
                    json!({"type":"user.message", "data":{"content":"complete prompt"}}),
                    json!({"type":"assistant.message", "data":{"content":"complete reply"}}),
                ],
            ),
            "prime_agent" => (
                ".prime/agent/sessions",
                "session.jsonl",
                vec![
                    json!({"type":"session","version":3,"id":"test","cwd":"/work"}),
                    json!({"type":"message","id":"u1","parentId":null,
                        "message":{"role":"user","content":"complete prompt"}}),
                    json!({"type":"message","id":"a1","parentId":"u1",
                        "message":{"role":"assistant","content":"complete reply"}}),
                ],
            ),
            "muse" => (
                ".local/share/muse/sessions",
                "session.jsonl",
                vec![
                    json!({"sequence":1,"payload_type":"runtime.session",
                        "payload":{"kind":"run","event":{"kind":"started","prompt":"complete prompt"}}}),
                    json!({"sequence":2,"payload_type":"runtime.session",
                        "payload":{"kind":"run","event":{"kind":"assistant_message_committed","text":"complete reply"}}}),
                ],
            ),
            other => panic!("unknown provider {other}"),
        };
        let root = directory.path().join(native_root);
        let contents = records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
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

fn connectors() -> [(&'static str, Box<dyn Connector>); 3] {
    [
        ("copilot_cli", Box::new(CopilotCliConnector::new())),
        ("prime_agent", Box::new(PrimeAgentConnector::new())),
        ("muse", Box::new(MuseConnector::new())),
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
fn copilot_legacy_array_stops_delivery_when_its_source_changes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join(".copilot/history-session-state");
    fs::create_dir_all(&root).unwrap();
    let batch = root.join("a-batch.json");
    let healthy = root.join("b-healthy.json");
    let session = |id: &str| json!({"session_id":id,"messages":[{"role":"user","content":"complete prompt"}]});
    fs::write(
        &batch,
        serde_json::to_vec(&json!([session("first"), session("second")])).unwrap(),
    )
    .unwrap();
    fs::write(&healthy, serde_json::to_vec(&session("healthy")).unwrap()).unwrap();
    let context = ScanContext::with_roots(
        directory.path().join("state"),
        vec![ScanRoot::local(root)],
        None,
    );
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    let error = CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &context,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion: &SourceCompletion| {
                    completed.push(completion.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                if conversation.source_path == batch {
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&batch)?
                        .write_all(b"\n")?;
                }
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, ["first", "healthy"]);
    assert_eq!(completed, [healthy]);
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert!(error.to_string().contains("1 source(s)"));
}

#[test]
fn malformed_utf8_legacy_copilot_json_is_a_format_skip() {
    let fixture = Fixture::new("copilot_cli");
    let invalid = fixture.context.scan_roots[0].path.join("broken.json");
    fs::write(&invalid, b"{\"messages\":[\xff]}").unwrap();
    let connector = CopilotCliConnector::new();
    assert!(
        connector
            .discover_source_files(&fixture.context)
            .unwrap()
            .iter()
            .any(|source| source.source_path == invalid)
    );
    let mut completed = Vec::new();
    let mut delivered = Vec::new();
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
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, fixture.files);
    assert_eq!(completed, delivered);
}
