//! Explicit mirror selections never fall back to unrelated transport data.
#![cfg(feature = "connectors")]

use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    AmpConnector, ClawdbotConnector, ClineConnector, Connector, CopilotCliConnector, KiroConnector,
    MuseConnector, Origin, ScanContext, ScanRoot, SourceScanHooks,
};

struct Case {
    connector: Box<dyn Connector>,
    store: &'static str,
    relative: &'static str,
    record: &'static str,
}

fn case(provider: &str) -> Case {
    match provider {
        "amp" => Case {
            connector: Box::new(AmpConnector::new()),
            store: ".local/share/amp",
            relative: "thread-selected.json",
            record: r#"{"id":"thread-selected","messages":[{"role":"user","content":"selected payload"}]}"#,
        },
        "clawdbot" => Case {
            connector: Box::new(ClawdbotConnector::new()),
            store: ".clawdbot/sessions",
            relative: "selected.jsonl",
            record: r#"{"role":"user","content":"selected payload"}"#,
        },
        "cline" => Case {
            connector: Box::new(ClineConnector::new()),
            store: ".config/Code/User/globalStorage/saoudrizwan.claude-dev",
            relative: "tasks/selected/ui_messages.json",
            record: r#"[{"ts":1700000000000,"type":"say","say":"task","text":"selected payload"}]"#,
        },
        "copilot_cli" => Case {
            connector: Box::new(CopilotCliConnector::new()),
            store: ".copilot/session-state",
            relative: "selected/events.jsonl",
            record: r#"{"type":"user.message","id":"e1","data":{"content":"selected payload"}}"#,
        },
        "kiro" => Case {
            connector: Box::new(KiroConnector::new()),
            store: ".kiro/sessions/cli",
            relative: "selected.jsonl",
            record: r#"{"kind":"Prompt","data":{"content":"selected payload"}}"#,
        },
        "muse" => Case {
            connector: Box::new(MuseConnector::new()),
            store: ".local/share/muse/sessions",
            relative: "selected/session.jsonl",
            record: r#"{"schema_version":"v1","stream_id":"selected","seq":1,"recorded_at_ms":1700000000000,"payload_type":"runtime.session","payload":{"kind":"run","event":{"kind":"started","prompt":"selected payload"}}}"#,
        },
        _ => unreachable!(),
    }
}

const PROVIDERS: &[&str] = &["amp", "clawdbot", "cline", "copilot_cli", "kiro", "muse"];

fn write(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.parent().unwrap().join("state"),
        vec![
            ScanRoot::remote(
                container.to_path_buf(),
                Origin::remote("selected-host"),
                None,
            )
            .with_mirrored_source_path(source),
        ],
        None,
    )
}

fn assert_scope(connector: &dyn Connector, ctx: &ScanContext, expected: &[PathBuf]) {
    let sources = connector.discover_source_files(ctx).unwrap();
    assert_eq!(
        sources
            .iter()
            .map(|source| source.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
        "discovery scope: {ctx:?}"
    );
    assert!(
        sources
            .iter()
            .all(|source| source.origin == Origin::remote("selected-host"))
    );

    let collected = connector.scan(ctx).unwrap();
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    let should_scan_count = Cell::new(0);
    let complete_count = Cell::new(0);
    let mut should_scan = |_: &_| {
        should_scan_count.set(should_scan_count.get() + 1);
        true
    };
    let mut complete = |completion: &franken_agent_detection::SourceCompletion| {
        assert!(expected.contains(&completion.source.source_path));
        assert_eq!(completion.source.origin, Origin::remote("selected-host"));
        complete_count.set(complete_count.get() + 1);
        Ok(())
    };
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        collected
            .iter()
            .map(|conversation| conversation.source_path.clone())
            .collect::<Vec<_>>(),
        expected,
        "conversation scope: {ctx:?}"
    );
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(streamed).unwrap()
    );
    assert_eq!(
        serde_json::to_value(collected).unwrap(),
        serde_json::to_value(bounded).unwrap()
    );
    let hook_count = if connector.supports_source_boundaries() {
        expected.len()
    } else {
        0
    };
    assert_eq!(should_scan_count.get(), hook_count);
    assert_eq!(complete_count.get(), hook_count);
}

fn rejected_selection(provider: &str) {
    let fixture = case(provider);
    for suffix in ["missing", "../missing", "./missing", "bad\nselection"] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let decoy = container.join(fixture.store).join(fixture.relative);
        write(&decoy, fixture.record);
        let bytes = fs::read(&decoy).unwrap();
        let modified = fs::metadata(&decoy).unwrap().modified().unwrap();
        let source = format!("~/{}/{suffix}", fixture.store);
        assert_scope(
            fixture.connector.as_ref(),
            &context(&container, &source),
            &[],
        );
        assert_eq!(fs::read(&decoy).unwrap(), bytes);
        assert_eq!(fs::metadata(&decoy).unwrap().modified().unwrap(), modified);
    }
}

#[test]
fn amp_rejects_unresolved_remote_selection() {
    rejected_selection("amp");
}

