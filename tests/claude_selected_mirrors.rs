//! Claude mirrors retain their selected scope and original transcript identities.
#![cfg(feature = "connectors")]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    ClaudeCodeConnector, Connector, DiscoveredSourceRole, Origin, Platform, ScanContext, ScanRoot,
    SourceScanHooks,
};
use serde_json::json;

const TRANSCRIPT: &[u8] = concat!(
    "{\"type\":\"user\",\"sessionId\":\"native-session\",\"cwd\":\"/remote/work/app\",",
    "\"timestamp\":1700000000000,\"message\":{\"role\":\"user\",\"content\":\"selected prompt\"}}\n",
    "{\"type\":\"assistant\",\"sessionId\":\"native-session\",\"timestamp\":1700000001000,",
    "\"message\":{\"role\":\"assistant\",\"content\":\"selected reply\"}}\n"
).as_bytes();

fn put(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, TRANSCRIPT).unwrap();
}

fn remote(container: PathBuf, source: &str) -> ScanRoot {
    ScanRoot::remote(
        container,
        Origin::remote_with_host("laptop", "alice@laptop"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
    .with_agent_rewrite("/remote/work", "/local/work", vec!["claude".into()])
}

fn context(root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(root.path.join("unused-state"), vec![root], None)
}

fn assert_transcript(root: ScanRoot, file: &Path, expected_id: &str, parent: Option<&str>) {
    let connector = ClaudeCodeConnector::new();
    let origin = root.origin.clone();
    let ctx = context(root);
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 1, "{ctx:?}");
    assert_eq!(discovered[0].source_path, file);
    assert_eq!(discovered[0].origin, origin);
    assert_eq!(discovered[0].platform, Some(Platform::Linux));
    assert_eq!(discovered[0].role, DiscoveredSourceRole::PrimarySessionLog);
    let collected = connector.scan(&ctx).unwrap();
    assert_eq!(collected.len(), 1);
    assert_eq!(
        collected[0].external_id.as_deref(),
        Some(expected_id),
        "{ctx:?}"
    );
    assert_eq!(collected[0].source_path, file);
    assert_eq!(collected[0].messages.len(), 2);
    assert_eq!(collected[0].messages[0].content, "selected prompt");
    assert_eq!(collected[0].messages[1].content, "selected reply");
    assert_eq!(
        collected[0].workspace.as_deref(),
        Some(Path::new("/local/work/app"))
    );
    assert_eq!(
        collected[0].metadata["cass"]["workspace_original"],
        "/remote/work/app"
    );
    assert_eq!(collected[0].metadata["sidechain"], parent.is_some());
    assert_eq!(collected[0].metadata["parentSessionId"].as_str(), parent);
    let mut streamed = Vec::new();
    let mut completed = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion| {
                    completed.push(completion.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                streamed.push(conversation.external_id);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(streamed, [Some(expected_id.to_owned())]);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].source, discovered[0]);
    assert_eq!(completed[0].conversations_emitted, 1);
    assert_eq!(fs::read(file).unwrap(), TRANSCRIPT);
    let mut incremental = ctx;
    incremental.since_ts = Some(i64::MAX);
    assert!(
        connector
            .discover_source_files(&incremental)
            .unwrap()
            .is_empty()
    );
    assert!(connector.scan(&incremental).unwrap().is_empty());
}

#[test]
fn selected_project_subtrees_preserve_full_store_identity_across_copy_layouts() {
    for store in [
        ".claude/projects",
        ".config/claude/projects",
        ".config/claude-code/projects",
        "custom-xdg/claude-code/projects",
    ] {
        for (selected, relative, parent) in [
            ("project-a", "main.jsonl", None),
            (
                "project-a/session-a",
                "subagents/agent-one.jsonl",
                Some("session-a"),
            ),
            (
                "project-a/session-a/subagents",
                "agent-one.jsonl",
                Some("session-a"),
            ),
            ("project-a/.claude", "main.jsonl", None),
        ] {
            for (slash, retained) in [(false, true), (true, true), (true, false)] {
                let temp = tempfile::tempdir().unwrap();
                let container = temp.path().join("opaque-transport");
                let payload = if retained {
                    container.join(Path::new(selected).file_name().unwrap())
                } else {
                    container.clone()
                };
                let file = payload.join(relative);
                put(&file);
                if retained {
                    put(&container.join("unselected.jsonl"));
                    let decoy = container.join(".claude/projects/decoy/other.jsonl");
                    if !decoy.starts_with(&payload) {
                        put(&decoy);
                    }
                }
                let source = format!("~/{store}/{selected}{}", if slash { "/" } else { "" });
                let expected = Path::new(selected)
                    .join(relative)
                    .to_string_lossy()
                    .into_owned();
                assert_transcript(remote(container, &source), &file, &expected, parent);
            }
        }
    }
}

#[test]
fn individually_copied_subagents_keep_distinct_original_parent_namespaces() {
    let temp = tempfile::tempdir().unwrap();
    let mut roots = Vec::new();
    let mut expected = HashSet::new();
    for (parent, source) in [
        (
            "parent-a",
            "~/.claude/projects/project/parent-a/subagents/agent-same.jsonl",
        ),
        (
            "parent-b",
            "C:\\Users\\alice\\.claude\\projects\\project\\parent-b\\subagents\\agent-same.jsonl",
        ),
    ] {
        let container = temp.path().join(parent);
        let file = container.join("agent-same.jsonl");
        put(&file);
        put(&container.join("nested/agent-same.jsonl"));
        put(&container.join(".claude/projects/decoy/main.jsonl"));
        let id = format!("project/{parent}/subagents/agent-same.jsonl");
        let root = remote(container, source);
        assert_transcript(root.clone(), &file, &id, Some(parent));
        expected.insert(id);
        roots.push(root.clone());
        roots.push(root);
    }
    let ctx = ScanContext::with_roots(temp.path().join("state"), roots, None);
    let connector = ClaudeCodeConnector::new();
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 2);
    let actual = connector
        .scan(&ctx)
        .unwrap()
        .into_iter()
        .map(|conversation| conversation.external_id.unwrap())
        .collect::<HashSet<_>>();
    assert_eq!(actual, expected);
}

