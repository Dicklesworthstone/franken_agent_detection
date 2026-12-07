//! A resume receipt must describe the source that supplied the delivered data.
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::{
    CodexConnector, Connector, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use serde_json::json;

fn contents(extension: &str, text: &str) -> String {
    let value = if extension == "json" {
        json!({"session":{"cwd":"/project"},"items":[{"role":"user","content":text}]})
    } else {
        json!({"type":"response_item","payload":{"role":"user","content":text}})
    };
    format!("{value}\n")
}

fn context(directory: &Path) -> ScanContext {
    ScanContext::with_roots(
        directory.join("cass"),
        vec![ScanRoot::local(directory.to_path_buf())],
        None,
    )
}

fn rewrite_preserving_receipt(path: &Path, content: &str, replace: bool) {
    let before = fs::metadata(path).unwrap();
    assert_eq!(before.len(), content.len() as u64);
    if replace {
        fs::rename(path, path.with_extension("retained")).unwrap();
    }
    fs::write(path, content).unwrap();
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    let after = fs::metadata(path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
}

fn verify_delivery_change(replace: bool) {
    for extension in ["jsonl", "json"] {
        let temp = tempfile::tempdir().unwrap();
        let changed = temp.path().join(format!("rollout-a.{extension}"));
        let healthy = temp.path().join("rollout-b.jsonl");
        fs::write(&changed, contents(extension, "old text")).unwrap();
        fs::write(&healthy, contents("jsonl", "sibling")).unwrap();
        let ctx = context(temp.path());
        let connector = CodexConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        let mut receipts = Vec::new();
        let mut complete = |source: &SourceCompletion| {
            receipts.push(source.source.clone());
            Ok(())
        };
        let mut delivered = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut complete),
                    ..Default::default()
                },
                &mut |conversation| {
                    if conversation.source_path == changed {
                        assert_eq!(conversation.messages[0].content, "old text");
                        rewrite_preserving_receipt(
                            &changed,
                            &contents(extension, "new text"),
                            replace,
                        );
                    }
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered, [changed.clone(), healthy.clone()]);
        assert_eq!(receipts, [discovered[1].clone()]);
        assert_eq!(receipts[0].source_path, healthy);

        let mut retried = Vec::new();
        let mut complete = |source: &SourceCompletion| {
            retried.push(source.source.source_path.clone());
            Ok(())
        };
        let mut text = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut complete),
                    ..Default::default()
                },
                &mut |conversation| {
                    text.push(conversation.messages[0].content.clone());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(text, ["new text", "sibling"]);
        assert_eq!(retried, [changed, healthy]);
    }
}

#[test]
fn replaced_source_with_identical_receipt_metadata_does_not_complete() {
    verify_delivery_change(true);
}

#[test]
#[cfg(unix)]
fn in_place_rewrite_with_restored_mtime_does_not_complete() {
    verify_delivery_change(false);
}

#[test]
#[cfg(unix)]
fn jsonl_rewrite_with_restored_mtime_is_rejected_before_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let changed = temp.path().join("rollout-rewrite.jsonl");
    fs::write(&changed, contents("jsonl", "old text")).unwrap();
    let ctx = context(temp.path());
    let path = changed.clone();
    let ran = AtomicBool::new(false);
    let ctx = ctx.with_progress_tick(Arc::new(move || {
        if !ran.swap(true, Ordering::Relaxed) {
            rewrite_preserving_receipt(&path, &contents("jsonl", "new text"), false);
        }
    }));
    let mut complete = |_: &SourceCompletion| panic!("changed source cannot complete");
    let error = CodexConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut complete),
                ..Default::default()
            },
            &mut |_| panic!("changed source cannot be delivered"),
        )
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(format!("{error:#}").contains(changed.to_str().unwrap()));
}

#[test]
fn legacy_mutation_during_normalization_is_retryable_and_keeps_healthy_siblings() {
    for mutation in ["append", "truncate", "replace"] {
        let temp = tempfile::tempdir().unwrap();
        let changed = temp.path().join("rollout-a.json");
        let healthy = temp.path().join("rollout-b.jsonl");
        fs::write(&changed, contents("json", "old text")).unwrap();
        fs::write(&healthy, contents("jsonl", "sibling")).unwrap();
        let ctx = context(temp.path());
        let path = changed.clone();
        let ran = AtomicBool::new(false);
        let ctx = ctx.with_progress_tick(Arc::new(move || {
            if ran.swap(true, Ordering::Relaxed) {
                return;
            }
            match mutation {
                "append" => {
                    use std::io::Write as _;
                    File::options()
                        .append(true)
                        .open(&path)
                        .unwrap()
                        .write_all(b" ")
                        .unwrap();
                }
                "truncate" => File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(0)
                    .unwrap(),
                "replace" => rewrite_preserving_receipt(&path, &contents("json", "new text"), true),
                _ => unreachable!(),
            }
        }));
        let mut delivered: Vec<PathBuf> = Vec::new();
        let mut receipts = Vec::new();
        let mut complete = |source: &SourceCompletion| {
            receipts.push(source.source.source_path.clone());
            Ok(())
        };
        let error = CodexConnector::new()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut complete),
                    ..Default::default()
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted,
            "{mutation}: {error:#}"
        );
        assert!(format!("{error:#}").contains(changed.to_str().unwrap()));
        assert_eq!(delivered, [healthy.clone()]);
        assert_eq!(receipts, [healthy]);
    }
}

#[test]
fn legacy_parse_failure_only_skips_an_unchanged_snapshot() {
    for repaired in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let changed = temp.path().join("rollout-a.json");
        let healthy = temp.path().join("rollout-b.jsonl");
        fs::write(&changed, r#"{"items":["#).unwrap();
        fs::write(&healthy, contents("jsonl", "sibling")).unwrap();
        let ctx = context(temp.path());
        let path = changed.clone();
        let ran = AtomicBool::new(false);
        let ctx = ctx.with_progress_tick(Arc::new(move || {
            if repaired && !ran.swap(true, Ordering::Relaxed) {
                fs::write(&path, contents("json", "repaired prompt")).unwrap();
            }
        }));
        let connector = CodexConnector::new();
        let mut delivered = Vec::new();
        let mut receipts = Vec::new();
        let mut complete = |source: &SourceCompletion| {
            receipts.push(source.source.source_path.clone());
            Ok(())
        };
        let result = connector.scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut complete),
                ..Default::default()
            },
            &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            },
        );
        if repaired {
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::Interrupted
            );
            assert!(format!("{error:#}").contains(changed.to_str().unwrap()));
        } else {
            result.unwrap();
        }
        assert_eq!(delivered, [healthy.clone()]);
        assert_eq!(receipts, [healthy]);

        if repaired {
            let retried = connector.scan(&ctx).unwrap();
            assert_eq!(retried.len(), 2);
            assert_eq!(retried[0].source_path, changed);
            assert_eq!(retried[0].messages[0].content, "repaired prompt");
            assert_eq!(retried[1].messages[0].content, "sibling");
        }
    }
}
