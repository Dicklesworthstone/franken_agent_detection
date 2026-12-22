//! Cline source changes must refresh complete histories without widening scope.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    ClineConnector, Connector, DiscoveredSourceRole, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot, SourceScanHooks, UnreadSources,
};
use serde_json::json;
use tempfile::TempDir;

const EXTENSION: &str = ".config/Code/User/globalStorage/saoudrizwan.claude-dev";
const SINCE: i64 = 200_000;

fn set_modified(path: &Path, seconds: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn write_task(home: &Path, id: &str) -> (PathBuf, PathBuf) {
    let task = home.join(EXTENSION).join("tasks").join(id);
    fs::create_dir_all(&task).unwrap();
    let transcript = task.join("ui_messages.json");
    fs::write(
        &transcript,
        serde_json::to_vec(&json!([
            {"ts":1,"type":"say","say":"task","text":format!("Prompt {id}")},
            {"ts":2,"type":"say","say":"text","text":format!("Reply {id}")}
        ]))
        .unwrap(),
    )
    .unwrap();
    set_modified(&transcript, 100);
    (transcript, task.join("task_metadata.json"))
}

fn write_metadata(path: &Path, title: &str, seconds: u64) {
    fs::write(
        path,
        serde_json::to_vec(&json!({"title":title,"cwd":"/remote/project"})).unwrap(),
    )
    .unwrap();
    set_modified(path, seconds);
}

fn context(data_dir: &Path, selected: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        data_dir.to_path_buf(),
        vec![ScanRoot::local(selected.to_path_buf())],
        since,
    )
}

fn scan_routes(ctx: &ScanContext) -> Vec<NormalizedConversation> {
    let connector = ClineConnector::new();
    let direct = connector.scan(ctx).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    let mut fallback = Vec::new();
    let mut completions = 0;
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| panic!("Cline has no safe resume boundary")),
                on_source_complete: Some(&mut |_| {
                    completions += 1;
                    Ok(())
                }),
            },
            &mut |conversation| {
                fallback.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert!(!connector.supports_source_boundaries());
    assert_eq!(completions, 0);
    let expected = serde_json::to_value(&direct).unwrap();
    assert_eq!(expected, serde_json::to_value(streamed).unwrap());
    assert_eq!(expected, serde_json::to_value(fallback).unwrap());
    direct
}

#[test]
fn legacy_metadata_updates_refresh_the_complete_history_across_selected_scopes() {
    let temp = TempDir::new().unwrap();
    let (transcript, metadata) = write_task(temp.path(), "selected");
    let (sibling, _) = write_task(temp.path(), "sibling");
    write_metadata(&metadata, "Updated title", 300);
    let original = fs::read(&transcript).unwrap();
    for selected in [
        temp.path().join(EXTENSION),
        transcript.parent().unwrap().to_path_buf(),
        transcript.clone(),
        metadata.clone(),
    ] {
        let ctx = context(&sibling, &selected, Some(SINCE));
        let sources = ClineConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2, "selection={selected:?}");
        assert_eq!(sources[0].source_path, transcript);
        assert_eq!(sources[1].source_path, metadata);
        assert_eq!(sources[1].role, DiscoveredSourceRole::MetadataSidecar);
        assert!(!sources[1].required_for_reconstruction);
        let conversations = scan_routes(&ctx);
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages.len(), 2);
        assert_eq!(conversations[0].title.as_deref(), Some("Updated title"));
        assert_eq!(
            conversations[0].workspace.as_deref(),
            Some(Path::new("/remote/project"))
        );
    }
    assert_eq!(fs::read(&transcript).unwrap(), original);
    set_modified(&metadata, 100);
    assert!(
        scan_routes(&context(
            temp.path(),
            &temp.path().join(EXTENSION),
            Some(SINCE)
        ))
        .is_empty()
    );
}

