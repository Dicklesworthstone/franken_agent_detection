//! Native metadata follows mistralai/mistral-vibe at 4ae5c5955da8e761318916bdb1a7f46f0b50c7d0:
//! `vibe/core/types.py` (`SessionMetadata`/`AgentStats`) and `core/session/session_logger.py`.
//! The writer stores cumulative usage and session times separately from `LLMMessage` rows.
#![cfg(feature = "connectors")]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, NormalizedConversation, Origin, PathMapping, Platform,
    ScanContext, ScanRoot, SourceScanHooks, TokenDataSource, VibeConnector,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const ID: &str = "12345678-1234-4123-8123-123456789abc";
const FOLDER: &str = "session_20260831_120000_12345678";
const START: i64 = 1_788_177_600_000;

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_owned())],
        since,
    )
}

fn transcript(store: &Path, name: &str) -> PathBuf {
    let path = store.join(name).join("messages.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        concat!(
            "{\"role\":\"user\",\"message_id\":\"user-1\",\"content\":\"Inspect the parser\"}\n",
            "{\"role\":\"assistant\",\"message_id\":\"reply-1\",\"content\":\"The parser is in src/lib.rs\"}\n"
        ),
    )
    .unwrap();
    path
}

fn native_metadata() -> Value {
    json!({
        "session_id":ID,
        "parent_session_id":"parent-session",
        "start_time":"2026-08-31T12:00:00+00:00",
        "end_time":"2026-08-31T12:02:00+00:00",
        "title":"Renamed parser investigation",
        "title_source":"manual",
        "environment":{"working_directory":"/work/parser", "secret":"PRIVATE_ENVIRONMENT"},
        "origin_directory":"/work/original",
        "git_branch":"feature/parser",
        "git_commit":"abc123",
        "username":"PRIVATE_USERNAME",
        "stats":{
            "session_prompt_tokens":90,"session_completion_tokens":12,
            "session_cached_tokens":0,"session_total_llm_tokens":102,
            "context_tokens":500,"last_turn_prompt_tokens":30,"secret":"PRIVATE_STATS"
        },
        "config":{"active_model":"devstral-alias","api_key":"PRIVATE_CONFIG"},
        "system_prompt":"PRIVATE_SYSTEM_PROMPT",
        "tools_available":[{"secret":"PRIVATE_TOOL_SCHEMA"}],
        "agent_profile":{"overrides":{"secret":"PRIVATE_AGENT_OVERRIDE"}}
    })
}

fn put_metadata(transcript: &Path, value: &Value) -> PathBuf {
    let path = transcript.with_file_name("metadata.json");
    fs::write(&path, value.to_string()).unwrap();
    path
}

fn modified_at(path: &Path, millis: i64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap()))
        .unwrap();
}

fn assert_native_projection(conversation: &NormalizedConversation) {
    assert_eq!(conversation.external_id.as_deref(), Some(ID));
    assert_eq!(
        conversation.title.as_deref(),
        Some("Renamed parser investigation")
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/work/parser"))
    );
    assert_eq!(conversation.started_at, Some(START));
    assert_eq!(conversation.ended_at, Some(START + 120_000));
    assert_eq!(conversation.metadata["session_id"], ID);
    assert_eq!(conversation.metadata["parent_session_id"], "parent-session");
    assert_eq!(conversation.metadata["origin_directory"], "/work/original");
    assert_eq!(conversation.metadata["active_model"], "devstral-alias");
    assert_eq!(
        conversation.metadata["usage"],
        json!({
            "session_prompt_tokens":90,"session_completion_tokens":12,
            "session_cached_tokens":0,"session_total_llm_tokens":102
        })
    );
    for message in &conversation.messages {
        assert!(message.created_at.is_none());
        let usage =
            extract_tokens_for_agent("vibe", &message.extra, &message.content, &message.role);
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert!(usage.model_name.is_none());
    }
    assert_eq!(conversation.messages[0].extra["message_id"], "user-1");
    assert!(
        !serde_json::to_string(conversation)
            .unwrap()
            .contains("PRIVATE_")
    );
}

