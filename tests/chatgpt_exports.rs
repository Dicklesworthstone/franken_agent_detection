//! Explicit `ChatGPT` exports share native normalization and truthful source receipts.
#![cfg(feature = "connectors")]

use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

#[cfg(feature = "chatgpt")]
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use franken_agent_detection::{
    ChatGptConnector, Connector, DiscoveredSourceFile, Origin, Platform, ScanContext, ScanRoot,
    SourceCompletion, SourceScanHooks,
};
use serde_json::{Value, json};

#[cfg(feature = "chatgpt")]
const KEY: [u8; 32] = [0x42; 32];
const OLD: u64 = 1_700_000_000_000;
const SINCE: i64 = 1_700_000_005_000;
const NEW: u64 = 1_700_000_010_000;

fn connector() -> ChatGptConnector {
    #[cfg(feature = "chatgpt")]
    {
        ChatGptConnector::with_encryption_key(KEY)
    }
    #[cfg(not(feature = "chatgpt"))]
    {
        ChatGptConnector::new()
    }
}

fn simple(id: Option<&str>, text: &str) -> Value {
    let mut value = json!({
        "title": text,
        "messages": [
            {"id": "prompt-id", "role": "user", "content": text, "timestamp": OLD},
            {"id": "answer-id", "role": "assistant", "content": "Answer", "timestamp": OLD + 1}
        ]
    });
    if let Some(id) = id {
        value["id"] = json!(id);
    }
    value
}

fn mapping() -> Value {
    json!({
        "conversation_id": "mapping-conversation", "title": "Voice and tools",
        "model": "gpt-4",
        "mapping": {
            "user-node": {"parent": null, "message": {
                "id": "voice-message", "author": {"role": "user"},
                "create_time": 1_700_000_000.0,
                "content": {"parts": [
                    "Read this",
                    {"content_type": "audio_transcription", "text": "spoken request"},
                    {"content_type": "image_asset_pointer", "text": "not a transcript"}
                ]}
            }},
            "tool-node": {"parent": "user-node", "message": {
                "id": "tool-message", "author": {"role": "assistant"},
                "create_time": 1_700_000_001.0, "content": {"parts": []},
                "metadata": {
                    "model_slug": "gpt-4",
                    "tool_calls": [{
                        "id": "call-1", "function": {
                            "name": "read_file", "arguments": "{\"path\":\"src/main.rs\"}"
                        }
                    }]
                }
            }}
        }
    })
}

fn write_export(directory: &Path, entries: &[Value]) -> PathBuf {
    fs::create_dir_all(directory).unwrap();
    let source = directory.join("conversations.json");
    fs::write(&source, serde_json::to_vec(entries).unwrap()).unwrap();
    source
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn modified(path: &Path, millis: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(millis))
        .unwrap();
}

#[test]
fn mapping_and_simple_exports_stream_one_source_with_native_message_semantics() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_export(
        temp.path(),
        &[
            mapping(),
            simple(Some("simple-conversation"), "Second conversation"),
            json!({"id": "empty-conversation", "messages": []}),
        ],
    );
    let mut bytes = b"\xef\xbb\xbf".to_vec();
    bytes.extend(fs::read(&source).unwrap());
    fs::write(&source, &bytes).unwrap();
    let original_modified = fs::metadata(&source).unwrap().modified().unwrap();
    let root = ScanRoot::remote(
        source.clone(),
        Origin::remote("archive-host"),
        Some(Platform::Linux),
    );
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root.clone()], None);
    let connector = connector();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].source_path, source);
    assert_eq!(discovered[0].scan_root, source);
    assert_eq!(discovered[0].origin, root.origin);
    assert_eq!(discovered[0].platform, root.platform);

    let delivered = Cell::new(0);
    let mut emitted = Vec::new();
    let mut receipts = Vec::new();
    let mut complete = |receipt: &SourceCompletion| {
        assert_eq!(delivered.get(), 2);
        assert_eq!(receipt.source.source_path, source);
        assert_eq!(receipt.source.origin, root.origin);
        assert!(receipt.required_sidecars.is_empty());
        receipts.push(receipt.conversations_emitted);
        Ok(())
    };
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                delivered.set(delivered.get() + 1);
                emitted.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(receipts, [2]);
    assert_eq!(emitted.len(), 2);
    assert_eq!(
        emitted[0].external_id.as_deref(),
        Some("mapping-conversation")
    );
    assert_eq!(emitted[0].title.as_deref(), Some("Voice and tools"));
    assert_eq!(emitted[0].messages[0].content, "Read this\nspoken request");
    assert_eq!(
        emitted[0].messages[0].extra["chatgpt_message_id"],
        "voice-message"
    );
    assert_eq!(emitted[0].messages[1].content, "[Tool: read_file]");
    assert_eq!(emitted[0].messages[1].invocations.len(), 1);
    assert_eq!(emitted[0].messages[1].invocations[0].name, "read_file");
    assert_eq!(
        emitted[0].messages[1].invocations[0].arguments,
        Some(json!({"path": "src/main.rs"}))
    );
    assert_eq!(
        emitted[1].external_id.as_deref(),
        Some("simple-conversation")
    );
    assert_eq!(emitted[1].messages.len(), 2);
    for (index, conversation) in emitted.iter().enumerate() {
        assert_eq!(conversation.source_path, source);
        assert_eq!(conversation.metadata["source"], "chatgpt_export");
        assert_eq!(conversation.metadata["export_index"], index);
        assert_eq!(conversation.metadata["encrypted"], false);
    }
    assert_eq!(
        serde_json::to_value(&emitted).unwrap(),
        serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap()
    );
    assert_eq!(fs::read(&source).unwrap(), bytes);
    assert_eq!(
        fs::metadata(&source).unwrap().modified().unwrap(),
        original_modified
    );
}

