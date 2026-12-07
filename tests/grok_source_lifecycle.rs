//! Grok watch events must reconstruct only the selected, permitted source set.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, GrokConnector, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::json;

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const GROUP: &str = "%2Fremote%2Fproject";

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn transcript(group: &Path, id: &str) -> PathBuf {
    let directory = group.join(id);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("updates.jsonl");
    fs::write(
        &path,
        format!(
            "{}\n",
            json!({
                "params": {"update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": format!("History of {id}")}
                }}
            })
        ),
    )
    .unwrap();
    modified(&path, OLD);
    directory
}

fn summary(directory: &Path, title: &str, millis: u64) -> PathBuf {
    let path = directory.join("summary.json");
    fs::write(&path, json!({"generated_title": title}).to_string()).unwrap();
    modified(&path, millis);
    path
}

fn history(directory: &Path, text: &str) -> PathBuf {
    let path = directory.join("chat_history.jsonl");
    fs::write(
        &path,
        format!(
            "{}\n",
            json!({"type": "user", "prompt_index": 0, "content": text})
        ),
    )
    .unwrap();
    modified(&path, OLD);
    path
}

fn context(path: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since_ts,
    )
}

#[test]
fn exact_transcript_and_summary_events_keep_scope_provenance_and_rewrites() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    transcript(&group, "sibling");
    let primary = selected.join("updates.jsonl");
    let fallback = history(&selected, "fallback");
    let metadata = summary(&selected, "Selected title", OLD);
    let connector = GrokConnector::new();

    for path in [&primary, &fallback, &metadata] {
        let root = ScanRoot::remote(
            path.clone(),
            Origin::remote("fixture-host"),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/mapped");
        // Even a stale exact watch event must refresh its owning session.
        let ctx = ScanContext::with_roots(group.clone(), vec![root.clone()], Some(i64::MAX));
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 3, "{}", path.display());
        assert!(sources.iter().all(|source| {
            source.scan_root == *path
                && source.origin == root.origin
                && source.platform == root.platform
        }));
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        assert_eq!(conversations[0].source_path, primary);
        assert_eq!(conversations[0].title.as_deref(), Some("Selected title"));
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/mapped/project"))
        );
        assert_eq!(
            conversations[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );
    }

    for path in [
        selected.join("notes.json"),
        group.join("missing/summary.json"),
    ] {
        assert!(connector.scan(&context(&path, None)).unwrap().is_empty());
        assert!(
            connector
                .discover_source_files(&context(&path, None))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn summary_and_group_cwd_changes_refresh_old_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    let connector = GrokConnector::new();
    let ctx = context(temp.path(), Some(SINCE));
    assert!(connector.scan(&ctx).unwrap().is_empty());

    let metadata = summary(&selected, "Refreshed title", NEW);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Refreshed title"));
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);

    modified(&metadata, OLD);
    let cwd = group.join(".cwd");
    fs::write(&cwd, "/long/workspace").unwrap();
    modified(&cwd, NEW);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 3);
    assert!(sources.iter().any(|source| source.source_path == cwd));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/long/workspace"))
    );

    modified(&cwd, OLD);
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}

#[test]
fn deleted_summary_and_primary_events_refresh_the_remaining_history() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    transcript(&group, "sibling");
    let metadata = summary(&selected, "Deleted title", OLD);
    let fallback = history(&selected, "Recovered fallback");
    fs::remove_file(&metadata).unwrap();
    let connector = GrokConnector::new();
    let ctx = context(&metadata, Some(i64::MAX));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("History of selected")
    );
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);

    let primary = selected.join("updates.jsonl");
    fs::remove_file(&primary).unwrap();
    let ctx = context(&primary, Some(i64::MAX));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, fallback);
    assert_eq!(conversations[0].messages[0].content, "Recovered fallback");
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
}

