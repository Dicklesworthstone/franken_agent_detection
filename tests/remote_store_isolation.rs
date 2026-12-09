//! Copied stores remain scoped to the explicitly selected remote source.
#![cfg(feature = "connectors")]

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, ContinueConnector, NormalizedConversation, OpenClawConnector, Origin, Platform,
    ScanContext, ScanRoot, SourceScanHooks,
};

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn continue_session(path: &Path) {
    let id = path.file_stem().unwrap().to_str().unwrap();
    write(
        path,
        &serde_json::json!({
            "sessionId": id,
            "title": id,
            "workspaceDirectory": "/remote/project",
            "history": [{"message": {"role": "user", "content": "selected history"}}],
        })
        .to_string(),
    );
}

fn openclaw_session(path: &Path) {
    write(
        path,
        concat!(
            "{\"type\":\"session\",\"id\":\"selected\",\"cwd\":\"/remote/project\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"selected history\"}}\n"
        ),
    );
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.parent().unwrap().join("state"),
        vec![
            ScanRoot::remote(
                container.to_path_buf(),
                Origin::remote("selected-host"),
                Some(Platform::Linux),
            )
            .with_mirrored_source_path(source)
            .with_rewrite("/remote", "/local"),
        ],
        None,
    )
}

fn assert_scope(
    connector: &dyn Connector,
    ctx: &ScanContext,
    expected: &[PathBuf],
) -> Vec<NormalizedConversation> {
    let files = connector.discover_source_files(ctx).unwrap();
    assert_eq!(
        files
            .iter()
            .map(|file| file.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
        "discovery: {ctx:?}",
    );
    assert!(files.iter().all(|file| {
        file.origin == Origin::remote("selected-host") && file.platform == Some(Platform::Linux)
    }));
    let collected = connector.scan(ctx).unwrap();
    assert_eq!(
        collected
            .iter()
            .map(|conv| conv.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
        "scan: {ctx:?}",
    );
    assert!(
        collected
            .iter()
            .all(|conv| conv.workspace == Some(PathBuf::from("/local/project")))
    );
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conv| {
            streamed.push(conv);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&streamed).unwrap()
    );

    let considered = Cell::new(0);
    let completed = Cell::new(0);
    let mut should_scan = |_: &_| {
        considered.set(considered.get() + 1);
        true
    };
    let mut complete = |completion: &franken_agent_detection::SourceCompletion| {
        assert!(expected.contains(&completion.source.source_path));
        assert_eq!(completion.source.origin, Origin::remote("selected-host"));
        completed.set(completed.get() + 1);
        Ok(())
    };
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: Some(&mut complete),
            },
            &mut |conv| {
                bounded.push(conv);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&bounded).unwrap()
    );
    let hook_count = if connector.supports_source_boundaries() {
        expected.len()
    } else {
        0
    };
    assert_eq!(considered.get(), hook_count);
    assert_eq!(completed.get(), hook_count);
    collected
}

#[test]
fn continue_rejects_missing_malformed_and_foreign_mirrors_with_native_decoys() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_continue");
    continue_session(&container.join(".continue/sessions/decoy.json"));
    continue_session(&container.join("sessions/decoy.json"));
    continue_session(&container.join("decoy.json"));
    for source in [
        "~/.continue/sessions/missing",
        "~/.continue/sessions/../sessions",
        "~/.continue/sessions/./sessions",
        "~/.continue/sessions/bad\nselection",
        "~/.continue-backup/sessions/",
        "~/.other/sessions/",
    ] {
        assert_scope(&ContinueConnector, &context(&container, source), &[]);
    }
}

#[test]
fn continue_preserves_native_copies_home_copies_and_exact_files() {
    for (source, relative) in [
        ("~/.continue", ".continue/sessions/selected.json"),
        ("~/.continue/", "sessions/selected.json"),
        ("~/.continue/sessions", "sessions/selected.json"),
        ("~/.continue/sessions/", "selected.json"),
        ("~/.continue/sessions/selected.json", "selected.json"),
        ("~", "~/.continue/sessions/selected.json"),
        ("~/", ".continue/sessions/selected.json"),
        ("/home/alice", "alice/.continue/sessions/selected.json"),
        ("/home/alice/", ".continue/sessions/selected.json"),
        (r"C:\Users\alice", "alice/.continue/sessions/selected.json"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_continue");
        let selected = container.join(relative);
        continue_session(&selected);
        // Native-looking siblings outside the selected copy are never fallback roots.
        if source != "~/.continue/" && !selected.starts_with(container.join(".continue")) {
            continue_session(&container.join(".continue/sessions/decoy.json"));
        }
        let conversations = assert_scope(
            &ContinueConnector,
            &context(&container, source),
            &[selected],
        );
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
    }
}

#[test]
fn continue_missing_exact_file_stays_empty_and_native_file_events_stay_exact() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_continue");
    let sibling = container.join("sibling.json");
    continue_session(&sibling);
    assert_scope(
        &ContinueConnector,
        &context(&container, "~/.continue/sessions/missing.json"),
        &[],
    );
    let selected = container.join("selected.json");
    continue_session(&selected);
    assert_scope(
        &ContinueConnector,
        &context(&selected, "~/.continue/sessions"),
        &[selected.clone()],
    );
}

