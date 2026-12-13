//! Complete native OpenClaw archives survive the former 100 MiB aggregate cap.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, OpenClawConnector, ScanContext, ScanRoot, SourceScanHooks, TokenDataSource,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const MIB: usize = 1024 * 1024;
const STAMP: &str = "2026-08-01T12-30-45.123Z";

fn sessions(base: &Path) -> PathBuf {
    let directory = base.join(".openclaw/agents/alice/sessions");
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        PathBuf::from("/unselected-cass-state"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn line(writer: &mut impl Write, value: &Value) -> usize {
    let line = format!("{value}\n");
    writer.write_all(line.as_bytes()).unwrap();
    line.len()
}

fn write_history(writer: &mut impl Write, padding_records: usize) -> usize {
    let mut bytes = line(
        writer,
        &json!({
            "type": "session", "version": 3, "id": "large", "cwd": "/workspace",
            "timestamp": "2026-08-01T10:00:00Z"
        }),
    );
    bytes += line(
        writer,
        &json!({
            "type": "message", "id": "prompt", "timestamp": "2026-08-01T10:00:01Z",
            "message": {"role": "user", "content": [{"type": "text", "text": "first question"}]}
        }),
    );

    // Real physical records, each well below the per-record limit. Internal
    // custom payloads are not display messages and must not hide later turns.
    let padding = format!(
        "{}\n",
        json!({"type": "custom", "customType": "fixture", "data": "x".repeat(MIB)})
    );
    for _ in 0..padding_records {
        writer.write_all(padding.as_bytes()).unwrap();
        bytes += padding.len();
    }
    bytes += line(
        writer,
        &json!({
            "type": "message", "id": "reply", "timestamp": "2026-08-01T10:00:02Z",
            "message": {
                "role": "assistant", "model": "claude-sonnet-4", "provider": "anthropic",
                "content": [
                    {"type": "text", "text": "answer after the old limit"},
                    {"type": "toolCall", "id": "call-1", "name": "read_file",
                     "arguments": {"path": "README.md"}}
                ],
                "usage": {"input": 12, "output": 8, "cacheRead": 3, "cacheWrite": 2}
            }
        }),
    );
    bytes += line(
        writer,
        &json!({
            "type": "message", "id": "result", "timestamp": "2026-08-01T10:00:03Z",
            "message": {"role": "toolResult", "toolCallId": "call-1", "toolName": "read_file",
                "content": [{"type": "text", "text": "complete late tool result"}]}
        }),
    );
    writer.flush().unwrap();
    bytes
}

fn write_archive(path: &Path, compressed: bool, padding_records: usize) -> usize {
    let file = fs::File::create(path).unwrap();
    if compressed {
        #[cfg(feature = "openclaw-zstd")]
        {
            let mut encoder = zstd::stream::write::Encoder::new(file, 3).unwrap();
            let length = write_history(&mut encoder, padding_records);
            encoder.finish().unwrap();
            return length;
        }
        #[cfg(not(feature = "openclaw-zstd"))]
        panic!("compressed test input requires openclaw-zstd");
    }
    write_history(&mut std::io::BufWriter::new(file), padding_records)
}

fn check_complete_history(path: &Path, compressed: bool) {
    let connector = OpenClawConnector::new();
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks_in_hook = Arc::clone(&ticks);
    let ctx = context(path).with_progress_tick(Arc::new(move || {
        ticks_in_hook.fetch_add(1, Ordering::SeqCst);
    }));
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path.as_path(), path);
    let mut conversations = Vec::new();
    let mut completed = Vec::new();
    connector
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
                conversations.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.agent_slug, "openclaw/alice");
    assert_eq!(conversation.source_path.as_path(), path);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/workspace"))
    );
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.messages[0].content, "first question");
    let reply = &conversation.messages[1];
    assert_eq!(reply.content, "answer after the old limit\n[tool: read_file]");
    assert_eq!(reply.author.as_deref(), Some("claude-sonnet-4"));
    assert_eq!(reply.extra["id"], "reply");
    assert_eq!(reply.invocations.len(), 1);
    assert_eq!(reply.invocations[0].call_id.as_deref(), Some("call-1"));
    assert_eq!(
        reply.invocations[0].arguments.as_ref().unwrap()["path"],
        "README.md"
    );
    let usage = extract_tokens_for_agent(
        &conversation.agent_slug,
        &reply.extra,
        &reply.content,
        &reply.role,
    );
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.input_tokens, Some(12));
    assert_eq!(usage.output_tokens, Some(8));
    assert_eq!(usage.cache_read_tokens, Some(3));
    assert_eq!(usage.cache_creation_tokens, Some(2));
    let result = &conversation.messages[2];
    assert_eq!(result.content, "complete late tool result");
    assert_eq!(result.extra["message"]["toolCallId"], "call-1");
    assert_eq!(
        conversation.metadata["archive"]["encoding"],
        if compressed { "zstd" } else { "identity" }
    );
    // A compressed 104 MiB history occupies much less than 4 MiB on disk.
    // These ticks therefore prove progress during decoded record reads.
    assert!(ticks.load(Ordering::SeqCst) > 20);
    if connector.supports_source_boundaries() {
        assert_eq!(completed, [path.to_path_buf()]);
    } else {
        assert!(completed.is_empty());
    }
}

