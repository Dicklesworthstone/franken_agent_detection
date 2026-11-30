//! Native Pi-family watcher paths must preserve the caller's selected scope.
//! Children isolate native environment overrides from the parallel test suite.
#![cfg(all(feature = "connectors", unix))]

use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{
    AgentDetectOptions, Connector, DiscoveredSourceFile, NormalizedConversation, OmpConnector,
    Origin, PiAgentConnector, Platform, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
    detect_installed_agents,
};
use serde_json::json;
use tempfile::TempDir;

const CHILD_ROOT: &str = "FAD_PI_OMP_SCOPE_ROOT";
const CHILD_PROVIDER: &str = "FAD_PI_OMP_SCOPE_PROVIDER";
const CHILD_CASE: &str = "FAD_PI_OMP_SCOPE_CASE";
const STEM: &str = "2026-11-29T10-00-00_selected";

fn write_session(path: &Path, id: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let header = json!({
        "type": "session", "version": 3, "id": id,
        "timestamp": "2026-11-29T10:00:00Z", "cwd": "/remote/project",
    });
    let user = json!({
        "type": "message", "id": "m1", "parentId": null,
        "timestamp": "2026-11-29T10:00:01Z",
        "message": {"role": "user", "content": id},
    });
    let assistant = json!({
        "type": "message", "id": "m2", "parentId": "m1",
        "timestamp": "2026-11-29T10:00:02Z",
        "message": {"role": "assistant", "content": "Answer",
            "provider": "anthropic", "model": "claude-sonnet-4-5",
            "usage": {"input": 11, "output": 7}},
    });
    std::fs::write(path, format!("{header}\n{user}\n{assistant}\n")).unwrap();
}

fn make_connector(provider: &str) -> Box<dyn Connector> {
    match provider {
        "pi_agent" => Box::new(PiAgentConnector::new()),
        "omp" => Box::new(OmpConnector::new()),
        other => panic!("unknown provider {other}"),
    }
}

fn run(provider: &str, case: &str, environment: &[(&str, &str)]) {
    let temp = TempDir::new().unwrap();
    std::fs::create_dir_all(temp.path().join("home")).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "pi_omp_scope_child", "--nocapture"])
        .current_dir(temp.path())
        .env(CHILD_ROOT, temp.path())
        .env(CHILD_PROVIDER, provider)
        .env(CHILD_CASE, case)
        .env("HOME", temp.path().join("home"))
        .env("USERPROFILE", temp.path().join("home"));
    for key in [
        "PI_SESSIONS_DIR",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "PI_CONFIG_DIR",
        "OMP_PROFILE",
        "PI_PROFILE",
        "CASS_OMP_DATA_ROOT",
        "XDG_DATA_HOME",
        "CASS_EXCLUDE_PATHS",
    ] {
        command.env_remove(key);
    }
    for &(key, value) in environment {
        let value = value.replace("$ROOT", &temp.path().display().to_string());
        command.env(key, value);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{provider} {case}:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn assert_scan(
    connector: &dyn Connector,
    ctx: &ScanContext,
    expected: &[PathBuf],
) -> Vec<NormalizedConversation> {
    let discovered = connector.discover_source_files(ctx).unwrap();
    assert_eq!(
        discovered
            .iter()
            .map(|source| source.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
    );
    let collected = connector.scan(ctx).unwrap();
    assert_eq!(
        collected
            .iter()
            .map(|conversation| conversation.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
    );
    let mut streamed = Vec::new();
    let mut completions = Vec::new();
    let mut on_complete = |completion: &SourceCompletion| {
        completions.push(completion.clone());
        Ok(())
    };
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut on_complete),
            },
            &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&streamed).unwrap()
    );
    assert_eq!(
        completions
            .iter()
            .map(|completion| completion.source.clone())
            .collect::<Vec<_>>(),
        discovered
    );
    assert!(
        completions
            .iter()
            .all(|completion| completion.conversations_emitted == 1
                && completion.required_sidecars.is_empty())
    );
    let mut skip = |_: &DiscoveredSourceFile| false;
    let mut forbid_complete = |_: &SourceCompletion| panic!("skipped source completed");
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut skip),
                on_source_complete: Some(&mut forbid_complete),
            },
            &mut |_| panic!("skipped source emitted"),
        )
        .unwrap();
    collected
}

