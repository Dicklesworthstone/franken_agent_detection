//! Complete native chat arrays remain readable and coherent at large sizes.
#![cfg(feature = "codebuff")]
use franken_agent_detection::{CodebuffConnector, Connector, ScanContext, ScanRoot, UnreadSources};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(root.into())], None)
}
fn chat(store: &Path, project: &str) -> PathBuf {
    let directory = store
        .join("projects")
        .join(project)
        .join("chats/native-chat");
    fs::create_dir_all(&directory).unwrap();
    directory.join("chat-messages.json")
}
fn message(id: &str, variant: &str, content: &str) -> Value {
    json!({"id":id, "variant":variant, "content":content, "timestamp":"12:00 PM"})
}
fn small_chat(path: &Path, text: &str) {
    fs::write(
        path,
        json!([message("user-1700000000000", "user", text)]).to_string(),
    )
    .unwrap();
}
fn large_chat(path: &Path, records: usize) {
    let mut writer = BufWriter::new(fs::File::create(path).unwrap());
    writer.write_all(b"[").unwrap();
    serde_json::to_writer(
        &mut writer,
        &message("user-1700000000000", "user", "Inspect the complete history"),
    )
    .unwrap();
    let padding = "x".repeat(4 * 1024 * 1024);
    for index in 0..records {
        writer.write_all(b",").unwrap();
        let mut record = message(
            &format!("ai-{}-record", 1_700_000_001_000_u64 + index as u64),
            "ai",
            &format!("Saved turn {index}"),
        );
        record["metadata"] = json!({"runState":{"context":padding}});
        serde_json::to_writer(&mut writer, &record).unwrap();
    }
    writer.write_all(b",").unwrap();
    let mut last = message("ai-1700000100000-final", "ai", "Final retained answer");
    last["credits"] = json!(1.25);
    last["blocks"] = json!([{"type":"tool", "toolName":"read_files", "toolCallId":"final-call", "input":{"paths":["src/final.rs"]}, "output":"Tail tool result"}]);
    serde_json::to_writer(&mut writer, &last).unwrap();
    writer.write_all(b"]").unwrap();
    writer.flush().unwrap();
}

#[test]
fn complete_history_above_100_mib_keeps_final_turns_tools_and_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let path = chat(temp.path(), "large");
    large_chat(&path, 26);
    assert!(fs::metadata(&path).unwrap().len() > 100 * 1024 * 1024);
    fs::write(
        path.with_file_name("run-state.json"),
        json!({"sessionState":{
            "fileContext":{"projectRoot":"/work/complete"},
            "mainAgentState":{"contextTokenCount":321}
        }})
        .to_string(),
    )
    .unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(&path).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let rows = CodebuffConnector::new().scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.messages.len(), 28);
    assert_eq!(row.title.as_deref(), Some("Inspect the complete history"));
    assert_eq!(row.workspace.as_deref(), Some(Path::new("/work/complete")));
    assert_eq!(row.metadata["context_token_estimate"]["tokens"], 321);
    assert!(
        row.messages
            .iter()
            .all(|m| m.extra.pointer("/metadata/runState").is_none())
    );
    assert_eq!(row.messages[26].content, "Saved turn 25");
    let last = row.messages.last().unwrap();
    assert_eq!(last.idx, 27);
    assert!(last.content.starts_with("Final retained answer"));
    assert!(last.content.contains("Tail tool result"));
    assert_eq!(last.invocations[0].call_id.as_deref(), Some("final-call"));
    assert_eq!(last.extra["credits"], 1.25);
    assert!(
        ticks.load(Ordering::Relaxed) >= 27,
        "byte progress continues during large reads"
    );
}

#[test]
fn growth_during_reading_requires_retry_and_keeps_healthy_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let changed = chat(temp.path(), "a-changing");
    large_chat(&changed, 2);
    let healthy = chat(temp.path(), "b-healthy");
    small_chat(&healthy, "Healthy sibling");
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let target = changed.clone();
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if observed.fetch_add(1, Ordering::Relaxed) == 1 {
            fs::OpenOptions::new()
                .append(true)
                .open(&target)
                .unwrap()
                .write_all(b" ")
                .unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = CodebuffConnector::new()
        .scan_with_callback(&ctx, &mut |row| {
            delivered.push(row.source_path);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, [healthy]);
    assert!(format!("{error:#}").contains("byte read limit"));
    assert_eq!(
        CodebuffConnector::new()
            .scan(&context(&changed))
            .unwrap()
            .len(),
        1
    );
}

#[cfg(unix)]
#[test]
fn final_callback_checks_replacement_of_transcript_and_admitted_state() {
    for state in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let changed = chat(temp.path(), "a-changing");
        small_chat(&changed, "First conversation");
        let metadata = changed.with_file_name("run-state.json");
        fs::write(
            &metadata,
            json!({"sessionState":{"fileContext":{"projectRoot":"/original"}}}).to_string(),
        )
        .unwrap();
        let target = if state { metadata } else { changed.clone() };
        let healthy = chat(temp.path(), "b-healthy");
        small_chat(&healthy, "Healthy sibling");
        let mut delivered = Vec::new();
        let error = CodebuffConnector::new()
            .scan_with_callback(&context(temp.path()), &mut |row| {
                if row.source_path == changed {
                    let before = fs::metadata(&target).unwrap();
                    let replacement = target.with_extension("replacement");
                    fs::write(&replacement, fs::read(&target).unwrap()).unwrap();
                    fs::File::options()
                        .write(true)
                        .open(&replacement)
                        .unwrap()
                        .set_modified(before.modified().unwrap())
                        .unwrap();
                    fs::rename(replacement, &target).unwrap();
                }
                delivered.push(row.source_path);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(delivered, [changed, healthy]);
        assert!(format!("{error:#}").contains("changed during scanning"));
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    }
}

#[test]
fn malformed_or_duplicate_final_record_never_delivers_a_partial_chat() {
    for tail in [
        ",",
        ",{}",
        ",{\"id\":\"same\",\"variant\":\"ai\",\"content\":\"Duplicate\",\"timestamp\":\"12:00 PM\"}",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let broken = chat(temp.path(), "a-broken");
        let valid = message("same", "user", "Do not deliver a prefix");
        fs::write(&broken, format!("[{valid}{tail}]")).unwrap();
        let healthy = chat(temp.path(), "b-healthy");
        small_chat(&healthy, "Healthy sibling");
        let mut delivered = Vec::new();
        assert!(
            CodebuffConnector::new()
                .scan_with_callback(&context(temp.path()), &mut |row| {
                    delivered.push(row.source_path);
                    Ok(())
                })
                .is_err()
        );
        assert_eq!(delivered, [healthy]);
    }
}

#[test]
fn cancellation_wins_over_post_delivery_mutation_and_stops_later_reads() {
    let temp = tempfile::tempdir().unwrap();
    let first = chat(temp.path(), "a-first");
    small_chat(&first, "First");
    let later = chat(temp.path(), "b-later");
    small_chat(&later, "Later");
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let error = CodebuffConnector::new()
        .scan_with_callback(&ctx, &mut |row| {
            assert_eq!(row.source_path, first);
            fs::write(&first, b"[]").unwrap();
            anyhow::bail!("stop this consumer")
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "stop this consumer");
    assert_eq!(ticks.load(Ordering::Relaxed), 1);
}
