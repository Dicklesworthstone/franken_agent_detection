//! Detection, discovery and watcher scopes agree on the active OpenClaw state directory.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{AgentDetectOptions, detect_installed_agents};

const CHILD: &str = "FAD_EXPECTED_OPENCLAW_STATE";
const LOG: &str = "agents/alice/sessions/one.jsonl";
#[cfg(feature = "openclaw-sqlite")]
const DB: &str = "agents/bob/agent/openclaw-agent.sqlite";

fn write_store(root: &Path) {
    let log = root.join(LOG);
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        concat!(
            r#"{"type":"session","id":"one","cwd":"/work"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"user","content":"hello"}}"#,
            "\n"
        ),
    )
    .unwrap();
    #[cfg(feature = "openclaw-sqlite")]
    {
        use franken_agent_detection::connectors::sqlite_sync::Connection;
        let db = root.join(DB);
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        let writer = Connection::open(db.to_str().unwrap()).unwrap();
        writer.execute("CREATE TABLE transcript_events(session_id TEXT, seq INTEGER, event_json TEXT, created_at INTEGER)").unwrap();
        writer.execute(r#"INSERT INTO transcript_events VALUES ('one', 1, '{"type":"session","id":"one"}', 1), ('one', 2, '{"type":"message","message":{"role":"user","content":"native"}}', 2)"#).unwrap();
    }
}

#[test]
fn native_state_directory_selects_only_its_own_histories() {
    if let Some(expected) = std::env::var_os(CHILD) {
        check_selected_store(Path::new(&expected));
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(tmp.path()).unwrap();
    for store in [
        "home/.openclaw",
        "home/profile/.openclaw-Team_2",
        "home/profile/moved",
        "home/profile/moved/.openclaw",
        "relative",
    ] {
        write_store(&base.join(store));
    }
    fs::write(base.join("file"), b"unrelated").unwrap();
    for (state, home, profile, expected) in [
        ("", "", "", "home/.openclaw"),
        (
            "",
            " ~/profile ",
            " Team_2 ",
            "home/profile/.openclaw-Team_2",
        ),
        (" ~//moved ", "~/profile", "Team_2", "home/profile/moved"),
        ("unused/../relative", "~/profile", "Team_2", "relative"),
        ("missing", "", "", "missing"),
        ("file", "", "", "missing"),
        ("", "", "../bad", "home/.openclaw"),
        ("", "", "DeFaUlt", "home/.openclaw"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "native_state_directory_selects_only_its_own_histories",
                "--nocapture",
            ])
            .current_dir(&base)
            .env("HOME", base.join("home"))
            .env("USERPROFILE", base.join("home"))
            .env("OPENCLAW_STATE_DIR", state)
            .env("OPENCLAW_HOME", home)
            .env("OPENCLAW_PROFILE", profile)
            .env_remove("CASS_EXCLUDE_PATHS")
            .env(CHILD, base.join(expected))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "state={state:?}, home={home:?}, profile={profile:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn check_selected_store(expected: &Path) {
    let present = expected.is_dir();
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["openclaw".into()]),
        include_undetected: true,
        root_overrides: Vec::new(),
    })
    .unwrap();
    let entry = &report.installed_agents[0];
    assert_eq!(entry.detected, present);
    let expected_roots = if present {
        vec![expected.to_path_buf(), expected.join("agents")]
    } else {
        Vec::new()
    };
    assert_eq!(
        entry
            .root_paths
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
        expected_roots
    );

    #[cfg(feature = "connectors")]
    {
        use franken_agent_detection::{Connector, OpenClawConnector, ScanContext, ScanRoot};
        let connector = OpenClawConnector::new();
        assert_eq!(connector.detect().detected, present);
        let primary_files = if present {
            vec![
                expected.join(LOG),
                #[cfg(feature = "openclaw-sqlite")]
                expected.join(DB),
            ]
        } else {
            Vec::new()
        };
        for (selection, files) in [
            (None, primary_files.clone()),
            (Some(expected.to_path_buf()), primary_files),
            (
                Some(expected.join(LOG)),
                present.then(|| expected.join(LOG)).into_iter().collect(),
            ),
        ] {
            let roots = selection.into_iter().map(ScanRoot::local).collect();
            let ctx = ScanContext::with_roots(PathBuf::from("cass-state"), roots, None);
            let sources = connector.discover_source_files(&ctx).unwrap();
            for file in &files {
                assert!(sources.iter().any(|source| source.source_path == *file));
            }
            assert!(
                sources
                    .iter()
                    .all(|source| source.source_path.starts_with(expected))
            );
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), files.len());
            for file in files {
                assert!(conversations.iter().any(|c| c.source_path == file));
            }
        }
    }
}