fn exact_scope(root: &Path, provider: &str, selected: &Path, profile: Option<&str>) {
    let connector = make_connector(provider);
    let before = std::fs::read(selected).unwrap();
    let origin = Origin::remote_with_host("workstation", "workstation.example");
    let scan_root = ScanRoot::remote(
        selected.to_path_buf(),
        origin.clone(),
        Some(Platform::Linux),
    )
    .with_rewrite("/remote", "/local");
    // A provider-shaped data_dir must never broaden the explicit file root.
    let ctx = ScanContext::with_roots(
        selected.parent().unwrap().to_path_buf(),
        vec![scan_root],
        None,
    );
    let conversations = assert_scan(connector.as_ref(), &ctx, &[selected.to_path_buf()]);
    let conversation = &conversations[0];
    assert_eq!(conversation.agent_slug, provider);
    assert_eq!(
        conversation.external_id.as_deref(),
        selected.file_name().and_then(|name| name.to_str())
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/local/project"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "/remote/project"
    );
    assert_eq!(conversation.messages.len(), 2);
    assert_eq!(conversation.messages[0].content, "selected");
    assert_eq!(conversation.metadata["profile"].as_str(), profile);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources[0].origin, origin);
    assert_eq!(sources[0].platform, Some(Platform::Linux));
    assert_eq!(sources[0].scan_root, selected);
    assert_eq!(std::fs::read(selected).unwrap(), before);

    let mut stale = ctx.clone();
    stale.since_ts = Some(i64::MAX);
    assert_scan(connector.as_ref(), &stale, &[]);
    let missing = selected.with_file_name("2026-11-29T10-00-00_missing.jsonl");
    let missing_ctx = ScanContext::with_roots(
        selected.parent().unwrap().to_path_buf(),
        vec![ScanRoot::local(missing)],
        None,
    );
    assert_scan(connector.as_ref(), &missing_ctx, &[]);
    // A supplied archive must not pull in the process's otherwise detectable history.
    let unrelated = ScanContext::with_roots(
        root.join("home"),
        vec![ScanRoot::local(root.join("missing"))],
        None,
    );
    assert_scan(connector.as_ref(), &unrelated, &[]);
}

fn detection_matches_scan(root: &Path, provider: &str, expected: &[PathBuf]) {
    let report = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec![provider.into()]),
        include_undetected: true,
        root_overrides: vec![],
    })
    .unwrap();
    assert_eq!(report.installed_agents[0].detected, !expected.is_empty());
    let connector = make_connector(provider);
    assert_eq!(connector.detect().detected, !expected.is_empty());
    let ctx = ScanContext::local_default(root.join("cass-state"), None);
    assert_scan(connector.as_ref(), &ctx, expected);
}

