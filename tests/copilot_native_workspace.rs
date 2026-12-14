//! Native Copilot workspaces are shared reconstruction dependencies.
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, CopilotConnector, DiscoveredSourceRole, ScanContext, ScanRoot,
};
use serde_json::json;

fn write_session(user: &Path, owner: &str, id: &str, extension: &str) -> PathBuf {
    let store = user
        .join("workspaceStorage")
        .join(owner)
        .join("chatSessions");
    fs::create_dir_all(&store).unwrap();
    let path = store.join(format!("{id}.{extension}"));
    let value = json!({
        "sessionId": id,
        "responderUsername": "GitHub Copilot",
        "requests": [{
            "message": {"text": format!("question-{id}")},
            "response": [{"value": format!("answer-{id}")}]
        }]
    });
    let value = if extension == "jsonl" {
        json!({"kind": 0, "v": value})
    } else {
        value
    };
    fs::write(&path, value.to_string()).unwrap();
    path
}

fn metadata(user: &Path, owner: &str) -> PathBuf {
    user.join("workspaceStorage")
        .join(owner)
        .join("workspace.json")
}

fn write_workspace(path: &Path, workspace: &str) {
    fs::write(
        path,
        json!({"folder": format!("file://{workspace}")}).to_string(),
    )
    .unwrap();
}

fn set_mtime(path: &Path, seconds: u64) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .unwrap();
}

fn context(root: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        root.join("unrelated-data"),
        vec![ScanRoot::local(root.to_path_buf())],
        since_ts,
    )
}

#[test]
fn metadata_only_update_refreshes_every_dependent_session_and_discovery() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let paths = [
        write_session(&user, "project", "flat", "json"),
        write_session(&user, "project", "journal", "jsonl"),
    ];
    let sidecar = metadata(&user, "project");
    write_workspace(&sidecar, "/before");
    for path in paths.iter().chain(std::iter::once(&sidecar)) {
        set_mtime(path, 1_000);
    }
    let connector = CopilotConnector::new();
    let ctx = context(&user, Some(2_000_000));
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());

    write_workspace(&sidecar, "/after");
    set_mtime(&sidecar, 3_000);
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row.workspace.as_deref() == Some(Path::new("/after")))
    );
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(
        files
            .iter()
            .filter(|file| file.source_path == sidecar)
            .count(),
        1
    );
    assert!(files.iter().any(|file| {
        file.source_path == sidecar
            && file.role == DiscoveredSourceRole::MetadataSidecar
            && !file.required_for_reconstruction
    }));
    for path in paths {
        assert!(files.iter().any(|file| {
            file.source_path == path && file.role == DiscoveredSourceRole::PrimarySessionLog
        }));
    }
    // Per-file skipping would forget accepted IDs and resurrect an older
    // generation or export. Internal dependency fencing does not opt into it.
    assert!(!connector.supports_source_groups());
    assert!(!connector.supports_source_boundaries());
}

#[test]
fn exact_workspace_event_refreshes_its_owner_even_after_deletion_and_overlapping_roots() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let expected = [
        write_session(&user, "owner", "flat", "json"),
        write_session(&user, "owner", "journal", "jsonl"),
    ];
    write_session(&user, "sibling", "unrelated", "json");
    let unrelated = directory.path().join("other/User");
    write_session(&unrelated, "other", "other", "json");
    let sidecar = metadata(&user, "owner");
    write_workspace(&sidecar, "/original/project");
    let connector = CopilotConnector::new();
    for removed in [false, true] {
        if removed {
            fs::remove_file(&sidecar).unwrap();
        }
        let mut ctx = ScanContext::with_roots(
            unrelated.clone(),
            vec![
                ScanRoot::local(user.clone()),
                ScanRoot::local(sidecar.clone()).with_rewrite("/original", "/mapped"),
            ],
            Some(i64::MAX),
        );
        for exact_only in [false, true] {
            if exact_only {
                ctx.scan_roots.remove(0);
            }
            let rows = connector.scan(&ctx).unwrap();
            assert_eq!(rows.len(), 2);
            for row in &rows {
                assert!(expected.contains(&row.source_path));
                assert_eq!(
                    row.workspace.as_deref(),
                    (!removed).then_some(Path::new("/mapped/project"))
                );
            }
            let files = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(files.len(), if removed { 2 } else { 3 });
            assert!(files.iter().all(|file| file.scan_root == sidecar));
            assert_eq!(
                files
                    .iter()
                    .filter(|file| file.role == DiscoveredSourceRole::MetadataSidecar)
                    .count(),
                usize::from(!removed)
            );
        }
    }
}

