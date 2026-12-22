//! Native archive generations are searchable after reset/deletion and compression.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, OpenClawConnector, Origin, Platform, ScanContext, ScanRoot,
    SourceScanHooks, UnreadSources,
};
use serde_json::json;

const STAMP: &str = "2026-08-01T12-30-45.123Z";
const GENERATION: &str = "0123456789abcdef0123456789abcdef";
const EXCLUSION_CHILD: &str = "FAD_OPENCLAW_ARCHIVE_EXCLUSION_ROOT";

fn sessions(base: &Path) -> PathBuf {
    let directory = base.join(".openclaw/agents/alice/sessions");
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn transcript(id: &str, text: &str) -> Vec<u8> {
    // The existing wrapped session/message schema is unchanged by archival.
    // Filenames follow the producer contract pinned in openclaw/archives.rs.
    [
        json!({"type":"session", "version":3, "id":id, "cwd":"/remote/work",
            "timestamp":"2026-02-01T10:00:00Z"}),
        json!({"type":"message", "id":"prompt", "message":{"role":"user",
            "content":[{"type":"text", "text":text}]}, "timestamp":"2026-02-01T10:00:01Z"}),
        json!({"type":"message", "id":"reply", "message":{"role":"assistant",
            "model":"claude-sonnet-4", "content":[{"type":"text", "text":"archived answer"}],
            "usage":{"input":12,"output":8}}, "timestamp":"2026-02-01T10:00:02Z"}),
    ]
    .into_iter()
    .map(|record| format!("{record}\n"))
    .collect::<String>()
    .into_bytes()
}

fn write(directory: &Path, name: &str, id: &str, text: &str) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, transcript(id, text)).unwrap();
    path
}

