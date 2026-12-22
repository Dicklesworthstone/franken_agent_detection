//! Cline must retain input identity through the final consumer callback.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    ClineConnector, Connector, ScanContext, ScanRoot, SourceGroupHooks, UnreadSources,
};
use serde_json::{Value, json};

const EXTENSION: &str = ".config/Code/User/globalStorage/saoudrizwan.claude-dev";
const WARNING: &str = "Warning: this is a legacy conversation, which means tool names may have changed. Please use the most up-to-date tools you are aware of.";

fn write_json(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
}

fn write_ui(path: &Path, prompt: &str) {
    write_json(
        path,
        &json!([
            {"ts":1,"type":"say","say":"task","text":prompt},
            {"ts":2,"type":"say","say":"text","text":"Native UI reply"}
        ]),
    );
}

fn legacy(home: &Path, id: &str) -> (PathBuf, PathBuf) {
    let dir = home.join(EXTENSION).join("tasks").join(id);
    let primary = dir.join("ui_messages.json");
    write_ui(&primary, "Original UI prompt");
    (primary, dir.join("task_metadata.json"))
}

fn manifest(id: &str, migrated: bool) -> Value {
    json!({
        "version":1, "session_id":id, "source":"vscode",
        "cwd":"/remote/project", "metadata":{"migratedFromLegacyTask":migrated}
    })
}

fn sdk(home: &Path, id: &str, migrated: bool) -> (PathBuf, PathBuf) {
    let dir = home.join(".cline/data/sessions").join(id);
    let messages = dir.join(format!("{id}.messages.json"));
    let header = dir.join(format!("{id}.json"));
    write_json(
        &messages,
        &json!({
            "version":1, "agent":"lead", "sessionId":id,
            "origin":{"source":"vscode","sessionId":id},
            "messages":[
                {"id":"old","role":"user","content":"Old SDK context"},
                {"id":"boundary","role":"user","content":WARNING},
                {"id":"new","role":"assistant","content":"New SDK reply"}
            ]
        }),
    );
    write_json(&header, &manifest(id, migrated));
    (messages, header)
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(path.into(), vec![ScanRoot::local(path.into())], None)
}

#[cfg(unix)]
fn replace_same_bytes_and_mtime(path: &Path) {
    let original = fs::read(path).unwrap();
    let modified = fs::metadata(path).unwrap().modified().unwrap();
    let replacement = path.with_extension("replacement");
    fs::write(&replacement, original).unwrap();
    fs::File::open(&replacement)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::rename(replacement, path).unwrap();
}

