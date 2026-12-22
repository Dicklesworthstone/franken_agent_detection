//! A native conversation is complete only for the source generation it read.
#![cfg(feature = "grok-sqlite")]

#[path = "support/grok_agent_host_fixture.rs"]
mod fixture;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{
    Connector, GrokConnector, ScanContext, ScanRoot, SourceScanHooks, UnreadSources,
};
use frankensqlite::compat::RowExt;
use serde_json::json;

fn context(home: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(home.to_path_buf())],
        None,
    )
}

#[test]
#[cfg(unix)]
fn same_size_database_replacement_after_selection_retries_and_streams_healthy_siblings() {
    let home = tempfile::tempdir().unwrap();
    let selected = fixture::create(home.path(), fixture::SESSION, "Replaced source");
    fixture::create(home.path(), fixture::OTHER, "Healthy source");
    let database = selected.join("session.sqlite");
    let before = fs::metadata(&database).unwrap();
    let replacement = selected.join("replacement.sqlite");
    fs::copy(&database, &replacement).unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    assert_eq!(fs::metadata(&replacement).unwrap().len(), before.len());
    let changed = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&changed);
    let ctx = context(home.path()).with_progress_tick(Arc::new(move || {
        if !observed.swap(true, Ordering::SeqCst) {
            fs::rename(&replacement, &database).unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = GrokConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(changed.load(Ordering::SeqCst));
    assert_eq!(delivered, [fixture::OTHER]);
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
}

#[test]
#[cfg(unix)]
fn earlier_delivery_cannot_replace_a_later_selected_database_unnoticed() {
    let home = tempfile::tempdir().unwrap();
    fixture::create(home.path(), fixture::SESSION, "Earlier healthy source");
    let later = fixture::create(home.path(), fixture::OTHER, "Later replaced source");
    let third = "00000000-1111-4222-8333-666666666666";
    fixture::create(home.path(), third, "Final healthy source");
    let database = later.join("session.sqlite");
    let replacement = later.join("replacement.sqlite");
    let before = fs::metadata(&database).unwrap();
    fs::copy(&database, &replacement).unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
    assert_eq!(fs::metadata(&replacement).unwrap().len(), before.len());
    let mut delivered = Vec::new();
    let error = GrokConnector::new()
        .scan_with_callback(&context(home.path()), &mut |conversation| {
            if conversation.external_id.as_deref() == Some(fixture::SESSION) {
                fs::rename(&replacement, &database).unwrap();
            }
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [fixture::SESSION, third]);
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains(fixture::OTHER), "{diagnostic}");
    assert!(diagnostic.contains("retry required"), "{diagnostic}");
    assert_eq!(
        GrokConnector::new()
            .scan(&context(home.path()))
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn sidecar_arrival_after_selection_prevents_partial_delivery() {
    for sidecar in ["session.sqlite-wal", "session.sqlite-journal"] {
        let home = tempfile::tempdir().unwrap();
        let selected = fixture::create(home.path(), fixture::SESSION, "Changing source");
        fixture::create(home.path(), fixture::OTHER, "Healthy source");
        let path = selected.join(sidecar);
        assert!(!path.exists());
        let changed = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&changed);
        let ctx = context(home.path()).with_progress_tick(Arc::new(move || {
            if !observed.swap(true, Ordering::SeqCst) {
                fs::write(&path, []).unwrap();
            }
        }));
        let mut delivered = Vec::new();
        let error = GrokConnector::new()
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert!(changed.load(Ordering::SeqCst));
        assert_eq!(delivered, [fixture::OTHER]);
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains(sidecar), "{diagnostic}");
        assert!(
            diagnostic.contains("appeared during scanning"),
            "{diagnostic}"
        );
    }
}

#[test]
fn database_removal_during_delivery_requires_retry_without_a_completion_receipt() {
    let home = tempfile::tempdir().unwrap();
    let selected = fixture::create(home.path(), fixture::SESSION, "Removed source");
    fixture::create(home.path(), fixture::OTHER, "Healthy source");
    let connector = GrokConnector::new();
    assert!(!connector.supports_source_boundaries());
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_source_boundaries(
            &context(home.path()),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    panic!("native stores cannot use partial receipts")
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("changed stores cannot be marked complete")
                }),
            },
            &mut |conversation| {
                if conversation.external_id.as_deref() == Some(fixture::SESSION) {
                    fs::remove_file(selected.join("session.sqlite")).unwrap();
                }
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, [fixture::SESSION, fixture::OTHER]);
    assert!(format!("{error:#}").contains("session.sqlite"));
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn wal_commit_during_delivery_requires_retry_and_still_streams_healthy_siblings() {
    let home = tempfile::tempdir().unwrap();
    let selected = fixture::create(home.path(), fixture::SESSION, "WAL source");
    fixture::create(home.path(), fixture::OTHER, "Healthy source");
    let writer = Connection::open(selected.join("session.sqlite").to_str().unwrap()).unwrap();
    let mode: String = writer
        .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    fixture::put_item(
        &writer,
        "agentHost:listingProjection",
        &json!({"title":"Before"}),
    );
    let wal = selected.join("session.sqlite-wal");
    assert!(wal.is_file());
    let mut delivered = Vec::new();
    let error = GrokConnector::new()
        .scan_with_callback(&context(home.path()), &mut |conversation| {
            if conversation.external_id.as_deref() == Some(fixture::SESSION) {
                fixture::replace_messages(
                    &writer,
                    fixture::SESSION,
                    &[
                        json!({"role":"user", "content":"Committed during delivery"}),
                        json!({"role":"assistant", "content":"A later answer"}),
                    ],
                );
            }
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [fixture::SESSION, fixture::OTHER]);
    let diagnostic = format!("{error:#}");
    assert!(diagnostic.contains("session.sqlite-wal"), "{diagnostic}");
    assert!(diagnostic.contains("retry required"), "{diagnostic}");
    let retried = GrokConnector::new().scan(&context(home.path())).unwrap();
    assert_eq!(retried[0].messages[0].content, "Committed during delivery");
    assert_eq!(retried[0].messages[1].content, "A later answer");
}

#[test]
fn wrong_wire_types_in_the_ordered_context_are_not_silently_discarded() {
    for invalid in [
        vec![8, 1],
        vec![9, 0, 0, 0, 0, 0, 0, 0, 0],
        vec![13, 0, 0, 0, 0],
    ] {
        let home = tempfile::tempdir().unwrap();
        let selected = fixture::create(home.path(), fixture::SESSION, "Malformed context");
        fixture::create(home.path(), fixture::OTHER, "Healthy context");
        let db = Connection::open(selected.join("session.sqlite").to_str().unwrap()).unwrap();
        let message = fixture::insert_blob(
            &db,
            json!({"role":"assistant", "content":"Must not be partially delivered"})
                .to_string()
                .as_bytes(),
        );
        let mut root = fixture::field(1, &message);
        root.extend(invalid);
        let root_id = fixture::hex(&fixture::insert_blob(&db, &root));
        fixture::put_item(
            &db,
            "agentHost:sessionManifest",
            &json!({"sessionId":fixture::SESSION,"latestRootBlobIdHex":root_id}),
        );
        drop(db);
        let mut delivered = Vec::new();
        let error = GrokConnector::new()
            .scan_with_callback(&context(home.path()), &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, [fixture::OTHER]);
        assert!(format!("{error:#}").contains("invalid protobuf reference type for field 1"));
    }
}
