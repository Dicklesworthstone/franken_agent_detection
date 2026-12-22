//! Multiple selected T3 stores must preserve healthy histories and source ownership.
#![cfg(feature = "t3code")]

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{Connector, ScanContext, ScanRoot, T3CodeConnector};
use tempfile::tempdir;

#[path = "support/settled_sqlite.rs"]
mod settled_sqlite;

const V1: &str = include_str!("../fixtures/t3code/v1.sql");

fn create_store(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(V1).unwrap();
    settled_sqlite::settle(db, path);
}

fn context(roots: Vec<ScanRoot>, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), roots, since)
}

fn wal(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-wal");
    name.into()
}

fn set_old(path: &Path) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1))
        .unwrap();
}

#[test]
fn corrupt_stores_report_failure_after_healthy_histories_stream() {
    let tmp = tempdir().unwrap();
    let first = tmp.path().join("first/state.sqlite");
    let second = tmp.path().join("second/state.sqlite");
    let healthy = tmp.path().join("healthy/state.sqlite");
    for path in [&first, &second] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"not a SQLite database").unwrap();
    }
    create_store(&healthy);
    let ctx = context(
        [&first, &second, &healthy]
            .into_iter()
            .map(|path| ScanRoot::local(path.clone()))
            .collect(),
        None,
    );
    let connector = T3CodeConnector::new();
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].source_path, healthy);
    assert_eq!(delivered[0].messages[1].content, "Legacy answer 世界");
    let error = format!("{error:#}");
    assert!(error.contains("2 source(s)"), "{error}");
    assert!(error.contains(first.to_str().unwrap()), "{error}");
    assert!(connector.scan(&ctx).is_err());
}

#[test]
fn consumer_failure_takes_precedence_over_a_deferred_store_failure() {
    let tmp = tempdir().unwrap();
    let bad = tmp.path().join("bad/state.sqlite");
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, b"not a SQLite database").unwrap();
    let first = tmp.path().join("first/state.sqlite");
    let second = tmp.path().join("second/state.sqlite");
    create_store(&first);
    create_store(&second);
    let ctx = context(
        [bad, first, second]
            .into_iter()
            .map(ScanRoot::local)
            .collect(),
        None,
    );
    let mut callbacks = 0;
    let error = T3CodeConnector::new()
        .scan_with_callback(&ctx, &mut |_| {
            callbacks += 1;
            anyhow::bail!("stop T3 consumer")
        })
        .unwrap_err();
    assert_eq!(callbacks, 1);
    assert_eq!(error.root_cause().to_string(), "stop T3 consumer");
}

#[test]
fn a_store_removed_after_selection_does_not_hide_later_histories() {
    let tmp = tempdir().unwrap();
    let first = tmp.path().join("first/state.sqlite");
    let removed = tmp.path().join("removed/state.sqlite");
    let last = tmp.path().join("last/state.sqlite");
    for path in [&first, &removed, &last] {
        create_store(path);
    }
    let ctx = context(
        [&first, &removed, &last]
            .into_iter()
            .map(|path| ScanRoot::local(path.clone()))
            .collect(),
        None,
    );
    let mut delivered = Vec::new();
    let error = T3CodeConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            if conversation.source_path == first {
                fs::remove_file(&removed).unwrap();
            }
            delivered.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [first, last]);
    let error = format!("{error:#}");
    assert!(error.contains("1 source(s)"), "{error}");
    assert!(error.contains(removed.to_str().unwrap()), "{error}");
}

#[test]
fn unsupported_stores_remain_intentional_skips() {
    let tmp = tempdir().unwrap();
    let foreign = tmp.path().join("foreign/state.sqlite");
    fs::create_dir_all(foreign.parent().unwrap()).unwrap();
    let db = Connection::open(foreign.to_str().unwrap()).unwrap();
    db.execute_batch("CREATE TABLE unrelated (value TEXT);")
        .unwrap();
    drop(db);
    let healthy = tmp.path().join("healthy/state.sqlite");
    create_store(&healthy);
    let ctx = context(
        vec![ScanRoot::local(foreign), ScanRoot::local(healthy.clone())],
        None,
    );
    let rows = T3CodeConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_path, healthy);
}

