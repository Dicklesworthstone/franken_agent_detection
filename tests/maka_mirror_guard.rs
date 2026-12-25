//! Mixed Maka containers must be excluded before any raw file transport.
#![cfg(feature = "maka")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::Connection;
use franken_agent_detection::{Connector, MakaConnector, ScanContext, ScanRoot, is_maka_container};

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn database(path: &Path, sql: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    Connection::open(path.to_str().unwrap())
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

const FUTURE_SCHEMA: &str = "CREATE TABLE session_metadata(future BLOB);
    CREATE TABLE session_messages(future BLOB);
    CREATE TABLE core_client_capability_session_grants(secret TEXT);
    INSERT INTO core_client_capability_session_grants VALUES ('private grant');";

#[test]
fn native_containers_and_deleted_sidecars_stay_protected_across_schema_changes() {
    let temp = tempfile::tempdir().unwrap();
    for profile in ["Maka", "maka"] {
        let db = temp
            .path()
            .join(profile)
            .join("workspaces/red/runtime.sqlite");
        for suffix in ["", "-wal", "-shm", "-journal"] {
            assert!(is_maka_container(&sidecar(&db, suffix)).unwrap());
        }
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, b"future native container").unwrap();
        assert!(is_maka_container(&db).unwrap());
    }
}

#[test]
fn renamed_containers_are_recognized_without_requiring_supported_columns() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("renamed ?#%.sqlite");
    database(&db, FUTURE_SCHEMA);
    let bytes = fs::read(&db).unwrap();
    let entries = fs::read_dir(temp.path()).unwrap().count();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        assert!(is_maka_container(&sidecar(&db, suffix)).unwrap());
    }
    assert_eq!(fs::read(&db).unwrap(), bytes);
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), entries);
}

#[test]
fn ordinary_files_are_admitted_and_ambiguous_databases_return_errors() {
    let temp = tempfile::tempdir().unwrap();
    let plain = temp.path().join("notes.jsonl");
    fs::write(&plain, b"{\"message\":\"ordinary transcript\"}\n").unwrap();
    assert!(!is_maka_container(&plain).unwrap());
    let unrelated = temp.path().join("runtime.sqlite");
    database(&unrelated, "CREATE TABLE notes(body TEXT)");
    assert!(!is_maka_container(&unrelated).unwrap());
    assert!(!is_maka_container(&sidecar(&unrelated, "-wal")).unwrap());

    let partial = temp.path().join("partial.sqlite");
    database(&partial, "CREATE TABLE session_messages(future TEXT)");
    assert!(is_maka_container(&partial).is_err());
    let views = temp.path().join("views.sqlite");
    database(
        &views,
        "CREATE VIEW session_metadata AS SELECT 1; CREATE VIEW session_messages AS SELECT 1;",
    );
    assert!(is_maka_container(&views).is_err());
    let corrupt = temp.path().join("corrupt.sqlite");
    fs::write(&corrupt, b"SQLite format 3\0incomplete header").unwrap();
    assert!(is_maka_container(&corrupt).is_err());
    let orphan = temp.path().join("missing.sqlite-wal");
    fs::write(&orphan, b"orphaned WAL").unwrap();
    assert!(is_maka_container(&orphan).is_err());
    assert!(is_maka_container(&temp.path().join("absent.sqlite")).is_err());
    assert!(is_maka_container(temp.path()).is_err());
}

#[test]
fn incomplete_sidecar_bundles_are_deferred_without_repair() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("copy.sqlite");
    database(&db, FUTURE_SCHEMA);
    let wal = sidecar(&db, "-wal");
    let shm = sidecar(&db, "-shm");
    // This line's SQLite engine can leave the fixture writer's SHM behind;
    // the copy under test has none (as in Alma's incomplete-WAL test).
    if shm.exists() {
        fs::remove_file(&shm).unwrap();
    }
    let bytes = fs::read(&db).unwrap();
    fs::write(&wal, b"incomplete WAL copy").unwrap();
    assert!(is_maka_container(&db).is_err());
    assert!(is_maka_container(&wal).is_err());
    assert!(!shm.exists());
    assert_eq!(fs::read(&wal).unwrap(), b"incomplete WAL copy");
    fs::remove_file(wal).unwrap();
    let journal = sidecar(&db, "-journal");
    fs::write(&journal, b"uncommitted journal").unwrap();
    assert!(is_maka_container(&db).is_err());
    assert_eq!(fs::read(&db).unwrap(), bytes);
    assert_eq!(fs::read(journal).unwrap(), b"uncommitted journal");
}