#[test]
fn native_metadata_restores_session_identity_workspace_times_and_usage_without_private_state() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".vibe/logs/session");
    let file = transcript(&store, FOLDER);
    let sidecar = put_metadata(&file, &native_metadata());
    let before = [fs::read(&file).unwrap(), fs::read(&sidecar).unwrap()];
    let ctx = context(&store, None);
    let connector = VibeConnector::new();
    let found = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].source_path, file);
    assert_eq!(found[0].role, DiscoveredSourceRole::PrimarySessionLog);
    assert_eq!(found[1].source_path, sidecar);
    assert_eq!(found[1].role, DiscoveredSourceRole::MetadataSidecar);
    assert!(found[1].required_for_reconstruction);
    let mut completed = Vec::new();
    let mut conversations = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(conversations.len(), 1);
    assert_native_projection(&conversations[0]);
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].source, found[0]);
    assert_eq!(completed[0].required_sidecars, found[1..]);
    assert_eq!(
        [fs::read(&file).unwrap(), fs::read(&sidecar).unwrap()],
        before
    );
}

#[test]
fn message_timestamps_remain_authoritative_and_invalid_usage_fields_are_not_guessed() {
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(temp.path(), FOLDER);
    fs::write(
        &file,
        concat!(
            "{\"role\":\"user\",\"content\":\"Question\",\"timestamp\":1700000000000}\n",
            "{\"role\":\"assistant\",\"content\":\"Answer\",\"model\":\"explicit-model\",\"timestamp\":1700000001000}\n"
        ),
    )
    .unwrap();
    let mut metadata = native_metadata();
    metadata["stats"] = json!({
        "session_prompt_tokens":-1,"session_completion_tokens":0,
        "session_cached_tokens":"400","session_total_llm_tokens":1.5
    });
    put_metadata(&file, &metadata);
    let conversations = VibeConnector::new().scan(&context(&file, None)).unwrap();
    let conversation = &conversations[0];
    assert_eq!(conversation.started_at, Some(1_700_000_000_000));
    assert_eq!(conversation.ended_at, Some(1_700_000_001_000));
    assert_eq!(conversation.messages[0].created_at, conversation.started_at);
    assert_eq!(conversation.messages[1].created_at, conversation.ended_at);
    assert_eq!(conversation.messages[1].extra["model"], "explicit-model");
    assert_eq!(
        conversation.metadata["usage"],
        json!({"session_completion_tokens":0})
    );
}

#[test]
fn malformed_foreign_and_oversized_optional_metadata_keep_the_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(temp.path(), FOLDER);
    let connector = VibeConnector::new();
    let ctx = context(&file, None);
    let expected = serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap();
    let mut wrong_id = native_metadata();
    wrong_id["session_id"] = json!("87654321-1234-4123-8123-123456789abc");
    let mut wrong_schema = native_metadata();
    wrong_schema["environment"] = json!([]);
    for contents in [
        "{unfinished".to_owned(),
        json!({"session_id":ID,"title":"Unrelated file"}).to_string(),
        wrong_id.to_string(),
        wrong_schema.to_string(),
        "x".repeat(4 * 1024 * 1024 + 1),
    ] {
        fs::write(file.with_file_name("metadata.json"), contents).unwrap();
        assert_eq!(
            serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
fn metadata_only_changes_and_removed_sidecar_events_refresh_only_the_owner() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".vibe/logs/session");
    let file = transcript(&store, FOLDER);
    let other = transcript(&store, "unrelated");
    let sidecar = put_metadata(&file, &native_metadata());
    for path in [&file, &other] {
        modified_at(path, START - 2_000);
    }
    modified_at(&sidecar, START + 2_000);
    let connector = VibeConnector::new();
    let incremental = context(&store, Some(START));
    assert_eq!(
        connector.discover_source_files(&incremental).unwrap().len(),
        2
    );
    let conversations = connector.scan(&incremental).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some(ID));
    assert_eq!(connector.scan(&context(&sidecar, None)).unwrap().len(), 1);
    fs::remove_file(&sidecar).unwrap();
    let removed = context(&sidecar, Some(START));
    let found = connector.discover_source_files(&removed).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].source_path, file);
    let mut delivered = Vec::new();
    connector
        .scan_with_source_boundaries(
            &removed,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |_| false),
                on_source_complete: Some(&mut |receipt| {
                    assert!(receipt.required_sidecars.is_empty());
                    Ok(())
                }),
            },
            &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].external_id.as_deref(), Some(FOLDER));
    assert!(delivered[0].workspace.is_none());
}

