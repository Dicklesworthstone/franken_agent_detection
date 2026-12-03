//! Continue copies retain their explicit scope across discovery and resume hooks.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, ContinueConnector, DiscoveredSourceFile, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::json;

fn session(path: &Path, id: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "sessionId": id,
            "title": id,
            "workspaceDirectory": "/remote/project",
            "history": [{"message": {"role": "user", "content": id}}],
        })
        .to_string(),
    )
    .unwrap();
}

fn root(path: &Path, source: &str) -> ScanRoot {
    ScanRoot::remote(
        path.to_path_buf(),
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
    .with_rewrite("/remote", "/local")
}

fn context(path: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        path.parent().unwrap().join("unused-state"),
        vec![root(path, source)],
        None,
    )
}

fn assert_selection(ctx: &ScanContext, expected: Option<&Path>) {
    let connector = ContinueConnector::new();
    let discovered = connector.discover_source_files(ctx).unwrap();
    assert_eq!(discovered.len(), usize::from(expected.is_some()), "{ctx:?}");
    if let Some(path) = expected {
        assert_eq!(discovered[0].source_path, path);
        assert_eq!(discovered[0].origin, Origin::remote("selected-host"));
        assert_eq!(discovered[0].platform, Some(Platform::Linux));
    }
    let collected = connector.scan(ctx).unwrap();
    assert_eq!(collected.len(), discovered.len(), "{ctx:?}");
    if let Some(path) = expected {
        assert_eq!(collected[0].source_path, path);
        assert_eq!(collected[0].external_id.as_deref(), Some("selected"));
        assert_eq!(collected[0].messages[0].content, "selected");
        assert_eq!(
            collected[0].workspace,
            Some(PathBuf::from("/local/project"))
        );
        assert_eq!(
            collected[0].metadata["origin"]["source_id"],
            "selected-host"
        );
        assert_eq!(
            collected[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );
    }
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&streamed).unwrap()
    );

    let mut admitted = Vec::new();
    let mut completed = Vec::new();
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                    admitted.push(source.clone());
                    true
                }),
                on_source_complete: Some(&mut |completion: &SourceCompletion| {
                    completed.push(completion.source.clone());
                    assert_eq!(completion.conversations_emitted, 1);
                    assert!(completion.required_sidecars.is_empty());
                    Ok(())
                }),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(admitted, discovered);
    assert_eq!(completed, discovered);
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&bounded).unwrap()
    );
}

#[test]
fn continue_remote_file_events_require_matching_valid_source_identity() {
    let temp = tempfile::tempdir().unwrap();
    let selected = temp.path().join("transport/selected.json");
    session(&selected, "selected");
    for source in [
        "~/.other/sessions/selected.json",
        "~/.continue-backup/sessions/selected.json",
        "~/.continue/sessions/../selected.json",
        "~/.continue/sessions/./selected.json",
        "~/.continue/sessions/bad\nselection",
        "~/.continue/sessions/missing",
        "~/.continue/sessions/missing.json",
        "~/.continue/sessions/selected.json/",
        "~/.continue/sessions/selected.json:other",
        "",
    ] {
        assert_selection(&context(&selected, source), None);
    }
    for source in [
        "~/.continue/sessions",
        "~/.continue/sessions/",
        "~/.continue/sessions/selected.json",
        "C:\\Users\\alice\\.continue\\sessions\\selected.json",
    ] {
        assert_selection(&context(&selected, source), Some(&selected));
    }
}

#[test]
fn continue_exact_copied_file_never_broadens_to_a_named_directory() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    session(&container.join("selected.json/sibling.json"), "unselected");
    session(&container.join("decoy.json"), "unselected");
    for source in [
        "~/.continue/sessions/selected.json",
        "~/.continue/sessions/selected.json/",
    ] {
        assert_selection(&context(&container, source), None);
    }
}

#[test]
fn continue_individually_copied_file_keeps_siblings_out() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.json");
    session(&selected, "selected");
    session(&container.join("sibling.json"), "unselected");
    session(
        &container.join(".continue/sessions/decoy.json"),
        "unselected",
    );
    assert_selection(
        &context(&container, "~/.continue/sessions/selected.json"),
        Some(&selected),
    );
}

#[test]
fn continue_windows_contents_copies_use_the_selected_directory() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.json");
    session(&selected, "selected");
    session(
        &container.join(".continue/sessions/decoy.json"),
        "unselected",
    );
    assert_selection(
        &context(&container, "C:\\Users\\alice\\.continue\\sessions\\"),
        Some(&selected),
    );
}

#[test]
fn continue_overlapping_copies_keep_the_most_specific_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("sessions/selected.json");
    session(&selected, "selected");
    let broad = ScanRoot::remote(container.clone(), Origin::remote("broad-host"), None)
        .with_mirrored_source_path("~/.continue/")
        .with_rewrite("/remote", "/wrong");
    // Both scopes resolve to the same local directory. The original remote
    // selection, not sorting or argument order, identifies its rightful owner.
    let specific = root(&container, "~/.continue/sessions");
    for roots in [
        vec![broad.clone(), specific.clone()],
        vec![specific, broad.clone()],
        vec![
            broad,
            root(
                &container.join("sessions"),
                "~/.continue/sessions/selected.json",
            ),
        ],
    ] {
        assert_selection(
            &ScanContext::with_roots(temp.path().join("state"), roots, None),
            Some(&selected),
        );
    }
}

#[cfg(unix)]
#[test]
fn continue_copied_directories_never_follow_transcript_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.json");
    let outside = temp.path().join("outside/linked.json");
    session(&selected, "selected");
    session(&outside, "unselected");
    symlink(&outside, container.join("linked.json")).unwrap();
    assert_selection(
        &context(&container, "~/.continue/sessions/"),
        Some(&selected),
    );
    assert_selection(
        &context(
            &container.join("linked.json"),
            "~/.continue/sessions/linked.json",
        ),
        None,
    );
    let alias = temp.path().join("alias");
    symlink(&container, &alias).unwrap();
    assert_selection(&context(&alias, "~/.continue/sessions/"), None);
    assert_selection(
        &context(&alias.join("selected.json"), "~/.continue/sessions"),
        None,
    );
}

#[test]
fn continue_selected_copy_exclusions_apply_before_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.json");
    session(&selected, "selected");
    for excluded in [&selected, &container] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "continue_selected_copy_exclusion_child",
                "--nocapture",
            ])
            .env("FAD_CONTINUE_MIRROR_TEST_ROOT", &container)
            .env("CASS_EXCLUDE_PATHS", excluded)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn continue_selected_copy_exclusion_child() {
    let Some(container) = std::env::var_os("FAD_CONTINUE_MIRROR_TEST_ROOT") else {
        return;
    };
    assert_selection(
        &context(
            &PathBuf::from(container),
            "~/.continue/sessions/selected.json",
        ),
        None,
    );
}
