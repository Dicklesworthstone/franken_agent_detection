//! Native Gemini, Qwen and Kiro scans must not hide incomplete sources.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, GeminiConnector, KiroConnector, QwenConnector, ScanContext,
    ScanRoot, SourceCompletion, SourceScanHooks, UnreadSources,
};
use serde_json::json;

const FORMATS: [&str; 5] = [
    "gemini-json",
    "gemini-jsonl",
    "qwen-json",
    "qwen-jsonl",
    "kiro",
];

struct Fixture {
    _directory: tempfile::TempDir,
    files: Vec<PathBuf>,
    context: ScanContext,
    contents: String,
}

impl Fixture {
    fn new(format: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let (native_root, extension) = match format {
            "gemini-json" => (".gemini/tmp/project/chats", "json"),
            "gemini-jsonl" => (".gemini/tmp/project/chats", "jsonl"),
            "qwen-json" => (".qwen/tmp/project/chats", "json"),
            "qwen-jsonl" => (".qwen/projects/project/chats", "jsonl"),
            "kiro" => (".kiro/sessions/cli", "jsonl"),
            other => panic!("unknown format {other}"),
        };
        let records = match format {
            "gemini-json" | "qwen-json" => vec![json!({
                "sessionId":"test", "projectHash":"project",
                "messages":[
                    {"type":"user", "content":"complete prompt"},
                    {"type":if format == "gemini-json" { "gemini" } else { "qwen" },
                        "content":"complete reply"},
                ],
            })],
            "gemini-jsonl" => vec![
                json!({"sessionId":"test", "projectHash":"project"}),
                json!({"id":"u1", "type":"user", "content":"complete prompt"}),
                json!({"id":"a1", "type":"gemini", "content":"complete reply"}),
            ],
            "qwen-jsonl" => vec![
                json!({"uuid":"u1", "parentUuid":null, "sessionId":"test", "type":"user", "cwd":"/work",
                    "message":{"role":"user", "parts":[{"text":"complete prompt"}]}}),
                json!({"uuid":"a1", "parentUuid":"u1", "sessionId":"test", "type":"assistant",
                    "message":{"role":"model", "parts":[{"text":"complete reply"}]}}),
            ],
            "kiro" => vec![
                json!({"version":"v1", "kind":"Prompt", "data":{"content":"complete prompt"}}),
                json!({"version":"v1", "kind":"AssistantMessage", "data":{"content":"complete reply"}}),
            ],
            other => panic!("unknown format {other}"),
        };
        let root = directory.path().join(native_root);
        let contents = records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let files: Vec<_> = (1..=3)
            .map(|index| {
                let stem = if format == "qwen-jsonl" {
                    format!("00000000-0000-0000-0000-{index:012}")
                } else {
                    format!("session-{index}")
                };
                root.join(format!("{stem}.{extension}"))
            })
            .collect();
        fs::create_dir_all(&root).unwrap();
        for file in &files {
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

fn connector(format: &str) -> Box<dyn Connector> {
    match format {
        "gemini-json" | "gemini-jsonl" => Box::new(GeminiConnector::new()),
        "qwen-json" | "qwen-jsonl" => Box::new(QwenConnector::new()),
        "kiro" => Box::new(KiroConnector::new()),
        other => panic!("unknown format {other}"),
    }
}

#[test]
fn selected_read_failures_reach_healthy_siblings_and_retain_the_first_error() {
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let connector = connector(format);
        assert_eq!(
            connector
                .discover_source_files(&fixture.context)
                .unwrap()
                .len(),
            3,
            "{format}"
        );
        assert_eq!(
            connector.scan(&fixture.context).unwrap().len(),
            3,
            "{format}"
        );
        let selected = fixture.files.clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let context = fixture.context.with_progress_tick(Arc::new(move || {
            let index = observed.fetch_add(1, Ordering::SeqCst);
            if index < 2 {
                fs::rename(&selected[index], selected[index].with_extension("moved")).unwrap();
            }
        }));
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion: &SourceCompletion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    assert_eq!(conversation.messages.len(), 2, "{format}");
                    assert_eq!(conversation.messages[0].content, "complete prompt");
                    assert_eq!(conversation.messages[1].content, "complete reply");
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(ticks.load(Ordering::SeqCst), 3, "{format}");
        assert_eq!(delivered, [fixture.files[2].clone()], "{format}");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(
            error.to_string().contains("2 source(s)"),
            "{format}: {error:#}"
        );
        assert!(format!("{error:#}").contains(fixture.files[0].to_str().unwrap()));
        if connector.supports_source_boundaries() {
            assert_eq!(completed, delivered);
        } else {
            assert!(completed.is_empty());
        }
        for path in &fixture.files[..2] {
            assert_eq!(
                fs::read_to_string(path.with_extension("moved")).unwrap(),
                fixture.contents
            );
        }
    }
}

#[test]
fn collecting_scan_refuses_a_successful_partial_vector() {
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let removed = fixture.files[0].clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let context = fixture.context.with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::rename(&removed, removed.with_extension("moved")).unwrap();
            }
        }));
        let error = connector(format).scan(&context).unwrap_err();
        assert_eq!(ticks.load(Ordering::SeqCst), 3, "{format}");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }
}

