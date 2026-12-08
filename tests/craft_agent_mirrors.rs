//! Remote Craft histories stay inside their selected copies and original paths.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

use franken_agent_detection::{
    Connector, CraftAgentConnector, DiscoveredSourceFile, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::json;

fn put(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let header = json!({
        "id":"demo", "workspaceRootPath":"~/workspace/craft", "workingDirectory":"~/code/project",
        "createdAt":1700000000000_i64, "lastUsedAt":1700000001000_i64, "name":"Remote history",
    });
    let prompt =
        json!({"id":"u1", "type":"user", "content":"Inspect {{SESSION_PATH}}/plans/next.md"});
    let tool = json!({"id":"t1", "type":"tool", "toolName":"Read", "toolUseId":"call-1",
        "toolInput":{"paths":["{{SESSION_PATH}}/plans/next.md"]}, "toolResult":"Plan contents"});
    fs::write(path, format!("{header}\n{prompt}\n{tool}\n")).unwrap();
}

fn remote(path: PathBuf, source: Option<&str>) -> ScanRoot {
    let root = ScanRoot::remote(
        path,
        Origin::remote_with_host("craft-laptop", "alice@laptop"),
        Some(Platform::Macos),
    )
    .with_rewrite("~/code", "/mounted/code");
    match source {
        Some(source) => root.with_mirrored_source_path(source),
        None => root,
    }
}

fn ctx(root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(root.path.parent().unwrap().join("state"), vec![root], None)
}

fn assert_history(context: &ScanContext, file: &Path, original_session: &str) {
    let connector = CraftAgentConnector::new();
    let bytes = fs::read(file).unwrap();
    let modified = fs::metadata(file).unwrap().modified().unwrap();
    let discovered = connector.discover_source_files(context).unwrap();
    assert_eq!(discovered.len(), 1, "{context:?}");
    assert_eq!(discovered[0].source_path, file);
    assert_eq!(discovered[0].origin, context.scan_roots[0].origin);
    assert_eq!(discovered[0].platform, context.scan_roots[0].platform);
    let conversations = connector.scan(context).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(
        conversation.external_id.as_deref(),
        Some("~/workspace/craft:demo")
    );
    assert_eq!(conversation.source_path, file);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/mounted/code/project"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "~/code/project"
    );
    assert_eq!(
        conversation.metadata["cass"]["session_path_original"],
        original_session
    );
    assert_eq!(
        conversation.metadata["origin"],
        serde_json::to_value(&context.scan_roots[0].origin).unwrap()
    );
    assert_eq!(conversation.messages.len(), 2);
    let expected_path = format!("{original_session}/plans/next.md");
    assert_eq!(
        conversation.messages[0].content,
        format!("Inspect {expected_path}")
    );
    assert_eq!(
        conversation.messages[1].invocations[0]
            .arguments
            .as_ref()
            .unwrap()["paths"][0],
        expected_path
    );
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(context, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&conversations).unwrap()
    );
    let mut admitted = Vec::new();
    let mut completed = Vec::new();
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            context,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source: &DiscoveredSourceFile| {
                    admitted.push(source.clone());
                    true
                }),
                on_source_complete: Some(&mut |completion: &SourceCompletion| {
                    assert_eq!(completion.conversations_emitted, 1);
                    assert!(completion.required_sidecars.is_empty());
                    completed.push(completion.source.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(admitted, discovered);
    assert_eq!(completed, discovered);
    assert_eq!(
        serde_json::to_value(bounded).unwrap(),
        serde_json::to_value(conversations).unwrap()
    );
    assert_eq!(fs::read(file).unwrap(), bytes);
    assert_eq!(fs::metadata(file).unwrap().modified().unwrap(), modified);
}

#[test]
fn selected_transcript_session_sessions_and_workspace_copies_preserve_remote_paths() {
    for (source, relative, original) in [
        (
            "~/.craft-agent/workspaces/main/sessions/demo/session.jsonl",
            "",
            "~/.craft-agent/workspaces/main/sessions/demo",
        ),
        (
            "~/.craft-agent/workspaces.noindex/main/sessions/demo",
            "session.jsonl",
            "~/.craft-agent/workspaces.noindex/main/sessions/demo",
        ),
        (
            "~/.craft-agent/workspaces/main/sessions",
            "demo/session.jsonl",
            "~/.craft-agent/workspaces/main/sessions/demo",
        ),
        (
            "/data/registered/team",
            "sessions/demo/session.jsonl",
            "/data/registered/team/sessions/demo",
        ),
    ] {
        let variants: &[(bool, bool)] = if relative.is_empty() {
            &[(false, true)]
        } else {
            &[(false, true), (true, true), (true, false)]
        };
        for &(slash, retained) in variants {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let basename = source.rsplit('/').next().unwrap();
            let payload = if retained {
                container.join(basename)
            } else {
                container.clone()
            };
            let file = if relative.is_empty() {
                payload.clone()
            } else {
                payload.join(relative)
            };
            put(&file);
            // Native-looking siblings and copied registrations are deliberately
            // valid; any widening or following registration would ingest them.
            let outside = temp
                .path()
                .join("live-workspace/sessions/demo/session.jsonl");
            put(&outside);
            put(&container.join(".craft-agent/workspaces/decoy/sessions/demo/session.jsonl"));
            if retained && basename != "sessions" {
                put(&container.join("sessions/decoy/session.jsonl"));
            }
            let config_parent = if relative.is_empty() {
                &container
            } else {
                &payload
            };
            fs::write(
                config_parent.join("config.json"),
                json!({"workspaces":[{"rootPath":temp.path().join("live-workspace")}]}).to_string(),
            )
            .unwrap();
            fs::write(
                config_parent.join("credentials.enc"),
                "PRIVATE_CREDENTIAL_BYTES",
            )
            .unwrap();
            let source = format!("{source}{}", if slash { "/" } else { "" });
            let context = ctx(remote(container, Some(&source)));
            assert_history(&context, &file, original);
        }
    }
}

#[test]
fn direct_remote_roots_keep_recorded_workspaces_literal_and_do_not_follow_registrations() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("copied-workspace");
    let file = workspace.join("sessions/demo/session.jsonl");
    put(&file);
    let external = temp.path().join("external");
    put(&external.join("sessions/demo/session.jsonl"));
    fs::write(
        workspace.join("config.json"),
        json!({"workspaces":[{"rootPath":external}]}).to_string(),
    )
    .unwrap();
    for selected in [
        &file,
        &workspace.join("sessions/demo"),
        &workspace.join("sessions"),
        &workspace,
    ] {
        assert_history(
            &ctx(remote(selected.clone(), None)),
            &file,
            "~/workspace/craft/sessions/demo",
        );
    }
    let renamed_session = temp.path().join("saved-session");
    let renamed_file = renamed_session.join("session.jsonl");
    put(&renamed_file);
    assert_history(
        &ctx(remote(renamed_session, None)),
        &renamed_file,
        "~/workspace/craft/sessions/demo",
    );
    let context = ctx(ScanRoot::remote(file, Origin::remote("unaltered"), None));
    let conversation = CraftAgentConnector::new().scan(&context).unwrap().remove(0);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("~/code/project"))
    );
}

