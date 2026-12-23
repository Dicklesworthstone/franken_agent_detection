#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use franken_agent_detection::{Connector, McodeConnector, ScanContext, ScanRoot};

fn write_session(base: &Path, id: &str, transcript: &str) -> PathBuf {
    let dir = base.join(format!("v2/sessions/2026/12/04/08-52-31-674-session_{id}"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), format!(r#"{{"schemaVersion":1,"layout":"v2-final-dated-session","source":"local-runtime","sessionId":"mvs_{id}"}}"#)).unwrap();
    fs::write(dir.join("messages.jsonl"), transcript).unwrap();
    dir.join("messages.jsonl")
}

const GOOD: &str = r#"{"message_id":"m1","turn_id":"t1","message":{"role":"user","content":"Real question","timestamp":1767225600000}}"#;

#[test]
fn watcher_roots_resolve_to_the_same_runtime_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_session(temp.path(), "aa", GOOD);
    let db = temp.path().join("v2/sqlite/runtime-state.sqlite");
    for selected in [
        temp.path().to_path_buf(),
        temp.path().join("v2"),
        temp.path().join("v2/sessions/2026/12"),
        file.clone(),
        file.with_file_name("manifest.json"),
        db.clone(),
        db.with_file_name("runtime-state.sqlite-wal"),
        db.with_file_name("runtime-state.sqlite-shm"),
        db.with_file_name("runtime-state.sqlite-journal"),
    ] {
        assert_eq!(
            McodeConnector::database_for_root(&selected),
            Some(db.clone())
        );
    }
    for selected in [
        file.with_file_name("llm-call.json"),
        temp.path().join("v2/sqlite/backups/runtime-state.sqlite"),
        temp.path().join("auth/messages.jsonl"),
    ] {
        assert_eq!(McodeConnector::database_for_root(&selected), None);
    }
}

#[test]
fn corrupt_transcript_leaves_healthy_siblings_searchable_and_consumer_errors_stop() {
    let temp = tempfile::tempdir().unwrap();
    write_session(temp.path(), "aa", &format!("{GOOD}\n{{broken\n"));
    write_session(temp.path(), "bb", GOOD);
    let ctx = ScanContext::with_roots(
        temp.path().into(),
        vec![ScanRoot::local(temp.path().into())],
        None,
    );
    let reader = McodeConnector::new();
    let mut ids = vec![];
    let err = reader
        .scan_with_callback(&ctx, &mut |c| {
            ids.push(c.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(ids, ["mvs_bb"]);
    assert!(format!("{err:#}").contains("messages.jsonl"));
    let err = reader
        .scan_with_callback(&ctx, &mut |_| Err(anyhow!("consumer cancelled")))
        .unwrap_err();
    assert_eq!(err.to_string(), "consumer cancelled");
}

#[test]
fn exact_watcher_event_owns_overlapping_scan_and_does_not_read_other_data() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_session(temp.path(), "aa", GOOD);
    let dir = file.parent().unwrap();
    for name in [
        "llm-call.json",
        "snapshots/context.jsonl",
        "reports/tool-outputs/result",
    ] {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "DO NOT INDEX").unwrap();
    }
    let ctx = ScanContext::with_roots(
        temp.path().into(),
        vec![
            ScanRoot::local(temp.path().into()),
            ScanRoot::local(file.clone()),
        ],
        None,
    );
    let reader = McodeConnector::new();
    let sources = reader.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources.iter().all(|s| {
        s.scan_root == file
            && [file.as_path(), dir.join("manifest.json").as_path()]
                .contains(&s.source_path.as_path())
    }));
    let conversations = reader.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, file);
    assert!(
        !serde_json::to_string(&conversations)
            .unwrap()
            .contains("DO NOT INDEX")
    );
}

#[cfg(not(feature = "mcode"))]
#[test]
fn standalone_reader_requires_metadata_support_when_a_live_catalog_exists() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_session(temp.path(), "aa", GOOD);
    let sqlite = temp.path().join("v2/sqlite");
    fs::create_dir_all(&sqlite).unwrap();
    fs::write(
        sqlite.join("runtime-state.sqlite"),
        b"private runtime catalog",
    )
    .unwrap();
    let ctx = ScanContext::with_roots(temp.path().into(), vec![ScanRoot::local(file)], None);
    let reader = McodeConnector::new();
    let mut emitted = 0;
    assert!(
        reader
            .scan_with_callback(&ctx, &mut |_| {
                emitted += 1;
                Ok(())
            })
            .is_err()
    );
    assert_eq!(emitted, 0);
    assert!(reader.discover_source_files(&ctx).is_err());
}

#[test]
fn a_catalog_appearing_during_delivery_requires_rechecking_visibility() {
    let temp = tempfile::tempdir().unwrap();
    write_session(temp.path(), "aa", GOOD);
    write_session(temp.path(), "bb", GOOD);
    let ctx = ScanContext::with_roots(
        temp.path().into(),
        vec![ScanRoot::local(temp.path().into())],
        None,
    );
    let mut emitted = vec![];
    let err = McodeConnector::new()
        .scan_with_callback(&ctx, &mut |c| {
            emitted.push(c.external_id.unwrap());
            let sqlite = temp.path().join("v2/sqlite");
            fs::create_dir_all(&sqlite)?;
            fs::write(sqlite.join("runtime-state.sqlite"), b"new catalog")?;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(emitted, ["mvs_aa"]);
    assert!(format!("{err:#}").contains("MiniMax catalog changed"));
}

#[test]
fn mirrored_transport_cannot_detach_a_session_from_its_visibility_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let file = write_session(temp.path(), "aa", GOOD);
    let root = ScanRoot::local(file).with_mirrored_source_path("/remote/.minimax/v2/sessions");
    let ctx = ScanContext::with_roots(temp.path().into(), vec![root], None);
    assert!(McodeConnector::new().scan(&ctx).unwrap().is_empty());
    assert!(
        McodeConnector::new()
            .discover_source_files(&ctx)
            .unwrap()
            .is_empty()
    );
}