#[test]
fn application_store_and_home_copies_expand_only_known_session_stores() {
    for (source, relative) in [
        ("~/.claude", "projects/project/main.jsonl"),
        ("~/.claude/projects", "project/main.jsonl"),
        ("~/.config", "claude-code/projects/project/main.jsonl"),
        ("~/.config/claude", "projects/project/main.jsonl"),
        ("/home/alice", ".config/claude/projects/project/main.jsonl"),
        ("/custom/xdg/claude-code", "projects/project/main.jsonl"),
        ("/home/alice", ".claude/projects/project/main.jsonl"),
        (
            "C:\\Users\\alice",
            ".config/claude-code/projects/project/main.jsonl",
        ),
    ] {
        for (slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque-transport");
            let leaf = source.rsplit(['/', '\\']).next().unwrap();
            let payload = if retained {
                container.join(leaf)
            } else {
                container.clone()
            };
            let file = payload.join(relative);
            put(&file);
            if retained {
                put(&container.join("unselected.jsonl"));
                let decoy = container.join(".claude/projects/decoy/main.jsonl");
                if !decoy.starts_with(&payload) {
                    put(&decoy);
                }
            }
            let source = format!("{source}{}", if slash { "/" } else { "" });
            assert_transcript(
                remote(container, &source),
                &file,
                "project/main.jsonl",
                None,
            );
        }
    }
}

#[test]
fn desktop_file_mirrors_preserve_metadata_only_sessions_and_source_roles() {
    for store in ["claude-code-sessions", "local-agent-mode-sessions"] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque");
        fs::create_dir_all(&container).unwrap();
        let file = container.join("desktop.json");
        fs::write(
            &file,
            json!({
                "title":"Desktop title", "cwd":"/remote/work/app", "cliSessionId":"cli-123",
                "sessionId":"desktop-456", "createdAt":1700000000000_i64
            })
            .to_string(),
        )
        .unwrap();
        put(&container.join("unselected.jsonl"));
        let source = format!("~/Library/Application Support/Claude/{store}/account/desktop.json");
        let ctx = context(remote(container, &source));
        let connector = ClaudeCodeConnector::new();
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].role, DiscoveredSourceRole::MetadataSidecar);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        assert_eq!(conversation.external_id.as_deref(), Some("cli-123"));
        assert_eq!(conversation.title.as_deref(), Some("Desktop title"));
        assert_eq!(conversation.metadata["bodyAvailable"], false);
        assert_eq!(
            conversation.metadata["source"],
            "claude_code_desktop_sidecar"
        );
        assert_eq!(conversation.messages[0].role, "system");
        assert!(
            conversation.messages[0]
                .content
                .contains("Conversation body unavailable")
        );
    }
}