fn context(path: &Path, since_ts: Option<i64>) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::from("/unselected-cass-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        since_ts,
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
fn native_archives_keep_every_generation_and_ignore_replay_artifacts() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let active = write(&directory, "shared.jsonl", "shared", "current question");
    let reset_name = format!("shared.jsonl.reset.{STAMP}");
    let first = write(
        &directory,
        &reset_name,
        "shared",
        "first historical question",
    );
    let next_name = format!("shared.jsonl.reset.{STAMP}.{GENERATION}");
    let second = write(
        &directory,
        &next_name,
        "shared",
        "second historical question",
    );
    let deleted_name = format!("shared.jsonl.deleted.{STAMP}.{GENERATION}");
    let deleted = write(
        &directory,
        &deleted_name,
        "shared",
        "deleted historical question",
    );
    for name in [
        format!("shared.jsonl.bak.{STAMP}"),
        format!("shared.jsonl.reset.{STAMP}.tmp"),
        "shared.jsonl.reset.invalid".into(),
        "shared.trajectory.jsonl".into(),
        "shared.checkpoint.81da155f-cc4c-58b3-aadf-770858d5e55c.jsonl".into(),
        format!("shared.trajectory.jsonl.reset.{STAMP}"),
    ] {
        write(&directory, &name, "shared", "must not be imported");
    }
    let expected = [active, deleted, first, second];
    let originals: Vec<_> = expected
        .iter()
        .map(fs::read)
        .collect::<Result<_, _>>()
        .unwrap();
    let ctx = context(temp.path(), None);
    let connector = OpenClawConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 4);
    assert!(sources.iter().all(|source| {
        expected.contains(&source.source_path)
            && source.role == DiscoveredSourceRole::PrimarySessionLog
            && source.required_for_reconstruction
    }));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 4);
    for conversation in &conversations {
        assert_eq!(conversation.agent_slug, "openclaw/alice");
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/remote/work"))
        );
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].extra["id"], "prompt");
        assert_eq!(conversation.messages[1].content, "archived answer");
        assert_eq!(
            conversation.messages[1].extra["message"]["usage"]["output"],
            8
        );
        if let Some(archive) = conversation.metadata.get("archive") {
            assert_eq!(archive["timestamp"], STAMP);
            assert_eq!(archive["encoding"], "identity");
            assert_eq!(conversation.metadata["session_id"], "shared");
            assert_eq!(
                conversation.external_id.as_deref(),
                Some(
                    format!(
                        "alice/{}",
                        conversation
                            .source_path
                            .file_name()
                            .unwrap()
                            .to_str()
                            .unwrap()
                    )
                    .as_str()
                )
            );
        } else {
            assert_eq!(conversation.external_id.as_deref(), Some("alice/shared"));
        }
    }
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion| {
                    completed.push(completion.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(
        serde_json::to_value(emitted).unwrap(),
        serde_json::to_value(conversations).unwrap()
    );
    assert_eq!(
        completed.len(),
        if connector.supports_source_boundaries() {
            4
        } else {
            0
        }
    );
    assert!(
        completed
            .iter()
            .all(|completion| completion.conversations_emitted == 1
                && completion.required_sidecars.is_empty())
    );
    for (path, before) in expected.iter().zip(originals) {
        assert_eq!(fs::read(path).unwrap(), before);
    }
}

#[test]
fn archive_rename_timestamp_and_exact_events_refresh_old_transcripts() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let name = format!("old.jsonl.reset.{STAMP}");
    let selected = write(&directory, &name, "old", "retained question");
    modified(&selected, 1_700_000_000_000);
    let archive_time = chrono::DateTime::parse_from_rfc3339("2026-08-01T12:30:45.123Z")
        .unwrap()
        .timestamp_millis();
    let connector = OpenClawConnector::new();
    let renamed = context(&directory, Some(archive_time - 2_000));
    assert_eq!(connector.discover_source_files(&renamed).unwrap().len(), 1);
    assert_eq!(connector.scan(&renamed).unwrap().len(), 1);
    let stale = context(&directory, Some(archive_time + 2_000));
    assert!(connector.scan(&stale).unwrap().is_empty());
    assert!(connector.discover_source_files(&stale).unwrap().is_empty());

    let broad = ScanRoot::remote(directory.clone(), Origin::remote("broad"), None)
        .with_rewrite("/remote", "/wrong");
    let exact = ScanRoot::remote(selected.clone(), Origin::remote("watcher"), None)
        .with_rewrite("/remote", "/local");
    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![broad, exact],
        Some(archive_time + 2_000),
    );
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, selected);
    assert_eq!(sources[0].origin, Origin::remote("watcher"));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/local/work"))
    );

    let missing = directory.join(format!("missing.jsonl.reset.{STAMP}"));
    for ctx in [
        context(&missing, None),
        ScanContext::local_default(missing, None),
    ] {
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[test]
fn individually_mirrored_archives_keep_agent_identity_and_selected_scope() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("opaque");
    fs::create_dir_all(&container).unwrap();
    let name = format!("shared.jsonl.deleted.{STAMP}.{GENERATION}");
    let selected = write(&container, &name, "shared", "selected remote archive");
    let decoys = sessions(&container);
    write(&decoys, "decoy.jsonl", "decoy", "outside selected archive");
    let remote_path = format!("~/.openclaw/agents/alice/sessions/{name}");
    let root = ScanRoot::remote(
        container.clone(),
        Origin::remote("laptop"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(&remote_path)
    .with_rewrite("/remote", "/mapped");
    let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
    let connector = OpenClawConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, selected);
    assert_eq!(sources[0].origin, Origin::remote("laptop"));
    assert_eq!(sources[0].platform, Some(Platform::Linux));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].agent_slug, "openclaw/alice");
    assert_eq!(
        conversations[0].external_id.as_deref(),
        Some(format!("alice/{name}").as_str())
    );
    assert_eq!(
        conversations[0].workspace.as_deref(),
        Some(Path::new("/mapped/work"))
    );
    assert_eq!(
        conversations[0].metadata["cass"]["workspace_original"],
        "/remote/work"
    );
    fs::remove_file(selected).unwrap();
    assert!(connector.scan(&ctx).unwrap().is_empty());
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
}