#[test]
fn multipart_exports_preserve_authored_text_tool_results_and_ids() {
    let temp = tempfile::tempdir().unwrap();
    let path = write_export(
        temp.path(),
        &[json!({
            "id": "multipart", "messages": [
                {"id":"prompt", "role":"user", "content":[
                    {"type":"text", "text":"Read this"},
                    {"type":"image_url", "image_url":{"url":"data:image/png;base64,AAAA"},
                     "text":"asset metadata"},
                    {"type":"input_text", "text":"and report the result."}
                ]},
                {"id":"request", "role":"assistant", "model":"gpt-4o", "content":[
                    {"type":"output_text","text":"Looking it up."}
                ], "tool_calls":[{"id":"call-7","function":{"name":"lookup","arguments":"{}"}}]},
                {"id":"result", "role":"tool", "name":"lookup", "tool_call_id":"call-7",
                 "content":[{"type":"text","text":"Found the entry."}]},
                {"id":"assets", "role":"user", "content":[{"type":"file","text":"opaque data"}]},
                {"id":"answer", "role":"assistant", "content":[{"type":"refusal","refusal":"Unavailable."}]}
            ]
        })],
    );
    let conversations = connector().scan(&context(&path)).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(
        messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        [
            "Read this\nand report the result.",
            "Looking it up.",
            "Found the entry.",
            "Unavailable."
        ]
    );
    assert_eq!(messages[0].extra["chatgpt_message_id"], "prompt");
    assert_eq!(messages[1].author.as_deref(), Some("gpt-4o"));
    assert_eq!(messages[1].invocations.len(), 1);
    assert_eq!(
        messages[1].invocations[0].call_id.as_deref(),
        Some("call-7")
    );
    assert_eq!(messages[2].extra["tool_call_id"], "call-7");
    assert_eq!(messages[2].author.as_deref(), Some("lookup"));
    assert!(messages[2].invocations.is_empty());
    assert_eq!(messages[3].extra["chatgpt_message_id"], "answer");
}

