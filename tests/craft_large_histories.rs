//! Craft archives are bounded per physical row, not per file.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, CraftAgentConnector, ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::json;

const MIB: usize = 1024 * 1024;

fn header(id: &str) -> String {
    json!({"id":id,"workspaceRootPath":"/work/craft","workingDirectory":"/work/repo",
        "createdAt":1,"lastUsedAt":9,"lastMessageAt":8,"name":"Saved work",
        "model":"claude-sonnet-4-5","tokenUsage":{"inputTokens":400,"outputTokens":100}})
    .to_string()
}

fn session_path(workspace: &Path, id: &str) -> PathBuf {
    let directory = workspace.join("sessions").join(id);
    fs::create_dir_all(&directory).unwrap();
    directory.join("session.jsonl")
}

/// Native screenshot payloads are intentionally much larger than their
/// searchable filenames. No full archive is allocated while writing it.
fn history(workspace: &Path, id: &str, screenshots: usize) -> PathBuf {
    let path = session_path(workspace, id);
    let mut file = BufWriter::new(fs::File::create(&path).unwrap());
    writeln!(file, "{}", header(id)).unwrap();
    writeln!(
        file,
        "{}",
        json!({"id":"first","type":"user","content":"first prompt"})
    )
    .unwrap();
    let payload = vec![b'A'; MIB];
    for index in 0..screenshots {
        write!(file, "{{\"id\":\"image-{index}\",\"type\":\"user\",\"content\":\"saved turn {index}\",\"attachments\":[{{\"name\":\"screen-{index}.png\",\"thumbnailBase64\":\"").unwrap();
        file.write_all(&payload).unwrap();
        file.write_all(b"\"}]}\n").unwrap();
    }
    writeln!(
        file,
        "{}",
        json!({"id":"tool","type":"tool","content":"","toolName":"Read",
        "toolUseId":"call-1","toolInput":{"path":"{{SESSION_PATH}}/notes.txt"},
        "toolResult":"saved result","timestamp":7})
    )
    .unwrap();
    writeln!(
        file,
        "{}",
        json!({"id":"last","type":"assistant","content":"final answer","timestamp":8})
    )
    .unwrap();
    file.flush().unwrap();
    path
}

fn context(root: &Path, files: &[PathBuf]) -> ScanContext {
    ScanContext::with_roots(
        root.join("unrelated-data"),
        files.iter().cloned().map(ScanRoot::local).collect(),
        None,
    )
}

#[test]
fn history_over_100_mib_keeps_the_last_messages_and_completes_with_progress() {
    let temporary = tempfile::tempdir().unwrap();
    let selected = history(temporary.path(), "selected", 101);
    history(temporary.path(), "unselected", 0);
    let length = fs::metadata(&selected).unwrap().len();
    assert!(length > (100 * MIB) as u64);
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = ScanContext::with_roots(
        temporary.path().into(),
        vec![ScanRoot::local(selected.clone())],
        None,
    )
    .with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let connector = CraftAgentConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, selected);
    assert_eq!(sources[0].size_bytes, Some(length));
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |completion| {
                    assert_eq!(completion.conversations_emitted, 1);
                    completed.push(completion.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, [selected.clone()]);
    assert_eq!(emitted.len(), 1);
    let conversation = &emitted[0];
    assert_eq!(conversation.source_path, selected);
    assert_eq!(
        conversation.external_id.as_deref(),
        Some("/work/craft:selected")
    );
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/work/repo"))
    );
    assert_eq!(conversation.metadata["token_usage"]["inputTokens"], 400);
    assert_eq!(conversation.messages.len(), 104);
    assert_eq!(conversation.messages[0].content, "first prompt");
    assert_eq!(
        conversation.messages[101].content,
        "saved turn 100\n[Attachment: screen-100.png]"
    );
    let tool = &conversation.messages[102];
    assert_eq!(tool.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        tool.invocations[0].arguments.as_ref().unwrap()["path"],
        format!("{}/notes.txt", selected.parent().unwrap().display())
    );
    assert!(tool.content.contains("saved result"));
    assert_eq!(conversation.messages[103].content, "final answer");
    assert_eq!(conversation.messages[103].idx, 103);
    assert!(
        ticks.load(Ordering::SeqCst) >= 25,
        "long reads must keep the watchdog alive"
    );
    let projected = serde_json::to_vec(conversation).unwrap();
    assert!(
        projected.len() < MIB,
        "attachment bytes must not enter normalized messages"
    );
    assert!(
        !String::from_utf8(projected)
            .unwrap()
            .contains("thumbnailBase64")
    );
}