#[test]
fn exact_metadata_creation_update_and_deletion_keep_the_owning_task() {
    let temp = TempDir::new().unwrap();
    let (transcript, metadata) = write_task(temp.path(), "selected");
    let (sibling, _) = write_task(temp.path(), "sibling");
    set_modified(&sibling, 400);
    let contexts = [
        context(&sibling, &metadata, Some(SINCE)),
        ScanContext::local_default(metadata.clone(), Some(SINCE)),
    ];
    for title in ["Created metadata", "Updated metadata"] {
        write_metadata(&metadata, title, 300);
        for ctx in &contexts {
            let conversations = scan_routes(ctx);
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, transcript);
            assert_eq!(conversations[0].title.as_deref(), Some(title));
            assert_eq!(conversations[0].messages.len(), 2);
            for source in ClineConnector::new().discover_source_files(ctx).unwrap() {
                assert_eq!(source.scan_root, metadata);
            }
        }
    }
    fs::remove_file(&metadata).unwrap();
    for ctx in &contexts {
        let sources = ClineConnector::new().discover_source_files(ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, transcript);
        let conversations = scan_routes(ctx);
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].title.as_deref(), Some("Prompt selected"));
        assert!(conversations[0].workspace.is_none());
        assert_eq!(conversations[0].messages.len(), 2);
    }
    let missing = temp
        .path()
        .join(EXTENSION)
        .join("tasks/missing/task_metadata.json");
    assert!(scan_routes(&context(&sibling, &missing, None)).is_empty());
}

#[test]
fn exact_metadata_roots_win_provenance_and_rewrites_in_either_root_order() {
    let temp = TempDir::new().unwrap();
    let (transcript, metadata) = write_task(temp.path(), "selected");
    write_metadata(&metadata, "Selected", 300);
    let selected_origin = Origin::remote("selected-host");
    let broad = ScanRoot::remote(
        temp.path().join(EXTENSION),
        Origin::remote("broad-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/wrong");
    let exact = ScanRoot::remote(
        metadata.clone(),
        selected_origin.clone(),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/mapped");
    for roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(temp.path().join("unused"), roots, Some(SINCE));
        let sources = ClineConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(
            sources
                .iter()
                .all(|source| source.origin == selected_origin)
        );
        assert!(sources.iter().all(|source| source.scan_root == metadata));
        let conversations = scan_routes(&ctx);
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, transcript);
        assert_eq!(
            conversations[0].metadata["origin"],
            serde_json::to_value(&selected_origin).unwrap()
        );
        assert_eq!(
            conversations[0].workspace.as_deref(),
            Some(Path::new("/mapped/project"))
        );
        assert_eq!(
            conversations[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );
    }
}

#[cfg(unix)]
#[test]
fn removed_metadata_through_a_directory_alias_stays_specific_and_deduplicated() {
    let temp = TempDir::new().unwrap();
    let (transcript, metadata) = write_task(temp.path(), "selected");
    let alias = temp.path().join("short-alias");
    std::os::unix::fs::symlink(transcript.parent().unwrap(), &alias).unwrap();
    let event = alias.join("task_metadata.json");
    let exact_origin = Origin::remote("event-host");
    let broad = ScanRoot::local(temp.path().join(EXTENSION));
    let exact = ScanRoot::remote(event.clone(), exact_origin.clone(), Some(Platform::Linux));
    assert!(!metadata.exists());
    for roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad.clone()],
    ] {
        let ctx = ScanContext::with_roots(temp.path().join("unused"), roots, Some(SINCE));
        let sources = ClineConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].scan_root, event);
        assert_eq!(sources[0].origin, exact_origin);
        assert_eq!(
            fs::canonicalize(&sources[0].source_path).unwrap(),
            fs::canonicalize(&transcript).unwrap()
        );
        assert_eq!(scan_routes(&ctx).len(), 1);
    }
}

