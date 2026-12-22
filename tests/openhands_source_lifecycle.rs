//! `OpenHands` watcher events, incremental reconstruction and resume safety.
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, OpenHandsConnector, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks, UnreadSources,
};
use serde_json::json;

struct Fixture {
    temp: tempfile::TempDir,
    conversations: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let conversations = temp.path().join(".openhands/conversations");
        Self {
            temp,
            conversations,
        }
    }

    fn session(&self, id: &str, with_metadata: bool) -> PathBuf {
        let directory = self.conversations.join(id);
        put_event(&directory.join("events/event-00000-user.json"), "user", id);
        put_event(
            &directory.join("events/event-00001-answer.json"),
            "assistant",
            "original answer",
        );
        if with_metadata {
            put_state(&directory, "openai/gpt-5.1");
        }
        directory
    }

    fn context(&self, roots: Vec<ScanRoot>, since_ts: Option<i64>) -> ScanContext {
        ScanContext::with_roots(self.temp.path().join("unused-index"), roots, since_ts)
    }

    fn all(&self) -> ScanContext {
        self.context(vec![ScanRoot::local(self.conversations.clone())], None)
    }
}

fn put_event(path: &Path, role: &str, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "kind": "MessageEvent", "source": role,
            "timestamp": "2026-11-01T12:00:00Z",
            "llm_message": {"role": role, "content": [{"type": "text", "text": text}]},
        })
        .to_string(),
    )
    .unwrap();
}

fn put_state(directory: &Path, model: &str) {
    fs::write(
        directory.join("base_state.json"),
        json!({
            "id": directory.file_name().unwrap().to_str().unwrap(),
            "agent": {"llm": {"model": model}},
        })
        .to_string(),
    )
    .unwrap();
}

fn remote(path: PathBuf) -> ScanRoot {
    ScanRoot::remote(path, Origin::remote("laptop"), Some(Platform::Linux))
}

#[test]
fn exact_event_metadata_and_events_roots_reconstruct_only_their_conversation() {
    let fixture = Fixture::new();
    let selected = fixture.session("selected", true);
    fixture.session("unrelated", true);
    let first = selected.join("events/event-00000-user.json");
    let second = selected.join("events/event-00001-answer.json");
    let state = selected.join("base_state.json");
    let connector = OpenHandsConnector::new();

    for path in [
        first.clone(),
        second.clone(),
        state.clone(),
        selected.join("events"),
        selected,
    ] {
        let root = remote(path.clone());
        let ctx = fixture.context(vec![root.clone()], None);
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 3, "{}", path.display());
        for source in &discovered {
            assert!([&first, &second, &state].contains(&&source.source_path));
            assert_eq!(source.origin, root.origin);
            assert_eq!(source.platform, root.platform);
            assert_eq!(source.scan_root, path);
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{}", path.display());
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        assert_eq!(conversations[0].source_path, first);
        assert_eq!(conversations[0].messages.len(), 2);
        assert_eq!(conversations[0].metadata["model"], "openai/gpt-5.1");

        let scoped_default = ScanContext::local_default(path, None);
        assert_eq!(connector.scan(&scoped_default).unwrap().len(), 1);
    }

    for unowned in [
        "notes.json",
        "events/notes.json",
        "events/event-00002-not-json.txt",
    ] {
        let ctx = fixture.context(
            vec![ScanRoot::local(
                fixture.conversations.join("selected").join(unowned),
            )],
            None,
        );
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn removed_event_and_metadata_watch_paths_refresh_the_owner_before_deduplication() {
    for remove_metadata in [false, true] {
        let fixture = Fixture::new();
        let selected = fixture.session("selected", true);
        fixture.session("unrelated", true);
        let removed = selected.join(if remove_metadata {
            "base_state.json"
        } else {
            "events/event-00001-answer.json"
        });
        fs::remove_file(&removed).unwrap();
        let owner = remote(removed.clone());
        // The broad root sorts first and every timestamp is stale. The exact
        // deletion event must still refresh its conversation once, with that
        // event's origin, without waking an unrelated session.
        let ctx = fixture.context(
            vec![
                ScanRoot::local(fixture.conversations.clone()),
                owner.clone(),
            ],
            Some(i64::MAX),
        );
        let connector = OpenHandsConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 2);
        assert!(
            discovered
                .iter()
                .all(|source| source.source_path != removed)
        );
        assert!(
            discovered
                .iter()
                .all(|source| source.origin == owner.origin)
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        assert_eq!(
            conversations[0].messages.len(),
            if remove_metadata { 2 } else { 1 }
        );
        assert_eq!(
            conversations[0].metadata.get("model").is_none(),
            remove_metadata
        );
    }
}

#[cfg(unix)]
#[test]
fn ancestor_aliases_share_one_source_owner_for_existing_and_removed_events() {
    let fixture = Fixture::new();
    let selected = fixture.session("selected", true);
    let alias = fixture.temp.path().join("alias");
    std::os::unix::fs::symlink(&fixture.conversations, &alias).unwrap();
    let broad_alias = fixture
        .temp
        .path()
        .join("deep/transport/ancestor/root/alias");
    fs::create_dir_all(broad_alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&fixture.conversations, &broad_alias).unwrap();
    let watcher = alias.join("selected/events/event-00001-answer.json");
    let connector = OpenHandsConnector::new();

    for deleted in [false, true] {
        let ctx = fixture.context(
            vec![
                ScanRoot::local(fixture.conversations.clone()),
                ScanRoot::local(broad_alias.clone()),
                remote(watcher.clone()),
            ],
            deleted.then_some(i64::MAX),
        );
        if deleted {
            fs::remove_file(&watcher).unwrap();
        }
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), if deleted { 2 } else { 3 });
        assert!(sources.iter().all(|source| source.scan_root == watcher));
        assert!(
            sources
                .iter()
                .all(|source| source.origin == Origin::remote("laptop"))
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        assert_eq!(conversations[0].messages.len(), if deleted { 1 } else { 2 });
        assert_eq!(
            fs::canonicalize(&conversations[0].source_path).unwrap(),
            fs::canonicalize(selected.join("events/event-00000-user.json")).unwrap()
        );
    }
}

fn set_mtime(path: &Path, modified: SystemTime) {
    let file = if path.is_dir() {
        File::open(path)
    } else {
        File::options().write(true).open(path)
    };
    file.unwrap()
        .set_times(FileTimes::new().set_modified(modified))
        .unwrap();
}

#[test]
fn incremental_selection_observes_late_metadata_and_events_without_rescanning_stale_sessions() {
    for metadata_change in [false, true] {
        let fixture = Fixture::new();
        let directory = fixture.session("selected", false);
        let future = SystemTime::now() + Duration::from_secs(3_600);
        let since = i64::try_from(future.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
        let ctx = fixture.context(vec![ScanRoot::local(directory.clone())], Some(since));
        let connector = OpenHandsConnector::new();
        assert!(
            connector.scan(&ctx).unwrap().is_empty(),
            "an absent optional metadata file is not a change"
        );
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());

        let changed = if metadata_change {
            put_state(&directory, "anthropic/claude-sonnet-4");
            directory.join("base_state.json")
        } else {
            let event = directory.join("events/event-00002-new.json");
            put_event(&event, "user", "new turn");
            event
        };
        set_mtime(&changed, future + Duration::from_secs(2));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].messages.len(),
            if metadata_change { 2 } else { 3 }
        );
        if metadata_change {
            assert_eq!(
                conversations[0].metadata["model"],
                "anthropic/claude-sonnet-4"
            );
            assert_eq!(
                conversations[0].messages[1].author.as_deref(),
                Some("anthropic/claude-sonnet-4")
            );
        }
        assert!(
            connector
                .discover_source_files(&ctx)
                .unwrap()
                .iter()
                .any(|source| source.source_path == changed)
        );
    }
}

