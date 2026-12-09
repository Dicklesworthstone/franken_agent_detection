//! Installation detection includes the selected Cursor CLI history even in a
//! detection-only build. Each test process has its own home and CLI environment.
use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, detect_installed_agents,
};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn cursor_cli_detector_child() {
    let Some(expected) = std::env::var_os("FAD_CURSOR_EXPECT") else {
        return;
    };
    let scope = std::env::var_os("FAD_CURSOR_SCOPE").map(PathBuf::from);
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["cursor".to_owned()]),
        include_undetected: true,
        root_overrides: scope
            .into_iter()
            .map(|root| AgentDetectRootOverride {
                slug: "cursor".into(),
                root,
            })
            .collect(),
    })
    .unwrap();
    let entry = &report.installed_agents[0];
    let wanted: Vec<_> = std::env::split_paths(&expected)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    let actual: Vec<_> = entry.root_paths.iter().map(PathBuf::from).collect();
    assert_eq!(actual, wanted);
    assert_eq!(entry.detected, !wanted.is_empty());
}

#[test]
fn cli_stores_follow_native_precedence_and_coexist_with_project_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    for rel in [
        "home/.cursor/chats",
        "xdg/cursor/chats",
        "selected/chats",
        "transcripts",
        "empty-profile",
    ] {
        fs::create_dir_all(dir.join(rel)).unwrap();
    }
    let run = |env: &[(&str, &str)], roots: &[&str]| {
        let home = dir.join("home");
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "cursor_cli_detector_child", "--nocapture"])
            .current_dir(dir)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CURSOR_CONFIG_DIR")
            .env_remove("CASS_CURSOR_PROJECTS_ROOT")
            .env_remove("FAD_CURSOR_SCOPE")
            .env(
                "FAD_CURSOR_EXPECT",
                std::env::join_paths(roots.iter().map(|rel| dir.join(rel))).unwrap(),
            );
        for (key, rel) in env {
            child.env(key, dir.join(rel));
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "{env:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&[], &["home/.cursor", "home/.cursor/chats"]);
    run(&[("XDG_CONFIG_HOME", "xdg")], &["xdg/cursor/chats"]);
    run(
        &[
            ("XDG_CONFIG_HOME", "xdg"),
            ("CURSOR_CONFIG_DIR", "selected"),
        ],
        &["selected/chats"],
    );
    run(
        &[
            ("XDG_CONFIG_HOME", "xdg"),
            ("CURSOR_CONFIG_DIR", "empty-profile"),
        ],
        &[],
    );
    run(
        &[
            ("CASS_CURSOR_PROJECTS_ROOT", "transcripts"),
            ("CURSOR_CONFIG_DIR", "selected"),
        ],
        &["transcripts", "selected/chats"],
    );
    run(
        &[
            ("CURSOR_CONFIG_DIR", "selected"),
            ("FAD_CURSOR_SCOPE", "transcripts"),
        ],
        &["transcripts"],
    );
    fs::create_dir_all(dir.join("home/.cursor/projects")).unwrap();
    run(
        &[("CURSOR_CONFIG_DIR", "empty-profile")],
        &["home/.cursor/projects"],
    );
}

#[test]
fn remote_cursor_probes_only_offer_the_readable_agent_project_tree() {
    let (_, roots) = franken_agent_detection::default_probe_paths_tilde()
        .into_iter()
        .find(|(slug, _)| *slug == "cursor")
        .unwrap();
    assert!(roots.iter().any(|p| p == "~/.cursor/projects"));
    assert!(
        !roots
            .iter()
            .any(|p| p == "~/.cursor" || p.starts_with("~/.cursor/chats"))
    );
}
