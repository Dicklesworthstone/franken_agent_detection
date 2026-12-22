//! A durable JSONL source includes committed agent documents, not just main.jsonl.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, Origin, PiDurableConnector, ScanContext, ScanRoot,
    SourceScanHooks, UnreadSources,
};
use serde_json::{Value, json};

const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;
const EXCLUSION_CHILD: &str = "FAD_DURABLE_EXCLUSION_SOURCE";

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::from("/unselected-cass-state"),
        vec![ScanRoot::local(path.to_owned())],
        since,
    )
}

fn append(path: &Path, record: &Value) {
    writeln!(
        fs::OpenOptions::new().append(true).open(path).unwrap(),
        "{record}"
    )
    .unwrap();
}

fn document(path: &Path, workspace: &str) {
    let record = json!({
        "format": 1, "type": "record", "seq": 1, "ordinal": 0,
        "payload": {"type": "document", "id": 2,
            "content": {"version": 1, "kind": "base", "value": {
                "cwd": workspace, "model": {"provider": "fixture", "modelId": "model"},
                "instructions": "PRIVATE_INSTRUCTIONS_NOT_INDEXED"
            }}}
    });
    fs::write(path, format!("{record}\n")).unwrap();
}

fn store(directory: &Path) -> (PathBuf, PathBuf) {
    fs::create_dir_all(directory).unwrap();
    let main = directory.join("main.jsonl");
    let doc = directory.join("doc-2.jsonl");
    let marker = json!({"format": 1, "type": "commit", "seq": 1, "writes": [
        {"type": "conversation", "value": {"id": 1}},
        {"type": "document.create", "ordinal": 0, "record": {
            "id": 2, "kind": "pi.agent", "scope": {"kind": "conversation", "conversationId": 1}
        }},
        {"type": "entry", "value": {"id": 10, "conversationId": 1, "kind": "pi.user",
            "model": [{"role": "user", "content": "durable question", "timestamp": OLD}]}}
    ]});
    fs::write(&main, format!("{marker}\n")).unwrap();
    document(&doc, "/remote/original");
    (main, doc)
}

#[cfg(unix)]
#[test]
fn backdated_local_archives_refresh_jsonl_and_sqlite_discovery() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    modified(&main, OLD);
    modified(&doc, OLD);
    let named = |path: &Path| {
        let mut ctx = context(path, Some(SINCE));
        ctx.scan_roots[0].origin.source_id = "backup".into();
        ctx
    };
    let connector = PiDurableConnector::new();
    assert!(
        connector
            .scan(&context(&main, Some(SINCE)))
            .unwrap()
            .is_empty()
    );
    let conversation = connector.scan(&named(&main)).unwrap().remove(0);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/remote/original"))
    );
    assert_eq!(conversation.messages[0].content, "durable question");

    // SQLite discovery consults filesystem metadata before schema admission.
    let db = temp.path().join("session.sqlite");
    let wal = temp.path().join("session.sqlite-wal");
    fs::write(&db, b"database").unwrap();
    fs::write(&wal, b"wal").unwrap();
    modified(&db, OLD);
    modified(&wal, OLD);
    assert!(
        connector
            .discover_source_files(&context(&db, Some(SINCE)))
            .unwrap()
            .is_empty()
    );
    let sources = connector.discover_source_files(&named(&db)).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].source_path, db);
    assert_eq!(sources[1].source_path, wal);
    assert!(
        sources
            .iter()
            .all(|source| source.modified_at_ms == Some(i64::try_from(OLD).unwrap()))
    );
}

#[test]
fn discovery_includes_only_committed_active_agent_documents() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    append(
        &main,
        &json!({"format": 1, "type": "commit", "seq": 2, "writes": [
            {"type": "document.create", "ordinal": 0, "record": {
                "id": 3, "kind": "pi.agent", "scope": {"kind": "conversation", "conversationId": 1}}},
            {"type": "document.retire", "id": 3},
            {"type": "document.create", "ordinal": 1, "record": {
                "id": 4, "kind": "private.application", "scope": {"kind": "conversation", "conversationId": 1}}}
        ]}),
    );
    for name in ["doc-3.jsonl", "doc-4.jsonl", "doc-99.jsonl", "task-1.jsonl"] {
        fs::write(temp.path().join(name), "PRIVATE_APPLICATION_STATE").unwrap();
    }
    let connector = PiDurableConnector::new();
    let sources = connector
        .discover_source_files(&context(&main, None))
        .unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].source_path, main);
    assert_eq!(sources[1].source_path, doc);
    assert_eq!(sources[1].role, DiscoveredSourceRole::MetadataSidecar);
    assert!(sources[1].required_for_reconstruction);
    let conversation = connector.scan(&context(&main, None)).unwrap().remove(0);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/remote/original"))
    );
    assert!(
        !serde_json::to_string(&conversation)
            .unwrap()
            .contains("PRIVATE_")
    );
}

