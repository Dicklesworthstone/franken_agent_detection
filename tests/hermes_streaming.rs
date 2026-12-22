//! Hermes profiles stream one coherent session at a time, retaining healthy
//! histories when another session has invalid `SQLite` row values.
#![cfg(feature = "hermes")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use franken_agent_detection::{Connector, HermesConnector, ScanContext, ScanRoot};
use frankensqlite::params;

fn database(path: &Path, sessions: &[&str]) -> Connection {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = Connection::open(path.to_str().unwrap()).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA wal_autocheckpoint=0;
         CREATE TABLE sessions (
             id TEXT PRIMARY KEY, source TEXT, model TEXT, title TEXT,
             parent_session_id TEXT, started_at REAL, ended_at REAL,
             end_reason TEXT, message_count INTEGER, tool_call_count INTEGER,
             input_tokens INTEGER, output_tokens INTEGER);
         CREATE TABLE messages (
             id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT,
             tool_calls TEXT, tool_name TEXT, tool_call_id TEXT, reasoning TEXT,
             reasoning_content TEXT, timestamp REAL);",
    )
    .unwrap();
    for id in sessions {
        db.execute_compat(
            "INSERT INTO sessions (id,source,model,title,started_at)
             VALUES (?1,'cli','native-model',?1,1700000000.0)",
            params![*id],
        )
        .unwrap();
        db.execute_compat(
            "INSERT INTO messages (session_id,role,content,timestamp)
             VALUES (?1,'user',?2,1700000000.0)",
            params![*id, format!("original {id}")],
        )
        .unwrap();
    }
    db
}

fn context(roots: &[PathBuf]) -> ScanContext {
    ScanContext::with_roots(
        roots[0].clone(),
        roots.iter().cloned().map(ScanRoot::local).collect(),
        None,
    )
}

#[test]
fn damaged_session_rows_preserve_healthy_siblings_and_other_profiles() {
    for damage in [
        "UPDATE sessions SET started_at=X'00' WHERE id='b-bad'",
        "UPDATE messages SET content=X'00' WHERE session_id='b-bad'",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let broken = temp.path().join(".hermes/profiles/dev ops/state.db");
        let healthy = temp.path().join(".hermes/profiles/production/state.db");
        let writer = database(&broken, &["a-good", "b-bad", "c-good"]);
        writer.execute(damage).unwrap();
        drop(writer);
        drop(database(&healthy, &["a-good"]));
        let before = [fs::read(&broken).unwrap(), fs::read(&healthy).unwrap()];
        let ctx = context(&[broken.clone(), healthy.clone()]);
        let connector = HermesConnector::new();
        let mut delivered = Vec::new();
        let error = connector
            .scan_with_callback(&ctx, &mut |conversation| {
                let id = conversation.metadata["session_id"].as_str().unwrap();
                assert_eq!(conversation.messages[0].content, format!("original {id}"));
                assert_eq!(conversation.messages[0].idx, 0);
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            delivered,
            [
                "profile/dev%20ops/a-good",
                "profile/dev%20ops/c-good",
                "profile/production/a-good"
            ],
            "{damage}"
        );
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("b-bad"), "{diagnostic}");
        assert!(
            diagnostic.contains("1 selected SQLite store(s)"),
            "{diagnostic}"
        );
        assert!(connector.scan(&ctx).is_err());
        assert_eq!(
            [fs::read(&broken).unwrap(), fs::read(&healthy).unwrap()],
            before
        );
    }
}

#[test]
fn callback_cancellation_stops_before_later_reads_and_overrides_prior_failures() {
    for sessions in [["a-good", "b-bad", "c-good"], ["a-bad", "b-good", "c-good"]] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let writer = database(&path, &sessions);
        writer
            .execute("UPDATE messages SET content=X'00' WHERE session_id LIKE '%bad'")
            .unwrap();
        drop(writer);
        let mut delivered = Vec::new();
        let error = HermesConnector::new()
            .scan_with_callback(&context(&[path]), &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "consumer stopped").into())
            })
            .unwrap_err();
        assert_eq!(
            delivered,
            [sessions
                .into_iter()
                .find(|id| id.ends_with("good"))
                .unwrap()]
        );
        assert_eq!(error.to_string(), "consumer stopped");
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
    }
}

#[test]
fn callback_writes_do_not_change_later_sessions_in_the_read_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state.db");
    let writer = database(&path, &["a-good", "b-good"]);
    let ctx = context(&[path]);
    let connector = HermesConnector::new();
    let mut delivered = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            if delivered.is_empty() {
                writer
                    .execute(
                        "INSERT INTO messages (session_id,role,content,timestamp)
                         VALUES ('b-good','assistant','committed after first delivery',1700000010.0)",
                    )
                    .unwrap();
                writer
                    .execute(
                        "UPDATE sessions SET title='updated after first delivery' WHERE id='b-good'",
                    )
                    .unwrap();
            }
            delivered.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[1].external_id.as_deref(), Some("b-good"));
    assert_eq!(delivered[1].title.as_deref(), Some("b-good"));
    assert_eq!(delivered[1].messages.len(), 1);
    let refreshed = connector.scan(&ctx).unwrap();
    assert_eq!(
        refreshed[1].title.as_deref(),
        Some("updated after first delivery")
    );
    assert_eq!(refreshed[1].messages.len(), 2);
    assert_eq!(
        refreshed[1].messages[1].content,
        "committed after first delivery"
    );
}

