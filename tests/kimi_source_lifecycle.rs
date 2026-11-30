//! Kimi metadata events must replay their owning session without widening scope.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, KimiConnector, Origin, Platform,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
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

fn legacy(store: &Path, id: &str) -> PathBuf {
    let path = store.join(id).join("wire.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = json!({
        "timestamp": OLD,
        "message": {
            "type": "TurnBegin",
            "payload": {"role": "human", "content": format!("History of {id}")}
        }
    });
    fs::write(&path, format!("{row}\n")).unwrap();
    modified(&path, OLD);
    path
}

fn modern(store: &Path, id: &str, agent: &str) -> PathBuf {
    let path = store.join(id).join("agents").join(agent).join("wire.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = json!({
        "type": "turn.prompt",
        "input": format!("History of {id}/{agent}"),
        "time": "2026-01-01T00:00:00Z"
    });
    fs::write(&path, format!("{row}\n")).unwrap();
    modified(&path, OLD);
    path
}

fn state_for(wire: &Path, is_modern: bool) -> PathBuf {
    let parent = wire.parent().unwrap();
    let session = if is_modern {
        parent.parent().unwrap().parent().unwrap()
    } else {
        parent
    };
    session.join("state.json")
}

fn write_state(path: &Path, title: &str, millis: u64) {
    fs::write(
        path,
        json!({"title": title, "cwd": "/remote/project", "workDir": "/remote/project"}).to_string(),
    )
    .unwrap();
    modified(path, millis);
}

fn context(root: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since_ts,
    )
}

#[test]
fn state_only_changes_refresh_legacy_and_modern_discovery_and_scan() {
    let temp = tempfile::tempdir().unwrap();
    let connector = KimiConnector::new();
    for is_modern in [false, true] {
        let store = temp.path().join(is_modern.to_string()).join("sessions");
        let wire = if is_modern {
            modern(&store, "selected", "main")
        } else {
            legacy(&store, "selected")
        };
        let state = state_for(&wire, is_modern);
        write_state(&state, "Updated session", NEW);
        let ctx = context(&store, Some(SINCE));

        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_path, wire);
        assert_eq!(sources[1].source_path, state);
        assert_eq!(sources[1].role, DiscoveredSourceRole::MetadataSidecar);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages.len(), 1);
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/remote/project"))
        );
        if is_modern {
            assert_eq!(conversations[0].title.as_deref(), Some("Updated session"));
        }

        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            serde_json::to_value(streamed).unwrap(),
            serde_json::to_value(conversations).unwrap()
        );
        let future = context(&store, Some(i64::MAX));
        assert!(connector.scan(&future).unwrap().is_empty());
        assert!(connector.discover_source_files(&future).unwrap().is_empty());
    }
}

#[test]
fn exact_state_events_refresh_only_the_legacy_owner_including_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let wire = legacy(&store, "selected");
    legacy(&store, "sibling");
    let state = state_for(&wire, false);
    let ctx = context(&state, Some(i64::MAX));
    let connector = KimiConnector::new();

    for title in ["Created", "Updated"] {
        write_state(&state, title, OLD);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, wire);
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/remote/project"))
        );
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    }
    fs::remove_file(&state).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, wire);
    assert!(conversations[0].workspace.is_none());
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, wire);
}

#[test]
fn modern_state_events_refresh_all_owning_agents_and_discover_shared_state_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let main = modern(&store, "selected", "main");
    let worker = modern(&store, "selected", "worker");
    modern(&store, "sibling", "main");
    let state = state_for(&main, true);
    write_state(&state, "Shared title", OLD);
    let ctx = context(&state, Some(i64::MAX));
    let connector = KimiConnector::new();

    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(conversations.iter().all(|conversation| {
        conversation.title.as_deref() == Some("Shared title")
            && (conversation.source_path == main || conversation.source_path == worker)
    }));
    let mut identities: Vec<_> = conversations
        .iter()
        .map(|conversation| conversation.external_id.as_deref().unwrap())
        .collect();
    identities.sort_unstable();
    assert_eq!(identities, ["selected", "selected:worker"]);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 3);
    assert_eq!(
        sources
            .iter()
            .filter(|source| source.role == DiscoveredSourceRole::MetadataSidecar)
            .count(),
        1
    );

    fs::remove_file(&state).unwrap();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(conversations.iter().all(|conversation| {
        conversation.title.as_deref() != Some("Shared title") && conversation.workspace.is_none()
    }));
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
}

