//! OpenHands mirror reconstruction stays within explicitly copied fragments.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, OpenHandsConnector, Origin, Platform,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use serde_json::json;

const FIRST: &str = "event-00000-user.json";
const SECOND: &str = "event-00001-answer.json";
const LAST: &str = "event-00002-tool.json";

fn write(path: &Path, value: &serde_json::Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value.to_string()).unwrap();
}

fn message(path: &Path, role: &str, content: &str) {
    write(
        path,
        &json!({
            "kind":"MessageEvent", "source":role, "timestamp":"2026-11-01T12:00:00Z",
            "llm_message":{"role":role, "content":[{"type":"text", "text":content}]}
        }),
    );
}

fn events(directory: &Path) -> Vec<PathBuf> {
    message(&directory.join(FIRST), "user", "question");
    message(&directory.join(SECOND), "assistant", "answer");
    write(
        &directory.join(LAST),
        &json!({
            "kind":"ObservationEvent", "tool_call_id":"call-1",
            "observation":{"content":"tool result", "metadata":{"working_dir":"/remote/work"}}
        }),
    );
    [FIRST, SECOND, LAST]
        .map(|name| directory.join(name))
        .into()
}

fn state(directory: &Path, id: &str) -> PathBuf {
    let path = directory.join("base_state.json");
    write(
        &path,
        &json!({"id":id, "agent":{"llm":{"model":"native-model"}}}),
    );
    path
}

fn conversation(directory: &Path, metadata: bool) -> Vec<PathBuf> {
    let mut sources = events(&directory.join("events"));
    if metadata {
        sources.push(state(directory, "stored-id"));
    }
    sources
}

fn root(container: &Path, source: &str) -> ScanRoot {
    ScanRoot::remote(
        container.to_path_buf(),
        Origin::remote("selected-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
    .with_rewrite("/remote", "/local")
}

fn context(container: &Path, source: &str) -> ScanContext {
    ScanContext::with_roots(
        container.parent().unwrap().join("unused-state"),
        vec![root(container, source)],
        None,
    )
}

fn assert_scope(ctx: &ScanContext, expected: &[PathBuf], ids: &[&str], model: bool) {
    let connector = OpenHandsConnector::new();
    let sources = connector.discover_source_files(ctx).unwrap();
    let mut found: Vec<_> = sources
        .iter()
        .map(|source| source.source_path.clone())
        .collect();
    found.sort();
    let mut expected = expected.to_vec();
    expected.sort();
    assert_eq!(found, expected, "{ctx:?}");
    for source in &sources {
        assert_eq!(source.origin, Origin::remote("selected-host"));
        assert_eq!(source.platform, Some(Platform::Linux));
        let metadata = source.source_path.file_name().unwrap() == "base_state.json";
        assert_eq!(source.required_for_reconstruction, !metadata);
        assert_eq!(
            source.role,
            if metadata {
                DiscoveredSourceRole::MetadataSidecar
            } else {
                DiscoveredSourceRole::PrimarySessionLog
            }
        );
    }
    let collected = connector.scan(ctx).unwrap();
    let mut actual_ids: Vec<_> = collected
        .iter()
        .map(|conversation| conversation.external_id.as_deref().unwrap())
        .collect();
    actual_ids.sort_unstable();
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    assert_eq!(actual_ids, ids, "{ctx:?}");
    assert_eq!(
        collected
            .iter()
            .map(|conversation| conversation.messages.len())
            .sum::<usize>(),
        expected
            .iter()
            .filter(|path| path.file_name().unwrap() != "base_state.json")
            .count()
    );
    for conversation in &collected {
        assert!(expected.contains(&conversation.source_path));
        assert_eq!(
            conversation
                .metadata
                .get("model")
                .and_then(serde_json::Value::as_str),
            model.then_some("native-model")
        );
        if conversation
            .messages
            .iter()
            .any(|message| message.role == "tool")
        {
            assert_eq!(conversation.workspace, Some(PathBuf::from("/local/work")));
            assert_eq!(
                conversation.metadata["cass"]["workspace_original"],
                "/remote/work"
            );
        }
        assert!(
            conversation
                .messages
                .iter()
                .all(|message| message.content != "unselected")
        );
    }
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&streamed).unwrap()
    );
    let mut bounded = Vec::new();
    connector
        .scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_: &DiscoveredSourceFile| {
                    panic!("OpenHands uses the streaming boundary fallback")
                }),
                on_source_complete: Some(&mut |_: &SourceCompletion| {
                    panic!("OpenHands cannot certify a conversation with an event-only receipt")
                }),
            },
            &mut |conversation| {
                bounded.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(&collected).unwrap(),
        serde_json::to_value(&bounded).unwrap()
    );
}

fn decoy(container: &Path) {
    message(
        &container.join("unselected/events").join(FIRST),
        "user",
        "unselected",
    );
    message(
        &container
            .join(".openhands/conversations/unselected/events")
            .join(FIRST),
        "user",
        "unselected",
    );
}

