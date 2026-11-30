//! Codebuff / Freebuff metadata events must replay exactly their owning chat.
#![cfg(feature = "codebuff")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    CodebuffConnector, Connector, DiscoveredSourceFile, DiscoveredSourceRole, Origin, Platform,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use serde_json::json;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const MESSAGES: &str = "chat-messages.json";
const RUN_STATE: &str = "run-state.json";

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn transcript(store: &Path, project: &str, id: &str) -> PathBuf {
    let directory = store.join("projects").join(project).join("chats").join(id);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(MESSAGES);
    fs::write(
        &path,
        json!([
            {"id": "user-1700000000000", "variant": "user",
             "content": format!("History of {id}"), "timestamp": "10:13 PM"},
            {"id": "ai-1700000001000-reply", "variant": "ai",
             "content": "Complete saved reply", "timestamp": "10:13 PM"}
        ])
        .to_string(),
    )
    .unwrap();
    modified(&path, OLD);
    path
}

fn state(transcript: &Path, workspace: &str, millis: u64) -> PathBuf {
    let path = transcript.with_file_name(RUN_STATE);
    fs::write(
        &path,
        json!({"sessionState": {
            "fileContext": {"projectRoot": workspace},
            "mainAgentState": {"contextTokenCount": 321}
        }})
        .to_string(),
    )
    .unwrap();
    modified(&path, millis);
    path
}

fn context(root: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since_ts,
    )
}

#[test]
fn exact_transcript_and_state_roots_preserve_scope_identity_and_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("relocated-config");
    let selected = transcript(&store, "project", "selected");
    let sidecar = state(&selected, "/remote/project", OLD);
    transcript(&store, "project", "sibling");
    let unrelated = temp.path().join("unrelated-config");
    transcript(&unrelated, "other", "unrelated");
    let connector = CodebuffConnector::new();
    let expected_id = connector.scan(&context(&selected, None)).unwrap()[0]
        .external_id
        .clone();

    for target in [&selected, &sidecar] {
        let root = ScanRoot::remote(
            target.clone(),
            Origin::remote("selected-host"),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/mapped");
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_path, selected);
        assert_eq!(sources[0].role, DiscoveredSourceRole::PrimarySessionLog);
        assert!(sources[0].required_for_reconstruction);
        assert_eq!(sources[1].source_path, sidecar);
        assert_eq!(sources[1].role, DiscoveredSourceRole::MetadataSidecar);
        assert!(!sources[1].required_for_reconstruction);
        for source in sources {
            assert_eq!(source.scan_root, *target);
            assert_eq!(source.origin, root.origin);
            assert_eq!(source.platform, Some(Platform::Linux));
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        assert_eq!(conversation.source_path, selected);
        assert_eq!(conversation.external_id, expected_id);
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].content, "History of selected");
        assert_eq!(
            conversation.metadata["origin"]["source_id"],
            "selected-host"
        );
        assert_eq!(
            conversation.workspace,
            Some(PathBuf::from("/mapped/project"))
        );
        assert_eq!(
            conversation.metadata["cass"]["workspace_original"],
            "/remote/project"
        );
    }
}

#[test]
fn native_session_project_and_chat_directories_keep_their_scope() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "selected-project", "selected");
    let sibling = transcript(temp.path(), "selected-project", "sibling");
    transcript(temp.path(), "other-project", "other");
    let connector = CodebuffConnector::new();

    let selected_chat = selected.parent().unwrap();
    let chats = selected_chat.parent().unwrap();
    let project = chats.parent().unwrap();
    for (root, expected) in [
        (selected_chat, vec![selected.clone()]),
        (chats, vec![selected.clone(), sibling.clone()]),
        (project, vec![selected.clone(), sibling]),
    ] {
        let ctx = context(root, None);
        let discovered: Vec<_> = connector
            .discover_source_files(&ctx)
            .unwrap()
            .into_iter()
            .map(|source| source.source_path)
            .collect();
        let scanned: Vec<_> = connector
            .scan(&ctx)
            .unwrap()
            .into_iter()
            .map(|conversation| conversation.source_path)
            .collect();
        assert_eq!(discovered, expected);
        assert_eq!(scanned, expected);
    }
}