#[test]
fn sidecar_only_repairs_refresh_complete_history_with_an_unchanged_primary() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    modified(&main, OLD);
    modified(&doc, OLD);
    let ctx = context(temp.path(), Some(SINCE));
    let connector = PiDurableConnector::new();
    assert!(connector.scan(&ctx).unwrap().is_empty());
    document(&doc, "/remote/repaired");
    modified(&doc, NEW);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "durable question");
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/remote/repaired"))
    );
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
}

#[test]
fn exact_document_create_update_and_delete_events_stay_with_their_owner() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(&temp.path().join("selected"));
    store(&temp.path().join("unselected"));
    modified(&main, OLD);
    let connector = PiDurableConnector::new();
    for workspace in [
        Some("/copy/first"),
        Some("/copy/repaired"),
        None,
        Some("/copy/restored"),
    ] {
        if let Some(workspace) = workspace {
            document(&doc, workspace);
            modified(&doc, OLD);
        } else {
            fs::remove_file(&doc).unwrap();
        }
        for ctx in [
            context(&doc, Some(SINCE)),
            ScanContext::local_default(doc.clone(), Some(SINCE)),
        ] {
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, main);
            assert_eq!(
                conversations[0].workspace.as_deref(),
                workspace.map(Path::new)
            );
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources[0].source_path, main);
            assert_eq!(sources.len(), if workspace.is_some() { 2 } else { 1 });
        }
    }
}

#[test]
fn overlapping_roots_keep_specific_document_event_provenance_and_rewrites() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    let origin = Origin::remote_with_host("selected-host", "selected.example");
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![
            ScanRoot::local(temp.path().to_owned()).with_rewrite("/remote", "/wrong"),
            ScanRoot::remote(doc.clone(), origin.clone(), None)
                .with_rewrite("/remote", "/selected"),
        ],
        None,
    );
    let connector = PiDurableConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(
        sources
            .iter()
            .all(|source| source.scan_root == doc && source.origin == origin)
    );
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, main);
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/selected/original"))
    );
}

#[cfg(not(feature = "pi-durable"))]
#[test]
fn receipts_include_committed_documents_and_never_certify_partial_stores() {
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    let connector = PiDurableConnector::new();
    assert!(connector.supports_source_boundaries());
    let mut completions = Vec::new();
    connector
        .scan_with_source_boundaries(
            &context(&main, None),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completions.push(receipt.clone());
                    Ok(())
                }),
            },
            &mut |_| Ok(()),
        )
        .unwrap();
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].required_sidecars.len(), 1);
    assert_eq!(completions[0].required_sidecars[0].source_path, doc);

    for damage in [
        "torn primary",
        "corrupt marker",
        "missing document",
        "torn document",
        "missing latest base",
    ] {
        let (main, doc) = store(temp.path());
        match damage {
            "torn primary" => write!(
                fs::OpenOptions::new().append(true).open(&main).unwrap(),
                "{{\"format\":1"
            )
            .unwrap(),
            "corrupt marker" => writeln!(
                fs::OpenOptions::new().append(true).open(&main).unwrap(),
                "not a marker"
            )
            .unwrap(),
            "missing document" => fs::remove_file(&doc).unwrap(),
            "torn document" => {
                let content = fs::read_to_string(&doc).unwrap();
                fs::write(&doc, content.trim_end()).unwrap();
            }
            "missing latest base" => append(
                &main,
                &json!({"format":1,"type":"commit","seq":2,
                "writes":[{"type":"document.change","id":2,"ordinal":0}]}),
            ),
            _ => unreachable!(),
        }
        let mut delivered = 0;
        connector
            .scan_with_source_boundaries(
                &context(&main, None),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        panic!("partial {damage} cannot authorize a receipt")
                    }),
                },
                &mut |_| {
                    delivered += 1;
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            delivered, 1,
            "the committed transcript prefix stays available: {damage}"
        );
        assert!(
            !connector
                .store_diagnostics(&context(&main, None))
                .is_empty()
        );
    }
}

