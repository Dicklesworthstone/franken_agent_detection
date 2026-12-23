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

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(root.into(), vec![ScanRoot::local(root.into())], None)
}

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
fn catalog_arrivals_during_the_only_or_last_delivery_require_retry() {
    for ids in [&["aa"][..], &["aa", "bb"][..]] {
        for filename in [
            "runtime-state.sqlite",
            "runtime-state.sqlite-wal",
            "runtime-state.sqlite-shm",
            "runtime-state.sqlite-journal",
        ] {
            let temp = tempfile::tempdir().unwrap();
            for id in ids {
                write_session(temp.path(), id, GOOD);
            }
            let expected: Vec<_> = ids.iter().map(|id| format!("mvs_{id}")).collect();
            let last = expected.last().unwrap();
            let mut emitted = Vec::new();
            let error = McodeConnector::new()
                .scan_with_callback(&context(temp.path()), &mut |conversation| {
                    let id = conversation.external_id.unwrap();
                    if &id == last {
                        let directory = temp.path().join("v2/sqlite");
                        fs::create_dir_all(&directory)?;
                        fs::write(directory.join(filename), b"new catalog generation")?;
                    }
                    emitted.push(id);
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(emitted, expected, "{filename}");
            assert!(
                format!("{error:#}").contains("MiniMax catalog changed"),
                "{filename}: {error:#}"
            );
        }
    }
}

#[test]
fn delivered_transcript_and_manifest_changes_retry_without_losing_healthy_siblings() {
    for filename in ["messages.jsonl", "manifest.json"] {
        for changed_id in ["aa", "bb"] {
            for remove in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let first = write_session(temp.path(), "aa", GOOD);
                let last = write_session(temp.path(), "bb", GOOD);
                let selected = if changed_id == "aa" { first } else { last };
                let target = selected.with_file_name(filename);
                let changed_id = format!("mvs_{changed_id}");
                let mut emitted = Vec::new();
                let error = McodeConnector::new()
                    .scan_with_callback(&context(temp.path()), &mut |conversation| {
                        let id = conversation.external_id.unwrap();
                        if id == changed_id {
                            if remove {
                                fs::remove_file(&target)?;
                            } else {
                                fs::write(&target, b"changed after delivery")?;
                            }
                        }
                        emitted.push(id);
                        Ok(())
                    })
                    .unwrap_err();
                assert_eq!(emitted, ["mvs_aa", "mvs_bb"]);
                assert!(format!("{error:#}").contains(target.to_str().unwrap()));
                if remove {
                    assert_eq!(
                        error.downcast_ref::<std::io::Error>().unwrap().kind(),
                        std::io::ErrorKind::NotFound
                    );
                } else {
                    assert!(format!("{error:#}").contains("retry required"));
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn same_size_and_mtime_replacements_after_delivery_keep_the_original_snapshot() {
    for filename in ["messages.jsonl", "manifest.json"] {
        let temp = tempfile::tempdir().unwrap();
        let path = write_session(temp.path(), "aa", GOOD);
        let target = path.with_file_name(filename);
        let before = fs::metadata(&target).unwrap();
        let contents = fs::read(&target).unwrap();
        let mut emitted = 0;
        let error = McodeConnector::new()
            .scan_with_callback(&context(temp.path()), &mut |_| {
                emitted += 1;
                fs::rename(&target, target.with_extension("retained"))?;
                fs::write(&target, &contents)?;
                fs::File::options()
                    .write(true)
                    .open(&target)?
                    .set_modified(before.modified()?)?;
                let after = fs::metadata(&target)?;
                assert_eq!(before.len(), after.len());
                assert_eq!(before.modified()?, after.modified()?);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(emitted, 1);
        assert!(format!("{error:#}").contains("retry required"));
        assert!(format!("{error:#}").contains(target.to_str().unwrap()));
    }
}

#[test]
fn consumer_error_wins_over_source_and_catalog_changes_during_delivery() {
    let temp = tempfile::tempdir().unwrap();
    write_session(temp.path(), "aa", GOOD);
    write_session(temp.path(), "bb", GOOD);
    let mut emitted = 0;
    let error = McodeConnector::new()
        .scan_with_callback(&context(temp.path()), &mut |conversation| {
            emitted += 1;
            fs::remove_file(conversation.source_path)?;
            let directory = temp.path().join("v2/sqlite");
            fs::create_dir_all(&directory)?;
            fs::write(directory.join("runtime-state.sqlite"), b"new catalog")?;
            Err(anyhow!("consumer cancelled during delivery"))
        })
        .unwrap_err();
    assert_eq!(emitted, 1);
    assert_eq!(error.to_string(), "consumer cancelled during delivery");
}

#[test]
fn empty_projection_still_rechecks_catalog_visibility() {
    let temp = tempfile::tempdir().unwrap();
    write_session(temp.path(), "aa", "");
    let directory = temp.path().join("v2/sqlite");
    let ctx = context(temp.path()).with_progress_tick(std::sync::Arc::new(move || {
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("runtime-state.sqlite"), b"new catalog").unwrap();
    }));
    let error = McodeConnector::new()
        .scan_with_callback(&ctx, &mut |_| panic!("empty transcript must not emit"))
        .unwrap_err();
    assert!(format!("{error:#}").contains("MiniMax catalog changed"));
}

#[cfg(feature = "mcode")]
#[test]
fn live_catalog_changes_after_the_last_delivery_require_retry() {
    use franken_agent_detection::connectors::sqlite_sync::Connection;

    for change in ["visibility", "wal"] {
        let temp = tempfile::tempdir().unwrap();
        write_session(temp.path(), "aa", GOOD);
        let path = temp.path().join("v2/sqlite/runtime-state.sqlite");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = Connection::open(path.to_str().unwrap()).unwrap();
        db.execute_batch(
            "CREATE TABLE local_runtime_sessions (
                session_id TEXT PRIMARY KEY, history_relative_dir TEXT, agent_name TEXT,
                parent_session_id TEXT, title TEXT, workspace_dir TEXT, project_workspace_dir TEXT,
                session_kind TEXT, archived INTEGER, visibility TEXT, created_at_ms INTEGER,
                updated_at_ms INTEGER, columnar_version INTEGER);
            CREATE TABLE local_runtime_message_rows (data_json TEXT);
            CREATE TABLE local_runtime_v2_schema_migrations (version INTEGER);
            CREATE TABLE local_runtime_token_usage (session_id TEXT, turn_id TEXT, model TEXT,
                input_tokens INTEGER, output_tokens INTEGER, cache_read_tokens INTEGER,
                cache_write_tokens INTEGER, reasoning_tokens INTEGER, cost_usd REAL);
            INSERT INTO local_runtime_sessions VALUES (
                'mvs_aa', NULL, NULL, NULL, 'Catalog title', NULL, NULL, 'task', 0,
                'visible', NULL, 1767225600000, 3);",
        )
        .unwrap();
        drop(db);
        let mut emitted = 0;
        let error = McodeConnector::new()
            .scan_with_callback(&context(temp.path()), &mut |conversation| {
                emitted += 1;
                assert_eq!(conversation.title.as_deref(), Some("Catalog title"));
                if change == "visibility" {
                    let writer = Connection::open(path.to_str().unwrap())?;
                    writer.execute(
                        "UPDATE local_runtime_sessions SET visibility = 'hidden' WHERE session_id = 'mvs_aa'",
                    )?;
                } else {
                    let wal = path.with_file_name("runtime-state.sqlite-wal");
                    fs::write(wal, b"new WAL after delivery")?;
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(emitted, 1, "{change}");
        assert!(
            format!("{error:#}").contains("retry"),
            "{change}: {error:#}"
        );
        if change == "visibility" {
            assert!(
                McodeConnector::new()
                    .scan(&context(temp.path()))
                    .unwrap()
                    .is_empty()
            );
        }
    }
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