#[test]
fn exact_state_creation_update_and_deletion_replay_only_the_owner() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    transcript(temp.path(), "project", "sibling");
    let sidecar = selected.with_file_name(RUN_STATE);
    let connector = CodebuffConnector::new();
    let ctx = context(&sidecar, Some(i64::MAX));

    for workspace in ["/created/project", "/updated/project"] {
        state(&selected, workspace, OLD);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(conversations[0].workspace, Some(PathBuf::from(workspace)));
        assert_eq!(conversations[0].messages.len(), 2);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    }
    fs::remove_file(&sidecar).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, selected);
    assert!(conversations[0].workspace.is_none());
    assert!(conversations[0].metadata["context_token_estimate"].is_null());
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, selected);
}

#[test]
fn metadata_only_changes_refresh_all_scan_apis_without_unsafe_resume_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let connector = CodebuffConnector::new();
    let ctx = context(temp.path(), Some(SINCE));
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    state(&selected, "/appeared/project", NEW);

    let expected = connector.scan(&ctx).unwrap();
    assert_eq!(expected.len(), 1);
    assert_eq!(
        expected[0].workspace,
        Some(PathBuf::from("/appeared/project"))
    );
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );

    assert!(!connector.supports_source_boundaries());
    let mut predicates = 0;
    let mut completions = 0;
    let mut should_scan = |_: &DiscoveredSourceFile| {
        predicates += 1;
        false
    };
    let mut complete = |_: &SourceCompletion| {
        completions += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: Some(&mut should_scan),
        on_source_complete: Some(&mut complete),
    };
    let mut resumed = Vec::new();
    connector
        .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            resumed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&resumed).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(predicates, 0);
    assert_eq!(completions, 0);
    let future = context(temp.path(), Some(i64::MAX));
    assert!(connector.scan(&future).unwrap().is_empty());
    assert!(connector.discover_source_files(&future).unwrap().is_empty());
}

#[test]
fn exact_state_event_wins_over_broader_roots_before_incremental_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let sidecar = state(&selected, "/remote/project", OLD);
    let broad = ScanRoot::local(temp.path().to_path_buf()).with_rewrite("/remote", "/broad");
    let event = ScanRoot::remote(sidecar, Origin::remote("event-host"), Some(Platform::Linux))
        .with_rewrite("/remote", "/event");
    let connector = CodebuffConnector::new();

    for roots in [
        vec![broad.clone(), event.clone()],
        vec![event.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/event/project"))
        );
        assert_eq!(
            conversations[0].metadata["origin"]["source_id"],
            "event-host"
        );
        assert_eq!(conversations[0].source_path, selected);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(sources.iter().all(|source| source.scan_root == event.path));
        assert!(sources.iter().all(|source| source.origin == event.origin));
    }
}

#[cfg(unix)]
#[test]
fn aliased_metadata_events_deduplicate_the_same_chat_and_keep_event_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let sidecar = state(&selected, "/remote/project", OLD);
    let alias = temp.path().join("short-alias");
    std::os::unix::fs::symlink(selected.parent().unwrap(), &alias).unwrap();
    let event = ScanRoot::remote(alias.join(RUN_STATE), Origin::remote("alias-host"), None)
        .with_rewrite("/remote", "/alias");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(temp.path().join("projects")),
            ScanRoot::local(selected.clone()),
            event.clone(),
        ],
        Some(SINCE),
    );
    let connector = CodebuffConnector::new();
    let expected_id = connector.scan(&context(&selected, None)).unwrap()[0]
        .external_id
        .clone();

    // Deletion still has to resolve through the selected directory alias.
    fs::remove_file(sidecar).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id, expected_id);
    assert_eq!(
        conversations[0].metadata["origin"]["source_id"],
        "alias-host"
    );
    assert_eq!(conversations[0].source_path, alias.join(MESSAGES));
    assert!(conversations[0].workspace.is_none());
    state(&selected, "/remote/project", OLD);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/alias/project"))
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|source| source.scan_root == event.path));
}