#[cfg(unix)]
#[test]
fn final_callback_checks_native_identity_of_every_migration_input() {
    for input in 0..4 {
        let home = tempfile::tempdir().unwrap();
        let (messages, header) = sdk(home.path(), "migrated", true);
        let (ui, metadata) = legacy(home.path(), "migrated");
        write_json(&metadata, &json!({"title":"Old task"}));
        let target = [&messages, &header, &ui, &metadata][input];
        let before = fs::metadata(target).unwrap();
        let mut delivered = 0;
        let error = ClineConnector::new()
            .scan_with_callback(&context(home.path()), &mut |row| {
                delivered += 1;
                assert_eq!(row.source_path, messages);
                assert_eq!(row.messages[0].content, "Original UI prompt");
                replace_same_bytes_and_mtime(target);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, 1);
        assert!(format!("{error:#}").contains("changed during delivery"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        let after = fs::metadata(target).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        let retried = ClineConnector::new().scan(&context(home.path())).unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].source_path, messages);
    }
}

#[test]
fn migration_decisions_are_fenced_by_snapshots_taken_before_admission() {
    let home = tempfile::tempdir().unwrap();
    let (_, header) = sdk(home.path(), "task", true);
    legacy(home.path(), "task");
    let changed = Arc::new(AtomicBool::new(false));
    let once = Arc::clone(&changed);
    let altered = header.clone();
    let ctx = context(home.path()).with_progress_tick(Arc::new(move || {
        if !once.swap(true, Ordering::Relaxed) {
            write_json(&altered, &manifest("task", false));
        }
    }));
    let mut delivered = 0;
    let error = ClineConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            delivered += 1;
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, 0);
    assert!(format!("{error:#}").contains("changed before reading"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    // A fresh scan observes the new unpaired ownership decision.
    assert_eq!(
        ClineConnector::new().scan(&context(home.path())).unwrap().len(),
        2
    );
}

#[test]
fn a_mutating_sink_requires_retry_after_delivering_healthy_siblings() {
    let home = tempfile::tempdir().unwrap();
    let (first, metadata) = legacy(home.path(), "a-first");
    let (second, _) = legacy(home.path(), "z-second");
    let mut delivered = Vec::new();
    let error = ClineConnector::new()
        .scan_with_callback(&context(home.path()), &mut |row| {
            if row.source_path == first {
                write_json(&metadata, &json!({"title":"Late metadata"}));
            }
            delivered.push(row.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [first, second]);
    assert!(format!("{error:#}").contains("1 selected source"));
    assert!(format!("{error:#}").contains("changed during delivery"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
}

#[test]
fn preferred_native_history_is_rechecked_after_delivery_without_widening_exact_scopes() {
    for exact in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let (ui, _) = legacy(home.path(), "task");
        fs::remove_file(&ui).unwrap();
        let api = ui.with_file_name("api_conversation_history.json");
        write_json(&api, &json!([{"role":"user","content":"API prompt"}]));
        let selected = if exact { api.as_path() } else { home.path() };
        let ctx = context(selected);
        let mut delivered = 0;
        let result = ClineConnector::new().scan_with_callback(&ctx, &mut |row| {
            assert_eq!(row.source_path, api);
            delivered += 1;
            write_ui(&ui, "Preferred native UI");
            Ok(())
        });
        assert_eq!(delivered, 1);
        if exact {
            result.unwrap();
            let retried = ClineConnector::new().scan(&ctx).unwrap();
            assert_eq!(retried[0].source_path, api);
        } else {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains("preferred transcript changed"));
            let retried = ClineConnector::new().scan(&ctx).unwrap();
            assert_eq!(retried[0].source_path, ui);
        }
    }
}

#[test]
fn consumer_cancellation_wins_over_a_source_change_and_stops_later_ticks() {
    let home = tempfile::tempdir().unwrap();
    let (first, metadata) = legacy(home.path(), "a-first");
    legacy(home.path(), "z-later");
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(home.path()).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let error = ClineConnector::new()
        .scan_with_callback(&ctx, &mut |row| {
            assert_eq!(row.source_path, first);
            write_json(&metadata, &json!({"title":"Changed by failed sink"}));
            anyhow::bail!("consumer cancelled Cline")
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "consumer cancelled Cline");
    assert_eq!(ticks.load(Ordering::Relaxed), 1);
}

#[test]
fn native_timestamp_precision_is_checked_even_within_one_display_millisecond() {
    let home = tempfile::tempdir().unwrap();
    let (primary, _) = legacy(home.path(), "task");
    let before = UNIX_EPOCH + Duration::new(100, 100_000);
    let after = UNIX_EPOCH + Duration::new(100, 200_000);
    fs::File::options()
        .write(true)
        .open(&primary)
        .unwrap()
        .set_modified(before)
        .unwrap();
    let error = ClineConnector::new()
        .scan_with_callback(&context(&primary), &mut |_| {
            fs::File::options()
                .write(true)
                .open(&primary)?
                .set_modified(after)?;
            Ok(())
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("changed during delivery"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert_eq!(
        before.duration_since(UNIX_EPOCH).unwrap().as_millis(),
        after.duration_since(UNIX_EPOCH).unwrap().as_millis()
    );
}

#[test]
fn private_lifecycle_checks_do_not_advertise_durable_source_group_receipts() {
    let home = tempfile::tempdir().unwrap();
    sdk(home.path(), "task", true);
    legacy(home.path(), "task");
    let connector = ClineConnector::new();
    assert!(!connector.supports_source_groups());
    assert!(!connector.supports_source_boundaries());
    let mut delivered = 0;
    connector
        .scan_with_source_groups(
            &context(home.path()),
            &mut SourceGroupHooks {
                should_scan_group: Some(&mut |_| panic!("unsupported resume predicate")),
                on_group_complete: Some(&mut |_, _| panic!("unsupported completion receipt")),
            },
            &mut |row| {
                delivered += 1;
                assert_eq!(row.metadata["legacy_merge"], "ui_history");
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 1);
}

#[test]
fn unchanged_ambiguous_peers_do_not_broaden_incremental_emission() {
    let home = tempfile::tempdir().unwrap();
    let (first, first_header) = sdk(home.path(), "same-id", true);
    let (second, second_header) = sdk(&home.path().join("copy"), "same-id", true);
    for path in [&first, &first_header, &second, &second_header] {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(100))
            .unwrap();
    }
    fs::File::options()
        .write(true)
        .open(&first_header)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(300))
        .unwrap();
    let ctx = ScanContext::with_roots(
        home.path().into(),
        vec![ScanRoot::local(first.clone()), ScanRoot::local(second)],
        Some(200_000),
    );
    let rows = ClineConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_path, first);
    let discovered = ClineConnector::new().discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 2);
    assert!(discovered.iter().all(|file| {
        file.source_path == first || file.source_path == first_header
    }));
}