#[test]
fn copied_openhands_applications_stores_and_conversations_keep_scope_and_identity() {
    for application in [".openhands", ".openhands-state"] {
        for (suffix, relative) in [
            ("", "conversations/selected"),
            ("/conversations", "selected"),
            ("/conversations/selected", ""),
        ] {
            for (slash, retained) in [(false, true), (true, true), (true, false)] {
                let temp = tempfile::tempdir().unwrap();
                let container = temp.path().join("transport");
                let source = format!("~/{application}{suffix}");
                let payload = if retained {
                    container.join(source.rsplit('/').next().unwrap())
                } else {
                    container.clone()
                };
                let directory = payload.join(relative);
                let expected = conversation(&directory, false);
                // This native-looking sibling is outside retained selected copies.
                if retained && payload != container.join(".openhands") {
                    decoy(&container);
                }
                let source = format!("{source}{}", if slash { "/" } else { "" });
                assert_scope(
                    &context(&container, &source),
                    &expected,
                    &["selected"],
                    false,
                );
            }
        }
    }
}

#[test]
fn copied_event_directories_keep_remote_ids_without_borrowing_container_metadata() {
    for retained in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        let payload = if retained {
            container.join("events")
        } else {
            container.clone()
        };
        let expected = events(&payload);
        state(&container, "unrelated-state-id");
        decoy(&container);
        let source = format!(
            "~/.openhands/conversations/selected/events{}",
            if retained { "" } else { "/" }
        );
        assert_scope(
            &context(&container, &source),
            &expected,
            &["selected"],
            false,
        );
    }
}

#[test]
fn exact_copied_events_read_only_the_declared_fragments_and_preserve_append_order() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let available = events(&container);
    state(&container, "unrelated-state-id");
    decoy(&container);
    let first_source = format!("~/.openhands/conversations/selected/events/{FIRST}");
    assert_scope(
        &context(&container, &first_source),
        &available[..1],
        &["selected"],
        false,
    );

    // Multiple exact selections can share one hashed transport directory.
    // Neither root deduplication nor conversation reconstruction may drop one.
    let last_source = format!("~/.openhands/conversations/selected/events/{LAST}");
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![
            root(&container, &last_source),
            root(&container, &first_source),
        ],
        None,
    );
    assert_scope(
        &ctx,
        &[available[0].clone(), available[2].clone()],
        &["selected"],
        false,
    );
    let scanned = OpenHandsConnector::new().scan(&ctx).unwrap();
    assert_eq!(scanned[0].messages[0].content, "question");
    assert_eq!(scanned[0].messages[1].content, "tool result");
}

#[test]
fn complete_mirrored_conversations_retain_admitted_state_and_specific_event_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let directory = container.join("selected");
    let expected = conversation(&directory, true);
    let broad = ScanRoot::remote(container.clone(), Origin::remote("broad-host"), None)
        .with_mirrored_source_path("~/.openhands/conversations/selected")
        .with_rewrite("/remote", "/wrong");
    let exact = root(
        &directory.join("events"),
        &format!("~/.openhands/conversations/selected/events/{SECOND}"),
    );
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![broad, exact], None);
    assert_scope(&ctx, &expected, &["stored-id"], true);
    assert!(
        OpenHandsConnector::new()
            .discover_source_files(&ctx)
            .unwrap()
            .iter()
            .all(|source| source.scan_root == directory.join("events").join(SECOND))
    );
}

#[test]
fn openhands_home_copies_keep_current_and_legacy_stores_within_the_selected_home() {
    for source in ["~", "/home/alice", "/Users/alice", "C:\\Users\\alice"] {
        for retained in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let container = temp.path().join("transport");
            let payload = if retained {
                container.join(source.rsplit(['/', '\\']).next().unwrap())
            } else {
                container.clone()
            };
            let mut expected =
                conversation(&payload.join(".openhands/conversations/current"), false);
            expected.extend(conversation(
                &payload.join(".openhands-state/conversations/legacy"),
                false,
            ));
            if retained {
                decoy(&container);
            }
            let source = format!("{source}{}", if retained { "" } else { "/" });
            assert_scope(
                &context(&container, &source),
                &expected,
                &["current", "legacy"],
                false,
            );
        }
    }
}

#[test]
fn unresolved_openhands_mirror_selections_do_not_import_unrelated_conversations() {
    for source in [
        "~/.openhands/conversations/missing",
        "~/.openhands/conversations/missing/events",
        "~/.openhands/conversations/missing/events/event-00000-missing.json",
        "~/.openhands/conversations/../selected",
        "~/.openhands/conversations/./selected",
        "~/.openhands/conversations/bad\nselection",
        "~/.foreign/conversations/selected",
        "~/.openhands/conversations/selected/base_state.json",
        "~/.openhands/conversations/selected/events/event-00000-user.json/",
        "~/.openhands/conversations/not-a-directory/",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let container = temp.path().join("transport");
        events(&container);
        state(&container, "unselected");
        decoy(&container);
        fs::write(container.join("not-a-directory"), "not a directory").unwrap();
        assert_scope(&context(&container, source), &[], &[], false);
    }
}

