#![cfg(feature = "connectors")]

//! V3/KAS fixtures follow kirodotdev/KiroCrew@3a0114a4d61d6ce7312338ef704a0a9294c5e6cf:
//! test/test_usage_kas_sessions.py and test/test_session_transfer_layer_b.py.
//! Native tool arguments are also demonstrated in kirodotdev/Kiro#12630.

use std::collections::BTreeSet;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, KiroConnector, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot,
};
use serde_json::{Value, json};

const BUCKET: &str = "19a97a0a1eda228a";
const STAMP: &str = "2026-04-20T12:00:00.000Z";
const OLD: u64 = 1_777_291_200;
const NEW: u64 = OLD + 200;

fn row(payload: Value) -> Value {
    // The producer's usage fixture intentionally reuses this ID across rows.
    json!({"id":"row","timestamp":STAMP,"payload":payload})
}

fn native_turn() -> Vec<Value> {
    vec![
        row(json!({"type":"agent_note","content":"bootstrap context"})),
        row(json!({"type":"user","content":"Investigate the saved project"})),
        row(json!({"type":"turn_start"})),
        row(json!({"type":"assistant","operationType":"Reasoning","content":"private reasoning"})),
        row(
            json!({"type":"tool_call","toolName":"read_file","toolCallId":"read-1","args":{"path":"src/main.rs"},"status":"completed"}),
        ),
        row(
            json!({"type":"tool_result","toolCallId":"read-1","content":"fn main() {}","success":true}),
        ),
        row(
            json!({"type":"tool_call","toolName":"tool_call","toolCallId":"mcp-1","args":{"tool_id":"tool::intellij-idea::xdebug_set_variable","arguments":{"path":["foo","bar"],"newValue":"null"}},"status":"failed"}),
        ),
        row(
            json!({"type":"tool_result","toolCallId":"mcp-1","content":"Debugger is unavailable","success":false}),
        ),
        row(
            json!({"type":"assistant","operationType":"Say","content":"The project has a minimal entry point"}),
        ),
        row(
            json!({"type":"usage_summary","promptTurnSummaries":[{"unit":"credit","unitPlural":"credits","usage":0.1}]}),
        ),
        row(json!({"type":"turn_end","stopReason":"end_turn"})),
    ]
}

fn write_rows(path: &Path, rows: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
}

fn write_session(directory: &Path, id: &str) -> PathBuf {
    let path = directory.join("messages.jsonl");
    write_rows(&path, &native_turn());
    fs::write(
        directory.join("session.json"),
        json!({
            "schemaVersion":"1.0.0", "id":id, "title":"Native V3 history",
            "workspacePaths":["/remote/work/project", "/remote/work/second"],
            "rootPaths":["/remote/work/project"], "modelId":"auto", "autopilot":true,
            "createdAt":STAMP, "lastModifiedAt":STAMP
        })
        .to_string(),
    )
    .unwrap();
    path
}

fn session(home: &Path, bucket: &str, id: &str) -> PathBuf {
    write_session(&home.join("sessions").join(bucket).join(id), id)
}

fn context(path: &Path, since: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(path.to_owned())],
        since,
    )
}

fn modified(path: &Path, seconds: u64) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
        .unwrap();
}

fn ids(conversations: &[NormalizedConversation]) -> BTreeSet<&str> {
    conversations
        .iter()
        .filter_map(|conversation| conversation.external_id.as_deref())
        .collect()
}

fn primary_paths(ctx: &ScanContext) -> BTreeSet<PathBuf> {
    KiroConnector::new()
        .discover_source_files(ctx)
        .unwrap()
        .into_iter()
        .filter(|source| source.role == DiscoveredSourceRole::PrimarySessionLog)
        .map(|source| source.source_path)
        .collect()
}

fn remote(path: PathBuf, source: &str) -> ScanRoot {
    ScanRoot::remote(path, Origin::remote("kiro-host"), Some(Platform::Linux))
        .with_mirrored_source_path(source)
        .with_rewrite("/remote/work", "/indexed")
}