#[test]
fn only_an_explicit_conventional_export_file_is_admitted() {
    let temp = tempfile::tempdir().unwrap();
    let export_dir = temp.path().join("archive");
    let source = write_export(&export_dir, &[simple(Some("selected"), "Selected")]);
    write_export(
        &export_dir.join("nested"),
        &[simple(Some("nested"), "Unselected nested archive")],
    );
    let renamed = export_dir.join("other.json");
    fs::copy(&source, &renamed).unwrap();
    let native = temp
        .path()
        .join("unrelated/com.openai.chat/conversations-profile");
    fs::create_dir_all(&native).unwrap();
    fs::write(
        native.join("native.json"),
        simple(Some("native"), "Unselected live history").to_string(),
    )
    .unwrap();
    let connector = connector();

    let ctx = ScanContext::with_roots(native.clone(), vec![ScanRoot::local(source.clone())], None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
    assert_eq!(
        connector
            .scan(&ScanContext::local_default(source, None))
            .unwrap()
            .len(),
        1
    );
    for path in [
        renamed,
        export_dir,
        temp.path().join("missing/conversations.json"),
    ] {
        let ctx = ScanContext::with_roots(native.clone(), vec![ScanRoot::local(path)], None);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
    assert!(
        connector
            .scan(&ScanContext::local_default(
                temp.path().join("missing/conversations.json"),
                None,
            ))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn missing_ids_are_stable_source_qualified_and_avoid_later_provider_ids() {
    let temp = tempfile::tempdir().unwrap();
    let entries = [simple(None, "First"), simple(None, "Second")];
    let first = write_export(&temp.path().join("first"), &entries);
    let second = write_export(&temp.path().join("second"), &entries);
    let connector = connector();
    let ids = |path: &Path| {
        connector
            .scan(&context(path))
            .unwrap()
            .into_iter()
            .map(|conversation| conversation.external_id.unwrap())
            .collect::<Vec<_>>()
    };
    let original = ids(&first);
    assert_ne!(original[0], original[1]);
    assert_eq!(ids(&first), original);
    let other_source = ids(&second);
    assert!(other_source.iter().all(|id| !original.contains(id)));

    // The provider ID appears after the missing ID that would otherwise use
    // the same fallback. Preserve the explicit ID and disambiguate the fallback.
    let mut alias = simple(None, "Alias");
    alias["id"] = Value::Null;
    alias["conversation_id"] = json!("native-alias");
    let entries = [
        entries[0].clone(),
        entries[1].clone(),
        simple(Some(&original[0]), "Explicit provider ID"),
        alias,
    ];
    write_export(first.parent().unwrap(), &entries);
    let with_collision = ids(&first);
    assert_ne!(with_collision[0], original[0]);
    assert_eq!(with_collision[1], original[1]);
    assert_eq!(with_collision[2], original[0]);
    assert_eq!(with_collision[3], "native-alias");
    assert_eq!(with_collision.iter().collect::<HashSet<_>>().len(), 4);
    assert_eq!(ids(&first), with_collision);
}

#[test]
fn malformed_or_unsupported_exports_fail_before_delivery_and_never_complete() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("conversations.json");
    let valid = simple(Some("valid"), "A complete conversation");
    let mut cases = vec![
        b"{}".to_vec(),
        b"null".to_vec(),
        b"[null]".to_vec(),
        br#"[{"messages":{}}]"#.to_vec(),
        format!("[{valid}, 42]").into_bytes(),
        format!("[{valid},").into_bytes(),
        format!("[{valid}] trailing").into_bytes(),
    ];
    cases.push(b"[{\"messages\":[],\"title\":\"\xff\"}]".to_vec());
    for payload in cases {
        fs::write(&source, &payload).unwrap();
        let mut emitted = 0;
        let mut completed = 0;
        let mut complete = |_: &SourceCompletion| {
            completed += 1;
            Ok(())
        };
        assert!(
            connector()
                .scan_with_source_boundaries(
                    &context(&source),
                    &mut SourceScanHooks {
                        should_scan_source: None,
                        on_source_complete: Some(&mut complete),
                    },
                    &mut |_| {
                        emitted += 1;
                        Ok(())
                    },
                )
                .is_err(),
            "invalid export must report failure"
        );
        assert_eq!(emitted, 0);
        assert_eq!(completed, 0);
        assert!(connector().scan(&context(&source)).is_err());
    }
}

#[test]
fn valid_empty_exports_complete_with_zero_deliveries() {
    let temp = tempfile::tempdir().unwrap();
    for entries in [Vec::new(), vec![json!({"id": "empty", "messages": []})]] {
        let source = write_export(temp.path(), &entries);
        let mut counts = Vec::new();
        let mut complete = |receipt: &SourceCompletion| {
            counts.push(receipt.conversations_emitted);
            Ok(())
        };
        connector()
            .scan_with_source_boundaries(
                &context(&source),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut complete),
                },
                &mut |_| panic!("empty export cannot emit a conversation"),
            )
            .unwrap();
        assert_eq!(counts, [0]);
    }
}

#[test]
fn resume_skip_runs_before_export_read_or_parse() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("conversations.json");
    fs::write(&source, b"invalid JSON that must not be parsed").unwrap();
    let mut offered = 0;
    let mut skip = |found: &DiscoveredSourceFile| {
        assert_eq!(found.source_path, source);
        offered += 1;
        false
    };
    connector()
        .scan_with_source_boundaries(
            &context(&source),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut skip),
                on_source_complete: Some(&mut |_| panic!("skipped source cannot complete")),
            },
            &mut |_| panic!("skipped source cannot emit"),
        )
        .unwrap();
    assert_eq!(offered, 1);
}

#[test]
fn sink_errors_stop_immediately_and_preserve_the_original_error() {
    let temp = tempfile::tempdir().unwrap();
    let first = write_export(
        &temp.path().join("a"),
        &[
            simple(Some("first"), "First"),
            simple(Some("second"), "Second"),
        ],
    );
    let later = write_export(
        &temp.path().join("z"),
        &[simple(Some("later"), "Later source")],
    );
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(first), ScanRoot::local(later)],
        None,
    );

    for fail_completion in [false, true] {
        let mut offers = 0;
        let mut delivered = 0;
        let mut completion_attempts = 0;
        let mut offer = |_: &DiscoveredSourceFile| {
            offers += 1;
            true
        };
        let mut complete = |receipt: &SourceCompletion| {
            completion_attempts += 1;
            assert_eq!(receipt.conversations_emitted, 2);
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "completion stopped").into())
        };
        let error = connector()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut offer),
                    on_source_complete: Some(&mut complete),
                },
                &mut |_| {
                    delivered += 1;
                    if !fail_completion {
                        return Err(
                            io::Error::new(io::ErrorKind::BrokenPipe, "delivery stopped").into(),
                        );
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(offers, 1, "later sources must remain untouched");
        assert_eq!(delivered, if fail_completion { 2 } else { 1 });
        assert_eq!(completion_attempts, usize::from(fail_completion));
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            if fail_completion {
                io::ErrorKind::ConnectionReset
            } else {
                io::ErrorKind::BrokenPipe
            }
        );
        assert_eq!(
            error.to_string(),
            if fail_completion {
                "completion stopped"
            } else {
                "delivery stopped"
            }
        );
    }
}

#[test]
fn freshness_replays_complete_exports_and_source_changes_withhold_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_export(
        temp.path(),
        &[
            simple(Some("first"), "First"),
            simple(Some("second"), "Second"),
        ],
    );
    modified(&source, OLD);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(source.clone())],
        Some(SINCE),
    );
    assert!(connector().discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector().scan(&ctx).unwrap().is_empty());

    modified(&source, NEW);
    let mut delivered = 0;
    let mut completed = 0;
    let mut complete = |_: &SourceCompletion| {
        completed += 1;
        Ok(())
    };
    connector()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut complete),
            },
            &mut |conversation| {
                assert_eq!(conversation.messages.len(), 2);
                assert_eq!(
                    conversation.messages[0].created_at,
                    Some(i64::try_from(OLD).unwrap())
                );
                delivered += 1;
                if delivered == 1 {
                    modified(&source, NEW + 1000);
                }
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 2);
    assert_eq!(completed, 0);
}