#[test]
fn excluded_state_is_not_discovered_read_or_used_as_freshness() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let sidecar = state(&selected, "/excluded/workspace", NEW);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "codebuff_exclusion_subprocess", "--nocapture"])
        .env("FAD_CODEBUFF_LIFECYCLE_FIXTURE", &selected)
        .env("CASS_EXCLUDE_PATHS", &sidecar)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn codebuff_exclusion_subprocess() {
    let Some(path) = std::env::var_os("FAD_CODEBUFF_LIFECYCLE_FIXTURE").map(PathBuf::from) else {
        return;
    };
    let connector = CodebuffConnector::new();
    let ctx = context(&path, None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert!(conversations[0].workspace.is_none());
    assert!(conversations[0].metadata["context_token_estimate"].is_null());
    assert!(conversations[0].metadata["run_state_status"].is_null());
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, path);

    let incremental = context(path.parent().unwrap(), Some(SINCE));
    assert!(connector.scan(&incremental).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&incremental)
            .unwrap()
            .is_empty()
    );
    let excluded_event = context(&path.with_file_name(RUN_STATE), None);
    assert!(connector.scan(&excluded_event).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&excluded_event)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn metadata_created_after_source_selection_waits_for_the_next_scan() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let created = Arc::new(AtomicBool::new(false));
    let created_flag = created.clone();
    let source = selected.clone();
    let ctx = context(temp.path(), None).with_progress_tick(Arc::new(move || {
        if !created_flag.swap(true, Ordering::SeqCst) {
            state(&source, "/next/scan", NEW);
        }
    }));
    let connector = CodebuffConnector::new();
    let first = connector.scan(&ctx).unwrap();
    assert_eq!(first.len(), 1);
    assert!(created.load(Ordering::SeqCst));
    assert!(first[0].workspace.is_none());
    let next = connector.scan(&context(temp.path(), None)).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].workspace, Some(PathBuf::from("/next/scan")));
}

#[test]
fn missing_events_and_unrelated_files_never_fall_back_to_the_context_store() {
    let temp = tempfile::tempdir().unwrap();
    let selected = transcript(temp.path(), "project", "selected");
    let missing = selected.parent().unwrap().with_file_name("missing");
    let foreign = selected.with_file_name("other.json");
    fs::write(&foreign, "not a transcript").unwrap();
    let connector = CodebuffConnector::new();

    for target in [missing.join(MESSAGES), missing.join(RUN_STATE), foreign] {
        let ctx = ScanContext::with_roots(
            temp.path().to_path_buf(),
            vec![ScanRoot::local(target)],
            None,
        );
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn disappearing_transcript_errors_follow_healthy_delivery_and_callback_errors_stop_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let broken = transcript(temp.path(), "a-broken", "selected");
    transcript(temp.path(), "b-healthy", "healthy");
    transcript(temp.path(), "c-later", "later");
    let ticks = Arc::new(AtomicUsize::new(0));
    let scan_ticks = ticks.clone();
    let broken_path = broken.clone();
    let ctx = context(temp.path(), None).with_progress_tick(Arc::new(move || {
        if scan_ticks.fetch_add(1, Ordering::SeqCst) == 0 {
            fs::remove_file(&broken_path).unwrap();
        }
    }));
    let connector = CodebuffConnector::new();
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.messages[0].content.clone());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, ["History of healthy", "History of later"]);
    assert_eq!(ticks.load(Ordering::SeqCst), 3);
    assert!(
        error
            .to_string()
            .starts_with(&format!("{}:", broken.display()))
    );
    assert!(
        error
            .chain()
            .any(|cause| cause.downcast_ref::<std::io::Error>().is_some())
    );

    transcript(temp.path(), "a-broken", "selected");
    ticks.store(0, Ordering::SeqCst);
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            Err(anyhow::anyhow!("stop at healthy conversation"))
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "stop at healthy conversation");
    assert_eq!(callbacks, 1);
    assert_eq!(ticks.load(Ordering::SeqCst), 2);
}
