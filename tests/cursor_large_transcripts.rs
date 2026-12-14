#![cfg(feature = "connectors")]

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, CursorConnector, DiscoveredSourceRole, NormalizedConversation, ScanContext,
    ScanRoot,
};
use serde_json::json;

const BLOCK_BYTES: usize = 4 * 1024 * 1024;
const LARGE_BLOCKS: usize = 26;

fn transcript(root: &Path, project: &str, id: &str, extension: &str) -> PathBuf {
    let path = root
        .join(".cursor/projects")
        .join(project)
        .join("agent-transcripts")
        .join(format!("{id}.{extension}"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    path
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.join("unused-state"),
        vec![ScanRoot::local(root.to_path_buf()).with_rewrite("/original", "/mapped")],
        None,
    )
}

fn workspace(path: &Path) -> PathBuf {
    path.parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".workspace-trusted")
}

fn write_jsonl(path: &Path, blocks: usize) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    writeln!(
        writer,
        "{}",
        json!({
            "role":"user",
            "timestamp":1_700_000_000_000_u64,
            "message":{"content":"Recover the complete history"}
        })
    )
    .unwrap();
    // Ignored provider data must not keep a second archive resident after
    // each authored turn has already been normalized.
    let padded = json!({
        "role":"assistant",
        "message":{"content":"Retained intermediate turn"},
        "provider_metadata":{"opaque":"x".repeat(BLOCK_BYTES)}
    })
    .to_string();
    for _ in 0..blocks {
        writeln!(writer, "{padded}").unwrap();
    }
    writeln!(
        writer,
        "{}",
        json!({
            "role":"assistant",
            "timestamp":1_700_000_002_000_u64,
            "message":{"content":[
                {"type":"text","text":"Final answer after the old archive cap"},
                {"type":"tool_use","id":"late-read","name":"Read","input":{"path":"src/main.rs"}}
            ]}
        })
    )
    .unwrap();
    writer.flush().unwrap();
}

fn write_text(path: &Path, blocks: usize) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    writeln!(writer, "user:\nRecover the complete legacy history").unwrap();
    let body = "x".repeat(BLOCK_BYTES);
    for _ in 0..blocks {
        writeln!(writer, "assistant:\n{body}").unwrap();
    }
    writeln!(
        writer,
        "assistant:\n[Tool call] Read\n{{\"path\":\"src/main.rs\"}}\n[Tool result] Read\nlate result\nassistant:\nFinal legacy answer"
    )
    .unwrap();
    writer.flush().unwrap();
}

fn write_history(path: &Path, extension: &str, blocks: usize) {
    if extension == "txt" {
        write_text(path, blocks);
    } else {
        write_jsonl(path, blocks);
    }
}

fn collect(ctx: &ScanContext) -> (anyhow::Result<()>, Vec<NormalizedConversation>) {
    let mut conversations = Vec::new();
    let result = CursorConnector::new().scan_with_callback(ctx, &mut |conversation| {
        conversations.push(conversation);
        Ok(())
    });
    (result, conversations)
}

#[test]
fn complete_large_jsonl_histories_preserve_late_turns_tools_and_attribution() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "project", "large", "jsonl");
    write_jsonl(&path, LARGE_BLOCKS);
    assert!(fs::metadata(&path).unwrap().len() > 100 * 1024 * 1024);
    fs::write(
        workspace(&path),
        json!({"workspacePath":"/original/project"}).to_string(),
    )
    .unwrap();
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let sources = CursorConnector::new().discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| {
        source.source_path == path && source.role == DiscoveredSourceRole::PrimarySessionLog
    }));

    let (result, conversations) = collect(&ctx);
    result.unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.source_path, path);
    assert_eq!(conversation.external_id.as_deref(), Some("large"));
    assert_eq!(
        conversation.title.as_deref(),
        Some("Recover the complete history")
    );
    assert_eq!(conversation.workspace.as_deref(), Some(Path::new("/mapped/project")));
    assert_eq!(conversation.started_at, Some(1_700_000_000_000));
    assert_eq!(conversation.ended_at, Some(1_700_000_002_000));
    assert_eq!(conversation.messages.len(), LARGE_BLOCKS + 2);
    let last = conversation.messages.last().unwrap();
    assert!(last.content.contains("Final answer after the old archive cap"));
    assert_eq!(last.invocations.len(), 1);
    assert_eq!(last.invocations[0].call_id.as_deref(), Some("late-read"));
    assert_eq!(last.invocations[0].arguments.as_ref().unwrap()["path"], "src/main.rs");
    assert!(ticks.load(Ordering::SeqCst) >= LARGE_BLOCKS);
    assert!(serde_json::to_string(conversation).unwrap().len() < 32 * 1024);
}