#[test]
fn oversized_and_vanished_exports_fail_without_delivery_or_completion() {
    let temp = tempfile::tempdir().unwrap();
    for vanish in [false, true] {
        let source = write_export(temp.path(), &[simple(Some("first"), "First")]);
        if !vanish {
            fs::OpenOptions::new()
                .write(true)
                .open(&source)
                .unwrap()
                .set_len(100 * 1024 * 1024 + 1)
                .unwrap();
        }
        let mut offers = 0;
        let mut offered = |found: &DiscoveredSourceFile| {
            offers += 1;
            if vanish {
                fs::remove_file(&found.source_path).unwrap();
            }
            true
        };
        let error = connector()
            .scan_with_source_boundaries(
                &context(&source),
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut offered),
                    on_source_complete: Some(&mut |_| panic!("failed source cannot complete")),
                },
                &mut |_| panic!("failed source cannot emit"),
            )
            .unwrap_err();
        assert_eq!(offers, 1);
        if vanish {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
        } else {
            assert!(error.to_string().contains("100 MiB"));
        }
    }
}

#[test]
#[cfg(feature = "chatgpt")]
fn native_conversations_named_like_an_export_keep_their_storage_version() {
    let temp = tempfile::tempdir().unwrap();
    for (name, encrypted) in [
        ("conversations-profile", false),
        ("conversations-v2-profile", true),
    ] {
        let directory = temp.path().join(name);
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("conversations.json");
        let plaintext = serde_json::to_vec(&simple(Some("native"), "Native history")).unwrap();
        let bytes = if encrypted {
            let nonce_bytes: [u8; 12] = [0x24; 12];
            let nonce = Nonce::try_from(nonce_bytes.as_slice()).unwrap();
            let cipher = Aes256Gcm::new_from_slice(&KEY).unwrap();
            let encrypted = cipher.encrypt(&nonce, plaintext.as_slice()).unwrap();
            let mut bytes = nonce_bytes.to_vec();
            bytes.extend(encrypted);
            bytes
        } else {
            plaintext
        };
        fs::write(&source, bytes).unwrap();
        let conversations = connector().scan(&context(&source)).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].external_id.as_deref(), Some("native"));
        assert_eq!(conversations[0].metadata["encrypted"], encrypted);
        assert!(conversations[0].metadata.get("export_index").is_none());
    }
}

#[test]
#[cfg(unix)]
fn aliased_export_roots_share_one_source_and_generated_identity() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("a");
    let source = write_export(&directory, &[simple(None, "Shared source")]);
    let alias_dir = temp.path().join("z-alias");
    symlink(&directory, &alias_dir).unwrap();
    let alias = alias_dir.join("conversations.json");
    let connector = connector();
    let id = connector.scan(&context(&source)).unwrap()[0]
        .external_id
        .clone();
    assert_eq!(connector.scan(&context(&alias)).unwrap()[0].external_id, id);
    let original = ScanRoot::remote(source.clone(), Origin::remote("original"), None);
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(alias), original.clone()],
        None,
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, source);
    assert_eq!(sources[0].origin, original.origin);
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
}

#[test]
fn excluded_export_files_and_parent_directories_never_reach_source_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let source = write_export(
        &temp.path().join("archive"),
        &[simple(Some("excluded"), "Private archive")],
    );
    let decoy = source
        .parent()
        .unwrap()
        .join("conversations-other/decoy.json");
    fs::create_dir_all(decoy.parent().unwrap()).unwrap();
    fs::write(&decoy, simple(Some("decoy"), "Unselected").to_string()).unwrap();
    let home = temp.path().join("empty-home");
    fs::create_dir_all(&home).unwrap();
    for excluded in [source.as_path(), source.parent().unwrap()] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "chatgpt_export_exclusion_child", "--nocapture"])
            .current_dir(&home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("APPDATA", home.join("appdata"))
            .env("LOCALAPPDATA", home.join("local-appdata"))
            .env_remove("CHATGPT_ENCRYPTION_KEY")
            .env("CASS_EXCLUDE_PATHS", excluded)
            .env("FAD_CHATGPT_EXPORT_FIXTURE", &source)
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
fn chatgpt_export_exclusion_child() {
    let Some(source) = std::env::var_os("FAD_CHATGPT_EXPORT_FIXTURE").map(PathBuf::from) else {
        return;
    };
    for ctx in [
        context(&source),
        mirror_context(source.parent().unwrap(), "/exports/conversations.json"),
    ] {
        assert!(connector().discover_source_files(&ctx).unwrap().is_empty());
        connector()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| panic!("excluded source reached skip hook")),
                    on_source_complete: Some(&mut |_| panic!("excluded source reached completion")),
                },
                &mut |_| panic!("excluded source emitted a conversation"),
            )
            .unwrap();
    }
}

