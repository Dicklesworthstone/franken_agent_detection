//! Rotated Copilot CLI session journals, per microsoft/copilot-sdk
//! 31cbab508382e821b782b10c3d20f5442ea8da00, docs/features/session-persistence.md.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use franken_agent_detection::{
    Connector, CopilotCliConnector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use serde_json::{Value, json};

fn start(session: &str) -> Value {
    json!({"type":"session.start","data":{"sessionId":session,"context":{"cwd":"/project"}}})
}

fn link(previous: &str) -> Value {
    json!({"type":"session.journal_link","data":{"sessionId":"owner","version":1,"previousFile":previous}})
}

fn message(text: &str) -> Value {
    json!({"type":"user.message","data":{"content":text}})
}

fn checkpoint(mut value: Value) -> Value {
    value["checkpoint"] = json!(true);
    value
}

fn write(path: &Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        since,
    )
}

fn session(dir: &Path) -> PathBuf {
    let root = dir.join(".copilot/session-state/folder");
    fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn linked_archives_form_one_ordered_session_across_scan_entry_points() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path());
    let first = dir.join("events.2.jsonl");
    let second = dir.join("events.10.jsonl");
    let orphan = dir.join("events.9.jsonl");
    let head = dir.join("events.jsonl");
    write(&first, &[start("owner"), message("original")]);
    write(&orphan, &[start("owner"), message("discarded fork")]);
    write(
        &second,
        &[
            link("events.2.jsonl"),
            checkpoint(message("replayed original")),
            message("middle"),
        ],
    );
    write(
        &head,
        &[
            link("events.10.jsonl"),
            checkpoint(message("replayed middle")),
            message("latest"),
        ],
    );
    let connector = CopilotCliConnector::new();
    for path in [temp.path(), head.as_path(), first.as_path()] {
        let ctx = context(path, None);
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].source_path, head);
        assert_eq!(files[0].role, DiscoveredSourceRole::PrimarySessionLog);
        assert_eq!(files[1].source_path, second);
        assert_eq!(files[2].source_path, first);
        assert!(
            files[1..]
                .iter()
                .all(|f| f.role == DiscoveredSourceRole::MetadataSidecar
                    && f.required_for_reconstruction)
        );
        let mut receipts = Vec::new();
        let mut histories = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt| {
                        receipts.push(receipt.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    histories.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].required_sidecars, files[1..]);
        assert_eq!(histories.len(), 1);
        let history = &histories[0];
        assert_eq!(history.source_path, head);
        assert_eq!(history.external_id.as_deref(), Some("owner"));
        assert_eq!(history.workspace.as_deref(), Some(Path::new("/project")));
        assert_eq!(
            history
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            ["original", "middle", "latest"]
        );
    }
    assert!(connector.scan(&context(&orphan, None)).unwrap().is_empty());
    // Incremental selection includes a changed predecessor of an unchanged head.
    let epoch = SystemTime::UNIX_EPOCH;
    for path in [&first, &second, &head, &orphan] {
        fs::File::open(path)
            .unwrap()
            .set_modified(epoch + Duration::from_secs(10))
            .unwrap();
    }
    fs::File::open(&orphan)
        .unwrap()
        .set_modified(epoch + Duration::from_secs(30))
        .unwrap();
    assert!(
        connector
            .scan(&context(&dir, Some(20_000)))
            .unwrap()
            .is_empty()
    );
    fs::File::open(&first)
        .unwrap()
        .set_modified(epoch + Duration::from_secs(30))
        .unwrap();
    assert_eq!(
        connector.scan(&context(&dir, Some(20_000))).unwrap()[0]
            .messages
            .len(),
        3
    );
}

#[test]
fn deleted_predecessor_retains_only_real_suffix_and_checkpoint_identity() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path());
    let head = dir.join("events.jsonl");
    write(
        &dir.join("events.3.jsonl"),
        &[start("owner"), message("unreachable")],
    );
    write(
        &head,
        &[
            link("events.4.jsonl"),
            checkpoint(start("owner")),
            checkpoint(message("old replay")),
            message("surviving"),
        ],
    );
    let mut completed = 0;
    let mut count = 0;
    CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &context(&dir, None),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |c| {
                assert_eq!(c.source_path, head);
                assert_eq!(c.external_id.as_deref(), Some("owner"));
                assert_eq!(c.workspace.as_deref(), Some(Path::new("/project")));
                assert_eq!(c.messages.len(), 1);
                assert_eq!(c.messages[0].content, "surviving");
                count += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(completed, 0);
    let removed = dir.join("events.4.jsonl");
    let on_delete = context(&removed, Some(i64::MAX));
    let histories = CopilotCliConnector::new().scan(&on_delete).unwrap();
    assert_eq!(histories.len(), 1);
    assert_eq!(histories[0].messages[0].content, "surviving");
}

#[test]
fn invalid_chain_cannot_deliver_or_acknowledge_partial_history() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path());
    let archive = dir.join("events.1.jsonl");
    let head = dir.join("events.jsonl");
    let connector = CopilotCliConnector::new();
    for (predecessor, header) in [
        ("../events.1.jsonl", start("owner")),
        ("events.1.jsonl", link("events.1.jsonl")),
        ("events.1.jsonl", start("another session")),
    ] {
        write(&head, &[link(predecessor), message("latest")]);
        write(&archive, &[header, message("archived")]);
        let mut count = 0;
        assert!(
            connector
                .scan_with_callback(&context(&dir, None), &mut |_| {
                    count += 1;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(count, 0);
    }
    write(&head, &[link("events.1.jsonl"), message("latest")]);
    write(&archive, &[start("owner"), message("archived")]);
    let mut completed = 0;
    let result = connector.scan_with_source_boundaries(
        &context(&dir, None),
        &mut SourceScanHooks {
            should_scan_source: None,
            on_source_complete: Some(&mut |_| {
                completed += 1;
                Ok(())
            }),
        },
        &mut |_| {
            fs::write(&archive, b"changed after delivery")?;
            Ok(())
        },
    );
    assert!(result.is_err());
    assert_eq!(completed, 0);
}

#[test]
fn detached_heads_and_single_file_mirrors_do_not_reconnect_neighbor_archives() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path());
    let head = dir.join("events.jsonl");
    write(
        &dir.join("events.1.jsonl"),
        &[start("owner"), message("outside selected history")],
    );
    write(
        &head,
        &[
            checkpoint(start("owner")),
            checkpoint(message("old replay")),
            message("still present"),
        ],
    );
    let connector = CopilotCliConnector::new();
    let detached = connector.scan(&context(&dir, None)).unwrap();
    assert_eq!(detached.len(), 1);
    assert_eq!(detached[0].messages.len(), 1);
    assert_eq!(detached[0].messages[0].content, "still present");

    write(
        &head,
        &[
            link("events.1.jsonl"),
            checkpoint(start("owner")),
            message("copied"),
        ],
    );
    let root = ScanRoot::remote(dir.clone(), Origin::remote("host"), None)
        .with_mirrored_source_path("/home/me/.copilot/session-state/folder/events.jsonl");
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 1);
    let mut completed = 0;
    let mut copied = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |conversation| {
                copied.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, 0);
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].messages.len(), 1);
    assert_eq!(copied[0].messages[0].content, "copied");
}