#[test]
fn windows_mirror_sources_preserve_original_separators_in_path_placeholders() {
    for (source, retained, transcript, expected) in [
        (
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo\session.jsonl",
            true,
            true,
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo",
        ),
        (
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo",
            true,
            false,
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo",
        ),
        (
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo\",
            false,
            false,
            r"C:\Users\alice\.craft-agent\workspaces\main\sessions\demo",
        ),
        (
            r"\\server\share\workspace\sessions\demo\session.jsonl",
            true,
            true,
            r"\\server\share\workspace\sessions\demo",
        ),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let file = if transcript || !retained {
            container.join("session.jsonl")
        } else {
            container.join("demo/session.jsonl")
        };
        put(&file);
        put(&container.join(".craft-agent/workspaces/decoy/sessions/demo/session.jsonl"));
        let mut root = remote(container, Some(source));
        root.platform = Some(Platform::Windows);
        assert_history(&ctx(root), &file, expected);
    }
}

fn assert_empty(context: &ScanContext) {
    let connector = CraftAgentConnector::new();
    assert!(
        connector.discover_source_files(context).unwrap().is_empty(),
        "{context:?}"
    );
    assert!(connector.scan(context).unwrap().is_empty(), "{context:?}");
    connector
        .scan_with_source_boundaries(
            context,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| panic!("rejected source must not complete")),
            },
            &mut |_| panic!("rejected source must not emit"),
        )
        .unwrap();
}

#[test]
fn missing_foreign_malformed_and_private_selections_never_widen_to_the_container() {
    for source in [
        "~/.craft-agent/workspaces/main/sessions/missing",
        "~/.foreign/history",
        "~/.craft-agent/workspaces/main/sessions/../demo",
        "~/.craft-agent/workspaces/main/sessions/./demo",
        "~/.craft-agent/workspaces/main/sessions/bad\nname",
        "~/.craft-agent/workspaces/main/sessions/C:demo",
        "~/.craft-agent/config.json",
        "~/.craft-agent/credentials.enc",
        "~/.craft-agent",
        "~/.craft-agent-2/",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        put(&container.join("sessions/demo/session.jsonl"));
        put(&container.join(".craft-agent/workspaces/main/sessions/demo/session.jsonl"));
        put(&container.join("session.jsonl"));
        fs::write(container.join("config.json"), "{}").unwrap();
        fs::write(container.join("credentials.enc"), "private").unwrap();
        assert_empty(&ctx(remote(container, Some(source))));
    }
}