#[test]
fn callback_cancellation_wins_over_a_deferred_source_failure() {
    for format in FORMATS {
        for cancel_completion in [false, true] {
            let connector = connector(format);
            if cancel_completion && !connector.supports_source_boundaries() {
                continue;
            }
            let fixture = Fixture::new(format);
            let removed = fixture.files[0].clone();
            let ticks = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&ticks);
            let context = fixture.context.with_progress_tick(Arc::new(move || {
                if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                    fs::rename(&removed, removed.with_extension("moved")).unwrap();
                }
            }));
            let mut delivered = Vec::new();
            let mut completed = Vec::new();
            let error = connector
                .scan_with_source_boundaries(
                    &context,
                    &mut SourceScanHooks {
                        should_scan_source: None,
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
            assert_eq!(ticks.load(Ordering::SeqCst), 2, "{format}");
            assert_eq!(delivered, [fixture.files[1].clone()]);
            if cancel_completion {
                assert_eq!(error.to_string(), "completion cancelled");
                assert_eq!(completed, delivered);
            } else {
                assert_eq!(error.to_string(), "conversation cancelled");
                assert!(completed.is_empty());
            }
        }
    }
}

#[test]
fn sources_changed_during_delivery_require_retry_without_receipts() {
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let connector = connector(format);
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
        assert_eq!(delivered, fixture.files, "{format}");
        if connector.supports_source_boundaries() {
            assert_eq!(completed, fixture.files[1..]);
        } else {
            assert!(completed.is_empty());
        }
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
        assert!(error.to_string().contains("1 source(s)"));
    }
}

#[test]
#[cfg(unix)]
fn preserved_mtime_and_size_do_not_hide_replaced_sources() {
    for format in FORMATS {
        let fixture = Fixture::new(format);
        let original = fixture.files[0].clone();
        let modified = fs::metadata(&original).unwrap().modified().unwrap();
        let contents = fixture.contents.clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let context = fixture.context.with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                let replacement = original.with_extension("replacement");
                fs::write(&replacement, &contents).unwrap();
                fs::File::options()
                    .write(true)
                    .open(&replacement)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(modified))
                    .unwrap();
                fs::rename(&replacement, &original).unwrap();
            }
        }));
        let mut delivered = Vec::new();
        let error = connector(format)
            .scan_with_callback(&context, &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, fixture.files[1..], "{format}");
        assert!(format!("{error:#}").contains("retry required"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!(
            (&unread.changed[..], unread.failed),
            (&fixture.files[..1], 0)
        );
    }
}

#[test]
fn tolerant_format_skips_remain_successful() {
    for format in FORMATS {
        let fixture = Fixture::new(format);
        fs::write(&fixture.files[0], "malformed or unsupported record\n").unwrap();
        fs::write(&fixture.files[1], [0xff, 0xfe, b'\n']).unwrap();
        let conversations = connector(format).scan(&fixture.context).unwrap();
        let paths: Vec<_> = conversations
            .into_iter()
            .map(|conversation| conversation.source_path)
            .collect();
        assert_eq!(paths, fixture.files[2..], "{format}");
    }
}

#[test]
fn gemini_captures_before_should_scan_and_ignores_explicitly_skipped_failures() {
    for skip in [false, true] {
        let fixture = Fixture::new("gemini-jsonl");
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let result = GeminiConnector::new().scan_with_source_boundaries(
            &fixture.context,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                    if source.source_path == fixture.files[0] {
                        fs::rename(
                            &source.source_path,
                            source.source_path.with_extension("moved"),
                        )
                        .unwrap();
                        return !skip;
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
        );
        if skip {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert_eq!(delivered, fixture.files[1..]);
        assert_eq!(completed, delivered);
    }
}

#[test]
fn fallback_connectors_never_consult_incomplete_source_receipts() {
    for format in ["qwen-json", "qwen-jsonl", "kiro"] {
        let fixture = Fixture::new(format);
        let connector = connector(format);
        assert!(!connector.supports_source_boundaries());
        let mut delivered = 0;
        connector
            .scan_with_source_boundaries(
                &fixture.context,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        panic!("no complete metadata receipt exists")
                    }),
                    on_source_complete: Some(&mut |_| {
                        panic!("cannot certify optional metadata absence")
                    }),
                },
                &mut |_| {
                    delivered += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered, 3, "{format}");
    }
}