#[cfg(unix)]
#[test]
fn directory_membership_changes_refresh_deleted_events_and_metadata() {
    for remove_metadata in [false, true] {
        let fixture = Fixture::new();
        let directory = fixture.session("selected", true);
        let future = SystemTime::now() + Duration::from_secs(3_600);
        let since = i64::try_from(future.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
        let (removed, parent) = if remove_metadata {
            (directory.join("base_state.json"), directory.clone())
        } else {
            (
                directory.join("events/event-00001-answer.json"),
                directory.join("events"),
            )
        };
        fs::remove_file(removed).unwrap();
        set_mtime(&parent, future + Duration::from_secs(2));
        let ctx = fixture.context(vec![ScanRoot::local(directory)], Some(since));
        let conversations = OpenHandsConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].messages.len(),
            if remove_metadata { 2 } else { 1 }
        );
        assert_eq!(
            conversations[0].metadata.get("model").is_none(),
            remove_metadata
        );
    }
}

#[test]
fn resume_fallback_preserves_new_events_and_metadata_after_an_unchanged_first_event() {
    let fixture = Fixture::new();
    let directory = fixture.session("selected", false);
    let first = directory.join("events/event-00000-user.json");
    let before = fs::metadata(&first).unwrap();
    let connector = OpenHandsConnector::new();
    assert!(!connector.supports_source_boundaries());
    assert!(connector.supports_streaming_scan());
    let mut skip_matching = |_: &DiscoveredSourceFile| false;
    let mut complete = |_: &SourceCompletion| -> anyhow::Result<()> {
        panic!("OpenHands cannot certify newly appearing event files with a file-only receipt")
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: Some(&mut skip_matching),
        on_source_complete: Some(&mut complete),
    };
    for expected_messages in [2, 3] {
        let mut emitted = Vec::new();
        connector
            .scan_with_source_boundaries(&fixture.all(), &mut hooks, &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].messages.len(), expected_messages);
        if expected_messages == 3 {
            assert_eq!(emitted[0].metadata["model"], "openai/gpt-5.1");
        }
        put_event(
            &directory.join("events/event-00002-new.json"),
            "user",
            "new turn",
        );
        put_state(&directory, "openai/gpt-5.1");
    }
    let after = fs::metadata(first).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
}