#[test]
fn exact_numbered_shards_have_independent_discovery_and_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("conversations-000.json");
    let second = temp.path().join("conversations-001.json");
    let unrelated = temp.path().join("conversations-copy.json");
    for path in [&first, &second, &unrelated] {
        let bytes = serde_json::to_vec(&[simple(None, "History")]).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let roots = [&second, &unrelated, &first, &first]
        .into_iter()
        .map(|path| ScanRoot::local(path.clone()))
        .collect();
    let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
    let sources = connector().discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    let mut completed = Vec::new();
    let mut ids = HashSet::new();
    connector()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    assert_eq!(receipt.conversations_emitted, 1);
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                assert!(ids.insert(conversation.external_id.unwrap()));
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, [first.clone(), second]);
    assert_eq!(connector().scan(&context(&first)).unwrap().len(), 1);
    let directory = context(temp.path());
    assert!(connector().scan(&directory).unwrap().is_empty());
}

#[test]
fn regenerated_answers_retain_their_branch_in_native_and_export_history() {
    let temp = tempfile::tempdir().unwrap();
    let native_dir = temp.path().join("conversations-local");
    fs::create_dir(&native_dir).unwrap();
    let native = native_dir.join("session.json");
    let graph = json!({
        "id": "branching", "current_node": "leaf",
        "mapping": {
            "prompt": {"parent": null, "message": {"id": "msg-prompt",
                "author": {"role":"user"}, "content":{"parts":["Question"]}}},
            "first": {"parent": "prompt", "message": {"author":{"role":"assistant"},
                "content":{"parts":["Original answer"]}, "create_time": 2}},
            "revised": {"parent": "bridge", "message": {"author":{"role":"assistant"},
                "content":{"parts":["Revised answer"]}, "create_time": 1}},
            "bridge": {"parent":"prompt","message":null},
            "leaf": {"parent":"revised","message":null}
        }
    });
    fs::write(&native, serde_json::to_vec(&graph).unwrap()).unwrap();
    let archive = write_export(temp.path(), &[graph]);
    for path in [&archive, &native] {
        let conversation = connector().scan(&context(path)).unwrap().pop().unwrap();
        let messages = conversation.messages;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "Question");
        assert_eq!(messages[0].extra["chatgpt_message_id"], "msg-prompt");
        assert_eq!(messages[0].extra["cass"]["node_id"], "prompt");
        for message in messages {
            let branch = &message.extra["cass"];
            assert_eq!(branch["on_active_branch"], branch["node_id"] != "first");
            if branch["node_id"] == "revised" {
                assert_eq!(branch["parent_node_id"], "bridge");
            }
        }
    }
}

#[test]
fn incomplete_or_cyclic_branch_information_preserves_messages_without_guessing_membership() {
    let temp = tempfile::tempdir().unwrap();
    for (current, parent) in [("absent", "a"), ("a", "missing-parent"), ("a", "b")] {
        let message = json!({"content":{"parts":["Still searchable"]}});
        let graph = json!({"current_node":current,"mapping":{
            "a":{"parent":parent,"message":message}, "b":{"parent":"a","message":message}
        }});
        let path = write_export(temp.path(), &[graph]);
        let result = connector().scan(&context(&path)).unwrap();
        assert_eq!(result[0].messages.len(), 2);
        for message in &result[0].messages {
            assert!(message.extra["cass"].get("on_active_branch").is_none());
        }
    }
}

#[test]
fn saved_reasoning_summaries_retain_message_and_branch_identity() {
    let temp = tempfile::tempdir().unwrap();
    let steps = json!([
        {"summary":"Choose a benchmark","content":"Use a warm cache.","chunks":["internal chunk"]},
        {"summary":"", "content":"Measure variance."},
        {"summary":"Compare results", "content":"Compare results"},
        {"chunks":["chunk without a summary"]}, null
    ]);
    let node = |id, parent: Option<&str>, content: Value| {
        json!({
            "parent":parent,
            "message":{"id":id, "author":{"role":"assistant"}, "metadata":{"model_slug":"o3"},
                       "content":content, "create_time":1.5,"recipient":"all"}
        })
    };
    let conversation = json!({
        "id":"benchmark", "current_node":"recap", "mapping":{
            "array":node("first", None, json!({"content_type":"thoughts","thoughts":steps})),
            "encoded":node("alternate", None, json!({"content_type":"thoughts","thoughts":steps.to_string()})),
            "recap":node("recap",Some("array"),json!({"content_type":"reasoning_recap","content":"Considered timings"})),
            "invalid":node("bad",None,json!({"content_type":"thoughts","thoughts":"malformed internal payload"})),
            "unknown":node("unsupported",None,json!({"content_type":"unknown","content":"opaque payload"}))
        }
    });
    let export = write_export(temp.path(), std::slice::from_ref(&conversation));
    let profile = temp.path().join("conversations-desktop");
    fs::create_dir(&profile).unwrap();
    let native = profile.join("session.json");
    fs::write(&native, serde_json::to_vec(&conversation).unwrap()).unwrap();
    for source in [&export, &native] {
        let result = connector().scan(&context(source)).unwrap();
        assert_eq!(result.len(), 1);
        let messages = &result[0].messages;
        assert_eq!(messages.len(), 3);
        for message in messages {
            let id = message.extra["chatgpt_message_id"].as_str().unwrap();
            assert_eq!(message.author.as_deref(), Some("o3"));
            assert_eq!(message.created_at, Some(1500));
            assert_eq!(message.role, "assistant");
            assert!(message.invocations.is_empty());
            assert_eq!(message.extra["cass"]["on_active_branch"], id != "alternate");
            match id {
                "first" | "alternate" => assert_eq!(
                    message.content,
                    "Choose a benchmark\nUse a warm cache.\nMeasure variance.\nCompare results"
                ),
                "recap" => assert_eq!(message.content, "Considered timings"),
                _ => panic!("unexpected message {id}"),
            }
        }
    }
}

