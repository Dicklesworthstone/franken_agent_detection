//! Public Aider source selection with isolated cwd and environment settings.
//! Unix home lookup honors HOME; Windows uses the known-folder API instead.
#![cfg(all(feature = "connectors", unix))]

use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    AiderConnector, Connector, DiscoveredSourceRole, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot, SourceScanHooks,
};
use tempfile::TempDir;

const CHILD_ROOT: &str = "FAD_AIDER_SCOPE_ROOT";
const CHILD_DATA: &str = "FAD_AIDER_SCOPE_DATA";
const CHILD_ROOTS: &str = "FAD_AIDER_SCOPE_EXPLICIT_ROOTS";
const CHILD_EXPECTED: &str = "FAD_AIDER_SCOPE_EXPECTED";
const CHILD_SINCE: &str = "FAD_AIDER_SCOPE_SINCE";
const HISTORY: &str = ".aider.chat.history.md";

struct Fixture {
    _root: TempDir,
    root: PathBuf,
    files: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        let tempdir = TempDir::new().unwrap();
        let root = std::fs::canonicalize(tempdir.path()).unwrap();
        let files = [
            "home",
            "home/project",
            "cwd",
            "selected",
            "selected/nested",
            "cassie/project",
            "cassette-player",
            "CASSANDRA/project",
            "cass-state/mirror/project",
            ".cass/mirror/project",
            "archive.CASS.state/mirror/project",
            "marked-state/mirror/project",
            "configured",
            "configured/nested",
        ]
        .into_iter()
        .map(|directory| {
            let parent = root.join(directory);
            std::fs::create_dir_all(&parent).unwrap();
            let path = parent.join(HISTORY);
            std::fs::write(
                &path,
                format!("#### User in {directory}\nAssistant in {directory}\n"),
            )
            .unwrap();
            path
        })
        .collect();
        std::fs::write(root.join("marked-state/agent_search.db"), []).unwrap();
        Self {
            _root: tempdir,
            root,
            files,
        }
    }

    fn run(
        &self,
        data_dir: &str,
        override_root: Option<&str>,
        explicit_roots: &[&str],
        expected: &[(&str, &str)],
        since_ts: Option<i64>,
    ) {
        let original: Vec<_> = self
            .files
            .iter()
            .map(|path| {
                (
                    std::fs::read(path).unwrap(),
                    std::fs::metadata(path).unwrap().modified().unwrap(),
                )
            })
            .collect();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "aider_scope_child", "--nocapture"])
            .current_dir(self.root.join("cwd"))
            .env("HOME", self.root.join("home"))
            .env("USERPROFILE", self.root.join("home"))
            .env(CHILD_ROOT, &self.root)
            .env(CHILD_DATA, data_dir)
            .env(CHILD_ROOTS, serde_json::to_string(explicit_roots).unwrap())
            .env(CHILD_EXPECTED, serde_json::to_string(expected).unwrap())
            .env(CHILD_SINCE, serde_json::to_string(&since_ts).unwrap())
            .env_remove("AIDER_CHAT_HISTORY_FILE")
            .env_remove("CASS_AIDER_DATA_ROOT");
        if let Some(override_root) = override_root {
            command.env("CASS_AIDER_DATA_ROOT", self.root.join(override_root));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "data_dir={data_dir:?}, override={override_root:?}, roots={explicit_roots:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        for (path, (bytes, modified)) in self.files.iter().zip(original) {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }
    }
}

fn assert_conversations(conversations: &[NormalizedConversation], expected: &[PathBuf]) {
    let actual: Vec<_> = conversations
        .iter()
        .map(|conversation| {
            assert_eq!(conversation.agent_slug, "aider");
            assert_eq!(
                conversation.external_id.as_deref(),
                conversation.source_path.to_str(),
            );
            assert_eq!(
                conversation.workspace.as_deref(),
                conversation.source_path.parent(),
            );
            assert_eq!(conversation.messages.len(), 2);
            assert_eq!(conversation.messages[0].idx, 0);
            assert_eq!(conversation.messages[0].role, "user");
            assert!(conversation.messages[0].content.starts_with("User in "));
            assert_eq!(conversation.messages[1].idx, 1);
            assert_eq!(conversation.messages[1].role, "assistant");
            assert!(
                conversation.messages[1]
                    .content
                    .starts_with("Assistant in ")
            );
            conversation.source_path.clone()
        })
        .collect();
    // Comparing vectors checks both stable traversal order and no duplicates.
    assert_eq!(actual, expected);
}