#[test]
fn archive_exclusions_are_applied_before_reading() {
    if let Some(root) = std::env::var_os(EXCLUSION_CHILD) {
        let ctx = context(Path::new(&root), None);
        let connector = OpenClawConnector::new();
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].messages[0].content, "admitted archive");
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    write(
        &directory,
        &format!("healthy.jsonl.reset.{STAMP}"),
        "healthy",
        "admitted archive",
    );
    let excluded = write(
        &directory,
        &format!("private.jsonl.deleted.{STAMP}"),
        "private",
        "excluded archive",
    );
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "archive_exclusions_are_applied_before_reading",
            "--nocapture",
        ])
        .env(EXCLUSION_CHILD, &directory)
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

#[test]
fn failed_archive_reads_keep_healthy_siblings_and_callback_cancellation() {
    for cancel in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let directory = sessions(temp.path());
        let failed = write(
            &directory,
            &format!("a.jsonl.reset.{STAMP}"),
            "a",
            "disappearing archive",
        );
        let healthy = write(
            &directory,
            &format!("b.jsonl.reset.{STAMP}"),
            "b",
            "healthy archive",
        );
        write(
            &directory,
            &format!("c.jsonl.reset.{STAMP}"),
            "c",
            "later archive",
        );
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_in_hook = Arc::clone(&ticks);
        let ctx = context(&directory, None).with_progress_tick(Arc::new(move || {
            if ticks_in_hook.fetch_add(1, Ordering::SeqCst) == 0 {
                fs::remove_file(&failed).unwrap();
            }
        }));
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let connector = OpenClawConnector::new();
        let error = connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    if cancel {
                        anyhow::bail!("consumer stopped")
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        if cancel {
            assert_eq!(error.to_string(), "consumer stopped");
            assert_eq!(emitted, [healthy]);
            assert_eq!(ticks.load(Ordering::SeqCst), 2);
            assert!(completed.is_empty());
        } else {
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::NotFound
            );
            assert_eq!(emitted.len(), 2);
            assert_eq!(
                completed.len(),
                if connector.supports_source_boundaries() {
                    2
                } else {
                    0
                }
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn replacement_with_preserved_size_and_mtime_cannot_complete_an_archive() {
    use std::os::unix::fs::MetadataExt;

    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let selected = write(
        &directory,
        &format!("selected.jsonl.reset.{STAMP}"),
        "selected",
        "old question",
    );
    let before = fs::metadata(&selected).unwrap();
    let mut completed = false;
    let mut emitted = 0;
    let error = OpenClawConnector::new()
        .scan_with_source_boundaries(
            &context(&selected, None),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completed = true;
                    Ok(())
                }),
            },
            &mut |_| {
                emitted += 1;
                let staged = directory.join("replacement.tmp");
                fs::write(&staged, transcript("selected", "new question")).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&staged)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(before.modified().unwrap()))
                    .unwrap();
                fs::rename(staged, &selected).unwrap();
                let after = fs::metadata(&selected).unwrap();
                assert_eq!(after.len(), before.len());
                assert_eq!(after.modified().unwrap(), before.modified().unwrap());
                assert_ne!(after.ino(), before.ino());
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(emitted, 1);
    assert!(!completed);
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
}

#[cfg(feature = "openclaw-zstd")]
#[test]
fn compressed_archives_keep_identity_and_deduplicate_plain_representations() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let name = format!("shared.jsonl.reset.{STAMP}.{GENERATION}");
    let plain = write(&directory, &name, "shared", "compressed history");
    let compressed = directory.join(format!("{name}.zst"));
    fs::write(
        &compressed,
        zstd::stream::encode_all(fs::read(&plain).unwrap().as_slice(), 3).unwrap(),
    )
    .unwrap();
    let connector = OpenClawConnector::new();
    let ctx = context(&directory, None);
    let before = connector.scan(&ctx).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].source_path, plain);
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    fs::remove_file(&plain).unwrap();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, compressed);
    assert_eq!(
        sources[0].size_bytes,
        Some(fs::metadata(&compressed).unwrap().len())
    );
    let after = connector.scan(&ctx).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].external_id, before[0].external_id);
    assert_eq!(
        serde_json::to_value(&after[0].messages).unwrap(),
        serde_json::to_value(&before[0].messages).unwrap()
    );
    assert_eq!(after[0].metadata["archive"]["encoding"], "zstd");
}