#[test]
fn admission_changes_and_document_read_errors_report_after_healthy_stores() {
    let temp = tempfile::tempdir().unwrap();
    let (broken_main, broken_doc) = store(&temp.path().join("a-broken"));
    let (healthy_main, _) = store(&temp.path().join("b-healthy"));
    let changed = Arc::new(AtomicBool::new(false));
    let ctx = context(temp.path(), None).with_progress_tick(Arc::new({
        let changed = Arc::clone(&changed);
        let broken_main = broken_main.clone();
        move || {
            if !changed.swap(true, Ordering::SeqCst) {
                fs::OpenOptions::new()
                    .append(true)
                    .open(&broken_main)
                    .unwrap()
                    .write_all(b" ")
                    .unwrap();
            }
        }
    }));
    let connector = PiDurableConnector::new();
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [healthy_main.clone()]);
    assert!(format!("{error:#}").contains("changed before reading"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));

    store(broken_main.parent().unwrap());
    fs::write(&broken_doc, b"\xffinvalid UTF-8").unwrap();
    delivered.clear();
    let error = connector
        .scan_with_callback(&context(temp.path(), None), &mut |conversation| {
            delivered.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [healthy_main]);
    assert!(error.downcast_ref::<std::io::Error>().is_some());
    assert!(format!("{error:#}").contains("doc-2.jsonl"));
    let mut callbacks = 0;
    let error = connector
        .scan_with_callback(&context(temp.path(), None), &mut |_| {
            callbacks += 1;
            anyhow::bail!("consumer cancelled")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(error.to_string(), "consumer cancelled");
}

#[test]
fn excluded_documents_are_never_read_or_discovered() {
    if let Some(main) = std::env::var_os(EXCLUSION_CHILD) {
        let main = PathBuf::from(main);
        let connector = PiDurableConnector::new();
        let ctx = context(&main, None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        let conversation = connector.scan(&ctx).unwrap().remove(0);
        assert!(conversation.workspace.is_none());
        assert_eq!(
            conversation.metadata["store_notes"][0]["code"],
            "excluded_document"
        );
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        panic!("excluded reconstruction data cannot certify a receipt")
                    }),
                },
                &mut |_| Ok(()),
            )
            .unwrap();
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let (main, doc) = store(temp.path());
    fs::write(&doc, b"\xffPRIVATE_EXCLUDED_DOCUMENT").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "excluded_documents_are_never_read_or_discovered",
            "--nocapture",
        ])
        .env(EXCLUSION_CHILD, &main)
        .env("CASS_EXCLUDE_PATHS", &doc)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(feature = "pi-durable")]
#[test]
fn sqlite_enabled_builds_ignore_incomplete_resume_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let (main, _) = store(temp.path());
    let connector = PiDurableConnector::new();
    assert!(!connector.supports_source_boundaries());
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &context(&main, None),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("a future WAL cannot be certified by a database-only receipt")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("SQLite-capable scans use the streaming fallback")
                }),
            },
            &mut |_| {
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 1);
}

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = database.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