#[test]
fn a_copy_without_sidecars_is_recognized() {
    // A database copied without its WAL or SHM is quiescent. This release
    // line's SQLite engine refuses to open it with `immutable=1`, so the
    // classification must not depend on that option.
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("source.sqlite");
    // Rollback journal mode keeps the whole database in the main file, so the
    // copy below is complete without any sidecar.
    database(&db, &format!("PRAGMA journal_mode=DELETE; {FUTURE_SCHEMA}"));
    let copy = temp.path().join("copy").join("unlabelled.sqlite");
    fs::create_dir_all(copy.parent().unwrap()).unwrap();
    fs::copy(&db, &copy).unwrap();
    assert!(is_maka_container(&copy).unwrap());
}

#[test]
fn committed_session_tables_in_a_live_wal_are_recognized_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("live-copy.sqlite");
    database(&db, "CREATE TABLE unrelated(x INTEGER)");
    let writer = Connection::open(db.to_str().unwrap()).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer.execute_batch(FUTURE_SCHEMA).unwrap();
    let paths = [db.clone(), sidecar(&db, "-wal"), sidecar(&db, "-shm")];
    let before: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    assert!(!before[1].is_empty());
    for path in &paths {
        assert!(is_maka_container(path).unwrap());
    }
    let after: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
    assert_eq!(before, after);
}

#[test]
#[cfg(unix)]
fn aliases_to_databases_and_live_or_deleted_sidecars_keep_their_owners() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("Maka/workspaces/blue/runtime.sqlite");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    fs::write(&db, b"future native container").unwrap();
    let alias = temp.path().join("innocent-name");
    symlink(&db, &alias).unwrap();
    assert!(is_maka_container(&alias).unwrap());
    let wal = sidecar(&db, "-wal");
    fs::write(&wal, b"future WAL").unwrap();
    let wal_alias = temp.path().join("another-name");
    symlink(&wal, &wal_alias).unwrap();
    assert!(is_maka_container(&wal_alias).unwrap());
    fs::remove_file(wal).unwrap();
    assert!(is_maka_container(&wal_alias).unwrap());

    let copied = temp.path().join("unlabelled.sqlite");
    database(&copied, FUTURE_SCHEMA);
    let copied_alias = temp.path().join("copied-alias");
    symlink("unlabelled.sqlite", &copied_alias).unwrap();
    assert!(is_maka_container(&copied_alias).unwrap());
    assert!(is_maka_container(&sidecar(&copied_alias, "-wal")).unwrap());
    let missing_alias = temp.path().join("deleted-wal-alias");
    symlink("unlabelled.sqlite-wal", &missing_alias).unwrap();
    assert!(is_maka_container(&missing_alias).unwrap());
}

#[test]
fn mirror_markers_block_scanning_even_with_local_origin() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("Maka/workspaces/selected/runtime.sqlite");
    database(&db, include_str!("../fixtures/maka/workspace.sql"));
    let connector = MakaConnector::new();
    let profile = temp.path().join("Maka");
    for path in [db.as_path(), db.parent().unwrap(), profile.as_path()] {
        let root = ScanRoot::local(path.to_owned());
        let local = ScanContext::with_roots(temp.path().into(), vec![root.clone()], None);
        assert_eq!(connector.scan(&local).unwrap().len(), 1);
        let mirrored = ScanContext::with_roots(
            temp.path().into(),
            vec![root.with_mirrored_source_path("~/.config/Maka/workspaces/selected")],
            None,
        );
        assert!(
            connector
                .discover_source_files(&mirrored)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&mirrored).unwrap().is_empty());
        connector
            .scan_with_callback(&mirrored, &mut |_| panic!("marked mirror must stay unread"))
            .unwrap();
    }
}
