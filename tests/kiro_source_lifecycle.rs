//! Kiro sidecar changes must replay the owning transcript without stale receipts.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, KiroConnector, Origin, Platform, ScanContext, ScanRoot, SourceScanHooks,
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

fn transcript(store: &Path, id: &str) -> PathBuf {
    fs::create_dir_all(store).unwrap();
    let path = store.join(format!("{id}.jsonl"));
    let prompt = json!({
        "version": "v1", "kind": "Prompt",
        "data": {"content": format!("History of {id}"), "meta": {"timestamp": OLD / 1000}}
    });
    let reply = json!({
        "version": "v1", "kind": "AssistantMessage",
        "data": {"content": format!("Reply for {id}")}
    });
    fs::write(&path, format!("{prompt}\n{reply}\n")).unwrap();
    modified(&path, OLD);
    path
}

fn metadata(file: &Path, title: &str, millis: u64) -> PathBuf {
    let path = file.with_extension("json");
    fs::write(
        &path,
        json!({
            "session_id": file.file_stem().unwrap().to_str().unwrap(),
            "cwd": "/remote/project", "title": title,
            "session_state": {"model_info": {"model_id": "kiro-test-model"}}
        })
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
fn metadata_only_changes_refresh_discovery_and_every_scan_entrypoint() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected");
    let sidecar = metadata(&file, "Updated title", NEW);
    let source_bytes = fs::read(&file).unwrap();
    let metadata_bytes = fs::read(&sidecar).unwrap();
    let source_modified = fs::metadata(&file).unwrap().modified().unwrap();
    let metadata_modified = fs::metadata(&sidecar).unwrap().modified().unwrap();
    let ctx = context(&store, Some(SINCE));
    let connector = KiroConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].source_path, file);
    assert_eq!(sources[1].source_path, sidecar);

    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Updated title"));
    assert_eq!(conversations[0].messages.len(), 2);
    assert_eq!(
        conversations[0].messages[1].author.as_deref(),
        Some("kiro-test-model")
    );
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

    let mut boundary_count = 0;
    connector
        .scan_with_source_boundaries(&ctx, &mut SourceScanHooks::default(), &mut |_| {
            boundary_count += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(boundary_count, 1);
    let future = context(&store, Some(i64::MAX));
    assert!(connector.scan(&future).unwrap().is_empty());
    assert!(connector.discover_source_files(&future).unwrap().is_empty());

    assert_eq!(fs::read(&file).unwrap(), source_bytes);
    assert_eq!(fs::read(&sidecar).unwrap(), metadata_bytes);
    assert_eq!(
        fs::metadata(&file).unwrap().modified().unwrap(),
        source_modified
    );
    assert_eq!(
        fs::metadata(&sidecar).unwrap().modified().unwrap(),
        metadata_modified
    );
}

#[test]
fn exact_transcript_and_metadata_roots_keep_scope_identity_and_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected.with.dots");
    let sidecar = metadata(&file, "Saved title", OLD);
    transcript(&store, "sibling");
    let unrelated = temp.path().join("unrelated/.kiro/sessions/cli");
    transcript(&unrelated, "unrelated");
    let connector = KiroConnector::new();
    let baseline = connector.scan(&context(&store, None)).unwrap();
    let original = baseline
        .iter()
        .find(|conv| conv.source_path == file)
        .unwrap();

    for target in [&file, &sidecar] {
        let root = ScanRoot::remote(
            target.to_path_buf(),
            Origin::remote("fixture-host"),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/mapped");
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_path, file);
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
        assert_eq!(conversations[0].source_path, file);
        assert_eq!(conversations[0].external_id, original.external_id);
        assert_eq!(conversations[0].title.as_deref(), Some("Saved title"));
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/mapped/project"))
        );
        assert_eq!(
            conversations[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );
        let local = connector
            .scan(&ScanContext::local_default(target.to_path_buf(), None))
            .unwrap();
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].external_id, original.external_id);
    }
}

#[test]
fn exact_metadata_creation_update_and_deletion_events_refresh_only_their_owner() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected");
    let sibling = transcript(&store, "sibling");
    modified(&sibling, NEW);
    let sidecar = file.with_extension("json");
    let connector = KiroConnector::new();
    let ctx = context(&sidecar, Some(i64::MAX));

    for title in ["Created title", "Updated title"] {
        metadata(&file, title, OLD);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, file);
        assert_eq!(conversations[0].title.as_deref(), Some(title));
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    }

    fs::remove_file(&sidecar).unwrap();
    for ctx in [ctx, ScanContext::local_default(sidecar, Some(i64::MAX))] {
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, file);
        assert_eq!(
            conversations[0].title.as_deref(),
            Some("History of selected")
        );
        assert!(conversations[0].workspace.is_none());
        assert!(conversations[0].metadata["model_id"].is_null());
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, file);
    }
}

#[test]
fn missing_exact_events_and_foreign_files_do_not_widen_to_other_histories() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    transcript(&store, "sibling");
    let unrelated = temp.path().join("unrelated/.kiro/sessions/cli");
    transcript(&unrelated, "unrelated");
    let foreign = transcript(&temp.path().join("lookalike"), "foreign");
    let foreign_metadata = metadata(&foreign, "Foreign title", NEW);
    let connector = KiroConnector::new();

    for target in [
        store.join("missing.jsonl"),
        store.join("missing.json"),
        foreign,
        foreign_metadata,
    ] {
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![ScanRoot::local(target)], None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn later_metadata_creation_does_not_consult_incomplete_resume_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected");
    let connector = KiroConnector::new();
    let initial = context(&store, None);
    assert_eq!(connector.discover_source_files(&initial).unwrap().len(), 1);
    assert_eq!(connector.scan(&initial).unwrap().len(), 1);

    metadata(&file, "Late title", NEW);
    let ctx = context(&store, Some(SINCE));
    let mut predicates = 0;
    let mut completions = 0;
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    predicates += 1;
                    false
                }),
                on_source_complete: Some(&mut |_| {
                    completions += 1;
                    Ok(())
                }),
            },
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert!(!connector.supports_source_boundaries());
    assert_eq!(predicates, 0);
    assert_eq!(completions, 0);
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Late title"));
}