#[test]
fn clawdbot_rejects_unresolved_remote_selection() {
    rejected_selection("clawdbot");
}

#[test]
fn cline_rejects_unresolved_remote_selection() {
    rejected_selection("cline");
}

#[test]
fn copilot_cli_rejects_unresolved_remote_selection() {
    rejected_selection("copilot_cli");
}

#[test]
fn kiro_rejects_unresolved_remote_selection() {
    rejected_selection("kiro");
}

#[test]
fn muse_rejects_unresolved_remote_selection() {
    rejected_selection("muse");
}

#[test]
fn valid_store_mirrors_do_not_add_unselected_native_looking_siblings() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        for (slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let payload = if retained {
                container.join(Path::new(fixture.store).file_name().unwrap())
            } else {
                container.clone()
            };
            let file = payload.join(fixture.relative);
            write(&file, fixture.record);
            if retained {
                let decoy = container.join(fixture.store).join(fixture.relative);
                write(
                    &decoy,
                    &fixture
                        .record
                        .replace("selected payload", "unselected payload"),
                );
            }
            let source = format!("~/{}{}", fixture.store, if slash { "/" } else { "" });
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, &source),
                &[file],
            );
        }
    }
}

#[test]
fn selected_provider_subtrees_stay_narrow() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        for (slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let payload = if retained {
                container.join("selected-scope")
            } else {
                container.clone()
            };
            let file = payload.join(fixture.relative);
            write(&file, fixture.record);
            if retained {
                write(
                    &container.join(fixture.store).join(fixture.relative),
                    &fixture
                        .record
                        .replace("selected payload", "unselected payload"),
                );
            }
            let source = format!(
                "~/{}/selected-scope{}",
                fixture.store,
                if slash { "/" } else { "" }
            );
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, &source),
                &[file],
            );
        }
    }
}

#[test]
fn whole_home_mirrors_select_the_copied_home() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        for (source, retained) in [
            ("/home/alice", true),
            ("/Users/alice", true),
            (r"C:\Users\alice", true),
            ("/home/alice/", false),
            ("~/", false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let home = if retained {
                container.join("alice")
            } else {
                container.clone()
            };
            let file = home.join(fixture.store).join(fixture.relative);
            write(&file, fixture.record);
            if retained {
                write(
                    &container.join(fixture.store).join(fixture.relative),
                    fixture.record,
                );
            }
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, source),
                &[file],
            );
        }
    }
}

#[test]
fn relative_or_malformed_home_identity_does_not_select_container_stores() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        for source in [
            "home/alice/",
            "Users/alice/",
            "invalid:/Users/alice/",
            "C:Users/alice/",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            write(
                &container.join(fixture.store).join(fixture.relative),
                fixture.record,
            );
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, source),
                &[],
            );
        }
    }
}

#[test]
fn non_directory_retained_leaf_cannot_become_a_contents_copy() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        write(
            &container.join(fixture.store).join(fixture.relative),
            fixture.record,
        );
        write(&container.join("selected"), "not a directory");
        let source = format!("~/{}/selected/", fixture.store);
        assert_scope(
            fixture.connector.as_ref(),
            &context(&container, &source),
            &[],
        );
    }
}

#[test]
fn unmarked_remote_roots_keep_native_store_discovery() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        let temp = tempfile::tempdir().unwrap();
        let native = temp.path().join("native");
        let file = native.join(fixture.store).join(fixture.relative);
        write(&file, fixture.record);
        let ctx = ScanContext::with_roots(
            temp.path().join("state"),
            vec![ScanRoot::remote(
                native,
                Origin::remote("selected-host"),
                None,
            )],
            None,
        );
        assert_scope(fixture.connector.as_ref(), &ctx, &[file]);
    }
}

#[cfg(unix)]
#[test]
fn symlinked_selected_leaf_and_transport_boundary_are_rejected() {
    use std::os::unix::fs::symlink;

    for provider in PROVIDERS {
        let fixture = case(provider);
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        write(
            &container.join(fixture.store).join(fixture.relative),
            fixture.record,
        );
        symlink(temp.path().join("missing"), container.join("selected")).unwrap();
        let source = format!("~/{}/selected/", fixture.store);
        assert_scope(
            fixture.connector.as_ref(),
            &context(&container, &source),
            &[],
        );
        let alias = temp.path().join("alias");
        symlink(&container, &alias).unwrap();
        let source = format!("~/{}/", fixture.store);
        assert_scope(fixture.connector.as_ref(), &context(&alias, &source), &[]);
    }
}