#[test]
fn whole_home_copies_include_native_xdg_and_existing_desktop_layouts() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    let home = container.join("alice");
    put(&home.join(".claude/projects/native/main.jsonl"));
    put(&home.join(".config/claude-code/projects/xdg/main.jsonl"));
    for store in ["claude-code-sessions", "local-agent-mode-sessions"] {
        let file = home
            .join("Library/Application Support/Claude")
            .join(store)
            .join("account/desktop.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(
            file,
            json!({"title":store,"cliSessionId":store}).to_string(),
        )
        .unwrap();
    }
    put(&home.join(".other/projects/foreign.jsonl"));
    put(&container.join(".claude/projects/unselected/main.jsonl"));
    let ctx = context(remote(container, "/Users/alice"));
    let connector = ClaudeCodeConnector::new();
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 4);
    let ids: HashSet<_> = connector
        .scan(&ctx)
        .unwrap()
        .into_iter()
        .map(|conversation| conversation.external_id.unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "native/main.jsonl",
            "xdg/main.jsonl",
            "claude-code-sessions",
            "local-agent-mode-sessions"
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    );
}

#[test]
fn missing_malformed_foreign_and_unsupported_selections_never_scan_container_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    put(&container.join("selected.jsonl"));
    put(&container.join(".claude/projects/decoy/main.jsonl"));
    put(&container.join("selected.txt"));
    for source in [
        "~/.claude/projects/missing",
        "~/.claude/projects/missing.jsonl",
        "~/.claude-backup/projects/selected.jsonl",
        "~/.claude/projects-old/selected.jsonl",
        "~/.claude/projects/../selected.jsonl",
        "~/.claude/projects/./selected.jsonl",
        "~/.claude/projects/\nselected.jsonl",
        "~/.claude/projects/bad:part/selected.jsonl",
        "~/arbitrary/selected.jsonl",
        "~/.claude/credentials.json",
        "~/.claude/projects/selected.txt",
        "",
        "/",
    ] {
        let ctx = context(remote(container.clone(), source));
        let connector = ClaudeCodeConnector::new();
        assert!(
            connector.discover_source_files(&ctx).unwrap().is_empty(),
            "{source}"
        );
        assert!(connector.scan(&ctx).unwrap().is_empty(), "{source}");
    }
}

#[cfg(unix)]
#[test]
fn mirror_containers_selected_payloads_and_nested_sources_do_not_follow_links() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    put(&outside.join("main.jsonl"));
    let container = temp.path().join("opaque");
    put(&container.join(".claude/projects/decoy/main.jsonl"));
    symlink(&outside, container.join("project")).unwrap();
    symlink(outside.join("main.jsonl"), container.join("main.jsonl")).unwrap();
    let alias = temp.path().join("linked-container");
    symlink(&container, &alias).unwrap();
    for (selected, source) in [
        (&container, "~/.claude/projects/project"),
        (&container, "~/.claude/projects/project/"),
        (&container, "~/.claude/projects/project/main.jsonl"),
        (&alias, "~/.claude/projects/project/main.jsonl"),
    ] {
        let ctx = context(remote(selected.clone(), source));
        assert!(
            ClaudeCodeConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
        assert!(ClaudeCodeConnector::new().scan(&ctx).unwrap().is_empty());
    }
    fs::remove_file(container.join("project")).unwrap();
    fs::create_dir_all(container.join("project")).unwrap();
    symlink(
        outside.join("main.jsonl"),
        container.join("project/linked.jsonl"),
    )
    .unwrap();
    symlink(&outside, container.join("project/linked-directory")).unwrap();
    let selected = container.join("project/main.jsonl");
    put(&selected);
    assert_transcript(
        remote(container, "~/.claude/projects/project"),
        &selected,
        "project/main.jsonl",
        None,
    );
    assert_eq!(fs::read(outside.join("main.jsonl")).unwrap(), TRANSCRIPT);
}

#[test]
fn exclusions_and_overlapping_selections_match_discovery_and_streaming() {
    const CHILD: &str = "FAD_CLAUDE_MIRROR_EXCLUSION_CHILD";
    if let Some(directory) = std::env::var_os(CHILD) {
        let container = PathBuf::from(directory);
        for source in [
            "~/.claude/projects/project",
            "~/.claude/projects/project/main.jsonl",
        ] {
            let ctx = context(remote(container.clone(), source));
            assert!(
                ClaudeCodeConnector::new()
                    .discover_source_files(&ctx)
                    .unwrap()
                    .is_empty()
            );
            assert!(ClaudeCodeConnector::new().scan(&ctx).unwrap().is_empty());
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    put(&container.join("project/main.jsonl"));
    put(&container.join("main.jsonl"));
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exclusions_and_overlapping_selections_match_discovery_and_streaming",
            "--nocapture",
        ])
        .env(CHILD, &container)
        .env("CASS_EXCLUDE_PATHS", &container)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    // Hosts may supply both a watched store and an exact file in the same scan.
    let store = temp.path().join("native/.claude/projects");
    let file = store.join("project/main.jsonl");
    put(&file);
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![ScanRoot::local(store), ScanRoot::local(file)],
        None,
    );
    let connector = ClaudeCodeConnector::new();
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
}