#[test]
fn plain_archive_retains_turns_and_usage_beyond_one_hundred_mib() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let path = directory.join(format!("large.jsonl.reset.{STAMP}"));
    let length = write_archive(&path, false, 104);
    assert!(length > 100 * MIB);
    assert_eq!(fs::metadata(&path).unwrap().len(), length as u64);
    check_complete_history(&path, false);
}

#[cfg(feature = "openclaw-zstd")]
#[test]
fn compressed_archive_retains_turns_and_usage_beyond_one_hundred_mib() {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let path = directory.join(format!("large.jsonl.deleted.{STAMP}.zst"));
    let length = write_archive(&path, true, 104);
    assert!(length > 100 * MIB);
    assert!(fs::metadata(&path).unwrap().len() < MIB as u64);
    check_complete_history(&path, true);
}

fn check_growing_source(name: &str, compressed: bool) {
    let temp = tempfile::tempdir().unwrap();
    let directory = sessions(temp.path());
    let path = directory.join(name);
    write_archive(&path, compressed, 8);
    let healthy = directory.join(format!("z-healthy.jsonl.reset.{STAMP}"));
    write_archive(&healthy, false, 0);
    let ticks = Arc::new(AtomicUsize::new(0));
    let ticks_in_hook = Arc::clone(&ticks);
    let growing = path.clone();
    let ctx = context(&directory).with_progress_tick(Arc::new(move || {
        // The first tick precedes open; the next comes after 4 MiB was read.
        if ticks_in_hook.fetch_add(1, Ordering::SeqCst) == 1 {
            fs::OpenOptions::new()
                .append(true)
                .open(&growing)
                .unwrap()
                .write_all(b"\n")
                .unwrap();
        }
    }));
    let connector = OpenClawConnector::new();
    let mut emitted = Vec::new();
    let mut completed = Vec::new();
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
                Ok(())
            },
        )
        .unwrap_err();
    let io_error = error.downcast_ref::<std::io::Error>().unwrap();
    assert!(
        matches!(
            io_error.kind(),
            std::io::ErrorKind::InvalidData | std::io::ErrorKind::Other
        ),
        "unexpected source failure: {error:#}"
    );
    let detail = format!("{error:#}");
    assert!(
        detail.contains("exceeds the byte read limit")
            || detail.contains("changed during scanning"),
        "{detail}"
    );
    assert_eq!(emitted, [healthy.clone()]);
    if connector.supports_source_boundaries() {
        assert_eq!(completed, [healthy]);
    } else {
        assert!(completed.is_empty());
    }
    assert!(!emitted.contains(&path));
}

#[test]
fn active_and_archived_plain_sources_stop_at_the_opened_length() {
    check_growing_source("a.jsonl", false);
    check_growing_source(&format!("a.jsonl.reset.{STAMP}"), false);
}

#[cfg(feature = "openclaw-zstd")]
#[test]
fn compressed_archive_input_growth_never_emits_partial_history() {
    check_growing_source(&format!("a.jsonl.deleted.{STAMP}.zst"), true);
}