#[cfg(not(feature = "chatgpt"))]
#[test]
fn plaintext_factory_skips_encrypted_stores_even_with_a_configured_key() {
    const CHILD: &str = "FAD_CHATGPT_PLAINTEXT_FACTORY_ROOT";
    if let Some(store) = std::env::var_os(CHILD).map(PathBuf::from) {
        let factories = franken_agent_detection::get_connector_factories();
        let mut matches = factories.iter().filter(|(slug, _)| *slug == "chatgpt");
        let connector = matches.next().expect("base ChatGPT connector").1();
        assert!(matches.next().is_none());
        for root in [
            store.clone(),
            store.join("conversations-v3-locked/session.data"),
        ] {
            let ctx = context(&root);
            let sources = connector.discover_source_files(&ctx).unwrap();
            let conversations = connector.scan(&ctx).unwrap();
            if root == store {
                assert_eq!(sources.len(), 1);
                assert_eq!(
                    sources[0].source_path,
                    store.join("conversations-plain/session.json")
                );
                assert_eq!(conversations.len(), 1);
                assert_eq!(conversations[0].external_id.as_deref(), Some("plain"));
            } else {
                assert!(sources.is_empty());
                assert!(conversations.is_empty());
            }
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    for (directory, filename, id) in [
        ("conversations-plain", "session.json", "plain"),
        ("conversations-v3-locked", "session.data", "encrypted"),
    ] {
        let store = tmp.path().join(directory);
        fs::create_dir(&store).unwrap();
        fs::write(store.join(filename), simple(Some(id), "Prompt").to_string()).unwrap();
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "plaintext_factory_skips_encrypted_stores_even_with_a_configured_key",
        ])
        .env(CHILD, tmp.path())
        .env(
            "CHATGPT_ENCRYPTION_KEY",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        )
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn damaged_shards_leave_healthy_shards_deliverable_and_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<_> = (0..3)
        .map(|n| dir.path().join(format!("conversations-{n:03}.json")))
        .collect();
    fs::write(&files[0], b"[{").unwrap();
    for file in &files[1..] {
        fs::write(
            file,
            serde_json::to_vec(&[simple(None, "healthy")]).unwrap(),
        )
        .unwrap();
    }
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        files.iter().cloned().map(ScanRoot::local).collect(),
        None,
    );
    let mut receipts = Vec::new();
    let mut delivered = Vec::new();
    let error = connector()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |receipt| {
                    assert_eq!(receipt.conversations_emitted, 1);
                    receipts.push(receipt.source.source_path.clone());
                    Ok(())
                }),
                ..Default::default()
            },
            &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("conversations-000.json"));
    assert_eq!(delivered, files[1..]);
    assert_eq!(receipts, delivered);
    assert!(connector().scan(&ctx).is_err());

    for stop_at_receipt in [false, true] {
        let mut offers = 0;
        let error = connector()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        offers += 1;
                        true
                    }),
                    on_source_complete: Some(&mut |_| {
                        Err(io::Error::other("receipt cancelled").into())
                    }),
                },
                &mut |_| {
                    if stop_at_receipt {
                        Ok(())
                    } else {
                        Err(io::Error::other("delivery cancelled").into())
                    }
                },
            )
            .unwrap_err();
        assert_eq!(offers, 2);
        assert_eq!(
            error.to_string(),
            if stop_at_receipt {
                "receipt cancelled"
            } else {
                "delivery cancelled"
            }
        );
    }
}

#[test]
fn disappearing_native_files_report_io_failure_after_healthy_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("conversations-profile");
    fs::create_dir(&profile).unwrap();
    for name in ["a.json", "b.json"] {
        fs::write(profile.join(name), simple(Some(name), "native").to_string()).unwrap();
    }
    let mut delivered = Vec::new();
    let error = connector()
        .scan_with_source_boundaries(
            &context(&profile),
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source| {
                    if source.source_path.ends_with("a.json") {
                        fs::remove_file(&source.source_path).unwrap();
                    }
                    true
                }),
                ..Default::default()
            },
            &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(delivered, [profile.join("b.json")]);
}

#[cfg(unix)]
#[test]
fn same_length_replacement_with_preserved_mtime_never_completes_a_stale_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_export(dir.path(), &[simple(Some("previous"), "old")]);
    let replacement = write_export(&dir.path().join("new"), &[simple(Some("replaced"), "new")]);
    for file in [&path, &replacement] {
        modified(file, OLD);
    }
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        fs::metadata(&replacement).unwrap().len()
    );
    let mut delivered = 0;
    connector()
        .scan_with_source_boundaries(
            &context(&path),
            &mut SourceScanHooks {
                on_source_complete: Some(&mut |_| panic!("receipt certifies a replaced export")),
                ..Default::default()
            },
            &mut |conversation| {
                assert_eq!(conversation.external_id.as_deref(), Some("previous"));
                fs::rename(&replacement, &path).unwrap();
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered, 1);
    assert_eq!(
        connector().scan(&context(&path)).unwrap()[0]
            .external_id
            .as_deref(),
        Some("replaced")
    );
}