#[test]
fn new_metadata_invalidates_an_older_primary_only_receipt_and_both_hooks_run() {
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(temp.path(), FOLDER);
    let connector = VibeConnector::new();
    let ctx = context(&file, None);
    let primary = connector.discover_source_files(&ctx).unwrap().remove(0);
    let sidecar = put_metadata(&file, &native_metadata());
    let mut ledger = HashMap::from([(primary.source_path.clone(), primary)]);
    let mut checked = Vec::new();
    let mut completed = Vec::new();
    let mut delivered = 0;
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source| {
                    checked.push(source.source_path.clone());
                    ledger.get(&source.source_path) != Some(source)
                }),
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                assert_eq!(conversation.external_id.as_deref(), Some(ID));
                delivered += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(checked, [file.clone(), sidecar.clone()]);
    assert_eq!(delivered, 1);
    assert_eq!(completed.len(), 1);
    for source in std::iter::once(&completed[0].source).chain(&completed[0].required_sidecars) {
        ledger.insert(source.source_path.clone(), source.clone());
    }
    checked.clear();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut |source| {
                    checked.push(source.source_path.clone());
                    ledger.get(&source.source_path) != Some(source)
                }),
                on_source_complete: Some(&mut |_| {
                    panic!("unchanged sources cannot complete again")
                }),
            },
            &mut |_| panic!("both unchanged sources should be skipped"),
        )
        .unwrap();
    assert_eq!(checked, [file, sidecar]);
}

