//! Whole-home SSH copies retain Codebuff histories inside the selected home.
#![cfg(feature = "codebuff")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    CodebuffConnector, Connector, Origin, Platform, ScanContext, ScanRoot,
};
use serde_json::json;

fn transcript(home: &Path, name: &str) -> PathBuf {
    let directory = home.join(".config/manicode/projects/demo/chats").join(name);
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join("chat-messages.json");
    fs::write(
        &path,
        json!([{
            "id": "user-1700000000000", "variant": "user",
            "content": name, "timestamp": "12:00 PM"
        }])
        .to_string(),
    )
    .unwrap();
    fs::write(
        directory.join("run-state.json"),
        json!({"sessionState": {"fileContext": {"projectRoot": "/remote/project"}}}).to_string(),
    )
    .unwrap();
    path
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.join("unrelated-state"),
        vec![
            ScanRoot::remote(
                container.to_path_buf(),
                Origin::remote("fixture-host"),
                Some(Platform::Linux),
            )
            .with_mirrored_source_path(source)
            .with_rewrite("/remote", "/mapped"),
        ],
        None,
    )
}

fn assert_empty(ctx: &ScanContext) {
    let connector = CodebuffConnector::new();
    assert!(connector.discover_source_files(ctx).unwrap().is_empty());
    assert!(connector.scan(ctx).unwrap().is_empty());
}

#[test]
fn whole_home_copies_replay_only_the_selected_home_with_provenance() {
    for (source, retained) in [
        ("~", None),
        ("~/", None),
        ("/home/alice", Some("alice")),
        ("/home/alice/", Some("alice")),
        ("/home/alice/", None),
        ("/Users/alice", Some("alice")),
        ("/root", Some("root")),
        ("C:\\Users\\alice", Some("alice")),
        ("C:\\Users\\alice\\", None),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let home = retained.map_or_else(|| container.clone(), |leaf| container.join(leaf));
        let selected = transcript(&home, "selected");
        if retained.is_some() {
            transcript(&container, "outside-the-selected-home");
        }
        let ctx = context(&container, source);
        let connector = CodebuffConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 2, "{source}");
        assert_eq!(discovered[0].source_path, selected);
        assert_eq!(
            discovered[1].source_path,
            selected.with_file_name("run-state.json")
        );
        assert!(discovered.iter().all(|file| {
            file.scan_root == container
                && file.origin == Origin::remote("fixture-host")
                && file.platform == Some(Platform::Linux)
        }));

        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{source}");
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(conversations[0].messages[0].content, "selected");
        assert_eq!(
            conversations[0].metadata["origin"]["source_id"],
            "fixture-host"
        );
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/mapped/project"))
        );
        assert_eq!(
            conversations[0].metadata["cass"]["workspace_original"],
            "/remote/project"
        );

        let mut stale = ctx;
        stale.since_ts = Some(i64::MAX);
        assert_empty(&stale);
    }
}

#[test]
fn missing_malformed_and_foreign_home_selections_never_use_container_history() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    transcript(&container, "unrelated");
    for source in [
        "/home/missing",
        "C:\\Users\\missing",
        "/home/alice/../",
        "/home/./alice",
        "~/\n",
        "C::\\Users\\alice",
        "/home/alice:invalid/",
        "~/.unrelated/",
        "/srv/workspace/",
    ] {
        assert_empty(&context(&container, source));
    }
    // A present non-directory leaf is never evidence of a contents-only copy.
    fs::write(container.join("alice"), b"not a home directory").unwrap();
    for source in ["/home/alice", "/home/alice/"] {
        assert_empty(&context(&container, source));
    }
}

#[cfg(unix)]
#[test]
fn linked_home_boundaries_and_provider_children_do_not_escape_or_broaden() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    let outside = temp.path().join("outside");
    transcript(&container, "container-sibling");
    transcript(&outside, "outside");
    std::os::unix::fs::symlink(&outside, container.join("alice")).unwrap();
    for source in ["/home/alice", "/home/alice/"] {
        assert_empty(&context(&container, source));
    }
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&container, &alias).unwrap();
    assert_empty(&context(&alias, "~/"));

    for child in [".config", ".config/manicode", ".config/manicode/projects"] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let outside = temp.path().join("outside");
        transcript(&outside, "outside");
        let link = container.join(child);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(outside.join(child), link).unwrap();
        assert_empty(&context(&container, "~/"));
    }
}

#[test]
fn home_mirror_exclusions_apply_before_discovery_and_parsing() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    let home = container.join("alice");
    let selected = transcript(&home, "selected");
    transcript(&container, "outside-the-selected-home");
    for (mode, excluded) in [
        ("home", home),
        ("transcript", selected.clone()),
        ("state", selected.with_file_name("run-state.json")),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "codebuff_home_exclusion_subprocess",
                "--nocapture",
            ])
            .env("FAD_CODEBUFF_HOME_MIRROR", &container)
            .env("FAD_CODEBUFF_HOME_EXCLUSION_MODE", mode)
            .env("CASS_EXCLUDE_PATHS", excluded)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn codebuff_home_exclusion_subprocess() {
    let Some(container) = std::env::var_os("FAD_CODEBUFF_HOME_MIRROR").map(PathBuf::from) else {
        return;
    };
    let ctx = context(&container, "/home/alice");
    if std::env::var("FAD_CODEBUFF_HOME_EXCLUSION_MODE").unwrap() == "state" {
        let connector = CodebuffConnector::new();
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages[0].content, "selected");
        assert!(conversations[0].workspace.is_none());
    } else {
        assert_empty(&ctx);
    }
}