#[test]
fn reserved_task_names_and_nonfile_optional_metadata_do_not_expand_or_fail() {
    let temp = TempDir::new().unwrap();
    let (sibling, _) = write_task(temp.path(), "sibling");
    for id in ["settings", "settings.json", "task_metadata.json"] {
        let (transcript, metadata) = write_task(temp.path(), id);
        fs::create_dir(&metadata).unwrap();
        for ctx in [
            context(&sibling, transcript.parent().unwrap(), None),
            ScanContext::local_default(transcript.parent().unwrap().to_path_buf(), None),
        ] {
            let conversations = scan_routes(&ctx);
            assert_eq!(conversations.len(), 1, "task={id}");
            assert_eq!(conversations[0].source_path, transcript);
            assert_eq!(conversations[0].external_id.as_deref(), Some(id));
            assert!(conversations[0].workspace.is_none());
        }
    }
}

#[test]
fn selected_source_failures_are_returned_after_healthy_delivery() {
    let temp = TempDir::new().unwrap();
    let (broken, _) = write_task(temp.path(), "a-broken");
    let (healthy, _) = write_task(temp.path(), "z-healthy");
    let removed = Arc::new(AtomicBool::new(false));
    let remove_once = Arc::clone(&removed);
    let doomed = broken.clone();
    let ctx = context(temp.path(), &temp.path().join(EXTENSION), None).with_progress_tick(
        Arc::new(move || {
            if !remove_once.swap(true, Ordering::SeqCst) {
                fs::remove_file(&doomed).unwrap();
            }
        }),
    );
    let mut delivered = Vec::new();
    let error = ClineConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].source_path, healthy);
    assert!(format!("{error:#}").contains("a-broken"));
    assert!(format!("{error:#}").contains("1 selected source"));
}

#[test]
fn a_new_optional_sidecar_during_admission_requires_a_retry() {
    let temp = TempDir::new().unwrap();
    let (transcript, metadata) = write_task(temp.path(), "selected");
    let created = Arc::new(AtomicBool::new(false));
    let create_once = Arc::clone(&created);
    let late_metadata = metadata.clone();
    let ctx = context(temp.path(), &transcript, None).with_progress_tick(Arc::new(move || {
        if !create_once.swap(true, Ordering::SeqCst) {
            write_metadata(&late_metadata, "Appeared after admission", 300);
        }
    }));
    let mut delivered = 0;
    let error = ClineConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 0);
    assert!(format!("{error:#}").contains("changed before reading"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    let retried = scan_routes(&context(temp.path(), &transcript, None));
    assert_eq!(retried.len(), 1);
    assert_eq!(
        retried[0].title.as_deref(),
        Some("Appeared after admission")
    );
}

#[test]
fn callback_cancellation_stops_before_the_next_source_tick() {
    let temp = TempDir::new().unwrap();
    let (first, _) = write_task(temp.path(), "a-first");
    let (later, _) = write_task(temp.path(), "z-later");
    let ticks = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&ticks);
    let ctx = context(temp.path(), &temp.path().join(EXTENSION), None).with_progress_tick(
        Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }),
    );
    let error = ClineConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            assert_eq!(conversation.source_path, first);
            anyhow::bail!("consumer cancelled Cline")
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "consumer cancelled Cline");
    assert_eq!(ticks.load(Ordering::SeqCst), 1);
    assert!(later.is_file());
}

#[test]
fn exact_native_transcript_precedes_a_same_stem_sdk_lookalike() {
    let temp = TempDir::new().unwrap();
    let (transcript, _) = write_task(temp.path(), "selected");
    fs::write(
        transcript.with_file_name("ui_messages.messages.json"),
        r#"{"version":1,"sessionId":"ui_messages","messages":[]}"#,
    )
    .unwrap();
    let ctx = context(temp.path(), &transcript, None);
    let conversations = scan_routes(&ctx);
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, transcript);
    assert_eq!(conversations[0].messages[0].content, "Prompt selected");
}