#[test]
fn selected_event_read_failures_discard_partial_sessions_and_continue_healthy_streaming() {
    for collecting in [false, true] {
        let fixture = Fixture::new();
        let directories: Vec<_> = ["a", "b", "c"].map(|id| fixture.session(id, true)).into();
        let missing: Vec<_> = directories
            .iter()
            .take(2)
            .map(|dir| dir.join("events/event-00001-answer.json"))
            .collect();
        let remove = missing.clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = fixture.all().with_progress_tick(Arc::new(move || {
            let index = observed.fetch_add(1, Ordering::SeqCst);
            if index < remove.len() {
                fs::remove_file(&remove[index]).unwrap();
            }
        }));
        let connector = OpenHandsConnector::new();
        let mut emitted = Vec::new();
        let error = if collecting {
            connector.scan(&ctx).unwrap_err()
        } else {
            connector
                .scan_with_callback(&ctx, &mut |conversation| {
                    emitted.push(conversation);
                    Ok(())
                })
                .unwrap_err()
        };
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        assert!(
            error
                .to_string()
                .contains("2 OpenHands conversation source(s)")
        );
        assert!(format!("{error:#}").contains(missing[0].to_str().unwrap()));
        assert_eq!(ticks.load(Ordering::SeqCst), 3);
        if !collecting {
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0].external_id.as_deref(), Some("c"));
            assert_eq!(emitted[0].messages.len(), 2);
        }
        for path in missing {
            put_event(&path, "assistant", "repaired answer");
        }
        assert_eq!(connector.scan(&fixture.all()).unwrap().len(), 3);
    }
}

#[test]
fn cancellation_takes_precedence_over_deferred_event_read_failure() {
    let fixture = Fixture::new();
    let directory = fixture.session("a", true);
    fixture.session("b", true);
    fixture.session("c", true);
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = fixture.all().with_progress_tick(Arc::new(move || {
        if observed.fetch_add(1, Ordering::SeqCst) == 0 {
            fs::remove_file(directory.join("events/event-00001-answer.json")).unwrap();
        }
    }));
    let error = OpenHandsConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            assert_eq!(conversation.external_id.as_deref(), Some("b"));
            anyhow::bail!("consumer stopped")
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("consumer stopped"));
    assert!(error.downcast_ref::<io::Error>().is_none());
    assert_eq!(ticks.load(Ordering::SeqCst), 2);
}

#[test]
fn event_membership_changes_require_retry_and_late_events_are_read_on_the_next_scan() {
    let fixture = Fixture::new();
    let directory = fixture.session("selected", true);
    let new_event = directory.join("events/event-00002-late.json");
    let ctx = fixture.all().with_progress_tick(Arc::new(move || {
        put_event(&new_event, "user", "created after source selection");
    }));
    let connector = OpenHandsConnector::new();
    let error = connector.scan(&ctx).unwrap_err();
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert_eq!(connector.scan(&fixture.all()).unwrap()[0].messages.len(), 3);
}

#[test]
fn corrupt_event_contents_and_optional_metadata_keep_best_effort_recovery() {
    let fixture = Fixture::new();
    let directory = fixture.session("selected", true);
    fs::write(directory.join("base_state.json"), b"invalid metadata").unwrap();
    fs::write(
        directory.join("events/event-00002-json.json"),
        b"invalid json",
    )
    .unwrap();
    fs::write(directory.join("events/event-00003-utf8.json"), b"\xff\xfe").unwrap();
    let connector = OpenHandsConnector::new();
    let conversations = connector.scan(&fixture.all()).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages.len(), 2);
    assert!(conversations[0].metadata.get("model").is_none());
    assert_eq!(
        connector
            .discover_source_files(&fixture.all())
            .unwrap()
            .len(),
        5
    );
}

#[test]
fn excluded_fragments_do_not_leave_discoverable_partial_conversations() {
    let fixture = Fixture::new();
    let excluded = fixture.session("excluded", true);
    fixture.session("kept", true);
    for path in [
        excluded.join("events/event-00001-answer.json"),
        excluded.join("base_state.json"),
        excluded.join("events"),
        excluded,
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("openhands_exclusion_child")
            .arg("--nocapture")
            .env("FAD_OPENHANDS_TEST_ROOT", &fixture.conversations)
            .env("CASS_EXCLUDE_PATHS", &path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}\n{}",
            path.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn openhands_exclusion_child() {
    let Some(root) = std::env::var_os("FAD_OPENHANDS_TEST_ROOT") else {
        return;
    };
    let path = PathBuf::from(root);
    let ctx = ScanContext::with_roots(
        path.join("unused-index"),
        vec![ScanRoot::local(path.clone())],
        None,
    );
    let connector = OpenHandsConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 3);
    assert!(
        discovered
            .iter()
            .all(|source| source.source_path.starts_with(path.join("kept")))
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("kept"));
}
