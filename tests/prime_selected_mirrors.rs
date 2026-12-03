//! Prime mirror identity selects one copied history, without probing transport siblings.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, Origin, Platform, PrimeAgentConnector, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::json;

fn session(path: &Path, id: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            "{}\n{}\n",
            json!({"type":"session", "version":1, "id":id, "cwd":"/remote/work"}),
            json!({"type":"message", "message":{"role":"user", "content":id}}),
        ),
    )
    .unwrap();
}

fn root(container: &Path, source: &str) -> ScanRoot {
    ScanRoot::remote(
        container.to_path_buf(),
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
    .with_rewrite("/remote", "/local")
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.parent().unwrap().join("unused-state"),
        vec![root(container, source)],
        None,
    )
}

fn assert_selection(ctx: &ScanContext, expected: Option<&Path>) {
    let connector = PrimeAgentConnector::new();
    let sources = connector.discover_source_files(ctx).unwrap();
    assert_eq!(sources.len(), usize::from(expected.is_some()), "{ctx:?}");
    if let Some(path) = expected {
        assert_eq!(sources[0].source_path, path);
        assert_eq!(sources[0].origin, Origin::remote("selected-host"));
        assert_eq!(sources[0].platform, Some(Platform::Linux));
    }

    let collected = connector.scan(ctx).unwrap();
    assert_eq!(collected.len(), sources.len(), "{ctx:?}");
    if let Some(path) = expected {
        assert_eq!(collected[0].source_path, path);
        assert_eq!(collected[0].external_id.as_deref(), Some("selected"));
        assert_eq!(collected[0].messages[0].content, "selected");
        assert_eq!(collected[0].workspace, Some(PathBuf::from("/local/work")));
        assert_eq!(
            collected[0].metadata["cass"]["workspace_original"],
            "/remote/work"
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
    assert_eq!(admitted, sources);
    assert_eq!(completed, sources);
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&bounded).unwrap()
    );
}

#[test]
fn selected_prime_stores_and_project_copies_do_not_add_native_looking_siblings() {
    for (source, relative) in [
        ("~/.prime", "agent/sessions/selected.jsonl"),
        ("~/.prime/agent", "sessions/selected.jsonl"),
        ("~/.prime/agent/sessions", "selected.jsonl"),
        ("~/.prime/agent/sessions/project", "selected.jsonl"),
        ("~/.prime/agent/sessions/.prime", "selected.jsonl"),
    ] {
        for (trailing_slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("transport");
            let payload = if retained {
                container.join(source.rsplit('/').next().unwrap())
            } else {
                container.clone()
            };
            let selected = payload.join(relative);
            session(&selected, "selected");
            let decoy = container.join(".prime/agent/sessions/decoy.jsonl");
            if !decoy.starts_with(&payload) {
                session(&decoy, "unselected");
            }
            let source = format!("{source}{}", if trailing_slash { "/" } else { "" });
            assert_selection(&context(&container, &source), Some(&selected));
        }
    }
}

#[test]
fn individually_copied_prime_sessions_are_ingested_with_their_native_identity() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.jsonl");
    session(&selected, "selected");
    session(&container.join("sibling.jsonl"), "unselected");
    session(
        &container.join(".prime/agent/sessions/decoy.jsonl"),
        "unselected",
    );
    assert_selection(
        &context(&container, "~/.prime/agent/sessions/project/selected.jsonl"),
        Some(&selected),
    );
}

#[test]
fn prime_home_mirrors_only_scan_the_selected_copied_home() {
    for source in ["~", "/home/alice", "/Users/alice", "C:\\Users\\alice"] {
        for retained in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("transport");
            let payload = if retained {
                container.join(source.rsplit(['/', '\\']).next().unwrap())
            } else {
                container.clone()
            };
            let selected = payload.join(".prime/agent/sessions/selected.jsonl");
            session(&selected, "selected");
            if retained {
                session(
                    &container.join(".prime/agent/sessions/decoy.jsonl"),
                    "unselected",
                );
            }
            let source = format!("{source}{}", if retained { "" } else { "/" });
            assert_selection(&context(&container, &source), Some(&selected));
        }
    }
}

#[test]
fn invalid_prime_mirror_identity_never_falls_back_to_transport_histories() {
    for source in [
        "~/.prime/agent/sessions/missing",
        "~/.prime/agent/sessions/missing.jsonl",
        "~/.prime/agent/sessions/../selected",
        "~/.prime/agent/sessions/./selected",
        "~/.prime/agent/sessions/bad\nselection",
        "~/.pi/agent/sessions/selected.jsonl",
        "~/.prime/agent/sessions/selected.jsonl/",
        "~/.prime/agent/sessions/not-a-directory/",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        session(&container.join("selected.jsonl"), "selected");
        session(
            &container.join(".prime/agent/sessions/decoy.jsonl"),
            "unselected",
        );
        fs::write(container.join("not-a-directory"), "not a directory").unwrap();
        assert_selection(&context(&container, source), None);
    }
}

#[cfg(unix)]
#[test]
fn prime_mirror_selections_reject_symlinked_files_directories_and_containers() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let outside = temp.path().join("outside");
    session(&outside.join("selected.jsonl"), "selected");
    session(
        &container.join(".prime/agent/sessions/decoy.jsonl"),
        "unselected",
    );
    std::os::unix::fs::symlink(&outside, container.join("project")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("selected.jsonl"),
        container.join("selected.jsonl"),
    )
    .unwrap();
    for source in [
        "~/.prime/agent/sessions/project",
        "~/.prime/agent/sessions/project/",
        "~/.prime/agent/sessions/selected.jsonl",
    ] {
        assert_selection(&context(&container, source), None);
    }
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&container, &alias).unwrap();
    assert_selection(&context(&alias, "~/.prime/agent/sessions"), None);
}

#[test]
fn overlapping_prime_mirror_selections_keep_the_exact_files_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("sessions/selected.jsonl");
    session(&selected, "selected");
    let broad = ScanRoot::remote(container.clone(), Origin::remote("broad-host"), None)
        .with_mirrored_source_path("~/.prime/agent/sessions")
        .with_rewrite("/remote", "/wrong");
    let exact = root(
        &container.join("sessions"),
        "~/.prime/agent/sessions/selected.jsonl",
    );
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![broad, exact], None);
    assert_selection(&ctx, Some(&selected));
    assert_eq!(
        PrimeAgentConnector::new()
            .discover_source_files(&ctx)
            .unwrap()[0]
            .scan_root,
        selected
    );
}

#[test]
fn excluded_prime_mirror_sources_stay_empty() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let selected = container.join("selected.jsonl");
    session(&selected, "selected");
    session(
        &container.join(".prime/agent/sessions/decoy.jsonl"),
        "unselected",
    );
    for excluded in [&selected, &container] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "prime_mirror_exclusion_child", "--nocapture"])
            .env("FAD_PRIME_MIRROR_TEST_ROOT", &container)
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
fn prime_mirror_exclusion_child() {
    let Some(container) = std::env::var_os("FAD_PRIME_MIRROR_TEST_ROOT") else {
        return;
    };
    assert_selection(
        &context(
            &PathBuf::from(container),
            "~/.prime/agent/sessions/selected.jsonl",
        ),
        None,
    );
}