fn mirror_context(container: &Path, source: &str) -> ScanContext {
    let root = ScanRoot::remote(
        container.into(),
        Origin::remote("archive-host"),
        Some(Platform::Macos),
    )
    .with_mirrored_source_path(source);
    ScanContext::with_roots(PathBuf::new(), vec![root], None)
}

#[test]
fn copied_files_preserve_the_selected_native_or_export_format() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let path = dir.join("conversations-000.json");
    let sibling = dir.join("conversations-other/unselected.json");
    fs::create_dir_all(sibling.parent().unwrap()).unwrap();
    fs::write(
        &sibling,
        simple(Some("unselected"), "other profile").to_string(),
    )
    .unwrap();
    for (remote, exported) in [
        ("/archive/conversations-000.json", true),
        (
            r"C:\copied\conversations-profile\conversations-000.json",
            false,
        ),
    ] {
        let value = simple(Some("selected"), "Selected");
        fs::write(
            &path,
            if exported { json!([value]) } else { value }.to_string(),
        )
        .unwrap();
        let ctx = mirror_context(dir, remote);
        let discovered = connector().discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1, "{remote}");
        assert_eq!(discovered[0].source_path, path);
        assert_eq!(discovered[0].origin, Origin::remote("archive-host"));
        let mut receipts = Vec::new();
        let mut results = Vec::new();
        connector()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |receipt| {
                        assert_eq!(receipt.conversations_emitted, 1);
                        receipts.push(receipt.source.clone());
                        Ok(())
                    }),
                    ..Default::default()
                },
                &mut |conversation| {
                    results.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(receipts, discovered);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].external_id.as_deref(), Some("selected"));
        assert_eq!(
            results[0].metadata["source"],
            if exported {
                "chatgpt_export"
            } else {
                "chatgpt_desktop"
            }
        );
    }
    for rejected in [
        "/archive/missing/conversations-001.json",
        "/archive/../archive/conversations-000.json",
        "/archive/conversations-000.json/",
        "/other/project/transcript.json",
        "/other/project",
    ] {
        let ctx = mirror_context(dir, rejected);
        assert!(
            connector().discover_source_files(&ctx).unwrap().is_empty(),
            "{rejected}"
        );
        assert!(connector().scan(&ctx).unwrap().is_empty(), "{rejected}");
    }
}

#[test]
fn copied_home_app_and_profile_scan_only_the_selected_payload() {
    let temp = tempfile::tempdir().unwrap();
    for (index, (remote, relative)) in [
        (
            "/Users/alice",
            "alice/Library/Application Support/com.openai.chat/conversations-me/chat.json",
        ),
        (
            "/Users/alice/",
            "Library/Application Support/com.openai.chat/conversations-me/chat.json",
        ),
        (
            "~/Library/Application Support/com.openai.chat",
            "com.openai.chat/conversations-me/chat.json",
        ),
        (
            "~/Library/Application Support/com.openai.chat/conversations-me",
            "conversations-me/chat.json",
        ),
        (
            "~/Library/Application Support/com.openai.chat/conversations-me/",
            "chat.json",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let container = temp.path().join(index.to_string());
        let file = container.join(relative);
        let sibling = container.join("conversations-someone-else/other.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::create_dir_all(sibling.parent().unwrap()).unwrap();
        fs::write(&file, simple(Some("selected"), "Selected").to_string()).unwrap();
        fs::write(
            &sibling,
            simple(Some("unselected"), "Unselected").to_string(),
        )
        .unwrap();
        let ctx = mirror_context(&container, remote);
        let discovered = connector().discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1, "{remote}");
        assert_eq!(discovered[0].source_path, file);
        let conversations = connector().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1, "{remote}");
        assert_eq!(conversations[0].source_path, file);
    }
}

#[cfg(unix)]
#[test]
fn mirrored_files_and_profiles_reject_symlinks_to_other_stores() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let foreign = write_export(
        &temp.path().join("elsewhere"),
        &[simple(Some("foreign"), "Other")],
    );
    let container = temp.path().join("transport");
    let app = container.join("com.openai.chat");
    fs::create_dir_all(&app).unwrap();
    symlink(&foreign, container.join("conversations.json")).unwrap();
    symlink(foreign.parent().unwrap(), app.join("conversations-linked")).unwrap();
    for source in ["/archive/conversations.json", "~/com.openai.chat"] {
        assert!(
            connector()
                .discover_source_files(&mirror_context(&container, source))
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(feature = "chatgpt")]
#[test]
fn copied_encrypted_file_uses_the_original_profile_version() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("conversations.json");
    let plaintext = serde_json::to_vec(&simple(Some("protected"), "Private history")).unwrap();
    let nonce = Nonce::try_from([0x55_u8; 12].as_slice()).unwrap();
    let ciphertext = Aes256Gcm::new_from_slice(&KEY)
        .unwrap()
        .encrypt(&nonce, plaintext.as_slice())
        .unwrap();
    fs::write(&file, [nonce.as_slice(), &ciphertext].concat()).unwrap();
    let ctx = mirror_context(
        temp.path(),
        "~/com.openai.chat/conversations-v3-user/conversations.json",
    );
    let messages = connector().scan(&ctx).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].external_id.as_deref(), Some("protected"));
    assert_eq!(messages[0].metadata["encrypted"], true);
}