#[test]
fn openclaw_rejects_unresolved_or_foreign_selection_with_native_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("openclaw_transport");
    openclaw_session(&container.join(".openclaw/agents/bob/sessions/decoy.jsonl"));
    // A top-level sessions/ is the valid basename-preserving copy of the
    // remote sessions directory. Keep the unselected sibling outside it.
    openclaw_session(&container.join("unrelated/sessions/decoy.jsonl"));
    for source in [
        "~/.openclaw/agents/missing",
        "~/.openclaw/agents/alice/sessions",
        "~/.openclaw/agents/alice/sessions/missing.jsonl",
        "~/.openclaw/agents/../agents",
        "~/.openclaw/agents/./alice",
        "~/.openclaw/agents/bad\nselection",
        "~/.openclaw-backup/agents/",
        "~/.other/agents/",
    ] {
        assert_scope(&OpenClawConnector::new(), &context(&container, source), &[]);
    }
}

#[test]
fn openclaw_copied_agent_and_session_scopes_keep_original_agent_identity() {
    for (source, relative) in [
        (
            "~/.openclaw",
            ".openclaw/agents/alice/sessions/selected.jsonl",
        ),
        ("~/.openclaw/", "agents/alice/sessions/selected.jsonl"),
        ("~/.openclaw/agents", "agents/alice/sessions/selected.jsonl"),
        ("~/.openclaw/agents/", "alice/sessions/selected.jsonl"),
        ("~/.openclaw/agents/alice", "alice/sessions/selected.jsonl"),
        ("~/.openclaw/agents/alice/", "sessions/selected.jsonl"),
        (
            "~/.openclaw/agents/alice/sessions",
            "sessions/selected.jsonl",
        ),
        ("~/.openclaw/agents/alice/sessions/", "selected.jsonl"),
        (
            "~/.openclaw/agents/alice/sessions/selected.jsonl",
            "selected.jsonl",
        ),
        (
            "/home/alice",
            "alice/.openclaw/agents/alice/sessions/selected.jsonl",
        ),
        (
            "/home/alice/",
            ".openclaw/agents/alice/sessions/selected.jsonl",
        ),
        (
            r"C:\Users\alice",
            "alice/.openclaw/agents/alice/sessions/selected.jsonl",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_transport");
        let selected = container.join(relative);
        openclaw_session(&selected);
        let decoy = container.join(".openclaw/agents/bob/sessions/decoy.jsonl");
        if source != "~/.openclaw/" && !selected.starts_with(container.join(".openclaw")) {
            openclaw_session(&decoy);
        }
        let conversations = assert_scope(
            &OpenClawConnector::new(),
            &context(&container, source),
            &[selected],
        );
        assert_eq!(conversations[0].agent_slug, "openclaw/alice", "{source}");
        assert_eq!(
            conversations[0].external_id.as_deref(),
            Some("alice/selected"),
            "{source}"
        );
        assert_eq!(conversations[0].metadata["agent_directory"], "alice");
    }
}

#[test]
fn mirrored_session_stores_keep_direct_archives_without_adopting_nested_histories() {
    let archive = "archived.jsonl.reset.2026-08-01T12-30-45.123Z";
    for (source, directory, expected_agent) in [
        ("~/.openclaw/agents/alice/sessions/", "", "openclaw/alice"),
        (
            "~/.openclaw/agents",
            "agents/alice/sessions",
            "openclaw/alice",
        ),
        ("~/.openclaw/sessions/", "", "openclaw"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        let sessions = container.join(directory);
        let archived = sessions.join(archive);
        openclaw_session(&archived);
        let active = sessions.join("current.jsonl");
        openclaw_session(&active);
        openclaw_session(&sessions.join(".openclaw/agents/bob/sessions/other.jsonl"));
        openclaw_session(&sessions.join("neighbor/another.jsonl"));
        let rows = assert_scope(
            &OpenClawConnector::new(),
            &context(&container, source),
            &[archived, active],
        );
        assert!(rows.iter().all(|row| row.agent_slug == expected_agent));
        assert_eq!(rows[0].metadata["archive"]["reason"], "reset");
    }
}

#[cfg(unix)]
#[test]
fn copied_store_files_and_inferred_directories_reject_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let real_continue = temp.path().join("real-continue/selected.json");
    continue_session(&real_continue);
    let continue_container = temp.path().join("continue-container");
    fs::create_dir_all(&continue_container).unwrap();
    symlink(&real_continue, continue_container.join("selected.json")).unwrap();
    continue_session(&continue_container.join(".continue/sessions/decoy.json"));
    assert_scope(
        &ContinueConnector,
        &context(&continue_container, "~/.continue/sessions/selected.json"),
        &[],
    );

    let real_sessions = temp.path().join("real-sessions");
    openclaw_session(&real_sessions.join("selected.jsonl"));
    let openclaw_container = temp.path().join("openclaw-container");
    fs::create_dir_all(openclaw_container.join("alice")).unwrap();
    symlink(&real_sessions, openclaw_container.join("alice/sessions")).unwrap();
    openclaw_session(&openclaw_container.join(".openclaw/agents/bob/sessions/decoy.jsonl"));
    assert_scope(
        &OpenClawConnector::new(),
        &context(&openclaw_container, "~/.openclaw/agents/alice"),
        &[],
    );
}