#[test]
fn overlapping_metadata_events_keep_the_selected_owners_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected");
    let sidecar = metadata(&file, "Saved title", OLD);
    let event = ScanRoot::remote(
        sidecar,
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/selected");
    let broad = ScanRoot::local(store).with_rewrite("/remote", "/broad");
    let connector = KiroConnector::new();

    for roots in [
        vec![broad.clone(), event.clone()],
        vec![event.clone(), broad],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(SINCE));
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
}

#[cfg(unix)]
#[test]
fn aliased_metadata_events_refresh_an_existing_owner_before_freshness_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("a/deeply/nested/copied/profile");
    let store = profile.join("sessions/cli");
    let file = transcript(&store, "selected");
    let sidecar = metadata(&file, "Saved title", OLD);
    let alias = temp.path().join("z-alias");
    std::os::unix::fs::symlink(&profile, &alias).unwrap();
    let event = ScanRoot::local(alias.join("sessions/cli/selected.json"));
    let owner = ScanRoot::remote(
        file.clone(),
        Origin::remote("owner-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/owner");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![event, owner.clone()], Some(SINCE));
    let connector = KiroConnector::new();

    for present in [true, false] {
        if !present {
            fs::remove_file(&sidecar).unwrap();
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, file);
        if present {
            assert_eq!(
                conversations[0].workspace,
                Some(PathBuf::from("/owner/project"))
            );
        } else {
            assert!(conversations[0].workspace.is_none());
            assert_eq!(
                conversations[0].title.as_deref(),
                Some("History of selected")
            );
        }
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), if present { 2 } else { 1 });
        assert!(sources.iter().all(|source| source.scan_root == owner.path));
        assert!(sources.iter().all(|source| source.origin == owner.origin));
    }
}

#[cfg(unix)]
#[test]
fn a_deep_directory_alias_does_not_steal_an_exact_metadata_events_owner() {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("profile");
    let store = profile.join("sessions/cli");
    let file = transcript(&store, "selected");
    let sidecar = metadata(&file, "Saved title", OLD);
    let alias_parent = temp
        .path()
        .join("a/deep/directory/alias/with/many/components");
    fs::create_dir_all(&alias_parent).unwrap();
    let alias = alias_parent.join(".kiro");
    std::os::unix::fs::symlink(&profile, &alias).unwrap();
    let broad = ScanRoot::local(alias.join("sessions/cli")).with_rewrite("/remote", "/wrong");
    let event = ScanRoot::remote(
        sidecar.clone(),
        Origin::remote("event-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/event");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![broad, event.clone()], Some(SINCE));
    let connector = KiroConnector::new();

    for present in [true, false] {
        if !present {
            fs::remove_file(&sidecar).unwrap();
        }
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, file);
        if present {
            assert_eq!(
                conversations[0].workspace,
                Some(PathBuf::from("/event/project"))
            );
        }
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), if present { 2 } else { 1 });
        assert!(sources.iter().all(|source| source.scan_root == event.path));
        assert!(sources.iter().all(|source| source.origin == event.origin));
    }
}

#[test]
fn callback_errors_stop_before_parsing_the_next_session() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    transcript(&store, "a-first");
    transcript(&store, "b-second");
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(&store, None).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let mut emitted = 0;
    let error = KiroConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            emitted += 1;
            anyhow::bail!("stop after first session");
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "stop after first session");
    assert_eq!(emitted, 1);
    assert_eq!(ticks.load(Ordering::Relaxed), 1);
}

#[test]
fn exclusions_cover_metadata_reads_freshness_and_targeted_events() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("profile/sessions/cli");
    let file = transcript(&store, "selected");
    let sidecar = metadata(&file, "Excluded title", NEW);
    for (kind, excluded) in [("metadata", &sidecar), ("transcript", &file)] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "kiro_exclusion_subprocess", "--nocapture"])
            .env("FAD_KIRO_LIFECYCLE_FIXTURE", &file)
            .env("FAD_KIRO_EXCLUDED_KIND", kind)
            .env("CASS_EXCLUDE_PATHS", excluded)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{kind}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn kiro_exclusion_subprocess() {
    let Some(file) = std::env::var_os("FAD_KIRO_LIFECYCLE_FIXTURE").map(PathBuf::from) else {
        return;
    };
    let connector = KiroConnector::new();
    let sidecar = file.with_extension("json");
    let store = file.parent().unwrap();
    let kind = std::env::var("FAD_KIRO_EXCLUDED_KIND").unwrap();
    if kind == "transcript" {
        for target in [store, file.as_path(), sidecar.as_path()] {
            let ctx = context(target, None);
            assert!(connector.scan(&ctx).unwrap().is_empty());
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        }
        return;
    }

    let ctx = context(&file, None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("History of selected")
    );
    assert!(conversations[0].workspace.is_none());
    assert!(conversations[0].metadata["model_id"].is_null());
    assert!(conversations[0].messages[1].author.is_none());
    assert!(conversations[0].messages[1].extra.get("model").is_none());
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, file);

    let incremental = context(store, Some(SINCE));
    assert!(connector.scan(&incremental).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&incremental)
            .unwrap()
            .is_empty()
    );
    let excluded_event = context(&sidecar, None);
    assert!(connector.scan(&excluded_event).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&excluded_event)
            .unwrap()
            .is_empty()
    );
}