#[test]
fn complete_large_legacy_histories_keep_every_section_and_the_late_tool_result() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "project", "legacy", "txt");
    write_text(&path, LARGE_BLOCKS);
    assert!(fs::metadata(&path).unwrap().len() > 100 * 1024 * 1024);
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));

    let (result, conversations) = collect(&ctx);
    result.unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(conversation.source_path, path);
    assert_eq!(conversation.external_id.as_deref(), Some("legacy"));
    assert_eq!(conversation.messages.len(), LARGE_BLOCKS + 4);
    for message in &conversation.messages[1..=LARGE_BLOCKS] {
        assert_eq!(message.content.len(), BLOCK_BYTES);
        assert!(message.content.bytes().all(|byte| byte == b'x'));
    }
    let call = &conversation.messages[LARGE_BLOCKS + 1];
    assert_eq!(call.invocations.len(), 1);
    assert_eq!(call.invocations[0].name, "Read");
    assert_eq!(call.invocations[0].arguments.as_ref().unwrap()["path"], "src/main.rs");
    assert_eq!(conversation.messages[LARGE_BLOCKS + 2].role, "tool");
    assert_eq!(conversation.messages[LARGE_BLOCKS + 2].content, "late result");
    assert_eq!(conversation.messages.last().unwrap().content, "Final legacy answer");
    assert!(ticks.load(Ordering::SeqCst) >= LARGE_BLOCKS);
}

#[test]
fn growth_during_jsonl_and_text_reads_requires_retry_without_starving_siblings() {
    for extension in ["jsonl", "txt"] {
        let temp = tempfile::tempdir().unwrap();
        let changing = transcript(temp.path(), "a-project", "changing", extension);
        write_history(&changing, extension, 2);
        let healthy = transcript(temp.path(), "z-project", "healthy", "jsonl");
        write_jsonl(&healthy, 0);
        let append_to = changing.clone();
        let ticks = AtomicUsize::new(0);
        let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
            // The first tick precedes opening. The second occurs only after
            // 4 MiB has been read from the already bounded file generation.
            if ticks.fetch_add(1, Ordering::SeqCst) == 1 {
                let mut writer = OpenOptions::new().append(true).open(&append_to).unwrap();
                writer.write_all(b"\n").unwrap();
            }
        }));

        let (result, conversations) = collect(&ctx);
        let error = result.unwrap_err();
        assert!(
            format!("{error:#}").contains("exceeds the byte read limit"),
            "{extension}: {error:#}"
        );
        assert!(format!("{error:#}").contains(changing.to_str().unwrap()));
        assert_eq!(conversations.len(), 1, "{extension}");
        assert_eq!(conversations[0].source_path, healthy);
    }
}

#[test]
fn workspace_changes_during_a_long_read_discard_the_mixed_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let changing = transcript(temp.path(), "a-project", "changing", "jsonl");
    write_jsonl(&changing, 2);
    let healthy = transcript(temp.path(), "z-project", "healthy", "jsonl");
    write_jsonl(&healthy, 0);
    let sidecar = workspace(&changing);
    let ticks = AtomicUsize::new(0);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if ticks.fetch_add(1, Ordering::SeqCst) == 1 {
            fs::write(&sidecar, json!({"workspacePath":"/new/project"}).to_string()).unwrap();
        }
    }));

    let (result, conversations) = collect(&ctx);
    assert!(format!("{:#}", result.unwrap_err()).contains("metadata appeared during scanning"));
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, healthy);
}

#[cfg(feature = "cursor")]
#[test]
fn large_transcripts_keep_cli_twin_ownership_and_tick_during_discovery() {
    use std::fmt::Write as _;

    use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
    use frankensqlite::params;

    const SESSION: &str = "00000000-1111-4222-8333-444444444444";
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "project", SESSION, "jsonl");
    write_jsonl(&path, LARGE_BLOCKS);
    let database = temp
        .path()
        .join(".cursor/chats/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .join(SESSION)
        .join("store.db");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = Connection::open(database.to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)").unwrap();
    db.execute("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB)").unwrap();
    let meta = json!({
        "agentId":SESSION,
        "name":"Secondary store",
        "latestRootBlobId":"1".repeat(64)
    })
    .to_string();
    let mut encoded = String::new();
    for byte in meta.as_bytes() {
        write!(encoded, "{byte:02x}").unwrap();
    }
    db.execute_compat("INSERT INTO meta VALUES ('0',?1)", params![encoded]).unwrap();
    drop(db);

    // A selected primary transcript owns this session even when a secondary
    // resume store has no usable blobs. Reading that fallback would fail.
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    let connector = CursorConnector::new();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|source| source.source_path == path));
    assert!(sources.iter().all(|source| source.source_path != database));
    assert!(ticks.load(Ordering::SeqCst) >= LARGE_BLOCKS);
    ticks.store(0, Ordering::SeqCst);

    let (result, conversations) = collect(&ctx);
    result.unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, path);
    assert_eq!(conversations[0].external_id.as_deref(), Some(SESSION));
    assert_eq!(conversations[0].messages.len(), LARGE_BLOCKS + 2);
    assert!(ticks.load(Ordering::SeqCst) >= LARGE_BLOCKS * 2);
}
