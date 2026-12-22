//! Incomplete transcripts and changing metadata must remain retryable.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, FactoryConnector, KimiConnector, ScanContext, ScanRoot, UnreadSources,
};
use serde_json::json;

struct Fixture {
    _directory: tempfile::TempDir,
    context: ScanContext,
    files: Vec<PathBuf>,
    metadata: Vec<PathBuf>,
}

impl Fixture {
    fn new(provider: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join(match provider {
            "factory" => ".factory/sessions/project",
            "kimi" => ".kimi/sessions/project",
            "kimi-modern" => ".kimi-code/sessions/project",
            _ => panic!("unknown provider {provider}"),
        });
        let mut files = Vec::new();
        let mut metadata = Vec::new();
        for name in ["a-first", "b-second", "c-third"] {
            let (file, state, records) = match provider {
                "factory" => (
                    root.join(format!("{name}.jsonl")),
                    root.join(format!("{name}.settings.json")),
                    vec![
                        json!({"type":"session_start", "id":name, "cwd":"/work"}),
                        json!({"type":"message", "message":{"role":"user", "content":"complete prompt"}}),
                    ],
                ),
                "kimi" => (
                    root.join(name).join("wire.jsonl"),
                    root.join(name).join("state.json"),
                    vec![
                        json!({"message":{"type":"TurnBegin", "payload":{"role":"human", "content":"complete prompt"}}}),
                    ],
                ),
                "kimi-modern" => (
                    root.join(name).join("agents/main/wire.jsonl"),
                    root.join(name).join("state.json"),
                    vec![
                        json!({"type":"turn.prompt", "input":"complete prompt", "time":"2026-01-01T00:00:00Z"}),
                    ],
                ),
                _ => unreachable!(),
            };
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let content = records
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            fs::write(&file, content).unwrap();
            write_metadata(&state);
            files.push(file);
            metadata.push(state);
        }
        let context = ScanContext::with_roots(
            directory.path().join("state"),
            vec![ScanRoot::local(root)],
            None,
        );
        Self {
            _directory: directory,
            context,
            files,
            metadata,
        }
    }

    fn remove_first_two_on_tick(&self) -> ScanContext {
        let files = self.files.clone();
        let tick = AtomicUsize::new(0);
        self.context.clone().with_progress_tick(Arc::new(move || {
            let index = tick.fetch_add(1, Ordering::SeqCst);
            if index < 2 {
                fs::remove_file(&files[index]).unwrap();
            }
        }))
    }
}

fn write_metadata(path: &Path) {
    fs::write(
        path,
        json!({"model":"saved-model", "cwd":"/work", "workDir":"/work", "title":"Saved title"})
            .to_string(),
    )
    .unwrap();
}

fn connectors() -> [(&'static str, Box<dyn Connector>); 3] {
    [
        ("factory", Box::new(FactoryConnector::new())),
        ("kimi", Box::new(KimiConnector::new())),
        ("kimi-modern", Box::new(KimiConnector::new())),
    ]
}

#[test]
fn failed_selected_transcripts_report_the_first_error_after_healthy_delivery() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        assert_eq!(
            connector.scan(&fixture.context).unwrap().len(),
            3,
            "{provider}"
        );
        let context = fixture.remove_first_two_on_tick();
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&context, &mut |conversation| {
                assert_eq!(conversation.messages[0].content, "complete prompt");
                delivered.push(conversation.source_path);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, vec![fixture.files[2].clone()], "{provider}");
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

        let fixture = Fixture::new(provider);
        assert!(
            connector.scan(&fixture.remove_first_two_on_tick()).is_err(),
            "{provider}"
        );
    }
}