#[test]
fn interactive_replies_index_the_provider_markdown_and_preserve_tool_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let node = |id, role, recipient, part, fallback: Value| {
        json!({"message":{
            "id":id, "author":{"role":role}, "create_time":1.25, "recipient":recipient,
            "content":{"content_type":"text","parts":[part]},
            "metadata":{"model_dil_v2":{"fallbackMarkdown":fallback, "code":"widget runtime metadata"}}
        }})
    };
    let mut conversation = json!({"id":"interactive-history","current_node":"reply","mapping":{
        "prompt":node("p", "user", "all", "Choose a plan", json!("irrelevant UI metadata")),
        "reply":node("r", "assistant", "all", "<box><selector /></box>", json!("**Weekend plan**\n\n- Walk to the lake")),
        "no-parts":node("n", "assistant", "all", "", json!("Previously invisible reply")),
        "empty-fallback":node("e","assistant","all","Plain answer",json!("  ")),
        "malformed-fallback":node("m","assistant","all","Another answer",json!({"text":"internal"})),
        "tool-call":node("c","assistant","weather",r#"{"city":"Rome"}"#,json!("Check the forecast")),
        "tool-result":node("t","tool","all","Weather data",json!("replacement tool result")),
        "media":node("v","assistant","all","Voice transcript",json!("irrelevant media metadata"))
    }});
    conversation["mapping"]["media"]["message"]["content"]["content_type"] =
        json!("multimodal_text");
    conversation["mapping"]["no-parts"]["message"]
        .as_object_mut()
        .unwrap()
        .remove("recipient");
    conversation["mapping"]["reply"]["parent"] = json!("prompt");
    let archive = write_export(dir.path(), std::slice::from_ref(&conversation));
    let profile = dir.path().join("conversations-profile");
    fs::create_dir(&profile).unwrap();
    let native = profile.join("history.json");
    fs::write(&native, conversation.to_string()).unwrap();
    for path in [&archive, &native] {
        let results = connector().scan(&context(path)).unwrap();
        let messages = &results[0].messages;
        assert_eq!(messages.len(), 8);
        for message in messages {
            match message.extra["chatgpt_message_id"].as_str().unwrap() {
                "r" => {
                    assert_eq!(message.content, "**Weekend plan**\n\n- Walk to the lake");
                    assert_eq!(
                        message.extra["content"]["parts"][0],
                        "<box><selector /></box>"
                    );
                    assert_eq!(message.extra["cass"]["parent_node_id"], "prompt");
                    assert_eq!(message.extra["cass"]["on_active_branch"], true);
                    assert_eq!(message.created_at, Some(1250));
                }
                "n" => assert_eq!(message.content, "Previously invisible reply"),
                "p" => assert_eq!(message.content, "Choose a plan"),
                "e" => assert_eq!(message.content, "Plain answer"),
                "m" => assert_eq!(message.content, "Another answer"),
                "t" => assert_eq!(message.content, "Weather data"),
                "v" => assert_eq!(message.content, "Voice transcript"),
                "c" => {
                    assert_eq!(message.content, r#"{"city":"Rome"}"#);
                    assert_eq!(
                        message.invocations[0].arguments,
                        Some(json!({"city":"Rome"}))
                    );
                }
                id => panic!("unexpected message {id}"),
            }
        }
    }
}

#[test]
fn selected_export_bundles_find_only_their_own_shards() {
    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("account-export");
    fs::create_dir(&bundle).unwrap();
    let first = bundle.join("conversations-000.json");
    let second = bundle.join("conversations-001.json");
    for (path, id) in [(&first, "one"), (&second, "two")] {
        fs::write(path, serde_json::to_vec(&[simple(Some(id), id)]).unwrap()).unwrap();
    }
    fs::write(bundle.join("conversations-copy.json"), b"unrelated").unwrap();
    write_export(
        &bundle.join("attachments"),
        &[simple(Some("other"), "Nested dump")],
    );
    assert!(connector().scan(&context(&bundle)).unwrap().is_empty());
    for viewer in ["index.html", "chat.html"] {
        let marker = bundle.join(viewer);
        fs::write(&marker, b"viewer").unwrap();
        for ctx in [
            context(&bundle),
            mirror_context(temp.path(), "/downloads/account-export"),
        ] {
            let connector = connector();
            let discovered = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(
                discovered
                    .iter()
                    .map(|source| &source.source_path)
                    .collect::<Vec<_>>(),
                [&first, &second]
            );
            let mut complete = Vec::new();
            let mut ids = Vec::new();
            connector
                .scan_with_source_boundaries(
                    &ctx,
                    &mut SourceScanHooks {
                        on_source_complete: Some(&mut |receipt| {
                            complete.push(receipt.source.clone());
                            Ok(())
                        }),
                        ..Default::default()
                    },
                    &mut |conv| {
                        ids.push(conv.external_id.unwrap());
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(ids, ["one", "two"]);
            assert_eq!(complete, discovered);
        }
        assert!(connector().scan(&context(temp.path())).unwrap().is_empty());
        fs::remove_file(marker).unwrap();
    }
}
