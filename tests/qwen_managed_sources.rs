//! Managed Qwen source ownership, incremental discovery and copied runtimes.
#![cfg(feature = "qwen-managed")]

#[path = "support/qwen_managed_fixture.rs"]
mod fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{Connector, Origin, QwenConnector, ScanContext, ScanRoot};
use serde_json::json;

use fixture::{Fixture, SESSION_ID, message_ids, text_record};

const CUTOFF: i64 = 1_791_633_600_000;

fn set_modified(path: &Path, millis: i64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap()))
        .unwrap();
}

fn legacy_neighbor(fixture: &Fixture) -> PathBuf {
    let id = "11111111-2222-3333-4444-555555555555";
    let path = fixture.path.with_file_name(format!("{id}.jsonl"));
    let mut record = text_record("neighbor", None, "user", "Unrelated conversation");
    record["sessionId"] = json!(id);
    fs::write(&path, format!("{record}\n")).unwrap();
    path
}

#[test]
fn exact_resource_events_select_only_the_owning_journal_including_removed_titles() {
    let mut fixture = Fixture::new();
    let body = fixture.add_message(text_record("user", None, "user", "Owner prompt"));
    let title = fixture.add_title("Saved title");
    legacy_neighbor(&fixture);
    let resource = fixture.resource_path(&body);
    let connector = QwenConnector::new();
    for selected in [
        fixture.path.clone(),
        resource.clone(),
        resource.parent().unwrap().to_path_buf(),
        resource.parent().unwrap().parent().unwrap().to_path_buf(),
    ] {
        let ctx = fixture.context(&selected);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "scope={selected:?}");
        assert_eq!(conversations[0].source_path, fixture.path);
        assert_eq!(conversations[0].external_id.as_deref(), Some(SESSION_ID));
        assert_eq!(conversations[0].title.as_deref(), Some("Saved title"));
        assert_eq!(message_ids(&conversations[0]), ["user"]);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 3);
        assert!(sources.iter().all(|source| source.scan_root == selected));
    }

    let removed = fixture.resource_path(&title);
    fs::remove_file(&removed).unwrap();
    for source in connector
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap()
    {
        if source.source_path.is_file() {
            set_modified(&source.source_path, CUTOFF - 1_000);
        }
    }
    let mut ctx = fixture.context(&removed);
    ctx.since_ts = Some(CUTOFF);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].title.as_deref(), Some("Owner prompt"));
    assert_eq!(conversations[0].source_path, fixture.path);
}

#[test]
fn resource_freshness_replays_old_journals_and_surfaces_fresh_corruption() {
    let mut fixture = Fixture::new();
    let body = fixture.add_message(text_record("user", None, "user", "Fresh body"));
    let connector = QwenConnector::new();
    for source in connector
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap()
    {
        set_modified(&source.source_path, CUTOFF - 2_000);
    }
    let mut ctx = fixture.context(&fixture.runtime);
    ctx.since_ts = Some(CUTOFF);
    assert!(connector.scan(&ctx).unwrap().is_empty());
    let resource = fixture.resource_path(&body);
    set_modified(&resource, CUTOFF + 2_000);
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);

    let mut bytes = fs::read(&resource).unwrap();
    let index = bytes.iter().position(|byte| *byte == b'F').unwrap();
    bytes[index] = b'B';
    fs::write(&resource, bytes).unwrap();
    set_modified(&resource, CUTOFF + 3_000);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| source.source_path == resource));
    let error = connector.scan(&ctx).unwrap_err();
    assert!(format!("{error:#}").contains("SHA-256"));
}

#[test]
fn complete_remote_runtimes_keep_resources_but_partial_copies_cannot_adopt_neighbors() {
    let mut fixture = Fixture::new();
    fixture.add_message(text_record("user", None, "user", "Remote prompt"));
    let connector = QwenConnector::new();
    for (container, selected) in [
        (fixture.root.path(), "~/.qwen"),
        (fixture.runtime.as_path(), "~/.qwen/"),
        (fixture.root.path(), "~/"),
    ] {
        let root = ScanRoot::remote(container.to_path_buf(), Origin::remote("qwen-copy"), None)
            .with_mirrored_source_path(selected)
            .with_rewrite("/home/remote", "/mapped");
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2, "{selected}");
        assert!(
            sources
                .iter()
                .all(|source| source.origin == Origin::remote("qwen-copy"))
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{selected}");
        assert_eq!(
            conversations[0].workspace.as_deref(),
            Some(Path::new("/mapped/project"))
        );
    }

    let chats = fixture.path.parent().unwrap();
    // A copied project or chat directory is not a copied runtime. Even a
    // plausible resources sibling within its transport cannot supply bodies.
    let project = chats.parent().unwrap();
    for (container, selected) in [
        (
            chats,
            format!("~/.qwen/projects/-home-remote-project/chats/{SESSION_ID}.jsonl"),
        ),
        (
            chats,
            "~/.qwen/projects/-home-remote-project/chats/".to_owned(),
        ),
        (project, "~/.qwen/projects/-home-remote-project/".to_owned()),
    ] {
        let root = ScanRoot::remote(container.to_path_buf(), Origin::remote("qwen-copy"), None)
            .with_mirrored_source_path(selected);
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, fixture.path);
        let error = connector.scan(&ctx).unwrap_err();
        assert!(format!("{error:#}").contains("runtime/resources"));
    }
}

#[test]
fn excluded_required_resources_omit_the_bundle_and_optional_titles_keep_the_dialogue() {
    const PROBE: &str = "FAD_QWEN_MANAGED_EXCLUSION_JOURNAL";
    if let Some(path) = std::env::var_os(PROBE).map(PathBuf::from) {
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path)], None);
        let connector = QwenConnector::new();
        let conversations = connector.scan(&ctx).unwrap();
        let sources = connector.discover_source_files(&ctx).unwrap();
        if std::env::var("FAD_QWEN_MANAGED_EXCLUSION_MODE").unwrap() == "optional" {
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].title.as_deref(), Some("Visible prompt"));
            assert_eq!(sources.len(), 2);
        } else {
            assert!(conversations.is_empty());
            assert!(sources.is_empty());
        }
        return;
    }

    let mut fixture = Fixture::new();
    let body = fixture.add_message(text_record("user", None, "user", "Visible prompt"));
    let title = fixture.add_title("Private title");
    for (excluded, mode) in [
        (fixture.resource_path(&body), "required"),
        (fixture.resource_path(&title), "optional"),
        (fixture.path.clone(), "primary"),
    ] {
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "excluded_required_resources_omit_the_bundle_and_optional_titles_keep_the_dialogue",
            ])
            .env(PROBE, &fixture.path)
            .env("FAD_QWEN_MANAGED_EXCLUSION_MODE", mode)
            .env("CASS_EXCLUDE_PATHS", excluded)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{mode}: {}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}
