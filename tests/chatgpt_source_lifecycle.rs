//! Native `ChatGPT` file events preserve scope, encryption, and source receipts.
#![cfg(feature = "chatgpt")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use franken_agent_detection::{
    ChatGptConnector, Connector, Origin, Platform, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::json;

const KEY: [u8; 32] = [0x42; 32];
const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

fn conversation(id: &str) -> serde_json::Value {
    json!({
        "id": id, "title": format!("Conversation {id}"),
        "mapping": {
            "user-node": {"parent": null, "message": {
                "id": "user-id", "author": {"role": "user"},
                "content": {"parts": [format!("Question from {id}")]},
                "create_time": 1_700_000_000.0
            }},
            "assistant-node": {"parent": "user-node", "message": {
                "id": "assistant-id", "author": {"role": "assistant"},
                "content": {"parts": [format!("Reply to {id}")]},
                "create_time": 1_700_000_001.0,
                "metadata": {"model_slug": "gpt-4"}
            }}
        }
    })
}

fn transcript(store: &Path, id: &str, extension: &str, encrypted: bool) -> PathBuf {
    fs::create_dir_all(store).unwrap();
    let file = store.join(format!("{id}.{extension}"));
    let plaintext = serde_json::to_vec(&conversation(id)).unwrap();
    let bytes = if encrypted {
        let nonce_bytes = [0x24; 12];
        let nonce = Nonce::try_from(nonce_bytes.as_slice()).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&KEY).unwrap();
        let ciphertext = cipher.encrypt(&nonce, plaintext.as_slice()).unwrap();
        let mut bytes = nonce_bytes.to_vec();
        bytes.extend(ciphertext);
        bytes
    } else {
        plaintext
    };
    fs::write(&file, bytes).unwrap();
    modified(&file, OLD);
    file
}

fn context(root: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(root.to_path_buf())],
        since_ts,
    )
}

#[test]
fn exact_discovered_files_replay_their_native_version_without_importing_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let connector = ChatGptConnector::with_encryption_key(KEY);
    let unrelated = temp.path().join("unrelated/com.openai.chat");
    transcript(
        &unrelated.join("conversations-other"),
        "unrelated",
        "json",
        false,
    );

    for (directory, extension, encrypted) in [
        ("conversations-profile", "json", false),
        ("conversations-v2-profile", "data", true),
        ("conversations-v3-profile", "json", true),
    ] {
        let store = temp.path().join(directory);
        let file = transcript(&store, "selected", extension, encrypted);
        transcript(&store, "sibling", extension, encrypted);
        let original_bytes = fs::read(&file).unwrap();
        let original_modified = fs::metadata(&file).unwrap().modified().unwrap();
        let discovered = connector
            .discover_source_files(&context(&store, None))
            .unwrap();
        assert!(discovered.iter().any(|source| source.source_path == file));

        let root = ScanRoot::remote(
            file.clone(),
            Origin::remote("fixture-host"),
            Some(Platform::Macos),
        );
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![root.clone()], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1, "{directory}");
        assert_eq!(sources[0].source_path, file);
        assert_eq!(sources[0].scan_root, file);
        assert_eq!(sources[0].origin, root.origin);
        assert_eq!(sources[0].platform, root.platform);

        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{directory}");
        assert_eq!(conversations[0].source_path, file);
        assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
        assert_eq!(conversations[0].metadata["encrypted"], encrypted);
        assert_eq!(conversations[0].messages.len(), 2);
        assert_eq!(
            conversations[0].messages[0].content,
            "Question from selected"
        );
        assert_eq!(conversations[0].messages[1].content, "Reply to selected");

        let local = ScanContext::local_default(file.clone(), None);
        assert_eq!(connector.scan(&local).unwrap().len(), 1);
        assert_eq!(fs::read(&file).unwrap(), original_bytes);
        assert_eq!(
            fs::metadata(&file).unwrap().modified().unwrap(),
            original_modified
        );
    }
}

