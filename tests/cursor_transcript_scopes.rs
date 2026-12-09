#![cfg(feature = "connectors")]

//! Native Cursor JSONL layouts, including delegated histories and exact watches.
//! The content shape extends the existing Cursor fixtures. Separate child
//! transcripts and divergent same-ID top-level copies are documented at:
//! https://forum.cursor.com/t/166681 and https://forum.cursor.com/t/176569.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, CursorConnector, DiscoveredSourceRole, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot,
};
use serde_json::json;

fn transcript(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines = [
        json!({"role":"user","timestamp":"2026-01-01T00:00:00Z",
            "message":{"content":[{"type":"text","text":text}]}}),
        json!({"role":"assistant","timestamp":"2026-01-01T00:00:01Z",
            "message":{"content":[{"type":"text","text":"investigated"},
                {"type":"tool_use","id":"read-1","name":"Read","input":{"path":"src/main.rs"}}]}}),
        json!({"type":"turn_ended","status":"success"}),
    ];
    fs::write(
        path,
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
}

fn workspace(project: &Path) -> PathBuf {
    let path = project.join(".workspace-trusted");
    fs::write(
        &path,
        json!({"workspacePath":"/remote/work/my-project"}).to_string(),
    )
    .unwrap();
    path
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.join("unused-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn ids(conversations: &[NormalizedConversation]) -> BTreeSet<&str> {
    conversations
        .iter()
        .filter_map(|conversation| conversation.external_id.as_deref())
        .collect()
}

fn primary_paths(ctx: &ScanContext) -> BTreeSet<PathBuf> {
    CursorConnector::new()
        .discover_source_files(ctx)
        .unwrap()
        .into_iter()
        .filter(|source| source.role == DiscoveredSourceRole::PrimarySessionLog)
        .map(|source| source.source_path)
        .collect()
}

fn populate(project: &Path) -> Vec<PathBuf> {
    let transcripts = project.join("agent-transcripts");
    let paths: Vec<_> = [
        "parent/parent.jsonl",
        "child.jsonl",
        "parent/subagents/child.jsonl",
        "other/subagents/child.jsonl",
    ]
    .iter()
    .map(|relative| transcripts.join(relative))
    .collect();
    for (index, path) in paths.iter().enumerate() {
        transcript(path, &format!("independent history {index}"));
    }
    workspace(project);
    paths
}

#[test]
fn flat_primary_and_parent_scoped_children_preserve_complete_independent_histories() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    let paths = populate(&project);
    // A JSONL file in a native-looking but unsupported location is not a session.
    transcript(
        &project.join("agent-transcripts/parent/notes.jsonl"),
        "unrelated notes",
    );
    transcript(
        &project.join("agent-transcripts/parent/subagents/deeper/deeper.jsonl"),
        "unsupported nesting",
    );
    transcript(&project.join("unrelated.jsonl"), "unrelated export");
    let connector = CursorConnector::new();
    let ctx = context(temp.path());
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(
        ids(&conversations),
        BTreeSet::from([
            "parent",
            "child",
            "parent/subagents/child",
            "other/subagents/child"
        ])
    );
    assert_eq!(primary_paths(&ctx), paths.iter().cloned().collect());
    for conversation in &conversations {
        assert_eq!(conversation.agent_slug, "cursor");
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/remote/work/my-project"))
        );
        assert_eq!(conversation.metadata["cursor_project_dir"], "project-slug");
        assert_eq!(conversation.messages.len(), 2);
        assert!(
            conversation.messages[0]
                .content
                .starts_with("independent history ")
        );
        assert_eq!(conversation.messages[1].invocations.len(), 1);
        assert_eq!(conversation.messages[1].invocations[0].name, "Read");
        assert_eq!(
            conversation.messages[1].invocations[0].call_id.as_deref(),
            Some("read-1")
        );
        if let Some(parent) = conversation.metadata["parent_session_id"].as_str() {
            assert_eq!(conversation.metadata["native_session_id"], "child");
            assert_eq!(conversation.metadata["is_sidechain"], true);
            assert_eq!(
                conversation.external_id.as_deref(),
                Some(format!("{parent}/subagents/child").as_str())
            );
        } else {
            assert!(conversation.metadata.get("is_sidechain").is_none());
        }
    }
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&conversations).unwrap()
    );
}

