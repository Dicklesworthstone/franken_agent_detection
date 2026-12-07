//! MiniMax discovery through the public detection-only API.
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, detect_installed_agents,
};
use serde_json::{Value, json};
use tempfile::tempdir;

const LEAF: &str = "08-52-31-674-session_bXZzX2FiY2Q";

fn manifest() -> Value {
    json!({
        "schemaVersion": 1, "layout": "v2-final-dated-session", "source": "local-runtime",
        "sessionId": "mvs_abcd", "paths": { "messages": "/never/follow/manifest/paths" }
    })
}

fn install(dir: &Path, value: &Value) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("manifest.json"), value.to_string()).unwrap();
    let messages = dir.join("messages.jsonl");
    fs::write(&messages, "{}\n").unwrap();
    messages
}

fn detected(selected: Option<&Path>) -> bool {
    let options = AgentDetectOptions {
        only_connectors: Some(vec!["mcode".to_owned()]),
        include_undetected: true,
        root_overrides: selected
            .into_iter()
            .map(|root| AgentDetectRootOverride {
                slug: "mcode".to_owned(),
                root: root.to_owned(),
            })
            .collect(),
    };
    detect_installed_agents(&options).unwrap().installed_agents[0].detected
}

#[test]
fn detection_accepts_selected_stores_files_and_partitions() {
    let temp = tempdir().unwrap();
    let store = temp.path().join(".minimax");
    let v2 = store.join("v2");
    let sessions = v2.join("sessions");
    let dir = sessions.join("2026/12/04").join(LEAF);
    let messages = install(&dir, &manifest());
    for root in [
        temp.path(),
        &store,
        &v2,
        &sessions,
        &sessions.join("2026/12"),
        &dir,
        &messages,
        &dir.join("manifest.json"),
    ] {
        assert!(detected(Some(root)), "missing {}", root.display());
    }
    for root in [
        sessions.join("2026/11"),
        dir.join("llm-call.json"),
        store.join("config.yaml"),
        store.join("auth"),
    ] {
        assert!(!detected(Some(&root)), "unexpected {}", root.display());
    }
}

#[test]
fn requires_structural_identity_and_sibling_transcript() {
    let temp = tempdir().unwrap();
    let dir = temp.path().join("exported");
    for (key, value) in [
        ("layout", json!("pi")),
        ("source", json!("remote")),
        ("sessionId", json!("mvs_nothex")),
        ("schemaVersion", json!(2)),
    ] {
        let mut bad = manifest();
        bad[key] = value;
        let messages = install(&dir, &bad);
        assert!(!detected(Some(&messages)));
    }
    let messages = install(&dir, &manifest());
    assert!(detected(Some(&messages)));
    fs::remove_file(messages).unwrap();
    assert!(!detected(Some(&dir)));
}

#[test]
fn rejects_store_copies_in_operational_subtrees() {
    let temp = tempdir().unwrap();
    let store = temp.path().join("custom-data");
    for subtree in [
        "v2/sqlite/backups",
        "v2/observability",
        "v2/mcode/drafts",
        "auth",
        "integrations",
        "v2/sessions/2026/12/04/08-52-31-674-session_ab/snapshots",
        "v2/sessions/2026/12/04/08-52-31-674-session_ab/reports/tool-outputs",
    ] {
        let copy = store.join(subtree).join("copied");
        let dir = copy.join("v2/sessions/2026/12/04").join(LEAF);
        let messages = install(&dir, &manifest());
        assert!(!detected(Some(&copy)), "selected excluded store {subtree}");
        assert!(
            !detected(Some(&messages)),
            "selected excluded transcript {subtree}"
        );
    }
    assert!(!detected(Some(&store)));
}

#[cfg(unix)]
#[test]
fn symlinks_cannot_detach_transcripts_from_their_native_database() {
    use std::os::unix::fs::symlink;
    let temp = tempdir().unwrap();
    let store = temp.path().join("custom");
    let sessions = store.join("v2/sessions");
    let day = sessions.join("2026/12/04");
    let dir = day.join(LEAF);
    let messages = install(&dir, &manifest());
    let alias = temp.path().join("copy");
    symlink(&day, &alias).unwrap();
    assert!(!detected(Some(&alias.join(LEAF).join("messages.jsonl"))));

    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::rename(&messages, outside.join("messages.jsonl")).unwrap();
    symlink(outside.join("messages.jsonl"), &messages).unwrap();
    assert!(!detected(Some(&store)));
    fs::remove_file(messages).unwrap();
    install(&dir, &manifest());

    let alias_store = temp.path().join("second/v2");
    fs::create_dir_all(&alias_store).unwrap();
    symlink(&sessions, alias_store.join("sessions")).unwrap();
    assert!(!detected(Some(&alias_store)));
}

#[test]
fn native_root_precedence() {
    const CHILD: &str = "FAD_MCODE_EXPECT_DETECTED";
    if let Ok(value) = std::env::var(CHILD) {
        assert_eq!(detected(None), value == "yes");
        return;
    }
    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    let primary = temp.path().join("primary");
    let legacy = temp.path().join("legacy");
    let missing = temp.path().join("missing");
    for data in [home.join(".minimax"), primary.clone(), legacy.clone()] {
        install(&data.join("v2/sessions/2026/12/04").join(LEAF), &manifest());
    }
    let mut cases = vec![
        (Some(primary.as_path()), Some(missing.as_path()), true),
        (Some(missing.as_path()), Some(legacy.as_path()), false),
        (Some(Path::new("  ")), Some(legacy.as_path()), true),
        (None, Some(missing.as_path()), false),
    ];
    if cfg!(unix) {
        cases.push((None, None, true));
    }
    for (main, old, expected) in cases {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "native_root_precedence"])
            .env(CHILD, if expected { "yes" } else { "no" })
            .env("HOME", &home)
            .env_remove("MINIMAX_DATA_DIR")
            .env_remove("MAVIS_DATA_DIR");
        if let Some(main) = main {
            child.env("MINIMAX_DATA_DIR", main);
        }
        if let Some(old) = old {
            child.env("MAVIS_DATA_DIR", old);
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}

#[test]
fn operational_names_in_ancestors_leave_real_stores_and_exports_discoverable() {
    let temp = tempdir().unwrap();
    for name in [
        "reports",
        "backups",
        "auth",
        "integrations",
        "drafts",
        "snapshots",
        "observability",
    ] {
        let parent = temp.path().join(name).join("team");
        let data = parent.join("custom-data");
        let dir = data.join("v2/sessions/2026/12/04").join(LEAF);
        let file = install(&dir, &manifest());
        assert!(detected(Some(&data)), "missed data root under {name}");
        assert!(detected(Some(&file)), "missed native session under {name}");

        let export = parent.join("standalone");
        let file = install(&export, &manifest());
        assert!(
            detected(Some(&file)),
            "missed standalone export under {name}"
        );
        for area in ["snapshots", "reports/tool-outputs"] {
            let nested = install(&export.join(area).join("copied"), &manifest());
            assert!(
                !detected(Some(&nested)),
                "selected artifact inside {name}/{area}"
            );
        }

        for area in ["auth", "integrations"] {
            let nested = install(&data.join(area).join("copy"), &manifest());
            assert!(!detected(Some(&nested)), "selected internal {name}/{area}");
        }
    }
}