#[cfg(feature = "openclaw-zstd")]
#[test]
fn truncated_compressed_archives_never_emit_partial_history_or_completion() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let failed = directory.join(format!("a.jsonl.deleted.{STAMP}.zst"));
    let compressed =
        zstd::stream::encode_all(transcript("a", "uncommitted prefix").as_slice(), 3).unwrap();
    fs::write(&failed, &compressed[..compressed.len() - 1]).unwrap();
    let healthy = write(
        &directory,
        &format!("b.jsonl.reset.{STAMP}"),
        "b",
        "healthy history",
    );
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let connector = OpenClawConnector::new();
    let error = connector
        .scan_with_source_boundaries(
            &context(&directory, None),
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion| {
                    completed.push(completion.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                emitted.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.downcast_ref::<std::io::Error>().is_some());
    assert_eq!(emitted, [healthy.clone()]);
    assert!(!completed.contains(&failed));
    if connector.supports_source_boundaries() {
        assert_eq!(completed, [healthy]);
    }
    assert!(connector.scan(&context(&directory, None)).is_err());
}

#[cfg(not(feature = "openclaw-zstd"))]
#[test]
fn compressed_archives_are_not_advertised_without_the_decoder_feature() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let compressed = directory.join(format!("cold.jsonl.reset.{STAMP}.zst"));
    fs::write(&compressed, b"requires optional decoder").unwrap();
    let connector = OpenClawConnector::new();
    for selected in [&directory, &compressed] {
        let ctx = context(selected, None);
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    }
}

#[cfg(feature = "openclaw-sqlite")]
#[test]
fn native_session_ownership_does_not_erase_archived_generations() {
    use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
    use frankensqlite::params;

    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let database = directory
        .parent()
        .unwrap()
        .join("agent/openclaw-agent.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let writer = Connection::open(database.to_str().unwrap()).unwrap();
    writer.execute("CREATE TABLE transcript_events (session_id TEXT, seq INTEGER, event_json TEXT, created_at INTEGER)").unwrap();
    for (index, line) in String::from_utf8(transcript("shared", "native history"))
        .unwrap()
        .lines()
        .enumerate()
    {
        writer
            .execute_compat(
                "INSERT INTO transcript_events VALUES (?, ?, ?, ?)",
                params![
                    "shared",
                    i64::try_from(index).unwrap(),
                    line,
                    1_700_000_000_000_i64
                ],
            )
            .unwrap();
    }
    let duplicate = write(
        &directory,
        "shared.jsonl",
        "shared",
        "active migration leftover",
    );
    let reset = write(
        &directory,
        &format!("shared.jsonl.reset.{STAMP}.{GENERATION}"),
        "shared",
        "older reset generation",
    );
    let deleted = write(
        &directory,
        &format!("shared.jsonl.deleted.{STAMP}.{GENERATION}"),
        "shared",
        "older deleted generation",
    );
    let conversations = OpenClawConnector::new()
        .scan(&context(temp.path(), None))
        .unwrap();
    assert_eq!(conversations.len(), 3);
    for path in [&database, &reset, &deleted] {
        assert!(
            conversations
                .iter()
                .any(|conversation| &conversation.source_path == path)
        );
    }
    assert!(
        conversations
            .iter()
            .all(|conversation| conversation.source_path != duplicate)
    );
    assert_eq!(
        conversations
            .iter()
            .filter(|conversation| conversation.external_id.as_deref() == Some("alice/shared"))
            .count(),
        1
    );
}
