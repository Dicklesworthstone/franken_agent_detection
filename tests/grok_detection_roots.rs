//! Native Grok histories remain visible to detection-only consumers.
//! Child processes isolate `HOME` and `GROK_HOME` from parallel connector tests.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, detect_installed_agents,
};

const CHILD: &str = "FAD_GROK_DETECTION_CHILD";
const EXPECTED: &str = "FAD_GROK_DETECTION_EXPECTED";
const OVERRIDE: &str = "FAD_GROK_DETECTION_OVERRIDE";

fn native(home: &Path) -> PathBuf {
    let sessions = home.join("agent-host/sessions");
    fs::create_dir_all(&sessions).unwrap();
    sessions
}

fn run(root: &Path, grok_home: Option<&str>, override_root: Option<&Path>, expected: &[PathBuf]) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "grok_detection_child", "--nocapture"])
        .current_dir(root)
        .env(CHILD, "1")
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env(EXPECTED, serde_json::to_string(expected).unwrap())
        .env_remove("GROK_HOME")
        .env_remove(OVERRIDE);
    if let Some(value) = grok_home {
        command.env("GROK_HOME", value);
    }
    if let Some(path) = override_root {
        command.env(OVERRIDE, path);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "GROK_HOME={grok_home:?} override={override_root:?}\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn grok_detection_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let expected: Vec<PathBuf> = serde_json::from_str(&std::env::var(EXPECTED).unwrap()).unwrap();
    let override_root = std::env::var_os(OVERRIDE).map(PathBuf::from);
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["grok-build".to_owned()]),
        include_undetected: true,
        root_overrides: override_root
            .map(|root| AgentDetectRootOverride {
                slug: "grok".to_owned(),
                root,
            })
            .into_iter()
            .collect(),
    })
    .unwrap();
    assert_eq!(report.summary.total_count, 1);
    assert_eq!(
        report.summary.detected_count,
        usize::from(!expected.is_empty())
    );
    assert_eq!(report.installed_agents.len(), 1);
    let entry = &report.installed_agents[0];
    assert_eq!(entry.slug, "grok");
    assert_eq!(entry.detected, !expected.is_empty());
    let actual: Vec<_> = entry.root_paths.iter().map(PathBuf::from).collect();
    assert_eq!(actual, expected);
}

#[test]
fn native_only_installations_report_the_session_store_without_connector_features() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home/.grok");
    let sessions = native(&home);
    run(temp.path(), None, None, &[sessions, home]);
}

#[test]
fn configured_native_home_replaces_an_existing_default_history() {
    let temp = tempfile::tempdir().unwrap();
    native(&temp.path().join("home/.grok"));
    let configured = temp.path().join("custom-installation");
    let sessions = native(&configured);
    run(
        temp.path(),
        Some(&format!("  {}  ", configured.display())),
        None,
        &[sessions, configured],
    );
}

#[test]
fn missing_configured_home_does_not_fall_back_to_default_sessions() {
    let temp = tempfile::tempdir().unwrap();
    native(&temp.path().join("home/.grok"));
    run(temp.path(), Some("missing-installation"), None, &[]);
}

#[test]
fn blank_override_uses_default_but_relative_override_stays_relative() {
    let temp = tempfile::tempdir().unwrap();
    let default_home = temp.path().join("home/.grok");
    let default_sessions = native(&default_home);
    run(
        temp.path(),
        Some(" \t "),
        None,
        &[default_sessions, default_home],
    );
    native(&temp.path().join("relative-home"));
    run(
        temp.path(),
        Some("relative-home"),
        None,
        &[
            PathBuf::from("relative-home/agent-host/sessions"),
            PathBuf::from("relative-home"),
        ],
    );
}

#[test]
fn explicit_detector_roots_keep_scope_ahead_of_environment_and_home() {
    let temp = tempfile::tempdir().unwrap();
    native(&temp.path().join("home/.grok"));
    native(&temp.path().join("configured"));
    let selected = native(&temp.path().join("selected"));
    run(
        temp.path(),
        Some("configured"),
        Some(&selected),
        std::slice::from_ref(&selected),
    );
    run(
        temp.path(),
        Some("configured"),
        Some(&temp.path().join("missing/agent-host/sessions")),
        &[],
    );
}

#[test]
fn legacy_and_native_stores_both_remain_detection_candidates() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home/.grok");
    let sessions = native(&home);
    let legacy = home.join("sessions");
    fs::create_dir(&legacy).unwrap();
    run(temp.path(), None, None, &[legacy, sessions, home]);
}