#[test]
fn local_profiles_projects_and_watch_roots_share_the_same_transcript_identity() {
    let connector = ClaudeCodeConnector::new();
    let temp = tempfile::tempdir().unwrap();
    for name in [".claude", ".config/claude", ".config/claude-code"] {
        let profile = temp.path().join(name);
        let projects = profile.join("projects");
        // A nested project may itself be named "projects".
        let project = projects.join("project-a").join("projects");
        let file = project.join("main.jsonl");
        put(&file);
        put(&profile.join("plugins/unrelated.jsonl"));
        fs::write(profile.join(".credentials.json"), b"{}").unwrap();
        for selection in [&profile, &projects, &project, &file] {
            for ctx in [
                ScanContext::local_default(selection.clone(), None),
                context(ScanRoot::local(selection.clone())),
            ] {
                let sources = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(sources.len(), 1, "{ctx:?}");
                assert_eq!(sources[0].source_path, file);
                let rows = connector.scan(&ctx).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    rows[0].external_id.as_deref().map(Path::new),
                    Some(Path::new("project-a/projects/main.jsonl"))
                );
                let mut completions = Vec::new();
                connector
                    .scan_with_source_boundaries(
                        &ctx,
                        &mut SourceScanHooks {
                            should_scan_source: None,
                            on_source_complete: Some(&mut |completion| {
                                completions.push(completion.source.clone());
                                Ok(())
                            }),
                        },
                        &mut |_| Ok(()),
                    )
                    .unwrap();
                assert_eq!(completions, sources);
            }
        }
    }
}

#[test]
fn custom_export_directories_keep_their_selected_root_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("my-repository/claude-code");
    let file = root.join("sample/session.jsonl");
    put(&file);
    let ctx = context(ScanRoot::local(root));
    let rows = ClaudeCodeConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_path, file);
    assert_eq!(
        rows[0].external_id.as_deref().map(Path::new),
        Some(Path::new("sample/session.jsonl"))
    );
}

#[test]
fn remote_probe_roots_select_claude_transcript_directories() {
    let (_, roots) = franken_agent_detection::default_probe_paths_tilde()
        .into_iter()
        .find(|(slug, _)| *slug == "claude")
        .unwrap();
    for store in [
        "~/.claude/projects",
        "~/.config/claude/projects",
        "~/.config/claude-code/projects",
    ] {
        assert!(roots.iter().any(|root| root == store));
    }
    assert!(!roots.iter().any(|root| matches!(
        root.as_str(),
        "~/.claude" | "~/.config/claude" | "~/.config/claude-code"
    )));
}

#[cfg(unix)]
#[test]
fn automatic_scans_and_detected_roots_agree_for_legacy_and_redirected_profiles() {
    const EXPECTED: &str = "FAD_CLAUDE_DETECTED_TRANSCRIPT";
    if let Some(file) = std::env::var_os(EXPECTED) {
        let file = PathBuf::from(file);
        let connector = ClaudeCodeConnector::new();
        let detection = connector.detect();
        assert!(detection.detected);
        // An ordinary indexer data directory requests automatic discovery.
        for path in std::iter::once(PathBuf::from("indexer-data")).chain(detection.root_paths) {
            let ctx = ScanContext::local_default(path, None);
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources.len(), 1, "{ctx:?}");
            assert_eq!(sources[0].source_path, file);
            let rows = connector.scan(&ctx).unwrap();
            assert_eq!(rows.len(), 1, "{ctx:?}");
            assert_eq!(rows[0].source_path, file);
            assert_eq!(rows[0].external_id.as_deref(), Some("project/main.jsonl"));
        }
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    for (name, layout) in [
        ("legacy", ".config/claude"),
        ("default-xdg", ".config/claude-code"),
        ("xdg", "custom-xdg/claude-code"),
        ("redirected", "account-a"),
    ] {
        let home = temp.path().join(name);
        let profile = home.join(layout);
        let file = profile.join("projects/project/main.jsonl");
        put(&file);
        put(&profile.join("plugins/unrelated.jsonl"));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "automatic_scans_and_detected_roots_agree_for_legacy_and_redirected_profiles",
            ])
            .current_dir(&home)
            .env("HOME", &home)
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("CASS_EXCLUDE_PATHS")
            .env(EXPECTED, &file);
        if name == "redirected" {
            put(&home.join(".claude/projects/unselected/other.jsonl"));
            command.env("CLAUDE_CONFIG_DIR", profile);
        } else if name == "xdg" {
            command.env("XDG_CONFIG_HOME", home.join("custom-xdg"));
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