#[test]
fn exact_wire_roots_do_not_expand_to_descendant_logs_or_data_dir_histories() {
    let temp = tempfile::tempdir().unwrap();
    let selected = legacy(&temp.path().join("selected"), "session");
    legacy(selected.parent().unwrap(), "nested");
    let state = state_for(&selected, false);
    write_state(&state, "selected", OLD);
    let unrelated = temp.path().join("unrelated/.kimi/sessions");
    legacy(&unrelated, "unrelated");
    let connector = KimiConnector::new();

    let root = ScanRoot::remote(
        selected.clone(),
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/mapped");
    let ctx = ScanContext::with_roots(unrelated, vec![root.clone()], None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, selected);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/mapped/project"))
    );
    assert_eq!(
        conversations[0].metadata["cass"]["workspace_original"],
        "/remote/project"
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|source| {
        source.scan_root == selected
            && source.origin == root.origin
            && source.platform == Some(Platform::Linux)
    }));

    let local = ScanContext::local_default(selected, None);
    assert_eq!(connector.scan(&local).unwrap().len(), 1);
}

#[test]
fn missing_exact_roots_and_explicit_scopes_never_fall_back_to_data_dir() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("selected/sessions");
    let selected = legacy(&store, "session");
    let unrelated = temp.path().join("unrelated/.kimi/sessions");
    legacy(&unrelated, "unrelated");
    let connector = KimiConnector::new();

    for missing in [
        store.join("missing/wire.jsonl"),
        store.join("missing/state.json"),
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
fn state_creation_cannot_be_hidden_by_an_unchanged_wire_resume_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let wire = modern(&store, "selected", "main");
    let ctx = context(&store, None);
    let connector = KimiConnector::new();
    assert!(connector.scan(&ctx).unwrap()[0].workspace.is_none());
    write_state(&state_for(&wire, true), "Appeared later", NEW);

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
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Appeared later"));
    assert_eq!(predicates, 0);
    assert_eq!(completions, 0);
}

#[test]
fn overlapping_state_events_refresh_the_specific_wires_without_replacing_their_owner() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let wire = modern(&store, "selected", "main");
    let worker = modern(&store, "selected", "worker");
    let state = state_for(&wire, true);
    write_state(&state, "Old metadata", OLD);
    let exact = ScanRoot::remote(
        wire.clone(),
        Origin::remote("wire-host"),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/specific");
    let event = ScanRoot::local(state.clone()).with_rewrite("/remote", "/event");
    let broad = ScanRoot::local(store).with_rewrite("/remote", "/broad");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![broad, event, exact.clone()],
        Some(i64::MAX),
    );
    let connector = KimiConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    let main = conversations
        .iter()
        .find(|conversation| conversation.source_path == wire)
        .unwrap();
    assert_eq!(main.workspace, Some(PathBuf::from("/specific/project")));
    let worker = conversations
        .iter()
        .find(|conversation| conversation.source_path == worker)
        .unwrap();
    assert_eq!(worker.workspace, Some(PathBuf::from("/event/project")));
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 3);
    let source = sources
        .iter()
        .find(|source| source.source_path == wire)
        .unwrap();
    assert_eq!(source.origin, exact.origin);
    assert_eq!(source.scan_root, wire);

    fs::remove_file(state).unwrap();
    assert_eq!(connector.scan(&ctx).unwrap().len(), 2);
}