#[test]
fn metadata_changes_during_hooks_cannot_deliver_a_stale_pair_and_healthy_siblings_continue() {
    for initial_metadata in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join(".vibe/logs/session");
        let changing = transcript(&store, "a-changing");
        let healthy = transcript(&store, "b-healthy");
        let sidecar = changing.with_file_name("metadata.json");
        if initial_metadata {
            put_metadata(&changing, &native_metadata());
        }
        let mut delivered = Vec::new();
        let mut completed = Vec::new();
        let error = VibeConnector::new()
            .scan_with_source_boundaries(
                &context(&store, None),
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        if source.source_path == changing {
                            if initial_metadata {
                                fs::remove_file(&sidecar).unwrap();
                            } else {
                                put_metadata(&changing, &native_metadata());
                            }
                        }
                        true
                    }),
                    on_source_complete: Some(&mut |receipt| {
                        completed.push(receipt.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(delivered, [healthy.clone()]);
        assert_eq!(completed, [healthy]);
        assert!(format!("{error:#}").contains("a-changing"));
        assert_eq!(
            VibeConnector::new()
                .scan(&context(&store, None))
                .unwrap()
                .len(),
            2
        );
    }
}

#[test]
fn metadata_mutation_during_delivery_suppresses_completion_and_cancellation_stops_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".vibe/logs/session");
    let first = transcript(&store, "a-first");
    let second = transcript(&store, "b-second");
    let sidecar = put_metadata(&first, &native_metadata());
    let mut completed = Vec::new();
    let mut delivered = Vec::new();
    let error = VibeConnector::new()
        .scan_with_source_boundaries(
            &context(&store, None),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    completed.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                if conversation.source_path == first {
                    fs::remove_file(&sidecar).unwrap();
                }
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(delivered, [first, second.clone()]);
    assert_eq!(completed, [second]);
    assert!(format!("{error:#}").contains("metadata.json"));
    let mut calls = 0;
    let error = VibeConnector::new()
        .scan_with_callback(&context(&store, None), &mut |_| {
            calls += 1;
            anyhow::bail!("consumer stopped")
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(error.to_string(), "consumer stopped");
}

fn remote(container: &Path, source: &str) -> ScanRoot {
    ScanRoot::remote(
        container.to_owned(),
        Origin::remote("laptop"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
    .with_mapping(PathMapping::new("/work", "/local"))
}

#[test]
fn copied_sessions_keep_metadata_provenance_and_individual_transcripts_do_not_adopt_neighbors() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    let file = transcript(&container, FOLDER);
    put_metadata(&file, &native_metadata());
    let root = remote(&container, &format!("~/.vibe/logs/session/{FOLDER}/"));
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let connector = VibeConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    for source in sources {
        assert_eq!(source.origin, Origin::remote("laptop"));
        assert_eq!(source.platform, Some(Platform::Linux));
    }
    let conversation = connector.scan(&ctx).unwrap().remove(0);
    assert_eq!(conversation.external_id.as_deref(), Some(ID));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/local/parser"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "/work/parser"
    );
    let exact = file.parent().unwrap();
    let root = remote(
        exact,
        &format!("~/.vibe/logs/session/{FOLDER}/messages.jsonl"),
    );
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    let conversation = connector.scan(&ctx).unwrap().remove(0);
    assert_eq!(conversation.external_id.as_deref(), Some(FOLDER));
    assert!(conversation.workspace.is_none());
    assert!(conversation.metadata.get("usage").is_none());
}

#[test]
fn removed_metadata_events_take_precedence_over_overlapping_cached_roots() {
    let temp = tempfile::tempdir().unwrap();
    let store = temp.path().join(".vibe/logs/session");
    let file = transcript(&store, FOLDER);
    let sidecar = put_metadata(&file, &native_metadata());
    fs::remove_file(&sidecar).unwrap();
    modified_at(&file, START - 2_000);
    let connector = VibeConnector::new();
    for since in [None, Some(START)] {
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::local(store.clone()),
                ScanRoot::local(sidecar.clone()),
            ],
            since,
        );
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].scan_root, sidecar);
        let mut completed = Vec::new();
        let mut delivered = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| false),
                    on_source_complete: Some(&mut |receipt| {
                        completed.push(receipt.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(delivered, [file.clone()]);
        assert_eq!(completed, sources);
    }
}

#[test]
fn excluded_metadata_never_supplies_fields_or_refreshes_an_old_transcript() {
    const PROBE: &str = "FAD_VIBE_METADATA_EXCLUSION_ROOT";
    if let Some(file) = std::env::var_os(PROBE).map(PathBuf::from) {
        let connector = VibeConnector::new();
        let ctx = context(&file, None);
        let found = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(found.len(), 1);
        let conversation = connector.scan(&ctx).unwrap().remove(0);
        assert_eq!(conversation.external_id.as_deref(), Some(FOLDER));
        assert!(conversation.workspace.is_none());
        assert!(
            connector
                .scan(&context(&file, Some(START)))
                .unwrap()
                .is_empty()
        );
        assert!(
            connector
                .scan(&context(&file.with_file_name("metadata.json"), None))
                .unwrap()
                .is_empty()
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let file = transcript(temp.path(), FOLDER);
    let sidecar = put_metadata(&file, &native_metadata());
    // Freshness includes the preceding second; keep this transcript strictly
    // outside that tolerance so only the excluded metadata would refresh it.
    modified_at(&file, START - 2_000);
    modified_at(&sidecar, START + 1_000);
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "excluded_metadata_never_supplies_fields_or_refreshes_an_old_transcript",
        ])
        .env(PROBE, &file)
        .env("CASS_EXCLUDE_PATHS", sidecar)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}