#[test]
fn cline_sdk_store_mirrors_keep_the_manifest_and_transcript_together() {
    for (slash, retained) in [(false, true), (true, true), (true, false)] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        // Contents-only copies of a task keep the session ID in filenames;
        // use a sessions-store copy so task identity still has its directory.
        let payload = if retained {
            container.join("sessions")
        } else {
            container.clone()
        };
        let task = payload.join("sdk-selected");
        let transcript = task.join("sdk-selected.messages.json");
        let manifest = task.join("sdk-selected.json");
        write(
            &transcript,
            r#"{"version":1,"agent":"lead","sessionId":"sdk-selected","origin":{"source":"vscode","sessionId":"sdk-selected"},"messages":[{"role":"user","content":"selected payload"}]}"#,
        );
        write(
            &manifest,
            r#"{"version":1,"session_id":"sdk-selected","source":"vscode","cwd":"/work/selected"}"#,
        );
        if retained {
            let decoy = container.join(".cline/data/sessions/sdk-other");
            write(
                &decoy.join("sdk-other.messages.json"),
                r#"{"version":1,"agent":"lead","sessionId":"sdk-other","origin":{"source":"vscode","sessionId":"sdk-other"},"messages":[{"role":"user","content":"unselected payload"}]}"#,
            );
            write(
                &decoy.join("sdk-other.json"),
                r#"{"version":1,"session_id":"sdk-other","source":"vscode"}"#,
            );
        }
        let source = format!("~/.cline/data/sessions{}", if slash { "/" } else { "" });
        let ctx = context(&container, &source);
        let connector = ClineConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(
            discovered
                .iter()
                .map(|file| file.source_path.clone())
                .collect::<Vec<_>>(),
            [transcript.clone(), manifest]
        );
        assert!(
            discovered
                .iter()
                .all(|file| file.origin == Origin::remote("selected-host"))
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, transcript);
        assert_eq!(conversations[0].messages[0].content, "selected payload");
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            serde_json::to_value(conversations).unwrap(),
            serde_json::to_value(streamed).unwrap()
        );
    }
}

#[test]
fn copied_single_files_preserve_identity_and_do_not_scan_siblings() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let file = container.join(Path::new(fixture.relative).file_name().unwrap());
        write(&file, fixture.record);
        write(
            &container.join(fixture.store).join(fixture.relative),
            &fixture
                .record
                .replace("selected payload", "unselected payload"),
        );
        let source = format!("~/{}/{}", fixture.store, fixture.relative);
        let ctx = context(&container, &source);
        assert_scope(
            fixture.connector.as_ref(),
            &ctx,
            std::slice::from_ref(&file),
        );

        let native = temp.path().join("native");
        let native_file = native.join(fixture.store).join(fixture.relative);
        write(&native_file, fixture.record);
        let local = ScanContext::with_roots(
            temp.path().join("state"),
            vec![ScanRoot::local(native)],
            None,
        );
        let expected = fixture.connector.scan(&local).unwrap();
        let actual = fixture.connector.scan(&ctx).unwrap();
        assert_eq!(expected.len(), 1, "{provider}");
        assert_eq!(actual[0].external_id, expected[0].external_id, "{provider}");
        assert!(!actual[0].external_id.as_deref().unwrap_or("").is_empty());
        assert_eq!(actual[0].messages[0].content, "selected payload");
        assert_eq!(fs::read_to_string(&file).unwrap(), fixture.record);
    }
}

#[test]
fn missing_malformed_and_foreign_file_selections_stay_empty() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        for source in [
            format!("~/{}/{}", fixture.store, fixture.relative),
            format!("~/{}/../{}", fixture.store, fixture.relative),
            format!("~/.unrelated/{}", fixture.relative),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            write(
                &container.join(fixture.store).join(fixture.relative),
                fixture.record,
            );
            if source.contains("../") || source.contains(".unrelated") {
                write(
                    &container.join(Path::new(fixture.relative).file_name().unwrap()),
                    fixture.record,
                );
            }
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, &source),
                &[],
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn symlinked_single_file_selections_stay_empty() {
    for provider in PROVIDERS {
        let fixture = case(provider);
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("opaque_hash");
        let decoy = container.join(fixture.store).join(fixture.relative);
        write(&decoy, fixture.record);
        let selected = container.join(Path::new(fixture.relative).file_name().unwrap());
        std::os::unix::fs::symlink(&decoy, &selected).unwrap();
        let source = format!("~/{}/{}", fixture.store, fixture.relative);
        assert_scope(
            fixture.connector.as_ref(),
            &context(&container, &source),
            &[],
        );
    }
}

#[test]
fn cline_tasks_named_settings_remain_selected_tasks() {
    let fixture = case("cline");
    for task in ["settings", "settings.json"] {
        for (slash, retained) in [(false, true), (true, true), (true, false)] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("opaque_hash");
            let payload = if retained {
                container.join(task)
            } else {
                container.clone()
            };
            let selected = payload.join("ui_messages.json");
            write(&selected, fixture.record);
            if retained {
                write(
                    &container
                        .join(fixture.store)
                        .join("tasks/other/ui_messages.json"),
                    &fixture
                        .record
                        .replace("selected payload", "unselected payload"),
                );
            }
            let source = format!(
                "~/{}/tasks/{task}{}",
                fixture.store,
                if slash { "/" } else { "" }
            );
            assert_scope(
                fixture.connector.as_ref(),
                &context(&container, &source),
                &[selected],
            );
        }
    }
}