#[test]
fn sqlite_wal_events_select_the_complete_bundle_including_deleted_events() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("selected/session.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    // Discovery must preserve source artifacts before attempting schema admission.
    fs::write(&database, b"unparsed SQLite source").unwrap();
    let wal = sidecar(&database, "-wal");
    let shm = sidecar(&database, "-shm");
    fs::write(&wal, b"unparsed committed WAL bytes").unwrap();
    fs::write(&shm, b"unparsed shared memory").unwrap();
    modified(&database, OLD);
    modified(&wal, OLD);
    modified(&shm, OLD);
    let connector = PiDurableConnector::new();
    assert!(
        connector
            .discover_source_files(&context(&database, Some(SINCE)))
            .unwrap()
            .is_empty()
    );
    modified(&wal, NEW);
    let sources = connector
        .discover_source_files(&context(&wal, Some(SINCE)))
        .unwrap();
    assert_eq!(sources.len(), 3);
    assert_eq!(sources[0].source_path, database);
    assert!(sources.iter().all(|source| source.scan_root == wal));
    assert!(
        sources
            .iter()
            .any(|source| source.source_path == wal && source.required_for_reconstruction)
    );
    assert!(
        sources
            .iter()
            .any(|source| source.source_path == shm && !source.required_for_reconstruction)
    );
    fs::remove_file(&wal).unwrap();
    for ctx in [
        context(&wal, Some(SINCE)),
        ScanContext::local_default(wal.clone(), Some(SINCE)),
    ] {
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].source_path, database);
        assert!(sources.iter().all(|source| source.scan_root == wal));
    }
    assert!(
        connector
            .discover_source_files(&context(&temp.path().join("other.sqlite-wal"), None))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn sqlite_sidecar_exclusions_cover_the_database_before_sidecars_exist() {
    const CHILD: &str = "FAD_DURABLE_SQLITE_EXCLUSION_SOURCE";
    if let Some(database) = std::env::var_os(CHILD) {
        let connector = PiDurableConnector::new();
        let ctx = context(Path::new(&database), None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.store_diagnostics(&ctx).is_empty());
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("session.sqlite");
    fs::write(&database, b"must not be read").unwrap();
    for suffix in ["-wal", "-shm"] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sqlite_sidecar_exclusions_cover_the_database_before_sidecars_exist",
                "--nocapture",
            ])
            .env(CHILD, &database)
            .env("CASS_EXCLUDE_PATHS", sidecar(&database, suffix))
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

#[cfg(unix)]
fn replace_preserving_fingerprint(path: &Path, original: &str, replacement: &str) {
    use std::os::unix::fs::MetadataExt;

    let before = fs::metadata(path).unwrap();
    let content = fs::read_to_string(path).unwrap();
    assert!(content.contains(original));
    let content = content.replacen(original, replacement, 1);
    assert_eq!(content.len() as u64, before.len());
    let staged = path.with_extension("replacement");
    fs::write(&staged, content).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&staged)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    // The new inode is allocated while the original still exists, so this
    // proves replacement independently of clock resolution or scheduler timing.
    fs::rename(staged, path).unwrap();
    let after = fs::metadata(path).unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_ne!(after.ino(), before.ino());
}

#[cfg(unix)]
#[test]
fn primary_replacement_during_progress_retries_without_blocking_healthy_stores() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _) = store(&temp.path().join("a-selected"));
    let (healthy, _) = store(&temp.path().join("b-healthy"));
    let changed = AtomicBool::new(false);
    let ctx = context(temp.path(), None).with_progress_tick(Arc::new({
        let selected = selected.clone();
        move || {
            if !changed.swap(true, Ordering::SeqCst) {
                replace_preserving_fingerprint(&selected, "durable question", "mutated question");
            }
        }
    }));
    let connector = PiDurableConnector::new();
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    let error = connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, [healthy.clone()]);
    assert!(format!("{error:#}").contains("changed before reading"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert!(error.downcast_ref::<std::io::Error>().is_some());
    assert!(!completed.contains(&selected));
    if connector.supports_source_boundaries() {
        assert_eq!(completed, [healthy]);
    }
}

#[cfg(all(unix, not(feature = "pi-durable")))]
#[test]
fn primary_replacement_in_admission_hook_retries_but_explicit_skips_stay_skipped() {
    let temp = tempfile::tempdir().unwrap();
    let (selected, _) = store(&temp.path().join("a-selected"));
    let (healthy, _) = store(&temp.path().join("b-healthy"));
    let connector = PiDurableConnector::new();
    let mut delivered = Vec::new();
    let mut completed = Vec::new();
    let error = connector
        .scan_with_source_boundaries(
            &context(temp.path(), None),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source| {
                    if source.source_path == selected {
                        replace_preserving_fingerprint(
                            &selected,
                            "durable question",
                            "mutated question",
                        );
                    }
                    true
                }),
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, [healthy.clone()]);
    assert_eq!(completed, [healthy]);
    assert!(format!("{error:#}").contains("changed before reading"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert!(error.downcast_ref::<std::io::Error>().is_some());

    let ctx = context(&selected, None).with_progress_tick(Arc::new(|| {
        panic!("a skipped source must not tick or parse")
    }));
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    replace_preserving_fingerprint(
                        &selected,
                        "mutated question",
                        "durable question",
                    );
                    false
                }),
                on_source_complete: Some(&mut |_| panic!("skipped source must not complete")),
            },
            &mut |_| panic!("skipped source must not emit"),
        )
        .unwrap();
}

