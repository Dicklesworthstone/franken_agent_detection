//! Native Copilot histories stream selected files and report retryable failures.
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{Connector, CopilotConnector, ScanContext, ScanRoot, UnreadSources};
use serde_json::{Value, json};
use tempfile::TempDir;

fn session(id: &str, reply: &str) -> Value {
    json!({
        "version": 3,
        "sessionId": id,
        "responderUsername": "GitHub Copilot",
        "requests": [{
            "requestId": format!("request-{id}"),
            "timestamp": 1_790_000_000_000_i64,
            "agent": {"extensionId": {"value": "GitHub.copilot-chat"}},
            "message": {"text": format!("question-{id}")},
            "response": [{"value": reply}]
        }]
    })
}

fn write_session(path: &Path, value: Value) {
    let value = if path.extension().is_some_and(|extension| extension == "jsonl") {
        json!({"kind": 0, "v": value})
    } else {
        value
    };
    fs::write(path, format!("{value}\n")).unwrap();
}

fn fixture(suffix: &str) -> (TempDir, PathBuf, Vec<PathBuf>) {
    let directory = TempDir::new().unwrap();
    let store = directory.path().join("chatSessions");
    fs::create_dir_all(&store).unwrap();
    let files = ["a", "b", "c"]
        .into_iter()
        .map(|id| {
            let file = store.join(format!("{id}.{suffix}"));
            write_session(&file, session(id, &format!("answer-{id}")));
            // Generation sorting uses mtime before the path. Equal timestamps
            // make source order deterministic without sleeping.
            File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_times(
                    FileTimes::new()
                        .set_modified(UNIX_EPOCH + Duration::from_secs(1_790_000_000)),
                )
                .unwrap();
            file
        })
        .collect();
    (directory, store, files)
}

fn context(store: &Path) -> ScanContext {
    ScanContext::with_roots(
        store.join("unrelated-data"),
        vec![ScanRoot::local(store.to_path_buf())],
        None,
    )
}

#[test]
fn native_callbacks_precede_reading_later_files() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let mut replies = Vec::new();
        CopilotConnector::new()
            .scan_with_callback(&context(&store), &mut |conversation| {
                if conversation.external_id.as_deref() == Some("a") {
                    write_session(&files[1], session("b", "changed after first delivery"));
                }
                replies.push(conversation.messages[1].content.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            replies,
            ["answer-a", "changed after first delivery", "answer-c"]
        );
    }
}

#[test]
fn native_missing_selected_file_reports_failure_after_healthy_siblings() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let mut delivered = Vec::new();
        let error = CopilotConnector::new()
            .scan_with_callback(&context(&store), &mut |conversation| {
                if delivered.is_empty() {
                    fs::remove_file(&files[1]).unwrap();
                }
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, ["a", "c"]);
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(format!("{error:#}").contains(files[1].to_str().unwrap()));
        assert!(error.to_string().contains("1 source(s)"));
    }
}

#[test]
fn native_collecting_scan_does_not_return_a_partial_corpus() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let removed = files[1].clone();
        let ctx = context(&store).with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                fs::remove_file(&removed).unwrap();
            }
        }));
        let error = CopilotConnector::new().scan(&ctx).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(format!("{error:#}").contains(files[1].to_str().unwrap()));
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn native_progress_cannot_replace_a_source_after_its_snapshot() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let changed = files[0].clone();
        let ctx = context(&store).with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                fs::write(&changed, b"{}").unwrap();
            }
        }));
        let mut delivered = Vec::new();
        let error = CopilotConnector::new()
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, ["b", "c"]);
        assert!(format!("{error:#}").contains("changed during scanning"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        assert!(format!("{error:#}").contains(files[0].to_str().unwrap()));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }
}

#[test]
fn native_delivery_mutation_remains_retryable_without_hiding_siblings() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let mut delivered = Vec::new();
        let error = CopilotConnector::new()
            .scan_with_callback(&context(&store), &mut |conversation| {
                if delivered.is_empty() {
                    fs::write(&files[0], b"{}").unwrap();
                }
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, ["a", "b", "c"]);
        assert!(format!("{error:#}").contains("changed during scanning"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        assert!(format!("{error:#}").contains(files[0].to_str().unwrap()));
        assert!(error.to_string().contains("1 source(s)"));
    }
}

#[test]
fn native_sink_failure_overrides_prior_source_errors_and_stops_reading() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let removed = files[0].clone();
        let ctx = context(&store).with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                fs::remove_file(&removed).unwrap();
            }
        }));
        let mut delivered = Vec::new();
        let error = CopilotConnector::new()
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                anyhow::bail!("consumer stopped")
            })
            .unwrap_err();
        assert_eq!(delivered, ["b"]);
        assert_eq!(error.to_string(), "consumer stopped");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn malformed_and_foreign_native_sources_remain_intentional_skips() {
    for suffix in ["json", "jsonl"] {
        let (_directory, store, files) = fixture(suffix);
        fs::write(&files[0], b"{incomplete").unwrap();
        let mut foreign = session("b", "not Copilot");
        foreign["responderUsername"] = "Other provider".into();
        foreign["requests"][0]["agent"]["extensionId"]["value"] = "other.chat".into();
        write_session(&files[1], foreign);
        let conversations = CopilotConnector::new().scan(&context(&store)).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("c"));
    }
}