#[test]
fn pi_omp_scope_child() {
    let Some(root) = std::env::var_os(CHILD_ROOT) else {
        return;
    };
    let root = PathBuf::from(root);
    let provider = std::env::var(CHILD_PROVIDER).unwrap();
    let case = std::env::var(CHILD_CASE).unwrap();
    let marker = if provider == "omp" { ".omp" } else { ".pi" };
    let native = root.join("home").join(marker).join("agent/sessions");
    match case.as_str() {
        "native" | "subagent" | "excluded" => {
            let parent = native.join("project");
            let main = parent.join(format!("{STEM}.jsonl"));
            let selected = if case == "subagent" {
                write_session(&main, "main");
                parent.join(STEM).join("worker.jsonl")
            } else {
                main
            };
            write_session(&selected, "selected");
            write_session(
                &selected.with_file_name("2026-11-29T11-00-00_sibling.jsonl"),
                "sibling",
            );
            if case == "excluded" {
                let ctx = ScanContext::with_roots(native, vec![ScanRoot::local(selected)], None);
                assert_scan(make_connector(&provider).as_ref(), &ctx, &[]);
            } else {
                exact_scope(&root, &provider, &selected, None);
            }
        }
        "configured-sessions" | "configured-agent" => {
            let directory = if case == "configured-agent" {
                root.join("relocated/sessions")
            } else {
                root.join("relocated")
            };
            let selected = directory.join("project").join(format!("{STEM}.jsonl"));
            write_session(&selected, "selected");
            detection_matches_scan(&root, &provider, std::slice::from_ref(&selected));
            write_session(
                &selected.with_file_name("2026-11-29T11-00-00_sibling.jsonl"),
                "sibling",
            );
            exact_scope(&root, &provider, &selected, None);
        }
        "profile-ignored" | "profile-default" => {
            let selected = root
                .join("relocated/sessions/project")
                .join(format!("{STEM}.jsonl"));
            write_session(&selected, "selected");
            let expected = if case == "profile-ignored" {
                vec![]
            } else {
                vec![selected.clone()]
            };
            detection_matches_scan(&root, &provider, &expected);
            if case == "profile-default" {
                exact_scope(&root, &provider, &selected, None);
            }
        }
        "xdg-default" | "xdg-missing" => {
            let selected = root
                .join("home/.local/share/omp/sessions/project")
                .join(format!("{STEM}.jsonl"));
            write_session(&selected, "selected");
            let expected = if case == "xdg-missing" {
                vec![]
            } else {
                vec![selected.clone()]
            };
            detection_matches_scan(&root, &provider, &expected);
            if case == "xdg-default" {
                exact_scope(&root, &provider, &selected, None);
            }
        }
        "configured-aliases" => {
            configured_alias_scope(&root, &provider);
        }
        "profile" => {
            let selected = root
                .join("home/.omp/profiles/work/agent/sessions/project")
                .join(format!("{STEM}.jsonl"));
            write_session(&selected, "selected");
            write_session(
                &selected.with_file_name("2026-11-29T11-00-00_sibling.jsonl"),
                "sibling",
            );
            exact_scope(&root, &provider, &selected, Some("work"));
        }
        other => panic!("unknown case {other}"),
    }
}

#[test]
fn exact_native_and_subagent_events_do_not_scan_siblings() {
    for provider in ["pi_agent", "omp"] {
        run(provider, "native", &[]);
        run(provider, "subagent", &[]);
    }
}

#[test]
fn excluded_exact_files_do_not_reintroduce_the_archive() {
    for (provider, marker) in [("pi_agent", ".pi"), ("omp", ".omp")] {
        run(
            provider,
            "excluded",
            &[(
                "CASS_EXCLUDE_PATHS",
                &format!("$ROOT/home/{marker}/agent/sessions/project/{STEM}.jsonl"),
            )],
        );
    }
}

#[test]
fn renamed_native_overrides_support_detection_and_exact_events() {
    for (provider, variable, case) in [
        ("pi_agent", "PI_SESSIONS_DIR", "configured-sessions"),
        ("pi_agent", "PI_CODING_AGENT_DIR", "configured-agent"),
        ("omp", "PI_CODING_AGENT_SESSION_DIR", "configured-sessions"),
        ("omp", "PI_CODING_AGENT_DIR", "configured-agent"),
        ("omp", "CASS_OMP_DATA_ROOT", "configured-agent"),
    ] {
        run(provider, case, &[(variable, "  $ROOT/relocated \t")]);
    }
}

#[test]
fn omp_detection_obeys_profile_override_precedence() {
    for profile_key in ["OMP_PROFILE", "PI_PROFILE"] {
        run(
            "omp",
            "profile-ignored",
            &[
                ("PI_CODING_AGENT_DIR", "$ROOT/relocated"),
                (profile_key, "work"),
            ],
        );
    }
    run(
        "omp",
        "profile-default",
        &[
            ("PI_CODING_AGENT_DIR", "$ROOT/relocated"),
            ("OMP_PROFILE", ""),
            ("PI_PROFILE", "work"),
        ],
    );
    run(
        "omp",
        "profile-default",
        &[
            ("PI_CODING_AGENT_DIR", "$ROOT/relocated"),
            ("OMP_PROFILE", "Bad profile"),
        ],
    );
}

