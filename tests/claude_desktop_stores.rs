//! Desktop sidecar ownership under the Linux, Windows installer and MSIX layouts.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, DiscoveredSourceRole, Origin, ScanContext, ScanRoot,
    default_probe_paths_tilde,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

const BASES: [&str; 3] = [
    ".config/Claude",
    "AppData/Roaming/Claude",
    "AppData/Local/Packages/Claude_pzs8sxrjxfjjc/LocalCache/Roaming/Claude",
];

fn sidecar(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, r#"{"title":"Resume the desktop task","cliSessionId":"cli-session","cwd":"/work","createdAt":1700000000000}"#).unwrap();
}

fn check(root: ScanRoot, expected: &Path) {
    let ctx = ScanContext::with_roots("indexer".into(), vec![root], None);
    let connector = ClaudeCodeConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1, "{ctx:?}");
    assert_eq!(sources[0].source_path, expected);
    assert_eq!(sources[0].role, DiscoveredSourceRole::MetadataSidecar);
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].external_id.as_deref(), Some("cli-session"));
    assert_eq!(rows[0].metadata["bodyAvailable"], false);
}

#[test]
fn desktop_copies_admit_only_session_leaves_for_local_home_remote_home_and_watched_file() {
    let (_, probes) = default_probe_paths_tilde()
        .into_iter()
        .find(|(slug, _)| *slug == "claude")
        .unwrap();
    for base in BASES {
        for leaf in ["claude-code-sessions", "local-agent-mode-sessions"] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("mirror");
            let home = container.join("alex");
            let relative = format!("{base}/{leaf}/account/local_one.json");
            let file = home.join(&relative);
            sidecar(&file);
            // An empty CLI projects tree can coexist with the only real history
            // in Desktop. Other Electron JSON must not become session candidates.
            fs::create_dir_all(home.join(".claude/projects")).unwrap();
            sidecar(&home.join(base).join("config.json"));
            assert!(probes.contains(&format!("~/{base}/{leaf}")));
            check(ScanRoot::local(home.clone()), &file);
            let source_home = if base.starts_with("AppData") {
                r"C:\Users\alex"
            } else {
                "/home/alex"
            };
            check(
                ScanRoot::remote(container, Origin::remote("copy"), None)
                    .with_mirrored_source_path(source_home),
                &file,
            );
            let exact = temp.path().join("file-copy/local_one.json");
            sidecar(&exact);
            sidecar(&temp.path().join("file-copy/sibling.json"));
            let source = if base.starts_with("AppData") {
                format!(r"C:\Users\alex\{}", relative.replace('/', r"\"))
            } else {
                format!("/home/alex/{relative}")
            };
            check(
                ScanRoot::remote(
                    exact.parent().unwrap().to_owned(),
                    Origin::remote("copy"),
                    None,
                )
                .with_mirrored_source_path(source),
                &exact,
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn automatic_detection_and_scanning_agree_on_desktop_only_homes() {
    const EXPECTED: &str = "FAD_DESKTOP_SIDECAR_FILE";
    if let Some(expected) = std::env::var_os(EXPECTED) {
        let expected = PathBuf::from(expected);
        let connector = ClaudeCodeConnector::new();
        let detection = connector.detect();
        assert!(detection.detected);
        assert!(
            detection
                .root_paths
                .iter()
                .any(|root| expected.starts_with(root))
        );
        let ctx = ScanContext::local_default("indexer".into(), None);
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_path, expected);
        return;
    }
    for base in BASES.into_iter().chain(["isolated-xdg/Claude"]) {
        let home = tempfile::tempdir().unwrap();
        let file = home
            .path()
            .join(base)
            .join("claude-code-sessions/account/local_one.json");
        sidecar(&file);
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "automatic_detection_and_scanning_agree_on_desktop_only_homes",
            ])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("isolated-xdg"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env(EXPECTED, file)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stdout)
        );
    }
}