#[test]
fn aider_scope_child() {
    let Some(root) = std::env::var_os(CHILD_ROOT) else {
        return;
    };
    let root = PathBuf::from(root);
    let data_dir = root.join(std::env::var(CHILD_DATA).unwrap());
    let explicit_roots: Vec<String> =
        serde_json::from_str(&std::env::var(CHILD_ROOTS).unwrap()).unwrap();
    let since_ts: Option<i64> = serde_json::from_str(&std::env::var(CHILD_SINCE).unwrap()).unwrap();
    let mut expected: Vec<(String, String)> =
        serde_json::from_str(&std::env::var(CHILD_EXPECTED).unwrap()).unwrap();
    expected.sort_by(|left, right| left.1.cmp(&right.1));
    let expected_sources: Vec<_> = expected.iter().map(|(_, path)| root.join(path)).collect();
    let remote = Origin::remote_with_host("archived-machine", "remote.example");
    let ctx = ScanContext::with_roots(
        data_dir,
        explicit_roots
            .iter()
            .map(|path| ScanRoot::remote(root.join(path), remote.clone(), Some(Platform::Linux)))
            .collect(),
        since_ts,
    );

    let connector = AiderConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), expected.len());
    for (source, (scan_root, source_path)) in discovered.iter().zip(&expected) {
        assert_eq!(source.provider_slug, "aider");
        assert_eq!(source.scan_root, root.join(scan_root));
        assert_eq!(source.source_path, root.join(source_path));
        assert_eq!(source.role, DiscoveredSourceRole::PrimarySessionLog);
        assert!(source.required_for_reconstruction);
        assert!(source.size_bytes.unwrap() > 0);
        assert!(source.modified_at_ms.is_some());
        assert_eq!(
            source.origin,
            if explicit_roots.is_empty() {
                Origin::local()
            } else {
                remote.clone()
            },
        );
        assert_eq!(
            source.platform,
            (!explicit_roots.is_empty()).then_some(Platform::Linux),
        );
    }

    let conversations = connector.scan(&ctx).unwrap();
    assert_conversations(&conversations, &expected_sources);
    let mut callback = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            callback.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_conversations(&callback, &expected_sources);
    assert_eq!(
        serde_json::to_value(&callback).unwrap(),
        serde_json::to_value(&conversations).unwrap(),
    );
    assert!(connector.supports_streaming_scan());
    assert!(connector.supports_source_boundaries());
    let mut boundary_fallback = Vec::new();
    connector
        .scan_with_source_boundaries(&ctx, &mut SourceScanHooks::default(), &mut |conversation| {
            boundary_fallback.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_conversations(&boundary_fallback, &expected_sources);
}

#[test]
fn exact_history_file_does_not_expand_to_sibling_projects() {
    Fixture::new().run(
        "selected/.aider.chat.history.md",
        None,
        &[],
        &[(
            "selected/.aider.chat.history.md",
            "selected/.aider.chat.history.md",
        )],
        None,
    );
}

#[test]
fn missing_exact_history_file_stays_scoped() {
    let mut fixture = Fixture::new();
    let missing = fixture.root.join("selected/.aider.chat.history.md");
    std::fs::remove_file(&missing).unwrap();
    // Retain the nested project's history, which the previous parent expansion
    // incorrectly emitted in place of the requested missing file.
    fixture.files.retain(|path| path != &missing);
    fixture.run("selected/.aider.chat.history.md", None, &[], &[], None);
}

#[test]
fn cass_substrings_in_user_and_project_names_do_not_redirect_scans() {
    let fixture = Fixture::new();
    for directory in ["cassie/project", "cassette-player", "CASSANDRA/project"] {
        let history = Path::new(directory).join(HISTORY);
        fixture.run(
            directory,
            None,
            &[],
            &[(directory, history.to_str().unwrap())],
            None,
        );
    }
}

#[test]
fn state_directory_names_and_database_marker_keep_live_fallback() {
    let fixture = Fixture::new();
    for directory in [
        "cass-state",
        "cass-state/mirror",
        ".cass",
        "archive.CASS.state",
        "marked-state",
    ] {
        fixture.run(
            directory,
            None,
            &[],
            &[
                ("cwd", "cwd/.aider.chat.history.md"),
                ("home", "home/.aider.chat.history.md"),
                ("home", "home/project/.aider.chat.history.md"),
            ],
            None,
        );
    }
}

#[test]
fn exact_file_in_state_directory_takes_precedence_over_name_heuristic() {
    let history = "cass-state/mirror/project/.aider.chat.history.md";
    Fixture::new().run(history, None, &[], &[(history, history)], None);
}

#[test]
fn environment_override_keeps_precedence_and_supports_exact_files() {
    let fixture = Fixture::new();
    for data_dir in ["cass-state", "selected/.aider.chat.history.md"] {
        let history = "configured/.aider.chat.history.md";
        fixture.run(data_dir, Some(history), &[], &[(history, history)], None);
    }
    fixture.run(
        "selected/.aider.chat.history.md",
        Some("configured"),
        &[],
        &[
            ("configured", "configured/.aider.chat.history.md"),
            ("configured", "configured/nested/.aider.chat.history.md"),
        ],
        None,
    );
    fixture.run("selected", Some("missing-override"), &[], &[], None);
}

#[test]
fn explicit_remote_roots_remain_exclusive_and_deduplicated() {
    let fixture = Fixture::new();
    let history = "cass-state/mirror/project/.aider.chat.history.md";
    fixture.run(
        "selected",
        Some("configured"),
        &[history, "cass-state/mirror", history],
        &[(history, history)],
        None,
    );
    fixture.run("selected", Some("configured"), &["missing-root"], &[], None);
}

#[test]
fn incremental_scan_filters_the_same_sources_as_discovery() {
    let history = "selected/.aider.chat.history.md";
    Fixture::new().run(history, None, &[], &[], Some(i64::MAX));
}

#[test]
fn native_announcements_attribute_only_subsequent_replies_in_the_same_run() {
    let temp = TempDir::new().unwrap();
    let file = temp.path().join(HISTORY);
    // Aider's get_announcements() prints "Model:" for a single model and
    // "Main model:" when a distinct weak model is also in use.
    std::fs::write(
        &file,
        concat!(
            "# aider chat started at 2026-01-01 10:00:00\n",
            "> Aider v0.86.1  \n> Model: gpt-4o with diff edit format  \n",
            "\n#### First line  \n####   \n#### Last line  \n",
            "\n#### Second prompt  \n\nFirst response.\n",
            "Main model: example in the answer\n",
            "````markdown\n```\n> Model: example in a fence\n",
            "#### /run example\n~~~\n````\n",
            "> Main model: claude-sonnet-4-5 with diff edit format  \n",
            "> Weak model: gpt-4o-mini  \n",
            "\n#### Summarize this snippet  \n#### ~~~sh  \n",
            "#### /run echo example  \n#### ~~~  \n\nSecond response.\n",
            "# aider chat started at 2026-01-02 10:00:00\n",
            "\n#### New run  \n\nThird response.\n",
        ),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(file)], None);
    let conversations = AiderConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    let prompts: Vec<_> = conversations
        .iter()
        .flat_map(|conversation| &conversation.messages)
        .filter(|m| m.role == "user")
        .collect();
    assert_eq!(prompts.len(), 4);
    assert_eq!(prompts[0].content, "First line\n\nLast line");
    assert_eq!(prompts[1].content, "Second prompt");
    assert!(prompts[2].invocations.is_empty());
    let replies: Vec<_> = conversations
        .iter()
        .flat_map(|conversation| &conversation.messages)
        .filter(|m| m.role == "assistant")
        .collect();
    assert_eq!(replies.len(), 3);
    assert!(replies[0].content.contains("#### /run example"));
    assert_eq!(replies[0].extra["model"], "gpt-4o");
    assert_eq!(replies[1].extra["model"], "claude-sonnet-4-5");
    assert!(replies[2].extra.get("model").is_none());
    assert_eq!(conversations[0].metadata["model"], "claude-sonnet-4-5");
    assert!(conversations[1].metadata.get("model").is_none());
}