#[test]
fn producer_backed_v3_turn_preserves_messages_tools_metadata_and_physical_order() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("profile");
    let path = session(&home, BUCKET, "sess_native");
    let before = fs::read(&path).unwrap();
    let before_time = fs::metadata(&path).unwrap().modified().unwrap();
    let connector = KiroConnector::new();
    let ctx = context(&home, None);
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some("sess_native"));
    assert_eq!(conversation.metadata["format"], "cli_v3");
    assert_eq!(conversation.metadata["history_mode"], "archive");
    assert_eq!(conversation.title.as_deref(), Some("Native V3 history"));
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/remote/work/project"))
    );
    assert_eq!(
        conversation.metadata["session_metadata"]["workspacePaths"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(conversation.messages.len(), 6);
    assert_eq!(
        conversation
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        [
            "user",
            "assistant",
            "tool",
            "assistant",
            "tool",
            "assistant"
        ]
    );
    assert_eq!(
        conversation.messages[1].invocations[0].call_id.as_deref(),
        Some("read-1")
    );
    assert_eq!(
        conversation.messages[2].author.as_deref(),
        Some("read_file")
    );
    assert_eq!(
        conversation.messages[3].invocations[0]
            .arguments
            .as_ref()
            .unwrap()["arguments"]["path"],
        json!(["foo", "bar"])
    );
    assert_eq!(conversation.messages[4].extra["payload"]["success"], false);
    assert_eq!(conversation.messages[5].author.as_deref(), Some("auto"));
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| message.extra["id"] == "row")
    );
    assert!(
        conversation
            .messages
            .iter()
            .all(|message| !message.content.contains("private reasoning")
                && !message.content.contains("bootstrap context"))
    );
    assert_eq!(
        conversation.metadata["kiro_v3_events"][0]["payload"]["promptTurnSummaries"][0]["unit"],
        "credit"
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(primary_paths(&ctx), BTreeSet::from([path.clone()]));
    let mut streamed = Vec::new();
    connector
        .scan_with_callback(&ctx, &mut |conversation| {
            streamed.push(conversation);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_value(streamed).unwrap(),
        serde_json::to_value(conversations).unwrap()
    );
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        before_time
    );
}

#[test]
fn v2_and_v3_coexist_without_claiming_subexecution_logs_twice() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join(".kiro");
    let v3 = session(&home, BUCKET, "sess_native");
    let v2 = home.join("sessions/cli/messages.jsonl");
    write_rows(
        &v2,
        &[json!({"kind":"Prompt","data":{"content":"Legacy V2 history"}})],
    );
    write_rows(
        &v3.parent().unwrap().join("sub-executions/child.jsonl"),
        &[json!({"kind":"Prompt","data":{"content":"unsupported nested store"}})],
    );
    let ctx = context(&home, None);
    let conversations = KiroConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    assert!(
        conversations
            .iter()
            .any(|conversation| conversation.messages[0].content == "Legacy V2 history")
    );
    assert!(
        conversations
            .iter()
            .any(|conversation| conversation.external_id.as_deref() == Some("sess_native"))
    );
    assert_eq!(primary_paths(&ctx), BTreeSet::from([v2, v3]));
}