#[test]
fn group_cwd_creation_and_deletion_events_refresh_only_immediate_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    transcript(&group, "one");
    transcript(&group, "two");
    transcript(&temp.path().join("sessions/other-group"), "unrelated");
    let cwd = group.join(".cwd");
    let ctx = context(&cwd, Some(i64::MAX));
    let connector = GrokConnector::new();
    fs::write(&cwd, "/changed/workspace").unwrap();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 3);
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.source_path == cwd)
            .count(),
        1
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(conversations.iter().all(|conversation| {
        conversation.workspace.as_deref() == Some(Path::new("/changed/workspace"))
    }));
    fs::remove_file(&cwd).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(conversations.iter().all(|conversation| {
        conversation.workspace.as_deref() == Some(Path::new("/remote/project"))
    }));
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
}

#[test]
fn exact_owner_precedes_broad_stale_root_and_preserves_remote_mapping() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    transcript(&group, "unrelated");
    let event = selected.join("summary.json");
    let owner = ScanRoot::remote(event.clone(), Origin::remote("laptop"), None)
        .with_rewrite("/remote", "/mapped");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(temp.path().to_path_buf()), owner.clone()],
        Some(i64::MAX),
    );
    let connector = GrokConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].scan_root, event);
    assert_eq!(sources[0].origin, owner.origin);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/mapped/project"))
    );
}

#[cfg(unix)]
#[test]
fn ancestor_aliases_share_one_session_and_the_specific_owner() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&group, &alias).unwrap();
    let event = alias.join("selected/summary.json");
    let owner = ScanRoot::remote(event.clone(), Origin::remote("alias-host"), None);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(group), owner.clone()],
        Some(i64::MAX),
    );
    let connector = GrokConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].scan_root, event);
    assert_eq!(sources[0].origin, owner.origin);
    assert_eq!(
        fs::canonicalize(&sources[0].source_path).unwrap(),
        fs::canonicalize(selected.join("updates.jsonl")).unwrap()
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/remote/project"))
    );
}

#[test]
fn late_metadata_cannot_be_hidden_by_an_old_primary_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let selected = transcript(&group, "selected");
    let connector = GrokConnector::new();
    let ctx = context(temp.path(), None);
    assert_eq!(
        connector.scan(&ctx).unwrap()[0].title.as_deref(),
        Some("History of selected")
    );
    summary(&selected, "Appeared later", NEW);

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
    let mut seen = Vec::new();
    connector
        .scan_with_source_boundaries(&ctx, &mut hooks, &mut |conversation| {
            seen.push(conversation);
            Ok(())
        })
        .unwrap();
    assert!(!connector.supports_source_boundaries());
    assert_eq!((predicates, completions), (0, 0));
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].title.as_deref(), Some("Appeared later"));
}

#[test]
fn selected_read_failures_stream_healthy_sessions_then_return_the_original_error() {
    for callback_error in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("sessions").join(GROUP);
        let failed = transcript(&group, "a-failed").join("updates.jsonl");
        transcript(&group, "b-healthy");
        transcript(&group, "c-unreached");
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = context(temp.path(), None).with_progress_tick(Arc::new(move || {
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::remove_file(&failed).unwrap();
            }
        }));
        let mut delivered = 0;
        let error = GrokConnector::new()
            .scan_with_callback(&ctx, &mut |_| {
                delivered += 1;
                if callback_error {
                    anyhow::bail!("stop at callback");
                }
                Ok(())
            })
            .unwrap_err();
        if callback_error {
            assert!(format!("{error:#}").contains("stop at callback"));
            assert_eq!(delivered, 1);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);
        } else {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(delivered, 2);
            assert_eq!(ticks.load(Ordering::SeqCst), 3);
        }
    }
}

#[test]
fn qualified_session_mirror_never_borrows_transport_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque-transport");
    fs::create_dir_all(&container).unwrap();
    let copied = transcript(&container, "selected");
    let unrelated_cwd = container.join(".cwd");
    fs::write(&unrelated_cwd, "/unrelated/transport-workspace").unwrap();
    let root = ScanRoot::remote(
        container,
        Origin::remote("mirror-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(format!("~/.grok/sessions/{GROUP}/selected"));
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = GrokConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, copied.join("updates.jsonl"));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/remote/project"))
    );
}

