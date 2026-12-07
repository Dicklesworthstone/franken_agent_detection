//! File events must preserve the selected Clawdbot/Vibe source and its identity.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;

use franken_agent_detection::{
    ClawdbotConnector, Connector, DiscoveredSourceFile, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks, VibeConnector,
};

const TRANSCRIPT: &str = concat!(
    "{\"role\":\"user\",\"content\":\"selected prompt\",\"timestamp\":1700000000000}\n",
    "{\"role\":\"assistant\",\"content\":\"selected answer\",\"timestamp\":1700000001000}\n"
);

fn cases() -> [(Box<dyn Connector>, &'static str, &'static str); 2] {
    [
        (
            Box::new(ClawdbotConnector::new()),
            ".clawdbot/sessions",
            "team/run.jsonl",
        ),
        (
            Box::new(VibeConnector::new()),
            ".vibe/logs/session",
            "team/run/messages.jsonl",
        ),
    ]
}

fn put(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, TRANSCRIPT).unwrap();
}

fn context(root: PathBuf, origin: Origin) -> ScanContext {
    ScanContext::with_roots(
        root.parent().unwrap().join("state"),
        vec![ScanRoot::remote(root, origin, Some(Platform::Linux))],
        None,
    )
}

fn assert_selected(
    connector: &dyn Connector,
    ctx: &ScanContext,
    expected_file: &Path,
    expected_id: &str,
) -> NormalizedConversation {
    let bytes = fs::read(expected_file).unwrap();
    let modified = fs::metadata(expected_file).unwrap().modified().unwrap();
    let sources = connector.discover_source_files(ctx).unwrap();
    assert_eq!(sources.len(), 1, "{ctx:?}");
    assert_eq!(sources[0].source_path, expected_file);
    let collected = connector.scan(ctx).unwrap();
    assert_eq!(collected.len(), 1, "{ctx:?}");
    assert_eq!(collected[0].source_path, expected_file);
    assert_eq!(collected[0].external_id.as_deref(), Some(expected_id));
    assert_eq!(collected[0].messages.len(), 2);
    assert_eq!(collected[0].messages[0].content, "selected prompt");
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&collected).unwrap()
    );
    let mut admitted = Vec::new();
    let mut completed = Vec::new();
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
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
    assert_eq!(admitted, sources);
    assert_eq!(completed, sources);
    assert_eq!(
        serde_json::to_value(&bounded).unwrap(),
        serde_json::to_value(&collected).unwrap()
    );
    assert_eq!(fs::read(expected_file).unwrap(), bytes);
    assert_eq!(
        fs::metadata(expected_file).unwrap().modified().unwrap(),
        modified
    );
    collected.into_iter().next().unwrap()
}

#[test]
fn exact_native_files_and_subtrees_keep_the_full_store_identity() {
    for (connector, store, relative) in cases() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = temp.path().join(store);
        let file = sessions.join(relative);
        put(&file);
        // A second messages.jsonl below the selected file's parent exposes
        // accidental file-to-parent traversal in Vibe.
        put(&file.parent().unwrap().join("nested/messages.jsonl"));
        put(&sessions.join("unrelated/messages.jsonl"));
        let expected_id = Path::new("team/run").to_string_lossy().into_owned();
        for ctx in [
            ScanContext::local_default(file.clone(), None),
            context(file.clone(), Origin::remote("selected-profile")),
        ] {
            assert_selected(connector.as_ref(), &ctx, &file, &expected_id);
            let source = connector.discover_source_files(&ctx).unwrap().remove(0);
            assert_eq!(source.scan_root, file);
            if let Some(root) = ctx.scan_roots.first() {
                assert_eq!(source.origin, root.origin);
                assert_eq!(source.platform, root.platform);
            }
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
        // Subtree selection retains the same IDs as a full native-store scan.
        let full = connector
            .scan(&ScanContext::local_default(sessions, None))
            .unwrap();
        let expected = full
            .iter()
            .find(|conversation| conversation.source_path == file)
            .unwrap();
        assert_eq!(expected.external_id.as_deref(), Some(expected_id.as_str()));
        let subtree = context(file.parent().unwrap().to_path_buf(), Origin::local());
        let selected = connector.scan(&subtree).unwrap();
        let actual = selected
            .iter()
            .find(|conversation| conversation.source_path == file)
            .unwrap();
        assert_eq!(actual.external_id, expected.external_id);
        assert!(
            selected
                .iter()
                .all(|conversation| conversation.source_path.starts_with(file.parent().unwrap()))
        );
    }
}