#[test]
fn metadata_creation_replacement_and_removal_during_progress_require_retry() {
    for extension in ["json", "jsonl"] {
        for change in ["create", "replace", "remove"] {
            let directory = tempfile::tempdir().unwrap();
            let user = directory.path().join("User");
            let changed = write_session(&user, "changed", "changed", extension);
            let healthy = write_session(&user, "healthy", "healthy", "json");
            set_mtime(&changed, 3_000);
            set_mtime(&healthy, 1_000);
            let sidecar = metadata(&user, "changed");
            if change != "create" {
                write_workspace(&sidecar, "/before");
            }
            let changed_metadata = sidecar.clone();
            let once = Arc::new(AtomicBool::new(false));
            let observed = Arc::clone(&once);
            let ctx = context(&user, None).with_progress_tick(Arc::new(move || {
                if !observed.swap(true, Ordering::Relaxed) {
                    if change == "remove" {
                        fs::remove_file(&changed_metadata).unwrap();
                    } else {
                        write_workspace(&changed_metadata, "/after/with/a/different/length");
                    }
                }
            }));
            let mut rows = Vec::new();
            let error = CopilotConnector::new()
                .scan_with_callback(&ctx, &mut |row| {
                    rows.push(row);
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(rows.len(), 1, "{extension}, {change}");
            assert_eq!(rows[0].source_path, healthy);
            assert!(format!("{error:#}").contains(sidecar.to_str().unwrap()));
            assert!(error.to_string().contains("1 source(s)"));
        }
    }
}

#[test]
fn mutation_during_delivery_reports_retry_without_reemitting_an_older_generation() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let preferred = write_session(&user, "preferred", "shared", "jsonl");
    write_session(&user, "fallback", "shared", "json");
    let healthy = write_session(&user, "healthy", "healthy", "json");
    let sidecar = metadata(&user, "preferred");
    write_workspace(&sidecar, "/before");
    let mut rows = Vec::new();
    let error = CopilotConnector::new()
        .scan_with_callback(&context(&user, None), &mut |row| {
            if row.source_path == preferred {
                fs::remove_file(&sidecar)?;
            }
            rows.push(row);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].source_path, preferred);
    assert!(rows.iter().any(|row| row.source_path == healthy));
    assert_eq!(
        rows.iter()
            .filter(|row| row.external_id.as_deref() == Some("shared"))
            .count(),
        1
    );
    assert!(format!("{error:#}").contains(sidecar.to_str().unwrap()));
}

#[test]
fn malformed_and_oversized_optional_metadata_do_not_discard_transcripts() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let source = write_session(&user, "owner", "session", "json");
    let sidecar = metadata(&user, "owner");
    fs::write(&sidecar, "{truncated").unwrap();
    let connector = CopilotConnector::new();
    let ctx = context(&source, None);
    for oversized in [false, true] {
        if oversized {
            File::create(&sidecar)
                .unwrap()
                .set_len(100 * 1024 * 1024 + 1)
                .unwrap();
        }
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].workspace.is_none());
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    }
}

#[test]
fn excluded_metadata_is_never_read_used_for_freshness_or_fenced() {
    const CHILD: &str = "FAD_COPILOT_WORKSPACE_EXCLUSION_TEST";
    if let Some(root) = std::env::var_os(CHILD) {
        let user = PathBuf::from(root);
        let source = user.join("workspaceStorage/owner/chatSessions/session.json");
        let sidecar = metadata(&user, "owner");
        let connector = CopilotConnector::new();
        let stale = context(&user, Some(2_000_000));
        assert!(connector.scan(&stale).unwrap().is_empty());
        assert!(connector.discover_source_files(&stale).unwrap().is_empty());

        let ctx = context(&user, None);
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source_path, source);
        let mut delivered = 0;
        connector
            .scan_with_callback(&ctx, &mut |row| {
                delivered += 1;
                assert!(row.workspace.is_none());
                fs::remove_file(&sidecar)?;
                Ok(())
            })
            .unwrap();
        assert_eq!(delivered, 1);
        let changed = sidecar.clone();
        let ctx = context(&user, None).with_progress_tick(Arc::new(move || {
            write_workspace(&changed, "/must/not/be/read");
        }));
        assert!(connector.scan(&ctx).unwrap()[0].workspace.is_none());
        let exact = context(&sidecar, None);
        assert!(connector.scan(&exact).unwrap().is_empty());
        assert!(connector.discover_source_files(&exact).unwrap().is_empty());
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let source = write_session(&user, "owner", "session", "json");
    let sidecar = metadata(&user, "owner");
    write_workspace(&sidecar, "/excluded");
    set_mtime(&source, 1_000);
    set_mtime(&sidecar, 3_000);
    // Give this one test its own process policy rather than mutating global
    // environment variables while the other integration tests are running.
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "excluded_metadata_is_never_read_used_for_freshness_or_fenced",
            "--nocapture",
        ])
        .env(CHILD, &user)
        .env("CASS_EXCLUDE_PATHS", &sidecar)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "child test failed:\n{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[cfg(unix)]
#[test]
fn deleted_metadata_event_through_an_owner_alias_stays_narrow() {
    let directory = tempfile::tempdir().unwrap();
    let user = directory.path().join("User");
    let source = write_session(&user, "owner", "session", "json");
    write_session(&user, "sibling", "unrelated", "json");
    let alias = directory.path().join("owner-alias");
    std::os::unix::fs::symlink(user.join("workspaceStorage/owner"), &alias).unwrap();
    let event = alias.join("workspace.json");
    let ctx = context(&event, Some(i64::MAX));
    let connector = CopilotConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        fs::canonicalize(&rows[0].source_path).unwrap(),
        fs::canonicalize(&source).unwrap()
    );
    assert!(rows[0].workspace.is_none());
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].scan_root, event);
}