#[test]
fn unsupported_foreign_headers_are_not_discovered_or_completed() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    let file = container.join("session.jsonl");
    fs::create_dir_all(&container).unwrap();
    fs::write(&file, "{\"type\":\"session\",\"id\":\"not-craft\"}\n").unwrap();
    assert_empty(&ctx(remote(container, Some("/archive/demo/session.jsonl"))));
}

#[test]
fn remote_boundaries_preserve_skip_and_callback_cancellation() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque_hash");
    let file = container.join("session.jsonl");
    put(&file);
    let context = ctx(remote(
        container,
        Some("/workspace/sessions/demo/session.jsonl"),
    ));
    let connector = CraftAgentConnector::new();
    let mut completed = 0;
    connector
        .scan_with_source_boundaries(
            &context,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| false),
                on_source_complete: Some(&mut |_| {
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |_| panic!("skipped source must not emit"),
        )
        .unwrap();
    assert_eq!(completed, 0);
    let error = connector
        .scan_with_source_boundaries(
            &context,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completed += 1;
                    Ok(())
                }),
            },
            &mut |_| anyhow::bail!("consumer cancelled"),
        )
        .unwrap_err();
    assert_eq!(error.to_string(), "consumer cancelled");
    assert_eq!(completed, 0);
    let mut incremental = context;
    incremental.since_ts = Some(i64::MAX);
    assert_empty(&incremental);
}

#[cfg(unix)]
#[test]
fn symlinked_transport_payload_and_session_components_are_rejected() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    put(&outside.join("sessions/demo/session.jsonl"));
    let container = temp.path().join("opaque_hash");
    fs::create_dir_all(&container).unwrap();
    symlink(&outside, container.join("team")).unwrap();
    assert_empty(&ctx(remote(container.clone(), Some("/work/team"))));
    let alias = temp.path().join("alias");
    symlink(&container, &alias).unwrap();
    assert_empty(&ctx(remote(alias, Some("/work/team"))));
    symlink(
        outside.join("sessions/demo/session.jsonl"),
        container.join("session.jsonl"),
    )
    .unwrap();
    assert_empty(&ctx(remote(
        container.clone(),
        Some("/work/sessions/demo/session.jsonl"),
    )));
    let workspace = container.join("selected");
    fs::create_dir_all(&workspace).unwrap();
    symlink(outside.join("sessions"), workspace.join("sessions")).unwrap();
    assert_empty(&ctx(remote(container, Some("/work/selected"))));
}

#[cfg(unix)]
#[test]
fn selected_remote_exclusions_apply_before_header_reads() {
    const CHILD: &str = "FAD_CRAFT_REMOTE_EXCLUSION_CHILD";
    if let Some(path) = std::env::var_os(CHILD) {
        assert_empty(&ctx(remote(
            PathBuf::from(path),
            Some("/work/sessions/demo/session.jsonl"),
        )));
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("session.jsonl");
    put(&file);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "selected_remote_exclusions_apply_before_header_reads",
            "--nocapture",
        ])
        .env(CHILD, temp.path())
        .env("CASS_EXCLUDE_PATHS", &file)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn exact_transcript_owns_provenance_in_overlapping_mirror_selections() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let file = container.join("team/sessions/demo/session.jsonl");
    put(&file);
    let broad = ScanRoot::remote(container, Origin::remote("broad-host"), None)
        .with_mirrored_source_path("/other/team")
        .with_rewrite("~/code", "/wrong");
    let exact = remote(
        file.parent().unwrap().into(),
        Some("/work/team/sessions/demo/session.jsonl"),
    );
    for roots in [[broad.clone(), exact.clone()], [exact.clone(), broad]] {
        let context = ScanContext::with_roots(temp.path().join("state"), roots.into(), None);
        let connector = CraftAgentConnector::new();
        let discovered = connector.discover_source_files(&context).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].scan_root, file);
        assert_eq!(discovered[0].origin, exact.origin);
        assert_eq!(discovered[0].platform, exact.platform);
        let mut completed = Vec::new();
        let mut conversations = Vec::new();
        connector
            .scan_with_source_boundaries(
                &context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |done| {
                        completed.push(done.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    conversations.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(completed, discovered);
        assert_eq!(conversations.len(), 1);
        let c = &conversations[0];
        assert_eq!(c.metadata["origin"]["source_id"], "craft-laptop");
        assert_eq!(
            c.workspace.as_deref(),
            Some(Path::new("/mounted/code/project"))
        );
        assert_eq!(
            c.metadata["cass"]["session_path_original"],
            "/work/team/sessions/demo"
        );
        assert_eq!(
            c.messages[0].content,
            "Inspect /work/team/sessions/demo/plans/next.md"
        );
    }
}