#[test]
fn oversized_individual_row_discards_its_source_after_healthy_siblings_stream() {
    let temporary = tempfile::tempdir().unwrap();
    let oversized = session_path(temporary.path(), "oversized");
    let mut file = fs::File::create(&oversized).unwrap();
    writeln!(file, "{}", header("oversized")).unwrap();
    writeln!(
        file,
        "{}",
        json!({"id":"prefix","type":"user","content":"must not be partial success"})
    )
    .unwrap();
    let start = file.stream_position().unwrap();
    file.write_all(b"{\"id\":\"too-large\",\"type\":\"assistant\",\"content\":\"")
        .unwrap();
    file.seek(SeekFrom::Start(start + (100 * MIB) as u64))
        .unwrap();
    file.write_all(b"\n").unwrap();
    drop(file);
    let healthy = history(temporary.path(), "healthy", 0);
    let ctx = context(temporary.path(), &[oversized.clone(), healthy.clone()]);
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
    let error = CraftAgentConnector::new()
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
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(emitted, [healthy]);
    assert_eq!(completed, emitted);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(format!("{error:#}").contains("Craft session record exceeds"));
    assert!(format!("{error:#}").contains(oversized.to_str().unwrap()));
}

enum Change {
    Append,
    Replace,
    Truncate,
}

#[test]
fn a_session_saved_during_the_read_is_delivered_as_opened_without_a_receipt() {
    for change in [Change::Append, Change::Replace, Change::Truncate] {
        let temporary = tempfile::tempdir().unwrap();
        let changed = history(temporary.path(), "changed", 6);
        let healthy = history(temporary.path(), "healthy", 0);
        let row = b"{\"id\":\"new\",\"type\":\"assistant\",\"content\":\"new tail\"}\n";
        let truncated = matches!(change, Change::Truncate);
        let target = changed.clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&ticks);
        let ctx = context(temporary.path(), &[changed.clone(), healthy.clone()])
            .with_progress_tick(Arc::new(move || {
                // The first tick admits the source. The second is inside the
                // opened reader after four MiB, well before its original EOF.
                if observed.fetch_add(1, Ordering::SeqCst) != 1 {
                    return;
                }
                let append = |path: &Path| {
                    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
                    file.write_all(row).unwrap();
                };
                match change {
                    Change::Append => append(&target),
                    // This is how Craft saves a session.
                    Change::Replace => {
                        let next = target.with_extension("jsonl.tmp");
                        fs::copy(&target, &next).unwrap();
                        append(&next);
                        fs::rename(&next, &target).unwrap();
                    }
                    Change::Truncate => {
                        let file = fs::OpenOptions::new().write(true).open(&target).unwrap();
                        file.set_len(0).unwrap();
                    }
                }
            }));
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        CraftAgentConnector::new()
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
                    emitted.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(completed, [healthy.clone()]);
        let paths: Vec<_> = emitted.iter().map(|c| c.source_path.clone()).collect();
        if truncated {
            assert_eq!(paths, [healthy]);
            continue;
        }
        assert_eq!(paths, [changed, healthy]);
        assert_eq!(emitted[0].messages.len(), 9);
        assert_eq!(emitted[0].messages[8].content, "final answer");
        // A later scan reads the saved version.
        let saved = CraftAgentConnector::new()
            .scan(&context(temporary.path(), &paths[..1]))
            .unwrap();
        assert_eq!(saved[0].messages.len(), 10);
        assert_eq!(saved[0].messages[9].content, "new tail");
    }
}

#[test]
fn consumer_cancellation_stops_before_the_next_source_or_receipt() {
    let temporary = tempfile::tempdir().unwrap();
    let first = history(temporary.path(), "first", 6);
    let later = history(temporary.path(), "later", 0);
    let ctx = context(temporary.path(), &[first.clone(), later]);
    for at_completion in [false, true] {
        let mut visited = Vec::new();
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = CraftAgentConnector::new()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        visited.push(source.source_path.clone());
                        true
                    }),
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        anyhow::bail!("stop at completion")
                    }),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    if !at_completion {
                        anyhow::bail!("stop at conversation");
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(visited, [first.clone()]);
        assert_eq!(emitted, visited);
        assert_eq!(completed.len(), usize::from(at_completion));
        assert_eq!(
            error.to_string(),
            if at_completion {
                "stop at completion"
            } else {
                "stop at conversation"
            }
        );
    }
}