#[test]
fn exact_files_and_subtrees_keep_identity_and_do_not_read_sibling_histories() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    let paths = populate(&project);
    let connector = CursorConnector::new();
    for (path, expected) in paths.iter().zip([
        "parent",
        "child",
        "parent/subagents/child",
        "other/subagents/child",
    ]) {
        for ctx in [
            context(path),
            ScanContext::local_default(path.clone(), None),
        ] {
            let before = fs::read(path).unwrap();
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(ids(&conversations), BTreeSet::from([expected]));
            assert_eq!(conversations[0].source_path, *path);
            assert_eq!(
                conversations[0].workspace.as_deref(),
                Some(Path::new("/remote/work/my-project"))
            );
            assert_eq!(primary_paths(&ctx), BTreeSet::from([path.clone()]));
            assert_eq!(fs::read(path).unwrap(), before);
        }
    }
    let child_scope = paths[2].parent().unwrap();
    assert_eq!(
        ids(&connector.scan(&context(child_scope)).unwrap()),
        BTreeSet::from(["parent/subagents/child"])
    );
    for missing in [
        child_scope.join("deleted.jsonl"),
        project.join("agent-transcripts/missing"),
    ] {
        for ctx in [
            context(&missing),
            ScanContext::local_default(missing.clone(), None),
        ] {
            assert!(connector.scan(&ctx).unwrap().is_empty());
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        }
    }
}

#[test]
fn overlapping_roots_keep_the_exact_roots_provenance_and_workspace_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    let paths = populate(&project);
    let origin = Origin::remote_with_host("selected-laptop", "dev@selected-laptop");
    let exact = ScanRoot::remote(paths[2].clone(), origin.clone(), Some(Platform::Linux))
        .with_rewrite("/remote/work", "/indexed");
    let broader = ScanRoot::local(project).with_rewrite("/remote/work", "/incorrect");
    for roots in [
        vec![broader.clone(), exact.clone()],
        vec![exact.clone(), broader.clone(), exact.clone()],
    ] {
        let ctx = ScanContext::with_roots(temp.path().join("state"), roots, None);
        let connector = CursorConnector::new();
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 4);
        let child = conversations
            .iter()
            .find(|conversation| {
                conversation.external_id.as_deref() == Some("parent/subagents/child")
            })
            .unwrap();
        assert_eq!(
            child.workspace.as_deref(),
            Some(Path::new("/indexed/my-project"))
        );
        let discovered = connector.discover_source_files(&ctx).unwrap();
        let source = discovered
            .iter()
            .find(|source| source.source_path == paths[2])
            .unwrap();
        assert_eq!(source.origin, origin);
        assert_eq!(source.platform, Some(Platform::Linux));
    }
}

#[test]
fn project_metadata_changes_and_deletions_refresh_flat_and_child_histories() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    let paths = populate(&project);
    let marker = project.join(".workspace-trusted");
    for path in paths.iter().chain(std::iter::once(&marker)) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1)))
            .unwrap();
    }
    let connector = CursorConnector::new();
    let mut ctx = context(&project);
    ctx.since_ts = Some(1_700_000_000_000);
    assert!(connector.scan(&ctx).unwrap().is_empty());
    workspace(&project);
    assert_eq!(connector.scan(&ctx).unwrap().len(), 4);
    assert_eq!(primary_paths(&ctx).len(), 4);
    fs::remove_file(&marker).unwrap();
    let mut deleted_marker = context(&marker);
    deleted_marker.since_ts = ctx.since_ts;
    let refreshed = connector.scan(&deleted_marker).unwrap();
    assert_eq!(refreshed.len(), 4);
    assert!(
        refreshed
            .iter()
            .all(|conversation| conversation.workspace.is_none())
    );
    assert_eq!(primary_paths(&deleted_marker).len(), 4);
}