#[test]
fn configured_chat_filename_is_exact_for_detection_and_all_scan_modes() {
    const MODE: &str = "FAD_AIDER_FILENAME_MODE";
    if let Ok(mode) = std::env::var(MODE) {
        let cwd = std::env::current_dir().unwrap();
        let selected = cwd.join("chosen/private log.md");
        let connector = AiderConnector::new();
        let default = ScanContext::local_default(cwd.join("cass-state"), None);
        let detected = connector.detect();
        if mode == "absent" || mode == "directory" {
            assert!(!detected.detected);
            assert!(
                connector
                    .discover_source_files(&default)
                    .unwrap()
                    .is_empty()
            );
            assert!(connector.scan(&default).unwrap().is_empty());
            return;
        }
        if mode == "cass-override" {
            assert_eq!(detected.root_paths, [cwd.join("other")]);
            assert_eq!(
                connector.scan(&default).unwrap()[0].source_path,
                cwd.join("other").join(HISTORY)
            );
            return;
        }
        assert_eq!(detected.root_paths, [selected.clone()]);
        for ctx in [
            default,
            ScanContext::with_roots(cwd.clone(), vec![ScanRoot::local(selected.clone())], None),
            ScanContext::with_roots(cwd.clone(), vec![ScanRoot::local(cwd.join("chosen"))], None),
        ] {
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources.len(), 1);
            assert_eq!(sources[0].source_path, selected);
            let mut completed = Vec::new();
            let mut delivered = Vec::new();
            connector
                .scan_with_source_boundaries(
                    &ctx,
                    &mut SourceScanHooks {
                        should_scan_source: None,
                        on_source_complete: Some(&mut |receipt| {
                            assert_eq!(receipt.conversations_emitted, 1);
                            completed.push(receipt.source.clone());
                            Ok(())
                        }),
                    },
                    &mut |conversation| {
                        delivered.push(conversation.source_path);
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(completed, sources);
            assert_eq!(delivered, [selected.clone()]);
        }
        // A separate root can have the same custom filename on this or
        // another host. The process-local environment does not select it.
        for root in [
            ScanRoot::local(cwd.join("unrelated")),
            ScanRoot::remote(cwd.join("chosen"), Origin::remote("remote"), None),
        ] {
            let ctx = ScanContext::with_roots(cwd.clone(), vec![root], None);
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
        return;
    }
    let temp = TempDir::new().unwrap();
    for path in [
        "chosen/private log.md",
        "unrelated/private log.md",
        "other/.aider.chat.history.md",
        HISTORY,
    ] {
        let path = temp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#### User prompt\nAssistant reply\n").unwrap();
    }
    for (mode, path) in [
        ("selected", "chosen/private log.md"),
        ("absent", "missing/chat.md"),
        ("directory", "other"),
        ("cass-override", "chosen/private log.md"),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "configured_chat_filename_is_exact_for_detection_and_all_scan_modes",
                "--nocapture",
            ])
            .current_dir(temp.path())
            .env(MODE, mode)
            .env("AIDER_CHAT_HISTORY_FILE", path)
            .env("HOME", temp.path())
            .env_remove("CASS_AIDER_DATA_ROOT")
            .env_remove("CASS_EXCLUDE_PATHS");
        if mode == "cass-override" {
            command.env("CASS_AIDER_DATA_ROOT", temp.path().join("other"));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn exact_history_owns_alias_overlaps_and_workspace_rewrites() {
    let temp = TempDir::new().unwrap();
    let project = temp.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let file = project.join(HISTORY);
    std::fs::write(&file, "#### Question\nAnswer\n").unwrap();
    let alias = temp.path().join("broad-alias");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let broad = ScanRoot::local(alias);
    let exact = ScanRoot::remote(file.clone(), Origin::remote("project-host"), None)
        .with_rewrite(project.to_str().unwrap(), "/mapped/project");
    let connector = AiderConnector::new();
    for roots in [
        vec![broad.clone(), exact.clone()],
        vec![exact.clone(), broad],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source_path, file);
        assert_eq!(discovered[0].scan_root, file);
        assert_eq!(discovered[0].origin, exact.origin);
        let rows = connector.scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].workspace.as_deref(),
            Some(Path::new("/mapped/project"))
        );
    }
}