#[test]
fn exact_session_files_and_buckets_keep_identity_and_exclude_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("renamed-profile");
    let selected = session(&home, BUCKET, "sess_selected");
    session(&home, "other-bucket", "sess_other");
    let directory = selected.parent().unwrap();
    for scope in [
        directory.to_owned(),
        directory.parent().unwrap().to_owned(),
        selected.clone(),
        directory.join("session.json"),
    ] {
        let ctx = context(&scope, None);
        let conversations = KiroConnector::new().scan(&ctx).unwrap();
        assert_eq!(
            ids(&conversations),
            BTreeSet::from(["sess_selected"]),
            "{}",
            scope.display()
        );
        assert_eq!(primary_paths(&ctx), BTreeSet::from([selected.clone()]));
    }
    for scope in [
        home.join("sessions/cli"),
        directory.join("missing.jsonl"),
        temp.path().join("unrelated"),
    ] {
        assert!(
            KiroConnector::new()
                .scan(&context(&scope, None))
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn metadata_only_changes_and_exact_deleted_metadata_events_refresh_the_owner() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("profile");
    let selected = session(&home, BUCKET, "sess_selected");
    let sibling = session(&home, BUCKET, "sess_sibling");
    let metadata = selected.with_file_name("session.json");
    for path in [
        &selected,
        &metadata,
        &sibling,
        &sibling.with_file_name("session.json"),
    ] {
        modified(path, OLD);
    }
    let ctx = context(&home, Some(((OLD + 100) * 1000) as i64));
    assert!(KiroConnector::new().scan(&ctx).unwrap().is_empty());
    modified(&metadata, NEW);
    assert_eq!(
        ids(&KiroConnector::new().scan(&ctx).unwrap()),
        BTreeSet::from(["sess_selected"])
    );
    modified(&metadata, OLD);
    fs::remove_file(&metadata).unwrap();
    let exact = context(&metadata, Some(i64::MAX));
    let conversations = KiroConnector::new().scan(&exact).unwrap();
    assert_eq!(ids(&conversations), BTreeSet::from(["sess_selected"]));
    assert_eq!(
        conversations[0].title.as_deref(),
        Some("Investigate the saved project")
    );
    assert!(conversations[0].workspace.is_none());
    assert_eq!(
        KiroConnector::new()
            .discover_source_files(&exact)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn overlapping_metadata_events_preserve_the_exact_owners_origin_and_rewrite() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("profile");
    let path = session(&home, BUCKET, "sess_selected");
    let event = ScanRoot::remote(
        path.with_file_name("session.json"),
        Origin::remote("exact"),
        None,
    )
    .with_rewrite("/remote/work", "/exact");
    let broad = ScanRoot::local(home).with_rewrite("/remote/work", "/broad");
    for roots in [
        vec![broad.clone(), event.clone()],
        vec![event.clone(), broad],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, Some(i64::MAX));
        let conversations = KiroConnector::new().scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(
            conversations[0].workspace.as_deref(),
            Some(Path::new("/exact/project"))
        );
        assert_eq!(conversations[0].metadata["origin"]["source_id"], "exact");
        assert!(
            KiroConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .iter()
                .all(|source| source.origin == event.origin)
        );
    }
}

#[test]
fn mirrored_stores_buckets_sessions_and_exact_files_preserve_native_identity() {
    for (source, suffix, retained) in [
        ("~/.kiro", "sessions/19a97a0a1eda228a/sess_native", ".kiro"),
        (
            "~/.kiro/sessions",
            "19a97a0a1eda228a/sess_native",
            "sessions",
        ),
        (
            "~/.kiro/sessions/19a97a0a1eda228a",
            "sess_native",
            "19a97a0a1eda228a",
        ),
        (
            "~/.kiro/sessions/19a97a0a1eda228a/sess_native",
            "",
            "sess_native",
        ),
    ] {
        for contents in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let wrapper = temp.path().join("opaque-copy");
            let payload = if contents {
                wrapper.clone()
            } else {
                wrapper.join(retained)
            };
            let path = write_session(&payload.join(suffix), "sess_native");
            write_session(
                &wrapper.join("unrelated/sessions/another/sess_foreign"),
                "sess_foreign",
            );
            let source = format!("{source}{}", if contents { "/" } else { "" });
            let ctx = ScanContext::with_roots(PathBuf::new(), vec![remote(wrapper, &source)], None);
            let conversations = KiroConnector::new().scan(&ctx).unwrap();
            assert_eq!(
                ids(&conversations),
                BTreeSet::from(["sess_native"]),
                "{source}"
            );
            assert_eq!(
                conversations[0].workspace.as_deref(),
                Some(Path::new("/indexed/project"))
            );
            assert_eq!(primary_paths(&ctx), BTreeSet::from([path]));
        }
    }
    for event in ["messages.jsonl", "session.json"] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("opaque-copy");
        let path = write_session(&wrapper, "sess_native");
        let source = format!("~/.kiro/sessions/{BUCKET}/sess_native/{event}");
        for physical in [wrapper.clone(), wrapper.join(event)] {
            let ctx =
                ScanContext::with_roots(PathBuf::new(), vec![remote(physical, &source)], None);
            assert_eq!(
                ids(&KiroConnector::new().scan(&ctx).unwrap()),
                BTreeSet::from(["sess_native"])
            );
            assert_eq!(primary_paths(&ctx), BTreeSet::from([path.clone()]));
        }
        if event == "session.json" {
            fs::remove_file(wrapper.join(event)).unwrap();
            let ctx = ScanContext::with_roots(
                PathBuf::new(),
                vec![remote(wrapper, &source)],
                Some(i64::MAX),
            );
            assert_eq!(KiroConnector::new().scan(&ctx).unwrap().len(), 1);
        }
    }
}