#[test]
fn copied_projects_subtrees_and_exact_files_preserve_child_identity_without_scope_escape() {
    for (source, relative, has_workspace) in [
        (
            "~/.cursor",
            "projects/project-slug/agent-transcripts/parent/subagents/child.jsonl",
            true,
        ),
        (
            "~/.cursor/projects",
            "project-slug/agent-transcripts/parent/subagents/child.jsonl",
            true,
        ),
        (
            "~/.cursor/projects/project-slug",
            "agent-transcripts/parent/subagents/child.jsonl",
            true,
        ),
        (
            "~/.cursor/projects/project-slug/agent-transcripts",
            "parent/subagents/child.jsonl",
            false,
        ),
        (
            "~/.cursor/projects/project-slug/agent-transcripts/parent",
            "subagents/child.jsonl",
            false,
        ),
        (
            "~/.cursor/projects/project-slug/agent-transcripts/parent/subagents",
            "child.jsonl",
            false,
        ),
        (
            r"C:\Users\dev\.cursor\projects\project-slug\agent-transcripts\parent\subagents",
            "child.jsonl",
            false,
        ),
    ] {
        for (slash, retain_basename) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let wrapper = temp.path().join("opaque-transport");
            let leaf = source.rsplit(['/', '\\']).next().unwrap();
            let payload = if retain_basename {
                wrapper.join(leaf)
            } else {
                wrapper.clone()
            };
            let file = payload.join(relative);
            transcript(&file, "copied delegated result");
            if has_workspace {
                let project = file
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap();
                workspace(project);
            }
            // A sibling transport store must never broaden an explicit copy.
            transcript(
                &wrapper.join("unrelated/.cursor/projects/other/agent-transcripts/noise.jsonl"),
                "outside scope",
            );
            if !wrapper.join(".workspace-trusted").exists() {
                fs::write(
                    wrapper.join(".workspace-trusted"),
                    json!({"workspacePath":"/outside"}).to_string(),
                )
                .unwrap();
            }
            let origin = Origin::remote("laptop");
            let trailing_separator = if source.contains('\\') { "\\" } else { "/" };
            let root = ScanRoot::remote(wrapper, origin.clone(), Some(Platform::Linux))
                .with_mirrored_source_path(format!(
                    "{source}{}",
                    if slash { trailing_separator } else { "" }
                ))
                .with_rewrite("/remote/work", "/indexed");
            let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
            let conversations = CursorConnector::new().scan(&ctx).unwrap();
            let label = format!("{source}, slash={slash}, retain={retain_basename}");
            assert_eq!(
                ids(&conversations),
                BTreeSet::from(["parent/subagents/child"]),
                "{label}"
            );
            let child = &conversations[0];
            assert_eq!(
                child.metadata["cursor_project_dir"], "project-slug",
                "{label}"
            );
            assert_eq!(child.metadata["parent_session_id"], "parent");
            assert_eq!(child.metadata["native_session_id"], "child");
            assert_eq!(
                child.workspace.as_deref(),
                has_workspace.then(|| Path::new("/indexed/my-project")),
                "{label}"
            );
            assert_eq!(primary_paths(&ctx), BTreeSet::from([file]));
            assert!(
                CursorConnector::new()
                    .discover_source_files(&ctx)
                    .unwrap()
                    .iter()
                    .all(|source| source.origin == origin)
            );
            let mut unchanged = ctx;
            unchanged.since_ts = Some(i64::MAX);
            assert!(CursorConnector::new().scan(&unchanged).unwrap().is_empty());
            assert!(
                CursorConnector::new()
                    .discover_source_files(&unchanged)
                    .unwrap()
                    .is_empty()
            );
        }
    }
    for (source, expected) in [
        (
            "~/.cursor/projects/project-slug/agent-transcripts/child.jsonl",
            "child",
        ),
        (
            "~/.cursor/projects/project-slug/agent-transcripts/parent/parent.jsonl",
            "parent",
        ),
        (
            "~/.cursor/projects/project-slug/agent-transcripts/parent/subagents/child.jsonl",
            "parent/subagents/child",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("opaque-exact-copy");
        let file = wrapper.join(source.rsplit('/').next().unwrap());
        transcript(&file, "exact copy");
        transcript(
            &wrapper.join("unrelated/agent-transcripts/noise.jsonl"),
            "outside scope",
        );
        let root = ScanRoot::remote(wrapper, Origin::remote("laptop"), None)
            .with_mirrored_source_path(source);
        for selection in [root.clone(), {
            let mut watched = root.clone();
            watched.path = file.clone();
            watched
        }] {
            let ctx = ScanContext::with_roots(temp.path().join("state"), vec![selection], None);
            let conversations = CursorConnector::new().scan(&ctx).unwrap();
            assert_eq!(ids(&conversations), BTreeSet::from([expected]));
            assert_eq!(
                conversations[0].metadata["cursor_project_dir"],
                "project-slug"
            );
            assert!(conversations[0].workspace.is_none());
            assert_eq!(primary_paths(&ctx), BTreeSet::from([file.clone()]));
        }
        fs::remove_file(&file).unwrap();
        let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
        assert!(CursorConnector::new().scan(&ctx).unwrap().is_empty());
        assert!(
            CursorConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn declared_exact_mirror_files_cannot_fall_back_to_different_native_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp
        .path()
        .join(".cursor/projects/local-project/agent-transcripts/actual.jsonl");
    transcript(&file, "physically selected history");
    let connector = CursorConnector::new();
    for declared in [
        "~/.cursor/projects/remote-project/agent-transcripts/missing.jsonl",
        "~/.cursor/projects/remote-project/agent-transcripts/parent/subagents/missing.jsonl",
        // A file outside any supported transcript layout cannot claim the
        // physically valid native transcript either.
        "~/.cursor/projects/remote-project/unsupported.jsonl",
    ] {
        let root = ScanRoot::remote(file.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path(declared);
        let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
        assert!(connector.scan(&ctx).unwrap().is_empty(), "{declared}");
        assert!(
            connector.discover_source_files(&ctx).unwrap().is_empty(),
            "{declared}"
        );
    }

    // A watcher is allowed to retain a directory's mirror identity while
    // selecting an intact native file below that copied directory.
    let root = ScanRoot::remote(file.clone(), Origin::remote("laptop"), None)
        .with_mirrored_source_path("~/.cursor/projects/local-project/agent-transcripts");
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
    assert_eq!(
        ids(&connector.scan(&ctx).unwrap()),
        BTreeSet::from(["actual"])
    );
    assert_eq!(primary_paths(&ctx), BTreeSet::from([file]));
}

#[test]
fn callback_cancellation_stops_before_later_delegated_histories() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    populate(&project);
    let mut delivered = 0;
    let error = CursorConnector::new()
        .scan_with_callback(&context(&project), &mut |_| {
            delivered += 1;
            anyhow::bail!("stop delegated replay")
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert!(error.to_string().contains("stop delegated replay"));
}

const CHILD: &str = "FAD_CURSOR_TRANSCRIPT_SCOPE_CHILD";

#[test]
fn cursor_transcript_environment_child() {
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    let ctx = context(&root);
    let conversations = CursorConnector::new().scan(&ctx).unwrap();
    let expected: Vec<String> =
        serde_json::from_str(&std::env::var("FAD_CURSOR_TRANSCRIPT_EXPECTED").unwrap()).unwrap();
    assert_eq!(
        ids(&conversations),
        expected.iter().map(String::as_str).collect()
    );
    assert_eq!(
        primary_paths(&ctx),
        conversations
            .iter()
            .map(|conversation| conversation.source_path.clone())
            .collect()
    );
    if std::env::var_os("FAD_CURSOR_TRANSCRIPT_NO_WORKSPACE").is_some() {
        assert!(
            conversations
                .iter()
                .all(|conversation| conversation.workspace.is_none())
        );
        assert!(
            CursorConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .iter()
                .all(|source| source.role != DiscoveredSourceRole::MetadataSidecar)
        );
    }
}

#[test]
fn subagent_opt_out_and_path_exclusions_match_discovery_without_global_env_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    let paths = populate(&project);
    for (skip, excluded, expected, no_workspace) in [
        ("1", PathBuf::new(), vec!["parent", "child"], false),
        (" TrUe ", PathBuf::new(), vec!["parent", "child"], false),
        ("yes", paths[0].clone(), vec!["child"], false),
        (
            "0",
            paths[2].clone(),
            vec!["parent", "child", "other/subagents/child"],
            false,
        ),
        (
            "false",
            project.join("agent-transcripts/parent"),
            vec!["child", "other/subagents/child"],
            false,
        ),
        (
            "",
            project.join(".workspace-trusted"),
            vec![
                "parent",
                "child",
                "parent/subagents/child",
                "other/subagents/child",
            ],
            true,
        ),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "cursor_transcript_environment_child",
                "--nocapture",
            ])
            .env(CHILD, &project)
            .env(
                "FAD_CURSOR_TRANSCRIPT_EXPECTED",
                serde_json::to_string(&expected).unwrap(),
            )
            .env("CASS_SKIP_SUBAGENTS", skip)
            .env("CASS_EXCLUDE_PATHS", &excluded)
            .env_remove("FAD_CURSOR_TRANSCRIPT_NO_WORKSPACE");
        if no_workspace {
            command.env("FAD_CURSOR_TRANSCRIPT_NO_WORKSPACE", "1");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "skip={skip}, excluded={}\n{}\n{}",
            excluded.display(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_project_roots_do_not_duplicate_the_same_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join(".cursor/projects/project-slug");
    populate(&project);
    let alias = temp.path().join("project-alias");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![ScanRoot::local(alias), ScanRoot::local(project)],
        None,
    );
    assert_eq!(CursorConnector::new().scan(&ctx).unwrap().len(), 4);
    assert_eq!(primary_paths(&ctx).len(), 4);
}

#[cfg(unix)]
#[test]
fn copied_subagent_symlinks_cannot_escape_the_selected_transport() {
    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("copy");
    let subagents = wrapper.join("subagents");
    fs::create_dir_all(&subagents).unwrap();
    let outside = temp.path().join("outside/child.jsonl");
    transcript(&outside, "outside source");
    std::os::unix::fs::symlink(&outside, subagents.join("child.jsonl")).unwrap();
    let root = ScanRoot::remote(wrapper, Origin::remote("laptop"), None).with_mirrored_source_path(
        "~/.cursor/projects/project-slug/agent-transcripts/parent/subagents",
    );
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
    assert!(CursorConnector::new().scan(&ctx).unwrap().is_empty());
    assert!(
        CursorConnector::new()
            .discover_source_files(&ctx)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn base_connector_registry_ingests_native_cursor_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp
        .path()
        .join(".cursor/projects/project/agent-transcripts/native.jsonl");
    transcript(&path, "available with the base connectors feature");
    let (_, factory) = franken_agent_detection::get_connector_factories()
        .into_iter()
        .find(|(slug, _)| *slug == "cursor")
        .expect("Cursor JSONL is registered in the base connector build");
    let conversations = factory().scan(&context(&path)).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].agent_slug, "cursor");
    assert_eq!(
        conversations[0].messages[0].content,
        "available with the base connectors feature"
    );
    assert_eq!(conversations[0].messages[1].invocations[0].name, "Read");
}

#[cfg(not(feature = "cursor"))]
#[test]
fn base_connector_does_not_read_sqlite_or_broaden_database_watches() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp
        .path()
        .join(".config/Cursor/User/globalStorage/state.vscdb");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(
        &database,
        b"SQLite must not be opened without the cursor feature",
    )
    .unwrap();
    let path = temp
        .path()
        .join(".cursor/projects/project/agent-transcripts/native.jsonl");
    transcript(&path, "native JSONL still works alongside a database");
    let connector = CursorConnector::new();
    let all = context(temp.path());
    assert_eq!(connector.scan(&all).unwrap().len(), 1);
    assert_eq!(primary_paths(&all), BTreeSet::from([path]));
    for selected in [database.clone(), database.with_file_name("state.vscdb-wal")] {
        assert!(connector.scan(&context(&selected)).unwrap().is_empty());
        assert!(
            connector
                .discover_source_files(&context(&selected))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn legacy_text_preserves_prompts_reasoning_calls_and_results() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join(".cursor/projects/my-project");
    let transcripts = project.join("agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let file = transcripts.join("legacy.txt");
    fs::write(
        &file,
        concat!(
            "\u{feff}user:\r\n<user_query>\r\nExplain this literal:\r\nassistant:\r\n",
            "[Tool call] Fake\r\n</user_query>\r\nassistant:\r\n",
            "[Thinking] Need to read it.\r\n[Tool call] Read\r\n  path: source.rs\r\n",
            "[Tool result] Read\r\n```text\r\nuser:\r\n```\r\nassistant:\r\nIt reads a file.",
        ),
    )
    .unwrap();
    workspace(&project);
    for ctx in [
        context(tmp.path()),
        ScanContext::local_default(file.clone(), None),
    ] {
        let conversations = CursorConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        let conv = &conversations[0];
        assert_eq!(conv.external_id.as_deref(), Some("legacy"));
        assert_eq!(conv.title.as_deref(), Some("Explain this literal:"));
        assert_eq!(
            conv.workspace.as_deref(),
            Some(Path::new("/remote/work/my-project"))
        );
        assert_eq!(primary_paths(&ctx), BTreeSet::from([file.clone()]));
        let messages = &conv.messages;
        assert_eq!(messages.len(), 5);
        assert_eq!(
            messages[0].content,
            "Explain this literal:\nassistant:\n[Tool call] Fake"
        );
        assert_eq!(messages[1].author.as_deref(), Some("reasoning"));
        assert_eq!(messages[1].content, "Need to read it.");
        let call = &messages[2].invocations[0];
        assert_eq!(call.name, "Read");
        assert_eq!(call.arguments, Some(json!("  path: source.rs")));
        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[3].author.as_deref(), Some("Read"));
        assert_eq!(messages[3].content, "```text\nuser:\n```");
        assert!(messages[3].invocations.is_empty());
        assert_eq!(messages[4].content, "It reads a file.");
    }
}

#[test]
fn migrated_projects_select_one_representation_and_exact_text_watches_stay_scoped() {
    let tmp = tempfile::tempdir().unwrap();
    let transcripts = tmp
        .path()
        .join(".cursor/projects/project/agent-transcripts");
    let jsonl = transcripts.join("session/session.jsonl");
    transcript(&jsonl, "modern copy");
    let legacy = transcripts.join("session.txt");
    fs::write(&legacy, "user:\nlegacy copy").unwrap();
    fs::write(
        transcripts.join("session/session.txt"),
        "user:\nunsupported layout",
    )
    .unwrap();
    let broad = context(tmp.path());
    assert_eq!(primary_paths(&broad), BTreeSet::from([jsonl]));
    let connector = CursorConnector::new();
    assert_eq!(
        connector.scan(&broad).unwrap()[0].messages[0].content,
        "modern copy"
    );
    let exact = context(&legacy);
    assert_eq!(primary_paths(&exact), BTreeSet::from([legacy]));
    assert_eq!(
        connector.scan(&exact).unwrap()[0].messages[0].content,
        "legacy copy"
    );
}

#[test]
fn copied_legacy_text_uses_the_remote_identity_and_skips_unrelated_files() {
    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("copy");
    fs::create_dir(&wrapper).unwrap();
    let file = wrapper.join("old.txt");
    fs::write(
        &file,
        "user:\nRecovered prompt\nassistant:\nRecovered answer",
    )
    .unwrap();
    fs::write(wrapper.join("other.txt"), "user:\nwrong source").unwrap();
    let root = ScanRoot::remote(wrapper, Origin::remote("archive"), None)
        .with_mirrored_source_path("/home/me/.cursor/projects/project/agent-transcripts/old.txt");
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
    assert_eq!(primary_paths(&ctx), BTreeSet::from([file.clone()]));
    let conversations = CursorConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("old"));
    assert_eq!(conversations[0].source_path, file);
    assert_eq!(conversations[0].messages[0].content, "Recovered prompt");
}