#[test]
fn clawdbot_subtree_mirrors_keep_store_relative_ids_across_teams() {
    let temp = tempfile::tempdir().unwrap();
    let mut roots = Vec::new();
    let mut expected = Vec::new();
    for (team, retains_basename) in [("alpha", true), ("beta", false)] {
        let container = temp.path().join(format!("mirror-{team}"));
        let selected = if retains_basename {
            container.join(team)
        } else {
            container.clone()
        };
        put(&selected.join("nested/run.jsonl"));
        put(&selected.join("run.jsonl"));
        if retains_basename {
            put(&container.join("unselected.jsonl"));
        }
        let trailing = if retains_basename { "" } else { "/" };
        roots.push(
            ScanRoot::remote(container, Origin::remote("host"), Some(Platform::Linux))
                .with_mirrored_source_path(format!("~/.clawdbot/sessions/{team}{trailing}")),
        );
        let prefix = Path::new(team);
        for id in [prefix.join("run"), prefix.join("nested").join("run")] {
            expected.push(id.to_str().unwrap().to_owned());
        }
    }
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let connector = ClawdbotConnector::new();
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 4);
    let mut ids: Vec<_> = connector
        .scan(&ctx)
        .unwrap()
        .into_iter()
        .map(|conversation| conversation.external_id.unwrap())
        .collect();
    ids.sort();
    expected.sort();
    assert_eq!(ids, expected);
}

#[test]
fn selected_archives_have_nonempty_ids_without_scanning_their_parents() {
    for (connector, _, relative) in cases() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp
            .path()
            .join("saved-session")
            .join(Path::new(relative).file_name().unwrap());
        put(&file);
        put(&file.parent().unwrap().join("nested/messages.jsonl"));
        let expected_id = if relative.ends_with("messages.jsonl") {
            "saved-session"
        } else {
            "run"
        };
        assert_selected(
            connector.as_ref(),
            &context(file.clone(), Origin::local()),
            &file,
            expected_id,
        );
    }
}

#[test]
fn file_boundaries_honor_skip_and_callback_failure() {
    for (connector, store, relative) in cases() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(store).join(relative);
        put(&file);
        let ctx = context(file, Origin::local());
        let mut completed = 0;
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| false),
                    on_source_complete: Some(&mut |_| {
                        completed += 1;
                        Ok(())
                    }),
                },
                &mut |_| panic!("a skipped file cannot emit a conversation"),
            )
            .unwrap();
        assert_eq!(completed, 0);
        let error = connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |_| {
                        completed += 1;
                        Ok(())
                    }),
                },
                &mut |_| anyhow::bail!("host rejected conversation"),
            )
            .unwrap_err();
        assert_eq!(error.to_string(), "host rejected conversation");
        assert_eq!(completed, 0);
    }
}

#[cfg(unix)]
#[test]
fn selected_source_exclusions_and_missing_files_never_select_live_history() {
    const CHILD: &str = "FAD_JSONL_SELECTED_SOURCE_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = PathBuf::from(root);
        for (connector, store, relative) in cases() {
            let file = root.join("selected").join(store).join(relative);
            for selected in [
                file.clone(),
                file.parent().unwrap().join("missing.jsonl"),
                root.join("missing").join(store).join(relative),
            ] {
                for ctx in [
                    ScanContext::local_default(selected.clone(), None),
                    context(selected, Origin::local()),
                ] {
                    assert!(
                        connector.discover_source_files(&ctx).unwrap().is_empty(),
                        "{ctx:?}"
                    );
                    assert!(connector.scan(&ctx).unwrap().is_empty(), "{ctx:?}");
                }
            }
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    for (_, store, relative) in cases() {
        put(&temp.path().join("home").join(store).join(relative));
        put(&temp.path().join("selected").join(store).join(relative));
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "selected_source_exclusions_and_missing_files_never_select_live_history",
            "--nocapture",
        ])
        .env(CHILD, temp.path())
        .env("HOME", temp.path().join("home"))
        .env("USERPROFILE", temp.path().join("home"))
        .env("CASS_EXCLUDE_PATHS", temp.path().join("selected"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