#[test]
fn callback_errors_stop_before_a_later_transcript_is_read() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    legacy(&store, "first");
    let later = legacy(&store, "later");
    let ctx = context(&store, None);
    let mut delivered = 0;
    let error = KimiConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            // If traversal ignored the callback error, it would try this
            // now-missing selected source before eventually reporting success.
            fs::remove_file(&later).unwrap();
            anyhow::bail!("stop after first conversation")
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert_eq!(error.to_string(), "stop after first conversation");
}

#[cfg(unix)]
#[test]
fn directory_aliases_share_one_wire_and_deleted_state_event_identity() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let wire = legacy(&store, "selected");
    let state = state_for(&wire, false);
    write_state(&state, "Metadata", OLD);
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&store, &alias).unwrap();
    let event = alias.join("selected/state.json");
    let roots = vec![
        ScanRoot::local(store.clone()),
        ScanRoot::local(event.clone()),
        ScanRoot::local(wire.clone()),
    ];
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(i64::MAX));
    let connector = KimiConnector::new();
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    fs::remove_file(state).unwrap();
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
}

#[test]
fn excluded_state_is_not_discovered_read_or_used_for_freshness() {
    let temp = tempfile::tempdir().unwrap();
    for is_modern in [false, true] {
        let store = temp.path().join(is_modern.to_string()).join("sessions");
        let wire = if is_modern {
            modern(&store, "selected", "main")
        } else {
            legacy(&store, "selected")
        };
        let state = state_for(&wire, is_modern);
        write_state(&state, "Excluded title", NEW);
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "kimi_exclusion_subprocess", "--nocapture"])
            .env("FAD_KIMI_EXCLUSION_WIRE", &wire)
            .env("FAD_KIMI_EXCLUSION_STORE", &store)
            .env("FAD_KIMI_EXCLUSION_STATE", &state)
            .env("CASS_EXCLUDE_PATHS", &state)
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
fn kimi_exclusion_subprocess() {
    let Some(wire) = std::env::var_os("FAD_KIMI_EXCLUSION_WIRE").map(PathBuf::from) else {
        return;
    };
    let store = PathBuf::from(std::env::var_os("FAD_KIMI_EXCLUSION_STORE").unwrap());
    let state = PathBuf::from(std::env::var_os("FAD_KIMI_EXCLUSION_STATE").unwrap());
    let connector = KimiConnector::new();
    let ctx = context(&wire, None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert!(conversations[0].workspace.is_none());
    assert_ne!(conversations[0].title.as_deref(), Some("Excluded title"));
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, wire);
    let incremental = context(&store, Some(SINCE));
    assert!(connector.scan(&incremental).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&incremental)
            .unwrap()
            .is_empty()
    );
    let excluded_event = context(&state, None);
    assert!(connector.scan(&excluded_event).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&excluded_event)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shadow_state_inside_a_modern_agent_directory_is_not_a_session_event() {
    let temp = tempfile::tempdir().unwrap();
    let wire = modern(&temp.path().join("sessions"), "selected", "main");
    let shadow = wire.parent().unwrap().join("state.json");
    write_state(&shadow, "Unrelated agent metadata", NEW);
    let connector = KimiConnector::new();
    for since in [None, Some(i64::MAX)] {
        let ctx = context(&shadow, since);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
    fs::remove_file(&shadow).unwrap();
    assert!(connector.scan(&context(&shadow, None)).unwrap().is_empty());
}

#[test]
fn qualified_agents_mirror_does_not_inherit_state_from_its_transport_container() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    let wire = modern(temp.path(), "opaque", "main");
    let state = state_for(&wire, true);
    write_state(&state, "Outside copied agents scope", NEW);
    let root = ScanRoot::remote(
        container,
        Origin::remote("mirror-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path("~/.kimi-code/sessions/workspace/session/agents");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = KimiConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, wire);
    assert!(conversations[0].workspace.is_none());
    assert_ne!(
        conversations[0].title.as_deref(),
        Some("Outside copied agents scope")
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, wire);

    let mut incremental = ctx;
    incremental.since_ts = Some(SINCE);
    assert!(connector.scan(&incremental).unwrap().is_empty());
    assert!(
        connector
            .discover_source_files(&incremental)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn qualified_full_session_mirror_keeps_its_copied_state() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    let wire = modern(&container, "selected", "main");
    let state = state_for(&wire, true);
    write_state(&state, "Copied session", NEW);
    let root = ScanRoot::remote(
        container,
        Origin::remote("mirror-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path("~/.kimi-code/sessions/workspace/selected");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], Some(SINCE));
    let connector = KimiConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Copied session"));
    assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/remote/project"))
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().any(|source| source.source_path == state));
}

#[cfg(unix)]
#[test]
fn deep_alias_of_a_broad_store_cannot_take_the_exact_event_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("sessions");
    let wire = legacy(&store, "selected");
    let state = state_for(&wire, false);
    write_state(&state, "Metadata", OLD);
    let alias = temp.path().join("deep/nested/broad/alias/sessions");
    fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&store, &alias).unwrap();
    let exact = ScanRoot::remote(state.clone(), Origin::remote("specific-host"), None)
        .with_rewrite("/remote", "/specific");
    let broad = ScanRoot::local(alias).with_rewrite("/remote", "/broad");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![broad, exact.clone()], Some(i64::MAX));
    let connector = KimiConnector::new();
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace,
        Some(PathBuf::from("/specific/project"))
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(
        sources
            .iter()
            .all(|source| { source.scan_root == state && source.origin == exact.origin })
    );
}

#[cfg(unix)]
#[test]
fn state_events_skip_the_nested_links_ignored_by_normal_session_scans() {
    let temp = tempfile::tempdir().unwrap();
    let connector = KimiConnector::new();
    for kind in [
        "legacy-wire",
        "agent-wire",
        "agent-directory",
        "agents-directory",
    ] {
        let fixture = temp.path().join(kind);
        let store = fixture.join(".kimi-code/sessions");
        let healthy = if kind == "legacy-wire" {
            modern(&store, "selected", "healthy")
        } else {
            legacy(&store, "selected")
        };
        let session = store.join("selected");
        let state = session.join("state.json");
        write_state(&state, "Selected session", OLD);
        let outside = fixture.join("outside/sessions");
        match kind {
            "legacy-wire" => {
                let wire = legacy(&outside, "outside");
                std::os::unix::fs::symlink(wire, session.join("wire.jsonl")).unwrap();
            }
            "agent-wire" => {
                let wire = modern(&outside, "outside", "main");
                let agent = session.join("agents/linked");
                fs::create_dir_all(&agent).unwrap();
                std::os::unix::fs::symlink(wire, agent.join("wire.jsonl")).unwrap();
            }
            "agent-directory" => {
                let wire = modern(&outside, "outside", "main");
                fs::create_dir_all(session.join("agents")).unwrap();
                std::os::unix::fs::symlink(wire.parent().unwrap(), session.join("agents/linked"))
                    .unwrap();
            }
            "agents-directory" => {
                let wire = modern(&outside, "outside", "main");
                std::os::unix::fs::symlink(
                    wire.parent().unwrap().parent().unwrap(),
                    session.join("agents"),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }

        let ordinary = connector.scan(&context(&session, None)).unwrap();
        assert_eq!(ordinary.len(), 1, "{kind}");
        assert_eq!(ordinary[0].source_path, healthy);
        let event_ctx = context(&state, None);
        let replay = connector.scan(&event_ctx).unwrap();
        assert_eq!(
            serde_json::to_value(&replay).unwrap(),
            serde_json::to_value(&ordinary).unwrap(),
            "{kind}"
        );
        let sources = connector.discover_source_files(&event_ctx).unwrap();
        assert_eq!(sources.len(), 2, "{kind}");
        assert!(
            sources
                .iter()
                .all(|source| { source.source_path == healthy || source.source_path == state })
        );
    }
}