#[test]
fn copied_whole_homes_find_v3_without_any_legacy_cli_directory() {
    for (source, payload) in [
        ("/home/alice", "alice"),
        ("/home/alice/", ""),
        (r"C:\Users\alice\", ""),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("transport");
        let path = session(&wrapper.join(payload).join(".kiro"), BUCKET, "sess_native");
        write_session(
            &wrapper.join("unrelated/.kiro/sessions/other/sess_other"),
            "sess_other",
        );
        let ctx = ScanContext::with_roots(PathBuf::new(), vec![remote(wrapper, source)], None);
        assert_eq!(
            ids(&KiroConnector::new().scan(&ctx).unwrap()),
            BTreeSet::from(["sess_native"]),
            "{source}"
        );
        assert_eq!(primary_paths(&ctx), BTreeSet::from([path]));
    }
}

#[cfg(unix)]
#[test]
fn mirror_links_and_foreign_declared_sources_cannot_escape_the_selected_store() {
    let temp = tempfile::tempdir().unwrap();
    let wrapper = temp.path().join("transport");
    let external = session(&temp.path().join("outside/.kiro"), BUCKET, "sess_external");
    fs::create_dir_all(&wrapper).unwrap();
    std::os::unix::fs::symlink(external.parent().unwrap(), wrapper.join("sess_external")).unwrap();
    let owned = remote(
        wrapper.clone(),
        &format!("~/.kiro/sessions/{BUCKET}/sess_external"),
    );
    assert!(
        KiroConnector::new()
            .scan(&ScanContext::with_roots(PathBuf::new(), vec![owned], None))
            .unwrap()
            .is_empty()
    );
    write_session(
        &wrapper.join("sessions/bucket/sess_unrelated"),
        "sess_unrelated",
    );
    for source in [
        "~/.other/sessions/",
        "~/.kiro/sessions/cli/",
        "~/.kiro/../sessions/",
        "~/.kiro/sessions/missing/",
    ] {
        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![remote(wrapper.clone(), source)], None);
        assert!(
            KiroConnector::new().scan(&ctx).unwrap().is_empty(),
            "{source}"
        );
    }
}

#[test]
fn archive_preserves_pre_compaction_dialogue_and_ignores_non_dialogue_rows() {
    let temp = tempfile::tempdir().unwrap();
    let path = session(&temp.path().join("profile"), BUCKET, "sess_archive");
    write_rows(
        &path,
        &[
            json!({"id":"before","timestamp":STAMP,"payload":{"type":"user","content":"Original searchable request"}}),
            row(
                json!({"type":"tombstone","kind":"summarization","effectiveFromMessageId":"before"}),
            ),
            row(json!({"type":"assistant","operationType":"Summary","content":"context summary"})),
            row(json!({"type":"session_start","content":"hidden bootstrap"})),
            row(json!({"type":"unknown_future_control","content":"unknown control"})),
            row(
                json!({"type":"assistant","operationType":"Say","content":"Visible later response"}),
            ),
        ],
    );
    let conversations = KiroConnector::new().scan(&context(&path, None)).unwrap();
    assert_eq!(conversations[0].messages.len(), 2);
    assert_eq!(
        conversations[0].messages[0].content,
        "Original searchable request"
    );
    assert_eq!(
        conversations[0].messages[1].content,
        "Visible later response"
    );
    assert_eq!(
        conversations[0].metadata["kiro_v3_events"][0]["payload"]["kind"],
        "summarization"
    );
}

#[test]
fn malformed_lines_and_absent_or_malformed_metadata_do_not_discard_healthy_messages() {
    let temp = tempfile::tempdir().unwrap();
    let path = session(&temp.path().join("profile"), BUCKET, "sess_native");
    let mut bytes = b"\xef\xbb\xbf".to_vec();
    bytes.extend_from_slice(
        row(json!({"type":"user","content":"first"}))
            .to_string()
            .as_bytes(),
    );
    bytes.extend_from_slice(b"\n{malformed}\n{\"payload\":\"\xff\"}\n");
    bytes.extend_from_slice(
        row(json!({"type":"assistant","operationType":"Say","content":"last"}))
            .to_string()
            .as_bytes(),
    );
    fs::write(&path, bytes).unwrap();
    let metadata = path.with_file_name("session.json");
    fs::write(&metadata, "{malformed}").unwrap();
    for present in [true, false] {
        if !present {
            fs::remove_file(&metadata).unwrap();
        }
        let conversations = KiroConnector::new().scan(&context(&path, None)).unwrap();
        assert_eq!(conversations[0].messages.len(), 2);
        assert_eq!(conversations[0].title.as_deref(), Some("first"));
        assert!(conversations[0].workspace.is_none());
    }
}