#[test]
fn exact_database_selection_owns_overlapping_roots_in_either_order() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".t3");
    let file = home.join("userdata/state.sqlite");
    create_store(&file);
    for reverse in [false, true] {
        let mut roots = vec![
            ScanRoot::local(home.clone()).with_rewrite("/repo", "/broad"),
            ScanRoot::local(file.clone()).with_rewrite("/repo", "/selected"),
        ];
        if reverse {
            roots.reverse();
        }
        let ctx = context(roots, None);
        let connector = T3CodeConnector::new();
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(
            files
                .iter()
                .filter(|source| source.source_path == file)
                .count(),
            1
        );
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].workspace.as_deref(),
            Some(Path::new("/selected/t3-work"))
        );
        assert_eq!(
            rows[0].metadata["cass"]["workspace_original"],
            "/repo/t3-work"
        );
    }
}

#[test]
fn removed_wal_event_retains_specific_ownership_before_freshness() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".t3");
    let file = home.join("userdata/state.sqlite");
    create_store(&file);
    let event = wal(&file);
    assert!(!event.exists());
    set_old(&file);
    let connector = T3CodeConnector::new();
    let broad = ScanRoot::local(home).with_rewrite("/repo", "/broad");
    assert!(
        connector
            .scan(&context(vec![broad.clone()], Some(5_000)))
            .unwrap()
            .is_empty()
    );
    let ctx = context(
        vec![
            broad,
            ScanRoot::local(event).with_rewrite("/repo", "/event"),
        ],
        Some(5_000),
    );
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].workspace.as_deref(),
        Some(Path::new("/event/t3-work"))
    );
    assert_eq!(rows[0].source_path, file);
}

#[cfg(unix)]
#[test]
fn directory_aliases_keep_exact_selection_and_one_physical_history() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join(".t3");
    let file = home.join("userdata/state.sqlite");
    create_store(&file);
    let alias = tmp.path().join("alias");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let selected = alias.join("userdata/state.sqlite");
    let ctx = context(
        vec![
            ScanRoot::local(home).with_rewrite("/repo", "/broad"),
            ScanRoot::local(selected.clone()).with_rewrite("/repo", "/alias"),
        ],
        None,
    );
    let connector = T3CodeConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_path, selected);
    assert_eq!(
        rows[0].workspace.as_deref(),
        Some(Path::new("/alias/t3-work"))
    );
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        files
            .iter()
            .filter(|source| {
                fs::canonicalize(&source.source_path).unwrap() == fs::canonicalize(&file).unwrap()
            })
            .count(),
        1
    );
}

#[cfg(unix)]
#[test]
fn a_short_exact_file_alias_owns_a_deeper_broad_directory_alias() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("native/.t3");
    let file = home.join("userdata/state.sqlite");
    create_store(&file);
    let broad = tmp.path().join("deep/mirror/container/application");
    fs::create_dir_all(broad.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&home, &broad).unwrap();
    let exact = tmp.path().join("state.sqlite");
    std::os::unix::fs::symlink(&file, &exact).unwrap();
    for reverse in [false, true] {
        let mut roots = vec![
            ScanRoot::local(broad.clone()).with_rewrite("/repo", "/broad"),
            ScanRoot::local(exact.clone()).with_rewrite("/repo", "/exact"),
        ];
        if reverse {
            roots.reverse();
        }
        let rows = T3CodeConnector::new().scan(&context(roots, None)).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_path, exact);
        assert_eq!(
            rows[0].workspace.as_deref(),
            Some(Path::new("/exact/t3-work"))
        );
    }
}
