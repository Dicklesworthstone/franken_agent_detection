//! A selected DeepSeek source failure requests a retry without hiding healthy siblings.
#![cfg(feature = "dsh")]

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, DshConnector, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, UnreadSources,
};
use serde_json::json;
use tempfile::TempDir;

struct Fixture {
    _dir: TempDir,
    paths: Vec<PathBuf>,
    ctx: ScanContext,
}

impl Fixture {
    fn new(names: &[&str], compressed: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let mut paths = Vec::new();
        for name in names {
            let session = dir.path().join(".dsh/sessions/--project--").join(name);
            fs::create_dir_all(&session).unwrap();
            let path = session.join(if compressed {
                "session.v4.jsonl.zstd"
            } else {
                "session.v4.jsonl"
            });
            let header = json!({"type": "session", "id": name, "version": 4,
                "createdAt": 1_730_000_000_000_i64, "cwd": "/project"});
            let prompt = json!({"type": "user/message", "seq": 1, "surfaceOp": "append",
                "time": 1_730_000_000_001_i64, "data": {"id": "prompt-1", "role": "user",
                "source": {"kind": "user"}, "content": [{"type": "text", "text": name}]}});
            let text = format!("{header}\n{prompt}\n");
            let bytes = if compressed {
                zstd::stream::encode_all(text.as_bytes(), 1).unwrap()
            } else {
                text.into_bytes()
            };
            fs::write(&path, bytes).unwrap();
            paths.push(path);
        }
        let ctx = ScanContext::with_roots(
            dir.path().join("state"),
            paths.iter().cloned().map(ScanRoot::local).collect(),
            None,
        );
        Self {
            _dir: dir,
            paths,
            ctx,
        }
    }
}

#[test]
fn vanished_selected_sources_report_the_first_io_error_after_healthy_delivery() {
    for compressed in [false, true] {
        let fixture = Fixture::new(&["a-missing", "b-missing", "c-healthy"], compressed);
        let connector = DshConnector::new();
        assert_eq!(
            connector.discover_source_files(&fixture.ctx).unwrap().len(),
            3
        );
        let mut visited = Vec::new();
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = {
            let mut select = |source: &DiscoveredSourceFile| {
                visited.push(source.source_path.clone());
                if fixture.paths[..2].contains(&source.source_path) {
                    fs::rename(
                        &source.source_path,
                        source.source_path.with_extension("saved"),
                    )
                    .unwrap();
                }
                true
            };
            let mut complete = |completion: &SourceCompletion| {
                completed.push(completion.source.source_path.clone());
                assert_eq!(completion.conversations_emitted, 1);
                Ok(())
            };
            connector
                .scan_with_source_boundaries(
                    &fixture.ctx,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut select),
                        on_source_complete: Some(&mut complete),
                    },
                    &mut |conversation| {
                        assert_eq!(conversation.messages[0].content, "c-healthy");
                        emitted.push(conversation.source_path);
                        Ok(())
                    },
                )
                .unwrap_err()
        };
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(error.to_string().contains("2 source(s)"));
        assert!(format!("{error:#}").contains(fixture.paths[0].to_str().unwrap()));
        assert_eq!(visited, fixture.paths);
        assert_eq!(emitted, [fixture.paths[2].clone()]);
        assert_eq!(completed, emitted);
    }
}

#[test]
fn replacing_a_selected_log_with_a_directory_is_a_retryable_source_failure() {
    let fixture = Fixture::new(&["a-replaced", "b-healthy"], false);
    let failed = &fixture.paths[0];
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let error = {
        let mut select = |source: &DiscoveredSourceFile| {
            if source.source_path == *failed {
                fs::rename(failed, failed.with_extension("saved")).unwrap();
                fs::create_dir(failed).unwrap();
            }
            true
        };
        let mut complete = |completion: &SourceCompletion| {
            completed.push(completion.source.source_path.clone());
            Ok(())
        };
        DshConnector::new()
            .scan_with_source_boundaries(
                &fixture.ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut select),
                    on_source_complete: Some(&mut complete),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err()
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Other
    );
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert_eq!(emitted, [fixture.paths[1].clone()]);
    assert_eq!(completed, emitted);
}

#[test]
fn source_changes_after_delivery_withhold_receipts_and_request_retry() {
    let fixture = Fixture::new(&["a-changed", "b-healthy"], false);
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let error = {
        let mut complete = |completion: &SourceCompletion| {
            completed.push(completion.source.source_path.clone());
            Ok(())
        };
        DshConnector::new()
            .scan_with_source_boundaries(
                &fixture.ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut complete),
                },
                &mut |conversation| {
                    if conversation.source_path == fixture.paths[0] {
                        OpenOptions::new()
                            .append(true)
                            .open(&conversation.source_path)?
                            .write_all(b"\n")?;
                    }
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err()
    };
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Other
    );
    assert_eq!(emitted, fixture.paths);
    assert_eq!(completed, [fixture.paths[1].clone()]);
}

#[test]
fn consumer_errors_stop_immediately_even_after_a_deferred_source_failure() {
    for fail_completion in [false, true] {
        let fixture = Fixture::new(&["a-missing", "b-consumer", "c-not-visited"], false);
        let mut visited = Vec::new();
        let mut delivered = 0;
        let mut completion_attempts = 0;
        let error = {
            let mut select = |source: &DiscoveredSourceFile| {
                visited.push(source.source_path.clone());
                if source.source_path == fixture.paths[0] {
                    fs::rename(
                        &source.source_path,
                        source.source_path.with_extension("saved"),
                    )
                    .unwrap();
                }
                true
            };
            let mut complete = |_: &SourceCompletion| {
                completion_attempts += 1;
                anyhow::bail!("consumer stopped")
            };
            DshConnector::new()
                .scan_with_source_boundaries(
                    &fixture.ctx,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut select),
                        on_source_complete: Some(&mut complete),
                    },
                    &mut |_| {
                        delivered += 1;
                        if !fail_completion {
                            anyhow::bail!("consumer stopped");
                        }
                        Ok(())
                    },
                )
                .unwrap_err()
        };
        assert_eq!(error.to_string(), "consumer stopped");
        assert_eq!(visited, fixture.paths[..2]);
        assert_eq!(delivered, 1);
        assert_eq!(completion_attempts, usize::from(fail_completion));
    }
}

#[test]
fn skipped_sources_do_not_open_or_complete_after_the_skip_hook_changes_them() {
    let fixture = Fixture::new(&["skipped"], false);
    let mut select = |source: &DiscoveredSourceFile| {
        fs::rename(
            &source.source_path,
            source.source_path.with_extension("saved"),
        )
        .unwrap();
        false
    };
    let mut complete = |_: &SourceCompletion| anyhow::bail!("skipped source cannot complete");
    DshConnector::new()
        .scan_with_source_boundaries(
            &fixture.ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut select),
                on_source_complete: Some(&mut complete),
            },
            &mut |_| anyhow::bail!("skipped source cannot emit"),
        )
        .unwrap();
}