#[test]
fn oversized_transcript_or_metadata_fails_without_starving_healthy_siblings() {
    for oversized_metadata in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profile");
        let bad = session(&home, BUCKET, "sess_a_bad");
        let good = session(&home, BUCKET, "sess_z_good");
        let oversized = if oversized_metadata {
            bad.with_file_name("session.json")
        } else {
            bad.clone()
        };
        OpenOptions::new()
            .write(true)
            .open(oversized)
            .unwrap()
            .set_len(100 * 1024 * 1024 + 1)
            .unwrap();
        let mut delivered = Vec::new();
        let error = KiroConnector::new()
            .scan_with_callback(&context(&home, None), &mut |conversation| {
                delivered.push(conversation.source_path);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, vec![good]);
        assert!(format!("{error:#}").contains("byte read limit"));
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn transcript_and_metadata_changes_during_scanning_require_retry() {
    for metadata_change in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profile");
        let path = session(&home, BUCKET, "sess_native");
        let removed = if metadata_change {
            path.with_file_name("session.json")
        } else {
            path.clone()
        };
        let once = AtomicBool::new(false);
        let ctx = context(&home, None).with_progress_tick(Arc::new(move || {
            if !once.swap(true, Ordering::SeqCst) {
                fs::remove_file(&removed).unwrap();
            }
        }));
        let mut delivered = 0;
        assert!(
            KiroConnector::new()
                .scan_with_callback(&ctx, &mut |_| {
                    delivered += 1;
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(delivered, 0);
    }
    let temp = tempfile::tempdir().unwrap();
    let path = session(&temp.path().join("profile"), BUCKET, "sess_native");
    let result = KiroConnector::new().scan_with_callback(&context(&path, None), &mut |_| {
        fs::remove_file(path.with_file_name("session.json")).unwrap();
        Ok(())
    });
    assert!(result.is_err());
}

#[test]
fn mismatched_metadata_identity_cannot_attribute_another_sessions_history() {
    let temp = tempfile::tempdir().unwrap();
    let path = session(&temp.path().join("profile"), BUCKET, "sess_native");
    fs::write(
        path.with_file_name("session.json"),
        json!({"id":"sess_foreign","title":"Wrong history"}).to_string(),
    )
    .unwrap();
    let error = KiroConnector::new()
        .scan(&context(&path, None))
        .unwrap_err();
    assert!(format!("{error:#}").contains("session ID does not match"));
}

#[test]
fn callback_cancellation_stops_before_later_v3_sessions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("profile");
    session(&home, BUCKET, "sess_a_first");
    session(&home, BUCKET, "sess_z_later");
    let mut delivered = 0;
    let error = KiroConnector::new()
        .scan_with_callback(&context(&home, None), &mut |_| {
            delivered += 1;
            Err(anyhow::anyhow!("stop native Kiro delivery"))
        })
        .unwrap_err();
    assert_eq!(delivered, 1);
    assert_eq!(error.to_string(), "stop native Kiro delivery");
}

#[test]
fn kiro_v3_exclusions_child() {
    let Some(root) = std::env::var_os("FAD_KIRO_V3_EXCLUSION_CHILD").map(PathBuf::from) else {
        return;
    };
    let mode = std::env::var("FAD_KIRO_V3_EXCLUSION_MODE").unwrap();
    let ctx = context(&root, None);
    let conversations = KiroConnector::new().scan(&ctx).unwrap();
    if mode == "transcript" {
        assert!(conversations.is_empty());
        assert!(
            KiroConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
    } else {
        assert_eq!(conversations.len(), 1);
        assert!(conversations[0].workspace.is_none());
        assert_eq!(
            KiroConnector::new()
                .discover_source_files(&ctx)
                .unwrap()
                .len(),
            1
        );
        let event = root
            .join("sessions")
            .join(BUCKET)
            .join("sess_native/session.json");
        assert!(
            KiroConnector::new()
                .scan(&context(&event, None))
                .unwrap()
                .is_empty()
        );
        let copied_event = ScanContext::with_roots(
            PathBuf::new(),
            vec![remote(
                event.parent().unwrap().to_owned(),
                &format!("~/.kiro/sessions/{BUCKET}/sess_native/session.json"),
            )],
            None,
        );
        assert!(KiroConnector::new().scan(&copied_event).unwrap().is_empty());
    }
}

#[test]
fn transcript_and_metadata_exclusions_match_discovery_without_environment_races() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("profile");
    let path = session(&home, BUCKET, "sess_native");
    for (mode, excluded) in [
        ("transcript", path.clone()),
        ("metadata", path.with_file_name("session.json")),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "kiro_v3_exclusions_child", "--nocapture"])
            .env("FAD_KIRO_V3_EXCLUSION_CHILD", &home)
            .env("FAD_KIRO_V3_EXCLUSION_MODE", mode)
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