#[test]
fn missing_or_foreign_exact_files_never_expand_to_another_store() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("conversations-profile");
    transcript(&store, "sibling", "json", false);
    let unrelated = temp.path().join("unrelated/com.openai.chat");
    transcript(
        &unrelated.join("conversations-other"),
        "unrelated",
        "json",
        false,
    );
    let foreign = transcript(&temp.path().join("other-app"), "foreign", "json", false);
    let nested = transcript(&store.join("nested"), "nested", "json", false);
    let connector = ChatGptConnector::with_encryption_key(KEY);

    for file in [
        store.join("missing.json"),
        store.join("missing.data"),
        foreign,
        nested,
    ] {
        let ctx = ScanContext::with_roots(unrelated.clone(), vec![ScanRoot::local(file)], None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn overlapping_roots_deliver_each_source_once_with_the_most_specific_owner() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("com.openai.chat");
    let store = app.join("conversations-profile");
    let selected = transcript(&store, "selected", "json", false);
    let sibling = transcript(&store, "sibling", "json", false);
    let broad = ScanRoot::local(app);
    let profile = ScanRoot::remote(store, Origin::remote("profile-host"), None);
    let exact = ScanRoot::remote(selected.clone(), Origin::remote("selected-host"), None);
    let connector = ChatGptConnector::with_encryption_key(KEY);

    for roots in [
        vec![broad.clone(), profile.clone(), exact.clone()],
        vec![exact.clone(), profile.clone(), broad],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 2);
        let selected_source = sources
            .iter()
            .find(|source| source.source_path == selected)
            .unwrap();
        assert_eq!(selected_source.scan_root, selected);
        assert_eq!(selected_source.origin, exact.origin);
        let sibling_source = sources
            .iter()
            .find(|source| source.source_path == sibling)
            .unwrap();
        assert_eq!(sibling_source.origin, profile.origin);

        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |completion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        assert!(completion.required_sidecars.is_empty());
                        completed.push(completion.source.clone());
                        Ok(())
                    }),
                    ..SourceScanHooks::default()
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(emitted.len(), 2);
        assert_eq!(completed, sources);
        assert_eq!(emitted, vec![selected.clone(), sibling.clone()]);
    }
}

#[cfg(unix)]
#[test]
fn directory_aliases_are_deduplicated_without_stealing_exact_source_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let app = temp.path().join("com.openai.chat");
    let store = app.join("conversations-v3-profile");
    let selected = transcript(&store, "selected", "data", true);
    transcript(&store, "sibling", "data", true);
    let alias_parent = temp.path().join("a/deep/alias/with/many/components");
    fs::create_dir_all(&alias_parent).unwrap();
    let alias = alias_parent.join("com.openai.chat");
    std::os::unix::fs::symlink(&app, &alias).unwrap();
    let exact = ScanRoot::remote(selected.clone(), Origin::remote("selected-host"), None);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(alias), ScanRoot::local(app), exact.clone()],
        None,
    );
    let connector = ChatGptConnector::with_encryption_key(KEY);
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    let source = sources
        .iter()
        .find(|source| source.source_path == selected)
        .unwrap();
    assert_eq!(source.scan_root, selected);
    assert_eq!(source.origin, exact.origin);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.metadata["encrypted"] == true)
    );
}

#[test]
fn exact_file_freshness_replays_the_full_conversation_and_preserves_resume_skips() {
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(
        &temp.path().join("conversations-profile"),
        "selected",
        "json",
        false,
    );
    let connector = ChatGptConnector::with_encryption_key(KEY);
    let ctx = context(&file, Some(SINCE));
    assert!(connector.scan(&ctx).unwrap().is_empty());
    modified(&file, NEW);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages.len(), 2);
    assert!(
        conversations[0]
            .messages
            .iter()
            .all(|message| message.created_at.unwrap() < SINCE)
    );

    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = ctx.with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let mut predicates = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    predicates += 1;
                    false
                }),
                on_source_complete: Some(&mut |_| panic!("skipped source cannot complete")),
            },
            &mut |_| panic!("skipped source cannot emit"),
        )
        .unwrap();
    assert_eq!(predicates, 1);
    assert_eq!(ticks.load(Ordering::Relaxed), 0);
}