#[test]
fn remote_profile_stores_keep_source_scope_and_qualify_colliding_ids() {
    use franken_agent_detection::Origin;

    let temp = tempfile::tempdir().unwrap();
    for (i, (source, paths, expected)) in [
        (
            "/home/tester",
            vec![
                "tester/.hermes/profiles/red/state.db",
                "tester/.hermes/profiles/blue/state.db",
            ],
            vec!["profile/blue/shared", "profile/red/shared"],
        ),
        (
            "~/.hermes",
            vec![".hermes/profiles/red/state.db"],
            vec!["profile/red/shared"],
        ),
        (
            "~/.hermes/profiles/",
            vec!["red/state.db", "blue/state.db"],
            vec!["profile/blue/shared", "profile/red/shared"],
        ),
        (
            "~/.hermes/profiles/red",
            vec!["red/state.db"],
            vec!["profile/red/shared"],
        ),
        (
            "~/.hermes/profiles/red/",
            vec!["state.db"],
            vec!["profile/red/shared"],
        ),
        (
            "~/.hermes/profiles/red/state.db",
            vec!["state.db"],
            vec!["profile/red/shared"],
        ),
        (
            "~/.hermes/profiles/red/state.db-wal",
            vec!["state.db"],
            vec!["profile/red/shared"],
        ),
        (
            r"C:\Users\tester",
            vec!["tester/AppData/Local/hermes/profiles/red/state.db"],
            vec!["profile/red/shared"],
        ),
        (
            "~/AppData/Local/hermes/",
            vec!["state.db", "profiles/red/state.db"],
            vec!["profile/red/shared", "shared"],
        ),
        (
            r"C:\Users\tester\AppData\Local\hermes\profiles\red\state.db-wal",
            vec!["state.db"],
            vec!["profile/red/shared"],
        ),
        (
            r"C:\Users\tester\AppData\Roaming\hermes\profiles\red\state.db",
            vec!["state.db"],
            vec![],
        ),
        (
            "~/.hermes/profiles/AppData",
            vec!["AppData/state.db"],
            vec!["profile/AppData/shared"],
        ),
        ("~/.hermes/state.db", vec!["state.db"], vec!["shared"]),
        ("~/foreign/profiles/red/state.db", vec!["state.db"], vec![]),
        (
            "~/.hermes/backups/AppData/Local/hermes/state.db",
            vec!["state.db"],
            vec![],
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let container = temp.path().join(i.to_string());
        let paths: Vec<_> = paths.into_iter().map(|path| container.join(path)).collect();
        for path in &paths {
            drop(database(path, &["shared"]));
        }
        // Tempting store at the transport root is outside the configured copy.
        if !paths.contains(&container.join("state.db")) {
            drop(database(&container.join("state.db"), &["sibling"]));
        }
        if source == "~/.hermes/profiles/AppData" {
            drop(database(
                &container.join("AppData/Local/hermes/state.db"),
                &["other-installation"],
            ));
        }
        let remote = Origin::remote("build-host");
        let root = ScanRoot::remote(container.clone(), remote.clone(), None)
            .with_mirrored_source_path(source);
        let ctx = ScanContext::with_roots(container.clone(), vec![root], None);
        let connector = HermesConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert!(discovered.iter().all(|source| source.origin == remote));
        if expected.is_empty() {
            assert!(discovered.is_empty());
        } else {
            for path in &paths {
                assert!(discovered.iter().any(|source| source.source_path == *path));
            }
        }
        let convs = connector.scan(&ctx).unwrap();
        let mut ids: Vec<_> = convs
            .iter()
            .map(|c| c.external_id.as_deref().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, expected, "{source}");
    }
}

#[test]
fn whole_home_mirrors_select_the_remote_platform_when_both_installations_exist() {
    use franken_agent_detection::{Origin, Platform};

    let temp = tempfile::tempdir().unwrap();
    let container = temp.path();
    let home = container.join("tester");
    drop(database(&home.join(".hermes/state.db"), &["dot-home"]));
    drop(database(
        &home.join("AppData/Local/hermes/state.db"),
        &["windows-native"],
    ));
    for (source, platform, expected) in [
        ("/home/tester", None, "dot-home"),
        (r"C:\Users\tester", None, "windows-native"),
        ("/home/tester", Some(Platform::Windows), "windows-native"),
    ] {
        let root = ScanRoot::remote(container.to_owned(), Origin::remote("tester"), platform)
            .with_mirrored_source_path(source);
        let ctx = ScanContext::with_roots(container.to_owned(), vec![root], None);
        let conversations = HermesConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{source}");
        assert_eq!(conversations[0].external_id.as_deref(), Some(expected));
    }
}

#[cfg(unix)]
#[test]
fn remote_profiles_skip_linked_stores_and_database_sidecars() {
    use franken_agent_detection::Origin;
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("copied");
    let home = container.join(".hermes");
    let outside = temp.path().join("outside/state.db");
    drop(database(&outside, &["foreign"]));
    drop(database(&home.join("profiles/ok/state.db"), &["visible"]));
    // Copied, because the engine may leave a real WAL where the link goes.
    let complete = temp.path().join("complete/state.db");
    drop(database(&complete, &["foreign"]));
    fs::create_dir_all(home.join("profiles/linked-wal")).unwrap();
    fs::copy(&complete, home.join("profiles/linked-wal/state.db")).unwrap();
    symlink(&outside, home.join("state.db")).unwrap();
    symlink(outside.parent().unwrap(), home.join("profiles/linked")).unwrap();
    symlink(&outside, home.join("profiles/linked-wal/state.db-wal")).unwrap();
    let root = ScanRoot::remote(container.clone(), Origin::remote("build-host"), None)
        .with_mirrored_source_path("~/.hermes");
    let ctx = ScanContext::with_roots(container, vec![root], None);
    let conversations = HermesConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].external_id.as_deref(),
        Some("profile/ok/visible")
    );
}
