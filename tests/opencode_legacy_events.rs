//! Native legacy file events refresh one owning session, including deletions.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{Connector, OpenCodeConnector, Origin, ScanContext, ScanRoot};
use serde_json::{Value, json};

fn write(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn session(storage: &Path, id: &str) -> Vec<PathBuf> {
    let header = storage.join(format!("session/global/{id}.json"));
    write(
        &header,
        json!({"id":id,"projectID":"global","directory":"/original/work","title":id}),
    );
    let mut paths = vec![header];
    for (index, role, text) in [(1, "user", "question"), (2, "assistant", "answer")] {
        let message_id = format!("msg_{id}_{index}");
        let message = storage.join(format!("message/{id}/{message_id}.json"));
        let part = storage.join(format!("part/{message_id}/prt_text.json"));
        write(
            &message,
            json!({"id":message_id,"sessionID":id,"role":role,"time":{"created":index}}),
        );
        write(
            &part,
            json!({"id":"prt_text","messageID":message_id,"type":"text","text":text}),
        );
        paths.extend([message, part]);
    }
    paths
}

fn context(data_dir: &Path, root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(data_dir.to_owned(), vec![root], Some(i64::MAX))
}

#[test]
fn exact_native_header_message_and_part_events_preserve_their_scope_and_origin() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("relocated");
    let selected = session(&storage, "ses_selected");
    session(&storage, "ses_sibling");
    let decoy = temp.path().join("unrelated");
    session(&decoy, "ses_decoy");
    let connector = OpenCodeConnector::new();
    for event in &selected {
        let root = ScanRoot::remote(event.clone(), Origin::remote("selected-origin"), None)
            .with_rewrite("/original", "/mapped");
        let ctx = context(&decoy, root.clone());
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), selected.len(), "{}", event.display());
        assert!(files.iter().all(|file| file.scan_root == *event
            && file.origin == root.origin
            && selected.contains(&file.source_path)));
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1, "{}", event.display());
        assert_eq!(rows[0].external_id.as_deref(), Some("ses_selected"));
        assert_eq!(rows[0].source_path, selected[0]);
        assert_eq!(
            rows[0].workspace.as_deref(),
            Some(Path::new("/mapped/work"))
        );
        assert_eq!(
            rows[0]
                .messages
                .iter()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            ["question", "answer"]
        );
        assert_eq!(
            connector
                .scan(&ScanContext::local_default(event.clone(), Some(i64::MAX)))
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn deleted_message_and_part_events_refresh_the_remaining_native_history() {
    for deleted in [3, 4] {
        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path().join("store");
        let selected = session(&storage, "ses_selected");
        session(&storage, "ses_sibling");
        fs::remove_file(&selected[deleted]).unwrap();
        let ctx = context(&storage, ScanRoot::local(selected[deleted].clone()));
        let connector = OpenCodeConnector::new();
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].external_id.as_deref(), Some("ses_selected"));
        assert_eq!(rows[0].messages.len(), 1);
        assert_eq!(rows[0].messages[0].content, "question");
        let files = connector.discover_source_files(&ctx).unwrap();
        assert!(
            files
                .iter()
                .all(|file| file.source_path != selected[deleted])
        );
        assert!(files.iter().all(|file| file.scan_root == selected[deleted]));
    }
}

#[test]
fn exact_events_own_overlapping_broad_selections_before_freshness_filtering() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let selected = session(&storage, "ses_selected");
    session(&storage, "ses_sibling");
    let event = ScanRoot::remote(selected[4].clone(), Origin::remote("event-origin"), None)
        .with_rewrite("/original", "/event");
    let broad = ScanRoot::local(storage).with_rewrite("/original", "/broad");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![broad, event.clone()], Some(i64::MAX));
    let connector = OpenCodeConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].workspace.as_deref(), Some(Path::new("/event/work")));
    assert_eq!(rows[0].metadata["origin"]["source_id"], "event-origin");
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), selected.len());
    assert!(
        files
            .iter()
            .all(|file| file.origin == event.origin && file.scan_root == event.path)
    );
}

#[test]
fn missing_owner_events_and_deleted_session_headers_do_not_select_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let selected = session(&storage, "ses_selected");
    session(&storage, "ses_sibling");
    fs::remove_file(&selected[0]).unwrap();
    let connector = OpenCodeConnector::new();
    for path in [
        selected[0].clone(),
        storage.join("session/global/ses_missing.json"),
        storage.join("message/ses_missing/msg_unknown.json"),
        storage.join("part/msg_unknown/prt_unknown.json"),
    ] {
        let ctx = context(&storage, ScanRoot::local(path));
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn native_event_ownership_precedes_a_portable_copy_of_the_same_session() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let selected = session(&storage, "ses_selected");
    let export = temp.path().join("portable.json");
    write(
        &export,
        json!({"info":{"id":"ses_selected","projectID":"global","time":{"created":1}},"messages":[{"id":"msg_old","type":"user","text":"old exported history"}]}),
    );
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(export),
            ScanRoot::local(selected[4].clone()),
        ],
        None,
    );
    let rows = OpenCodeConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_path, selected[0]);
    assert_eq!(rows[0].messages[0].content, "question");
}

#[test]
fn a_copied_native_leaf_cannot_borrow_transport_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("transport/.local/share/opencode/storage");
    let selected = session(&storage, "ses_selected");
    let transport = temp.path().join("transport");
    fs::copy(&selected[0], transport.join("ses_selected.json")).unwrap();
    let root = ScanRoot::remote(transport, Origin::remote("copied-file"), None)
        .with_mirrored_source_path(
            "~/.local/share/opencode/storage/session/global/ses_selected.json",
        );
    let ctx = context(&storage, root);
    let connector = OpenCodeConnector::new();
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}

#[test]
fn excluded_native_events_remain_empty_without_data_directory_fallback() {
    let temp = tempfile::tempdir().unwrap();
    let storage = temp.path().join("storage");
    let selected = session(&storage, "ses_selected");
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "opencode_legacy_event_exclusion_child",
            "--nocapture",
        ])
        .env("FAD_OPENCODE_LEGACY_EXCLUDED_EVENT", &selected[4])
        .env("CASS_EXCLUDE_PATHS", &selected[4])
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
fn opencode_legacy_event_exclusion_child() {
    let Some(event) = std::env::var_os("FAD_OPENCODE_LEGACY_EXCLUDED_EVENT").map(PathBuf::from)
    else {
        return;
    };
    let storage = event.parent().unwrap().parent().unwrap().parent().unwrap();
    let ctx = context(storage, ScanRoot::local(event.clone()));
    let connector = OpenCodeConnector::new();
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}