#[cfg(unix)]
#[test]
fn replaced_primary_and_documents_cannot_complete_after_delivery() {
    for replace_document in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (selected, document) = store(&temp.path().join("a-selected"));
        let (healthy, _) = store(&temp.path().join("b-healthy"));
        let connector = PiDurableConnector::new();
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = connector
            .scan_with_source_boundaries(
                &context(temp.path(), None),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt| {
                        completed.push(receipt.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    if conversation.source_path == selected {
                        if replace_document {
                            replace_preserving_fingerprint(
                                &document,
                                "/remote/original",
                                "/remote/replaced",
                            );
                        } else {
                            replace_preserving_fingerprint(
                                &selected,
                                "durable question",
                                "mutated question",
                            );
                        }
                    }
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, [selected.clone(), healthy.clone()]);
        assert!(format!("{error:#}").contains("changed during delivery"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        assert!(error.downcast_ref::<std::io::Error>().is_some());
        assert!(!completed.contains(&selected));
        if connector.supports_source_boundaries() {
            assert_eq!(completed, [healthy]);
        }
    }
}

#[test]
fn byte_damage_in_a_later_commit_preserves_the_last_committed_history() {
    let temp = tempfile::tempdir().unwrap();
    let connector = PiDurableConnector::new();
    for (tail, diagnostic) in [
        (
            &b"{\"format\":1,\"text\":\"\xe2\x82"[..],
            "torn_final_marker",
        ),
        (&b"\xff\n"[..], "corrupt_marker"),
    ] {
        let (main, doc) = store(temp.path());
        fs::OpenOptions::new()
            .append(true)
            .open(&main)
            .unwrap()
            .write_all(tail)
            .unwrap();
        // The component can also be interrupted in the middle of writing a
        // metadata record. Only the confirmed, newline-terminated base counts.
        fs::OpenOptions::new()
            .append(true)
            .open(&doc)
            .unwrap()
            .write_all(b"{\"text\":\"\xe2")
            .unwrap();
        if diagnostic == "corrupt_marker" {
            append(
                &main,
                &json!({"type":"commit","format":1,"seq":3,"writes":[
                    {"type":"entry","value":{"id":11,"conversationId":1,"kind":"pi.user","model":[
                        {"role":"user","content":"after corruption","timestamp":NEW}]}}
                ]}),
            );
        }
        let ctx = context(&main, None);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
        let mut delivered = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        panic!("a damaged main log cannot authorize a receipt")
                    }),
                },
                &mut |c| {
                    delivered.push(c);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].messages.len(), 1);
        assert_eq!(delivered[0].messages[0].content, "durable question");
        assert_eq!(
            delivered[0].workspace.as_deref(),
            Some(Path::new("/remote/original"))
        );
        let diagnostics = connector.store_diagnostics(&ctx);
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, diagnostic);
    }
}

#[test]
fn discovery_admits_large_first_commits_and_replays_their_full_text() {
    let temp = tempfile::tempdir().unwrap();
    let (main, _) = store(temp.path());
    let large_prompt = "long prompt ".repeat(100_000);
    let mut marker: Value = serde_json::from_slice(&fs::read(&main).unwrap()).unwrap();
    marker["writes"][2]["value"]["model"][0]["content"] = json!(large_prompt);
    fs::write(&main, format!("\u{feff}\n{marker}\r\n")).unwrap();
    let connector = PiDurableConnector::new();
    for selection in [temp.path(), main.as_path()] {
        let ctx = context(selection, None);
        assert_eq!(
            connector.discover_source_files(&ctx).unwrap()[0].source_path,
            main
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages[0].content, large_prompt);
    }
}

#[test]
fn invalid_transactions_never_publish_part_of_a_batch_or_a_later_commit() {
    let temp = tempfile::tempdir().unwrap();
    let connector = PiDurableConnector::new();
    let entry = json!({"type":"entry","value":{"id":11,"conversationId":1,"kind":"pi.user",
        "model":[{"role":"user","content":"uncommitted","timestamp":NEW}]}});
    for invalid in [
        json!({"format":1,"type":"commit","seq":1,"writes":[entry]}),
        json!({"format":1,"type":"commit","seq":2,"writes":[entry,
            {"type":"document.change","id":2,"ordinal":-1}]}),
        json!({"type":"commit","seq":2,"writes":[entry]}),
    ] {
        let (main, _) = store(temp.path());
        append(&main, &invalid);
        append(
            &main,
            &json!({"format":1,"type":"commit","seq":4,"writes":[entry]}),
        );
        let ctx = context(&main, None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "durable question");
        assert_eq!(connector.store_diagnostics(&ctx)[0].code, "corrupt_marker");
    }
    let (main, _) = store(temp.path());
    append(
        &main,
        &json!({"format":1,"type":"commit","seq":4,"writes":[entry]}),
    );
    let ctx = context(&main, None);
    assert_eq!(connector.scan(&ctx).unwrap()[0].messages.len(), 2);
    assert!(connector.store_diagnostics(&ctx).is_empty());
}
