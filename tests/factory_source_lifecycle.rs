//! Factory file-event replay must include the selected settings lifecycle.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, FactoryConnector, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::json;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn transcript(root: &Path, id: &str) -> PathBuf {
    let path = root.join(format!("{id}.jsonl"));
    fs::create_dir_all(root).unwrap();
    let header = json!({"type": "session_start", "id": id, "cwd": "/remote/project"});
    let message = json!({
        "type": "message", "timestamp": OLD,
        "message": {"role": "user", "content": format!("History of {id}")}
    });
    fs::write(&path, format!("{header}\n{message}\n")).unwrap();
    modified(&path, OLD);
    path
}

fn settings(transcript: &Path, model: &str, millis: u64) -> PathBuf {
    let path = transcript.with_extension("settings.json");
    fs::write(&path, json!({"model": model}).to_string()).unwrap();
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
fn exact_transcript_and_settings_roots_keep_history_scope_and_remote_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("relocated-store");
    let selected = transcript(&store, "selected.with.dots");
    let sidecar = settings(&selected, "selected-model", OLD);
    transcript(&store, "sibling");
    let unrelated_store = temp.path().join("unrelated/.factory/sessions");
    transcript(&unrelated_store, "unrelated");
    let connector = FactoryConnector::new();

    for target in [&selected, &sidecar] {
        let root = ScanRoot::remote(
            target.to_path_buf(),
            Origin::remote("fixture-host"),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/mapped");
        let ctx = ScanContext::with_roots(unrelated_store.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_path, selected);
        assert_eq!(sources[1].source_path, sidecar);
        assert!(sources[0].required_for_reconstruction);
        assert!(!sources[1].required_for_reconstruction);
        for source in sources {
            assert_eq!(source.scan_root, *target);
            assert_eq!(source.origin, root.origin);
            assert_eq!(source.platform, Some(Platform::Linux));
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(
            conversations[0].external_id.as_deref(),
            Some("selected.with.dots")
        );
        assert_eq!(conversations[0].metadata["model"], "selected-model");
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/mapped/project"))
        );
        assert_eq!(
            conversations[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );
        assert_eq!(
            conversations[0].messages[0].content,
            "History of selected.with.dots"
        );

        let local = ScanContext::local_default(target.to_path_buf(), None);
        assert_eq!(connector.scan(&local).unwrap().len(), 1);
    }
}

#[test]
fn missing_exact_events_and_explicit_directories_do_not_add_data_dir_histories() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("selected-store");
    let selected = transcript(&store, "selected");
    let unrelated = temp.path().join("unrelated/.factory/sessions");
    transcript(&unrelated, "unrelated");
    let connector = FactoryConnector::new();

    for missing in [
        store.join("missing.jsonl"),
        store.join("missing.settings.json"),
    ] {
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![ScanRoot::local(missing)], None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
    let ctx = ScanContext::with_roots(unrelated, vec![ScanRoot::local(store)], None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, selected);
}

#[test]
fn settings_only_changes_refresh_discovery_and_all_scan_entrypoints() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "old-transcript");
    let sidecar = settings(&path, "new-model", NEW);
    let ctx = context(temp.path(), Some(SINCE));
    let connector = FactoryConnector::new();

    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].source_path, path);
    assert_eq!(sources[1].source_path, sidecar);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["model"], "new-model");

    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(&conversations).unwrap()
    );

    // The no-boundary fallback must retain incremental filtering, too.
    let mut boundary_count = 0;
    connector
        .scan_with_source_boundaries(&ctx, &mut SourceScanHooks::default(), &mut |_| {
            boundary_count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(boundary_count, 1);
    let future = context(temp.path(), Some(i64::MAX));
    assert!(connector.scan(&future).unwrap().is_empty());
    assert!(connector.discover_source_files(&future).unwrap().is_empty());
}

#[test]
fn exact_settings_creation_update_and_deletion_events_refresh_only_their_owner() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "selected");
    transcript(temp.path(), "sibling");
    let sidecar = path.with_extension("settings.json");
    let connector = FactoryConnector::new();
    let ctx = context(&sidecar, Some(i64::MAX));

    for model in ["created-model", "updated-model"] {
        settings(&path, model, OLD);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, path);
        assert_eq!(conversations[0].metadata["model"], model);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    }
    fs::remove_file(&sidecar).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, path);
    assert!(conversations[0].metadata["model"].is_null());
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, path);
}

#[test]
fn settings_creation_cannot_be_skipped_by_a_transcript_only_resume_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "selected");
    let connector = FactoryConnector::new();
    let ctx = context(temp.path(), None);
    let before = connector.scan(&ctx).unwrap();
    assert!(before[0].metadata["model"].is_null());
    settings(&path, "appeared-later", NEW);

    assert!(!connector.supports_source_boundaries());
    let mut predicates = 0;
    let mut completions = 0;
    let mut should_scan = |_: &DiscoveredSourceFile| {
        predicates += 1;
        false
    };
    let mut completed = |_: &SourceCompletion| {
        completions += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: Some(&mut should_scan),
        on_source_complete: Some(&mut completed),
    };
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].metadata["model"], "appeared-later");
    assert_eq!(predicates, 0);
    assert_eq!(completions, 0);
}

#[test]
fn overlapping_settings_event_wins_before_freshness_and_preserves_its_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("store");
    let path = transcript(&store, "selected");
    let sidecar = settings(&path, "old-model", OLD);
    let event = ScanRoot::remote(
        sidecar,
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/selected");
    let broad = ScanRoot::local(store).with_rewrite("/remote", "/broad");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![broad, event.clone()], Some(SINCE));
    let connector = FactoryConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/selected/project"))
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|source| source.origin == event.origin));
}

#[test]
fn excluded_settings_are_not_discovered_read_or_used_for_incremental_freshness() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "selected");
    let sidecar = settings(&path, "excluded-model", NEW);
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "factory_exclusion_subprocess", "--nocapture"])
        .env("FAD_FACTORY_EXCLUSION_FIXTURE", &path)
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
fn factory_exclusion_subprocess() {
    let Some(path) = std::env::var_os("FAD_FACTORY_EXCLUSION_FIXTURE").map(PathBuf::from) else {
        return;
    };
    let connector = FactoryConnector::new();
    let ctx = context(&path, None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert!(conversations[0].metadata["model"].is_null());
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
    let excluded_event = context(&path.with_extension("settings.json"), None);
    assert!(connector.scan(&excluded_event).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&excluded_event)
            .unwrap()
            .is_empty()
    );
}
