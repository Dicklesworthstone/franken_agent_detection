//! Selected SSH mirrors retain the Pi family's provider and profile scope.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, Origin, PiAgentConnector, Platform,
    ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::json;

const SESSION: &str = "2026-11-30T10-00-00_selected.jsonl";

fn write_session(path: &Path, id: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let header = json!({"type":"session", "version":3, "id":id,
        "cwd":"/remote/project", "timestamp":"2026-11-30T10:00:00Z"});
    let message = json!({"type":"message", "id":"m1", "parentId":null,
        "message":{"role":"user", "content":id}});
    fs::write(path, format!("{header}\n{message}\n")).unwrap();
}

fn connector(provider: &str) -> Box<dyn Connector> {
    match provider {
        "pi_agent" => Box::new(PiAgentConnector::new()),
        "omp" => Box::new(OmpConnector::new()),
        _ => unreachable!(),
    }
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.join("unrelated-state"),
        vec![
            ScanRoot::remote(
                container.to_path_buf(),
                Origin::remote("workstation"),
                Some(Platform::Linux),
            )
            .with_mirrored_source_path(source)
            .with_rewrite("/remote", "/local"),
        ],
        None,
    )
}

fn assert_selected(
    provider: &str,
    ctx: &ScanContext,
    expected: &[PathBuf],
) -> Vec<NormalizedConversation> {
    let connector = connector(provider);
    let sources = connector.discover_source_files(ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .map(|s| s.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
    );
    for source in &sources {
        assert_eq!(source.origin, Origin::remote("workstation"));
        assert_eq!(source.platform, Some(Platform::Linux));
    }
    let conversations = connector.scan(ctx).unwrap();
    assert_eq!(
        conversations
            .iter()
            .map(|c| c.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
    );
    let mut streamed = Vec::new();
    let mut completed = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion| {
                    completed.push(completion.source.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&conversations).unwrap()
    );
    if connector.supports_source_boundaries() {
        assert_eq!(completed, sources);
    } else {
        assert!(completed.is_empty());
    }
    for conversation in &conversations {
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/local/project"))
        );
        assert_eq!(
            conversation.metadata["cass"]["workspace_original"],
            "/remote/project"
        );
        assert_eq!(conversation.agent_slug, provider);
    }
    conversations
}

#[test]
fn exact_mirrored_session_files_are_discovered_and_scanned_without_siblings() {
    for (provider, store, profile) in [
        ("pi_agent", ".pi/agent/sessions/project", None),
        ("omp", ".omp/agent/sessions/project", None),
        (
            "omp",
            ".omp/profiles/work/agent/sessions/project",
            Some("work"),
        ),
        ("omp", ".local/share/omp/sessions/project", None),
        (
            "omp",
            ".local/share/omp/profiles/work/sessions/project",
            Some("work"),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let selected = container.join(SESSION);
        write_session(&selected, "selected");
        write_session(&container.join("2026-11-30_other.jsonl"), "other");
        let bytes = fs::read(&selected).unwrap();
        for source in [
            format!("~/{store}/{SESSION}"),
            format!("C:\\Users\\alice\\{}\\{SESSION}", store.replace('/', "\\")),
        ] {
            let ctx = context(&container, &source);
            let conversations = assert_selected(provider, &ctx, std::slice::from_ref(&selected));
            assert_eq!(conversations[0].messages[0].content, "selected");
            assert_eq!(conversations[0].external_id.as_deref(), Some(SESSION));
            assert_eq!(conversations[0].metadata["profile"].as_str(), profile);
            let mut stale = ctx;
            stale.since_ts = Some(i64::MAX);
            assert_selected(provider, &stale, &[]);
        }
        assert_eq!(fs::read(&selected).unwrap(), bytes);
    }
}

#[test]
fn selected_profile_directories_keep_the_remote_profile() {
    for prefix in [
        ".omp/profiles/work/agent/sessions/project",
        ".local/share/omp/profiles/work/sessions/project",
    ] {
        for (slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let selected_dir = if retained {
                container.join("project")
            } else {
                container.clone()
            };
            let selected = selected_dir.join(SESSION);
            write_session(&selected, "profile-selected");
            write_session(&selected_dir.join("stray.jsonl"), "not a session artifact");
            if retained {
                write_session(&container.join("not-selected").join(SESSION), "other");
            }
            let source = format!("~/{prefix}{}", if slash { "/" } else { "" });
            let conversations = assert_selected("omp", &context(&container, &source), &[selected]);
            assert_eq!(conversations[0].metadata["profile"], "work");
            assert_eq!(conversations[0].messages[0].content, "profile-selected");
        }
    }
}

#[test]
fn exact_subagent_copies_do_not_require_an_uncopied_main_transcript() {
    for (provider, store) in [
        ("pi_agent", ".pi/agent/sessions/project/2026-11-30_main"),
        (
            "omp",
            ".omp/profiles/work/agent/sessions/project/2026-11-30_main",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let selected = container.join("Scout.jsonl");
        write_session(&selected, "scout");
        write_session(&container.join("Reviewer.jsonl"), "unselected reviewer");
        let ctx = context(&container, &format!("~/{store}/Scout.jsonl"));
        let conversations = assert_selected(provider, &ctx, &[selected]);
        assert_eq!(conversations[0].external_id.as_deref(), Some("Scout.jsonl"));
        assert_eq!(conversations[0].messages[0].content, "scout");
        if provider == "omp" {
            assert_eq!(conversations[0].metadata["profile"], "work");
        }
    }
}

#[test]
fn whole_omp_app_mirrors_include_default_and_named_profile_histories() {
    for (source, default_path, profile_path) in [
        (
            "~/.omp",
            ".omp/agent/sessions/project",
            ".omp/profiles/work/agent/sessions/project",
        ),
        (
            "~/.local/share/omp",
            "omp/sessions/project",
            "omp/profiles/work/sessions/project",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let default_file = container.join(default_path).join(SESSION);
        let profile_file = container.join(profile_path).join(SESSION);
        write_session(&default_file, "default");
        write_session(&profile_file, "profile");
        let conversations = assert_selected(
            "omp",
            &context(&container, source),
            &[profile_file, default_file],
        );
        assert_eq!(conversations[0].metadata["profile"], "work");
        assert!(conversations[1].metadata["profile"].is_null());
    }
}

#[test]
fn whole_home_mirrors_keep_native_histories_inside_the_copied_home() {
    for (provider, store) in [
        ("pi_agent", ".pi/agent/sessions/project"),
        ("omp", ".omp/profiles/work/agent/sessions/project"),
        ("omp", ".local/share/omp/profiles/work/sessions/project"),
    ] {
        for (source, retained) in [
            ("~", false),
            ("~/", false),
            ("/home/alice", true),
            ("/home/alice/", false),
            ("C:\\Users\\alice", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let home = if retained {
                container.join("alice")
            } else {
                container.clone()
            };
            let selected = home.join(store).join(SESSION);
            write_session(&selected, "home-selected");
            if retained {
                write_session(&container.join(store).join(SESSION), "outside copied home");
            }
            let conversations =
                assert_selected(provider, &context(&container, source), &[selected]);
            assert_eq!(conversations[0].messages[0].content, "home-selected");
            if provider == "omp" {
                assert_eq!(conversations[0].metadata["profile"], "work");
            }
        }
    }
}

#[test]
fn profile_agent_mirrors_keep_legacy_direct_histories() {
    for (app, profile_home) in [
        (".omp", ".omp/profiles/work/agent"),
        (".local/share/omp", ".local/share/omp/profiles/work"),
    ] {
        for source in [app, profile_home] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let suffix = profile_home
                .strip_prefix(source)
                .unwrap()
                .trim_start_matches('/');
            let leaf = Path::new(source).file_name().unwrap();
            let selected = container.join(leaf).join(suffix).join(SESSION);
            write_session(&selected, "legacy-profile");
            let conversations = assert_selected(
                "omp",
                &context(&container, &format!("~/{source}")),
                &[selected],
            );
            assert_eq!(conversations[0].metadata["profile"], "work");
        }
    }
}

#[test]
fn nested_layout_names_never_replace_the_owning_profile() {
    for (source, expected_profile) in [
        (
            "~/.local/share/omp/sessions/.omp/profiles/nested/agent/sessions/project",
            None,
        ),
        (
            "~/.omp/profiles/work/agent/sessions/.local/share/omp/profiles/nested/sessions/project",
            Some("work"),
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let selected = container.join("project").join(SESSION);
        write_session(&selected, "owned");
        let conversations = assert_selected("omp", &context(&container, source), &[selected]);
        assert_eq!(
            conversations[0].metadata["profile"].as_str(),
            expected_profile
        );
    }
}

#[test]
fn missing_or_invalid_mirror_selections_never_scan_container_histories() {
    for (provider, store) in [
        ("pi_agent", ".pi/agent/sessions"),
        ("omp", ".omp/agent/sessions"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        // A provider-shaped container used to activate ordinary root fallback.
        let container = temp.path().join(store);
        write_session(&container.join("2026-11-30_unrelated.jsonl"), "unrelated");
        for source in [
            format!("~/{store}/{SESSION}"),
            format!("~/{store}/{SESSION}/"),
            format!("~/{store}/../{SESSION}"),
            format!("~/{store}/./{SESSION}"),
            format!("~/{store}/{SESSION}\n"),
            format!("~/.other/sessions/{SESSION}"),
        ] {
            assert_selected(provider, &context(&container, &source), &[]);
        }
        let selected = container.join(SESSION);
        fs::write(&selected, b"{torn json").unwrap();
        let ctx = context(&container, &format!("~/{store}/{SESSION}"));
        let connector = connector(provider);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| panic!("malformed source completed")),
                },
                &mut |_| panic!("malformed source emitted"),
            )
            .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn selected_mirror_symlinks_never_escape_or_broaden_the_selection() {
    for (provider, store) in [
        ("pi_agent", ".pi/agent/sessions"),
        ("omp", ".omp/profiles/work/agent/sessions"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        write_session(&container.join("2026-11-30_other.jsonl"), "other");
        let outside = temp.path().join("outside").join(SESSION);
        write_session(&outside, "outside");
        std::os::unix::fs::symlink(&outside, container.join(SESSION)).unwrap();
        assert_selected(
            provider,
            &context(&container, &format!("~/{store}/{SESSION}")),
            &[],
        );
        let alias = temp.path().join("container_alias");
        std::os::unix::fs::symlink(&container, &alias).unwrap();
        assert_selected(
            provider,
            &context(&alias, &format!("~/{store}/2026-11-30_other.jsonl")),
            &[],
        );
    }
}

#[test]
fn excluded_mirrored_session_files_are_not_opened() {
    const CHILD_ROOT: &str = "FAD_PI_MIRROR_EXCLUSION_TEST";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let root = PathBuf::from(root);
        for (provider, store) in [
            ("pi_agent", ".pi/agent/sessions"),
            ("omp", ".omp/profiles/work/agent/sessions"),
        ] {
            assert_selected(
                provider,
                &context(&root, &format!("~/{store}/{SESSION}")),
                &[],
            );
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    let selected = container.join(SESSION);
    write_session(&selected, "excluded");
    write_session(&container.join("2026-11-30_other.jsonl"), "other");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "excluded_mirrored_session_files_are_not_opened",
            "--nocapture",
        ])
        .env(CHILD_ROOT, &container)
        .env("CASS_EXCLUDE_PATHS", &selected)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