#[test]
fn exclusions_cover_fallback_summary_and_group_cwd_before_parsing() {
    const CHILD: &str = "FAD_GROK_EXCLUSION_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let base = PathBuf::from(std::env::var_os("FAD_GROK_ROOT").unwrap());
        let connector = GrokConnector::new();
        let ctx = context(&base, None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(
            sources
                .iter()
                .all(|source| { source.source_path.file_name().unwrap() == "updates.jsonl" })
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("healthy"));
        assert_eq!(
            conversations[0].title.as_deref(),
            Some("History of healthy")
        );
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/remote/project"))
        );
        let serialized = serde_json::to_string(&conversations).unwrap();
        assert!(!serialized.contains("SECRET"));
        let incremental = context(&base, Some(SINCE));
        assert!(connector.scan(&incremental).unwrap().is_empty());
        assert!(
            connector
                .discover_source_files(&incremental)
                .unwrap()
                .is_empty()
        );
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let group = temp.path().join("sessions").join(GROUP);
    let fallback_only = transcript(&group, "fallback");
    fs::write(fallback_only.join("updates.jsonl"), "{}\n").unwrap();
    modified(&fallback_only.join("updates.jsonl"), OLD);
    let excluded_history = history(&fallback_only, "SECRET excluded fallback");
    let healthy = transcript(&group, "healthy");
    let excluded_summary = summary(&healthy, "SECRET excluded title", NEW);
    let excluded_cwd = group.join(".cwd");
    fs::write(&excluded_cwd, "/SECRET/excluded-workspace").unwrap();
    let policy = [excluded_history, excluded_summary, excluded_cwd]
        .iter()
        .map(|path| path.to_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exclusions_cover_fallback_summary_and_group_cwd_before_parsing",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("FAD_GROK_ROOT", temp.path())
        .env("CASS_EXCLUDE_PATHS", policy)
        .env_remove("GROK_HOME")
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn home_copies_read_only_the_admitted_grok_store() {
    const CHILD: &str = "FAD_GROK_HOME_COPY_TEST";
    if let Some(directory) = std::env::var_os(CHILD) {
        let temp = PathBuf::from(directory);
        let connector = GrokConnector::new();
        for (container, source, copied) in [
            ("basename", "/home/operator", "basename/operator"),
            ("contents", "/home/operator/", "contents"),
        ] {
            let root = ScanRoot::remote(temp.join(container), Origin::remote("host"), None)
                .with_mirrored_source_path(source)
                .with_rewrite("/remote", "/mapped");
            let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
            let expected = temp
                .join(copied)
                .join(".grok/sessions")
                .join(GROUP)
                .join("keep/updates.jsonl");
            let discovered = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(discovered.len(), 1, "{source}");
            assert_eq!(discovered[0].source_path, expected);
            let histories = connector.scan(&ctx).unwrap();
            assert_eq!(histories.len(), 1);
            assert_eq!(histories[0].external_id.as_deref(), Some("keep"));
            assert_eq!(histories[0].source_path, expected);
            assert_eq!(
                histories[0].workspace.as_deref(),
                Some(Path::new("/mapped/project"))
            );
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let mut excluded = Vec::new();
    for copied in ["basename/operator", "contents"] {
        let group = temp.path().join(copied).join(".grok/sessions").join(GROUP);
        transcript(&group, "keep");
        excluded.push(transcript(&group, "excluded"));
        transcript(
            &temp.path().join(copied).join(".other/sessions/group"),
            "unrelated",
        );
        #[cfg(unix)]
        {
            let outside = transcript(&temp.path().join("unselected"), "outside");
            std::os::unix::fs::symlink(outside, group.join("linked")).unwrap();
        }
    }
    transcript(
        &temp.path().join("basename/.grok/sessions/group"),
        "transport-sibling",
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "home_copies_read_only_the_admitted_grok_store",
            "--nocapture",
        ])
        .env(CHILD, temp.path())
        .env(
            "CASS_EXCLUDE_PATHS",
            excluded
                .iter()
                .map(|path| path.to_str().unwrap())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
