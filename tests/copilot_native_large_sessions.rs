//! Large native VS Code journals retain the final state without a raw-log copy.
#![cfg(feature = "connectors")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use franken_agent_detection::{
    Connector, CopilotConnector, ScanContext, ScanRoot, TokenDataSource, UnreadSources,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const MIB: usize = 1024 * 1024;

fn session(id: &str, answer: &str) -> Value {
    json!({
        "version": 3,
        "sessionId": id,
        "responderUsername": "GitHub Copilot",
        "requests": [{
            "requestId": format!("request-{id}"),
            "timestamp": 1_790_000_000_000_i64,
            "agent": {"extensionId": {"value": "GitHub.copilot-chat"}},
            "message": {"text": format!("question-{id}")},
            "response": [{"value": answer}]
        }]
    })
}

fn row(file: &mut impl Write, value: &Value) {
    serde_json::to_writer(&mut *file, value).unwrap();
    file.write_all(b"\n").unwrap();
}

fn journal(store: &Path, replacements: usize) -> PathBuf {
    fs::create_dir_all(store).unwrap();
    let path = store.join("large.jsonl");
    let mut writer = BufWriter::new(File::create(&path).unwrap());
    row(
        &mut writer,
        &json!({"kind": 0, "v": session("large", "initial answer")}),
    );
    let replacement = json!({
        "kind": 1,
        "k": ["requests", 0, "response", 0, "value"],
        "v": "x".repeat(4 * MIB)
    });
    let mut bytes = serde_json::to_vec(&replacement).unwrap();
    bytes.push(b'\n');
    for _ in 0..replacements {
        writer.write_all(&bytes).unwrap();
    }
    row(
        &mut writer,
        &json!({"kind": 1, "k": ["requests", 0, "response", 0, "value"], "v": "final answer"}),
    );
    row(
        &mut writer,
        &json!({
            "kind": 1,
            "k": ["requests", 0, "modelTotals"],
            "v": [{"model": "gpt-4o", "inputTokens": 10, "cachedTokens": 0, "outputTokens": 7}]
        }),
    );
    row(
        &mut writer,
        &json!({
            "kind": 2,
            "k": ["requests"],
            "i": 1,
            "v": [session("followup", "second answer")["requests"][0].clone()]
        }),
    );
    row(
        &mut writer,
        &json!({"kind": 1, "k": ["customTitle"], "v": "Final journal title"}),
    );
    writer.flush().unwrap();
    path
}

fn context(store: &Path) -> ScanContext {
    ScanContext::with_roots(
        store.join("unrelated-data"),
        vec![ScanRoot::local(store.to_path_buf())],
        None,
    )
}

#[test]
fn actual_104_mib_append_log_recovers_final_turns_usage_and_progress() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("chatSessions");
    let file = journal(&store, 26);
    let before = fs::metadata(&file).unwrap();
    assert!(before.len() > 100 * MIB as u64);
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(&store).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    }));
    let connector = CopilotConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, file);
    assert_eq!(sources[0].size_bytes, Some(before.len()));

    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.external_id.as_deref(), Some("large"));
    assert_eq!(conversation.title.as_deref(), Some("Final journal title"));
    assert_eq!(conversation.source_path, file);
    let turns: Vec<_> = conversation
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(
        turns,
        [
            ("user", "question-large"),
            ("assistant", "final answer"),
            ("user", "question-followup"),
            ("assistant", "second answer"),
        ]
    );
    let reported: Vec<_> = conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent("copilot", &message.extra, &message.content, &message.role)
        })
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .collect();
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].output_tokens, Some(7));
    assert_eq!(reported[0].model_name.as_deref(), Some("gpt-4o"));
    assert!(serde_json::to_vec(conversation).unwrap().len() < 4096);
    assert!(ticks.load(Ordering::Relaxed) > 20);
    let after = fs::metadata(&file).unwrap();
    assert_eq!(after.len(), before.len());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

#[test]
fn growing_append_log_discards_its_state_and_streams_healthy_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("chatSessions");
    let file = journal(&store, 2);
    fs::write(
        store.join("healthy.json"),
        session("healthy", "healthy answer").to_string(),
    )
    .unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let changed = file.clone();
    let ctx = context(&store).with_progress_tick(Arc::new(move || {
        // First tick precedes parsing; the second occurs after 4 MiB of I/O,
        // after the opened file's byte budget has been fixed.
        if observed.fetch_add(1, Ordering::Relaxed) == 1 {
            OpenOptions::new()
                .append(true)
                .open(&changed)
                .unwrap()
                .write_all(b"\n")
                .unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = CopilotConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered, ["healthy"]);
    assert!(error.downcast_ref::<io::Error>().is_some());
    assert!(format!("{error:#}").contains(file.to_str().unwrap()));
    assert!(error.to_string().contains("1 source(s)"));
}

#[cfg(unix)]
#[test]
fn changed_append_generation_does_not_reserve_a_healthy_fallbacks_identity() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("chatSessions");
    let file = journal(&store, 2);
    let fallback = store.join("large.json");
    fs::write(&fallback, session("large", "fallback answer").to_string()).unwrap();
    let replacement = directory.path().join("replacement.json");
    fs::write(&replacement, b"{}").unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let changed = file.clone();
    let ctx = context(&store).with_progress_tick(Arc::new(move || {
        if observed.fetch_add(1, Ordering::Relaxed) == 1 {
            // The opened descriptor still contains a complete valid journal.
            // Its parsed session must not reserve the ID before the changed
            // pathname is rejected by the post-read snapshot check.
            fs::rename(&replacement, &changed).unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = CopilotConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation);
            Ok(())
        })
        .unwrap_err();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].external_id.as_deref(), Some("large"));
    assert_eq!(delivered[0].source_path, fallback);
    assert_eq!(delivered[0].messages[1].content, "fallback answer");
    assert!(format!("{error:#}").contains("changed during scanning"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert!(format!("{error:#}").contains(file.to_str().unwrap()));
}