#[test]
fn omp_default_xdg_archive_agrees_with_detection() {
    run("omp", "xdg-default", &[]);
    run(
        "omp",
        "xdg-missing",
        &[("XDG_DATA_HOME", "$ROOT/missing-xdg")],
    );
}

#[test]
fn exact_omp_profile_events_keep_profile_identity() {
    run("omp", "profile", &[]);
}

fn configured_alias_scope(root: &Path, provider: &str) {
    use std::os::unix::fs::symlink;

    let connector = make_connector(provider);
    let configured = root.join("relocated");
    let selected = configured.join("project").join(format!("{STEM}.jsonl"));
    let foreign = root.join("foreign");
    let outside = foreign.join("project").join(format!("{STEM}.jsonl"));
    write_session(&selected, "selected");
    write_session(&outside, "outside");
    let alias = root.join("alias");
    symlink(&configured, &alias).unwrap();
    let linked_outside = configured.join("linked-outside");
    symlink(&foreign, &linked_outside).unwrap();

    let aliased = alias.join("project").join(format!("{STEM}.jsonl"));
    let ctx = ScanContext::with_roots(
        configured.clone(),
        vec![ScanRoot::local(aliased.clone())],
        None,
    );
    assert_scan(connector.as_ref(), &ctx, std::slice::from_ref(&aliased));
    for escaped in [
        configured
            .join("../foreign/project")
            .join(format!("{STEM}.jsonl")),
        linked_outside.join("project").join(format!("{STEM}.jsonl")),
    ] {
        let ctx = ScanContext::with_roots(configured.clone(), vec![ScanRoot::local(escaped)], None);
        assert_scan(connector.as_ref(), &ctx, &[]);
    }
}

#[test]
fn configured_store_aliases_match_without_admitting_parent_or_symlink_escapes() {
    run(
        "pi_agent",
        "configured-aliases",
        &[("PI_SESSIONS_DIR", "$ROOT/relocated")],
    );
    run(
        "omp",
        "configured-aliases",
        &[("PI_CODING_AGENT_SESSION_DIR", "$ROOT/relocated")],
    );
}

#[cfg(feature = "pi-sqlite")]
#[test]
fn exact_sqlite_wal_events_select_one_database_and_preserve_extension_case() {
    for (provider, marker) in [("pi_agent", ".pi"), ("omp", ".omp")] {
        for extension in ["sqlite", "SQLITE"] {
            let temp = TempDir::new().unwrap();
            let sessions = temp.path().join(marker).join("agent/sessions");
            std::fs::create_dir_all(&sessions).unwrap();
            let database = sessions.join(format!("{STEM}.{extension}"));
            let wal = sessions.join(format!("{STEM}.{extension}-wal"));
            let sibling = sessions.join("2026-11-29T11-00-00_sibling.sqlite");
            // Discovery must not open a database; opaque source bytes suffice.
            for path in [&database, &wal, &sibling] {
                std::fs::write(path, b"opaque source bytes").unwrap();
            }
            let connector = make_connector(provider);
            let ctx =
                ScanContext::with_roots(sessions.clone(), vec![ScanRoot::local(wal.clone())], None);
            let discovered = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(
                discovered
                    .iter()
                    .map(|source| &source.source_path)
                    .collect::<Vec<_>>(),
                vec![&database, &wal],
            );
            std::fs::remove_file(&wal).unwrap();
            let discovered = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(
                discovered
                    .iter()
                    .map(|source| &source.source_path)
                    .collect::<Vec<_>>(),
                vec![&database],
            );
            assert_eq!(std::fs::read(&database).unwrap(), b"opaque source bytes");
        }
    }
}