#[test]
fn consumer_cancellation_stops_before_later_sources_even_after_a_source_failure() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        let first = fixture.files[0].clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let tick_count = Arc::clone(&ticks);
        let context = fixture
            .context
            .clone()
            .with_progress_tick(Arc::new(move || {
                if tick_count.fetch_add(1, Ordering::SeqCst) == 0 {
                    fs::remove_file(&first).unwrap();
                }
            }));
        let error = connector
            .scan_with_callback(&context, &mut |_| anyhow::bail!("consumer cancelled"))
            .unwrap_err();
        assert_eq!(error.to_string(), "consumer cancelled", "{provider}");
        assert_eq!(ticks.load(Ordering::SeqCst), 2, "{provider}");
    }
}

#[test]
fn optional_metadata_removal_and_creation_during_admission_require_retry() {
    for (provider, connector) in connectors() {
        for create in [false, true] {
            let fixture = Fixture::new(provider);
            let state = fixture.metadata[0].clone();
            if create {
                fs::remove_file(&state).unwrap();
            }
            let tick = AtomicUsize::new(0);
            let context = fixture
                .context
                .clone()
                .with_progress_tick(Arc::new(move || {
                    if tick.fetch_add(1, Ordering::SeqCst) == 0 {
                        if create {
                            write_metadata(&state);
                        } else {
                            fs::remove_file(&state).unwrap();
                        }
                    }
                }));
            let mut delivered = Vec::new();
            let error = connector
                .scan_with_callback(&context, &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(delivered, fixture.files[1..], "{provider}, create={create}");
            assert!(format!("{error:#}").contains("1 source(s)"), "{provider}");
        }
    }
}

#[test]
fn changes_during_delivery_make_the_scan_retryable_without_losing_siblings() {
    for (provider, connector) in connectors() {
        for metadata in [false, true] {
            let fixture = Fixture::new(provider);
            let changed = if metadata {
                &fixture.metadata[0]
            } else {
                &fixture.files[0]
            };
            let mut delivered = Vec::new();
            let error = connector
                .scan_with_callback(&fixture.context, &mut |conversation| {
                    if conversation.source_path == fixture.files[0] {
                        fs::remove_file(changed).unwrap();
                    }
                    delivered.push(conversation.source_path);
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(delivered, fixture.files, "{provider}, metadata={metadata}");
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn replacement_preserving_size_and_mtime_is_not_certified_as_the_original_source() {
    for (provider, connector) in connectors() {
        for metadata in [false, true] {
            let fixture = Fixture::new(provider);
            let changed = if metadata {
                fixture.metadata[0].clone()
            } else {
                fixture.files[0].clone()
            };
            let original = fs::metadata(&changed).unwrap();
            let replacement = changed.with_extension("replacement");
            fs::write(&replacement, fs::read(&changed).unwrap()).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&replacement)
                .unwrap()
                .set_modified(original.modified().unwrap())
                .unwrap();
            let tick = AtomicUsize::new(0);
            let context = fixture
                .context
                .clone()
                .with_progress_tick(Arc::new(move || {
                    if tick.fetch_add(1, Ordering::SeqCst) == 0 {
                        fs::rename(&replacement, &changed).unwrap();
                    }
                }));
            let mut delivered = Vec::new();
            let error = connector
                .scan_with_callback(&context, &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(
                delivered,
                fixture.files[1..],
                "{provider}, metadata={metadata}"
            );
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
}

#[test]
fn malformed_metadata_and_transcript_lines_keep_their_tolerant_behavior() {
    for (provider, connector) in connectors() {
        let fixture = Fixture::new(provider);
        fs::write(&fixture.metadata[0], "not JSON").unwrap();
        fs::write(&fixture.metadata[1], [0xff, 0xfe]).unwrap();
        let content = fs::read_to_string(&fixture.files[0]).unwrap();
        fs::write(
            &fixture.files[0],
            format!("{{truncated\n{content}not JSON\n"),
        )
        .unwrap();
        let conversations = connector.scan(&fixture.context).unwrap();
        assert_eq!(conversations.len(), 3, "{provider}");
        for conversation in conversations {
            assert_eq!(
                conversation.messages[0].content, "complete prompt",
                "{provider}"
            );
        }
    }
}