#[cfg(unix)]
#[test]
fn symlinked_openhands_copies_cannot_escape_the_selected_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let outside = temp.path().join("outside");
    conversation(&outside, true);
    decoy(&container);
    std::os::unix::fs::symlink(&outside, container.join("selected")).unwrap();
    std::os::unix::fs::symlink(outside.join("events"), container.join("events")).unwrap();
    std::os::unix::fs::symlink(outside.join("events").join(FIRST), container.join(FIRST)).unwrap();
    for source in [
        "~/.openhands/conversations/selected".to_string(),
        "~/.openhands/conversations/selected/".to_string(),
        "~/.openhands/conversations/selected/events".to_string(),
        format!("~/.openhands/conversations/selected/events/{FIRST}"),
    ] {
        assert_scope(&context(&container, &source), &[], &[], false);
    }
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&container, &alias).unwrap();
    assert_scope(
        &context(&alias, "~/.openhands/conversations"),
        &[],
        &[],
        false,
    );
}

#[cfg(unix)]
#[test]
fn inferred_mirror_events_and_metadata_do_not_follow_links_outside_the_copy() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let directory = container.join("selected");
    let expected = conversation(&directory, false);
    let outside = temp.path().join("outside");
    conversation(&outside, true);
    std::os::unix::fs::symlink(
        outside.join("base_state.json"),
        directory.join("base_state.json"),
    )
    .unwrap();
    assert_scope(
        &context(&container, "~/.openhands/conversations/selected"),
        &expected,
        &["selected"],
        false,
    );
    fs::remove_file(directory.join("events").join(SECOND)).unwrap();
    std::os::unix::fs::symlink(
        outside.join("events").join(SECOND),
        directory.join("events").join(SECOND),
    )
    .unwrap();
    assert_scope(
        &context(&container, "~/.openhands/conversations/selected"),
        &[],
        &[],
        false,
    );
}

#[test]
fn mirror_exclusions_apply_to_owned_fragments_without_admitting_container_state() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let payload = container.join("events");
    events(&payload);
    let unowned_state = state(&container, "unrelated-state-id");
    decoy(&container);
    for (excluded, empty) in [
        (payload.join(FIRST), true),
        (container.clone(), true),
        (unowned_state, false),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "openhands_mirror_exclusion_child", "--nocapture"])
            .env("FAD_OPENHANDS_MIRROR_ROOT", &container)
            .env("FAD_OPENHANDS_MIRROR_EMPTY", if empty { "1" } else { "0" })
            .env("CASS_EXCLUDE_PATHS", excluded)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn openhands_mirror_exclusion_child() {
    let Some(container) = std::env::var_os("FAD_OPENHANDS_MIRROR_ROOT") else {
        return;
    };
    let container = PathBuf::from(container);
    let ctx = context(&container, "~/.openhands/conversations/selected/events");
    if std::env::var("FAD_OPENHANDS_MIRROR_EMPTY").as_deref() == Ok("1") {
        assert_scope(&ctx, &[], &[], false);
    } else {
        let expected = [FIRST, SECOND, LAST].map(|name| container.join("events").join(name));
        assert_scope(&ctx, &expected, &["selected"], false);
    }
}

#[test]
fn independently_copied_events_keep_numeric_timeline_order_past_five_digits() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let first = container.join("event-99999-first.json");
    let last = container.join("event-100000-last.json");
    message(&first, "user", "before");
    message(&last, "assistant", "after");
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![
            root(
                &container,
                "~/.openhands/conversations/selected/events/event-100000-last.json",
            ),
            root(
                &container,
                "~/.openhands/conversations/selected/events/event-99999-first.json",
            ),
        ],
        None,
    );
    assert_scope(&ctx, &[first, last], &["selected"], false);
    let scanned = OpenHandsConnector::new().scan(&ctx).unwrap();
    assert_eq!(scanned[0].messages[0].content, "before");
    assert_eq!(scanned[0].messages[1].content, "after");
}

#[cfg(unix)]
#[test]
fn directly_aliased_native_conversation_directories_share_one_reconstruction() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join(".openhands/conversations/selected");
    let expected = conversation(&directory, true);
    let alias = temp.path().join("different-conversation-name");
    std::os::unix::fs::symlink(&directory, &alias).unwrap();
    let roots = [directory, alias].map(|path| {
        ScanRoot::remote(path, Origin::remote("selected-host"), Some(Platform::Linux))
            .with_rewrite("/remote", "/local")
    });
    let ctx = ScanContext::with_roots(temp.path().join("state"), roots.into(), None);
    assert_scope(&ctx, &expected, &["stored-id"], true);
}

#[test]
fn separately_identified_exact_fragments_in_one_transport_do_not_merge_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transport");
    let first = container.join(FIRST);
    let second = container.join(SECOND);
    message(&first, "user", "first conversation");
    message(&second, "assistant", "second conversation");
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![
            root(
                &container,
                &format!("~/.openhands/conversations/first-session/events/{FIRST}"),
            ),
            root(
                &container,
                &format!("~/.openhands/conversations/second-session/events/{SECOND}"),
            ),
        ],
        None,
    );
    assert_scope(
        &ctx,
        &[first, second],
        &["first-session", "second-session"],
        false,
    );
}