#[test]
fn exact_file_parse_failures_oversize_and_source_changes_never_complete() {
    let temp = tempfile::tempdir().unwrap();
    let encrypted = transcript(
        &temp.path().join("conversations-v2-profile"),
        "encrypted",
        "data",
        true,
    );
    let store = temp.path().join("conversations-profile");
    let malformed = transcript(&store, "malformed", "json", false);
    fs::write(&malformed, "not JSON").unwrap();
    let oversized = transcript(&store, "oversized", "json", false);
    fs::OpenOptions::new()
        .write(true)
        .open(&oversized)
        .unwrap()
        .set_len(100 * 1024 * 1024 + 1)
        .unwrap();
    let connector = ChatGptConnector::with_encryption_key([0x11; 32]);
    for file in [&encrypted, &malformed, &oversized] {
        let ctx = context(file, None);
        assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
        let mut predicates = 0;
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        predicates += 1;
                        true
                    }),
                    on_source_complete: Some(&mut |_| panic!("failed source cannot complete")),
                },
                &mut |_| panic!("failed source cannot emit"),
            )
            .unwrap();
        assert_eq!(predicates, 1);
    }

    let file = transcript(&store, "changing", "json", false);
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &context(&file, None),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| {
                    modified(&file, NEW);
                    true
                }),
                on_source_complete: Some(&mut |_| panic!("changed source cannot complete")),
            },
            &mut |_| {
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 1);
}

#[test]
fn sink_failures_stop_before_the_next_source_and_never_complete_failed_delivery() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join("conversations-profile");
    transcript(&store, "a-first", "json", false);
    transcript(&store, "b-second", "json", false);
    let connector = ChatGptConnector::with_encryption_key(KEY);
    for fail_completion in [false, true] {
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = context(&store, None).with_progress_tick(Arc::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        }));
        let mut completions = 0;
        let error = connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |_| {
                        completions += 1;
                        anyhow::bail!("stop completion")
                    }),
                    ..SourceScanHooks::default()
                },
                &mut |_| {
                    if !fail_completion {
                        anyhow::bail!("stop delivery");
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            if fail_completion {
                "stop completion"
            } else {
                "stop delivery"
            }
        );
        assert_eq!(completions, usize::from(fail_completion));
        assert_eq!(ticks.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn excluded_exact_files_and_encrypted_files_without_a_key_are_not_opened() {
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(
        &temp.path().join("conversations-v3-profile"),
        "selected",
        "data",
        true,
    );
    let home = temp.path().join("empty-home");
    fs::create_dir_all(&home).unwrap();
    for mode in ["no-key", "exclude-file", "exclude-directory"] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "chatgpt_source_subprocess", "--nocapture"])
            .current_dir(&home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("appdata"))
            .env("LOCALAPPDATA", home.join("local-appdata"))
            .env_remove("CHATGPT_ENCRYPTION_KEY")
            .env_remove("CASS_EXCLUDE_PATHS")
            .env("FAD_CHATGPT_SOURCE_FIXTURE", &file)
            .env("FAD_CHATGPT_SOURCE_MODE", mode);
        if mode == "exclude-file" {
            command.env("CASS_EXCLUDE_PATHS", &file);
        }
        if mode == "exclude-directory" {
            command.env("CASS_EXCLUDE_PATHS", file.parent().unwrap());
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{mode}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn chatgpt_source_subprocess() {
    let Some(file) = std::env::var_os("FAD_CHATGPT_SOURCE_FIXTURE").map(PathBuf::from) else {
        return;
    };
    let mode = std::env::var("FAD_CHATGPT_SOURCE_MODE").unwrap();
    let connector = if mode == "no-key" {
        ChatGptConnector::new()
    } else {
        ChatGptConnector::with_encryption_key(KEY)
    };
    for target in [file.as_path(), file.parent().unwrap()] {
        let ctx = context(target, None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        panic!("unadmitted source cannot reach hooks");
                    }),
                    on_source_complete: Some(&mut |_| {
                        panic!("unadmitted source cannot complete");
                    }),
                },
                &mut |_| panic!("unadmitted source cannot emit"),
            )
            .unwrap();
    }
}
