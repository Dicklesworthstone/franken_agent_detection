//! Large native Copilot CLI journals retain searchable history without raw payload copies.
//!
//! Chronicle records follow microsoft/copilot-sdk at
//! d6df9a8f5298a740075c5dc8980512dccf7bf259, nodejs/src/generated/session-events.ts.
//! Rotation follows 31cbab508382e821b782b10c3d20f5442ea8da00,
//! docs/features/session-persistence.md. Fixtures stream real records to disk.
#![cfg(feature = "connectors")]

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, CopilotCliConnector, DiscoveredSourceRole, NormalizedConversation, Origin, Platform,
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks, UnreadSources,
    extract_tokens_for_agent,
};
use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
const OWNER: &str = "native-large-session";
const PAYLOAD_COUNT: usize = 26;
const REASONING: &str = "Check the source before deciding.";
const TAIL: &str = "Complete answer beyond the former 100 MiB file cap";
const ROTATED_TAIL: &str = "New answer in the linked journal head";

fn event(kind: &str, id: &str, data: Value) -> Value {
    json!({"type": kind, "id": id, "parentId": null,
        "timestamp": "2026-12-01T10:00:00Z", "data": data})
}

fn start() -> Value {
    event(
        "session.start",
        "start-event",
        json!({
            "sessionId": OWNER, "version": 1, "producer": "copilot-agent",
            "copilotVersion": "0.0.342", "startTime": "2026-12-01T10:00:00Z",
            "cwd": "/stale/project", "context": {"cwd": "/remote/project"}
        }),
    )
}

fn link(previous: &str) -> Value {
    event(
        "session.journal_link",
        "link-event",
        json!({
            "sessionId": OWNER, "version": 1, "previousFile": previous
        }),
    )
}

fn prompt(id: &str, text: &str) -> Value {
    event("user.message", id, json!({"content": text}))
}

fn write_record(writer: &mut impl Write, record: &Value) {
    serde_json::to_writer(&mut *writer, record).unwrap();
    writer.write_all(b"\n").unwrap();
}

fn write_records(path: &Path, records: &[Value]) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    for record in records {
        write_record(&mut writer, record);
    }
    writer.flush().unwrap();
}

fn session(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(".copilot/session-state").join(name);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn context(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.with_file_name("unused-state"),
        vec![
            ScanRoot::remote(
                path.to_path_buf(),
                Origin::remote_with_host("large-copilot-source", "fixture-host"),
                Some(Platform::Linux),
            )
            .with_rewrite("/remote", "/local"),
        ],
        None,
    )
}

fn progress_context(path: &Path) -> (ScanContext, Arc<AtomicUsize>) {
    let ticks = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&ticks);
    let ctx = context(path).with_progress_tick(Arc::new(move || {
        observed.fetch_add(1, Ordering::SeqCst);
    }));
    (ctx, ticks)
}

fn write_attachment(writer: &mut impl Write, payload: &str, index: usize) {
    write!(writer, "{{\"type\":\"user.message\",\"id\":\"attachment-{index}\",\"parentId\":null,\"timestamp\":\"2026-12-01T10:00:01Z\",\"data\":{{\"content\":\"Inspect attachment {index}\",\"attachments\":[{{\"type\":\"blob\",\"displayName\":\"frame-{index}.png\",\"mimeType\":\"image/png\",\"data\":\"").unwrap();
    writer.write_all(payload.as_bytes()).unwrap();
    writer.write_all(concat!(
        "\"},{\"type\":\"file\",\"path\":\"notes.md\",\"taggedFilesEntry\":\"HIDDEN_ATTACHMENT_BYTES\"},",
        "{\"type\":\"selection\",\"filePath\":\"src/lib.rs\",\"text\":\"fn selected() {}\",\"startLine\":2,\"endLine\":3},",
        "{\"type\":\"extension_context\",\"title\":\"Preview\",\"payload\":{\"text\":\"HIDDEN_ATTACHMENT_BYTES\"}},",
        "{\"type\":\"session_reference\",\"sessionId\":\"prior-session\"},",
        "{\"type\":\"github_reference\",\"url\":\"https://github.com/example/project/issues/1\"}],",
        "\"transformedContent\":\"HIDDEN_ATTACHMENT_BYTES\"}}\n"
    ).as_bytes()).unwrap();
}

fn descriptors(index: usize) -> Value {
    json!([
        {"type":"blob", "displayName":format!("frame-{index}.png"), "mimeType":"image/png"},
        {"type":"file", "path":"notes.md"},
        {"type":"selection", "filePath":"src/lib.rs", "startLine":2, "endLine":3},
        {"type":"extension_context", "title":"Preview"},
        {"type":"session_reference", "sessionId":"prior-session"},
        {"type":"github_reference", "url":"https://github.com/example/project/issues/1"}
    ])
}

fn attachment_text(index: usize) -> String {
    format!(
        concat!(
            "Inspect attachment {}\n[Attachment: frame-{}.png]\n[Attachment: notes.md]\n",
            "[Attachment: src/lib.rs]\nfn selected() {{}}\n[Attachment: Preview]\n",
            "[Attachment: prior-session]\n[Attachment: https://github.com/example/project/issues/1]"
        ),
        index, index
    )
}

fn arguments() -> Value {
    json!({"path":"src/lib.rs", "offset":3, "limit":25, "filters":["native", "complete"]})
}

fn full_answer() -> String {
    "Complete answer text remains searchable. ".repeat(4096)
}

fn full_result() -> String {
    "Full tool output remains searchable.\n".repeat(2048)
}

fn tail_records() -> Vec<Value> {
    let mut child_start = start();
    child_start["id"] = "child-start".into();
    child_start["agentId"] = "child".into();
    child_start["data"]["sessionId"] = "child-owner-must-not-replace-root".into();
    child_start["data"]["context"]["cwd"] = "/child/workspace".into();
    let mut child = event(
        "assistant.message",
        "answer",
        json!({
            "messageId":"child-answer", "apiCallId":"shared-api", "content":"Child answer",
            "reasoningText":REASONING, "reasoningOpaque":"HIDDEN_REASONING_BYTES"
        }),
    );
    child["agentId"] = "child".into();
    vec![
        child_start,
        event(
            "assistant.reasoning",
            "timeline",
            json!({
                "apiCallId":"shared-api", "reasoningId":"reasoning-1", "content":REASONING
            }),
        ),
        event(
            "assistant.message",
            "answer",
            json!({
                "messageId":"root-answer", "apiCallId":"shared-api", "content":full_answer(),
                "model":"gpt-5", "reasoningText":REASONING,
                "reasoningOpaque":"HIDDEN_REASONING_BYTES"
            }),
        ),
        event(
            "assistant.message",
            "duplicate-thinking",
            json!({
                "messageId":"duplicate-thinking", "apiCallId":"shared-api", "content":"",
                "reasoningText":REASONING
            }),
        ),
        child,
        event(
            "assistant.message",
            "other-api",
            json!({
                "messageId":"other-answer", "apiCallId":"different-api", "content":"Another API answer",
                "reasoningText":REASONING
            }),
        ),
        event(
            "assistant.message",
            "tool-request",
            json!({
                "messageId":"tool-request", "apiCallId":"tool-api", "content":"",
                "reasoningText":"Read the file to verify.",
                "toolRequests":[{"toolCallId":"read-1", "name":"read_file", "arguments":arguments()}]
            }),
        ),
        event(
            "tool.execution_start",
            "tool-start",
            json!({
                "toolCallId":"read-1", "toolName":"read_file", "arguments":arguments()
            }),
        ),
        event(
            "tool.execution_complete",
            "tool-result",
            json!({
                "toolCallId":"read-1", "success":true,
                "result":{"content":"Short output", "detailedContent":full_result()}
            }),
        ),
        event(
            "assistant.message",
            "tail-answer",
            json!({"messageId":"tail-answer", "content":TAIL}),
        ),
        prompt("tail-question", "Final user question"),
    ]
}

fn write_large_source(path: &Path) {
    let mut writer = BufWriter::new(File::create(path).unwrap());
    write_record(&mut writer, &start());
    write_record(&mut writer, &prompt("prompt", "Inspect this long session"));
    let payload = "A".repeat(4 * 1024 * 1024);
    for index in 0..PAYLOAD_COUNT {
        write_attachment(&mut writer, &payload, index);
    }
    for record in tail_records() {
        write_record(&mut writer, &record);
    }
    writer.flush().unwrap();
    assert!(fs::metadata(path).unwrap().len() > 100 * MIB);
}

fn rotate(head: &Path) -> PathBuf {
    let archive = head.with_file_name("events.0.jsonl");
    fs::rename(head, &archive).unwrap();
    let mut replay = prompt("prompt", "Checkpoint copy must not reappear");
    replay["checkpoint"] = true.into();
    write_records(
        head,
        &[
            link("events.0.jsonl"),
            replay,
            event(
                "assistant.message",
                "rotated-tail",
                json!({"content":ROTATED_TAIL}),
            ),
        ],
    );
    archive
}

fn assert_compact(conversation: &NormalizedConversation) {
    for (index, message) in conversation.messages.iter().enumerate() {
        assert_eq!(message.idx, i64::try_from(index).unwrap());
        assert_eq!(message.extra["cass"]["compact_extra"], true);
        assert!(message.extra.pointer("/data/content").is_none());
        assert!(message.extra.pointer("/data/reasoningText").is_none());
        assert!(message.extra.pointer("/data/result").is_none());
        assert!(message.extra.pointer("/data/toolRequests").is_none());
        let extra = serde_json::to_string(&message.extra).unwrap();
        assert!(
            extra.len() < 2048,
            "large raw payload retained: {} bytes",
            extra.len()
        );
        assert!(!extra.contains("HIDDEN_"));
        assert!(!extra.contains("AAAAAAAA"));
        assert!(!message.content.contains("HIDDEN_"));
        assert!(!message.content.contains("AAAAAAAA"));
    }
}

fn assert_large_history(conversation: &NormalizedConversation, head: &Path, rotated: bool) {
    assert_eq!(conversation.agent_slug, "copilot_cli");
    assert_eq!(conversation.external_id.as_deref(), Some(OWNER));
    assert_eq!(conversation.source_path, head);
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/local/project"))
    );
    assert_eq!(
        conversation.title.as_deref(),
        Some("Inspect this long session")
    );
    assert_eq!(
        conversation.messages.len(),
        PAYLOAD_COUNT + 9 + usize::from(rotated)
    );
    assert_eq!(
        conversation.messages[0].content,
        "Inspect this long session"
    );
    for index in 0..PAYLOAD_COUNT {
        let message = &conversation.messages[index + 1];
        assert_eq!(message.extra["id"], format!("attachment-{index}"));
        assert_eq!(message.role, "user");
        assert_eq!(message.content, attachment_text(index));
        assert_eq!(message.extra["data"]["attachments"], descriptors(index));
    }
    let tail = &conversation.messages[PAYLOAD_COUNT + 1..];
    assert_eq!(tail[0].extra["id"], "timeline");
    assert_eq!(tail[0].content, REASONING);
    assert_eq!(tail[1].extra["id"], "answer");
    assert!(tail[1].extra.get("agentId").is_none());
    assert_eq!(tail[1].content, full_answer());
    assert_eq!(tail[1].extra["data"]["apiCallId"], "shared-api");
    assert_eq!(tail[2].extra["id"], "answer");
    assert_eq!(tail[2].extra["agentId"], "child");
    assert_eq!(
        tail[2].content,
        format!("[Thinking] {REASONING}\nChild answer")
    );
    assert_eq!(
        tail[3].content,
        format!("[Thinking] {REASONING}\nAnother API answer")
    );
    let tool = &tail[4];
    assert_eq!(
        tool.content,
        "[Thinking] Read the file to verify.\n[Tool: read_file]"
    );
    assert_eq!(tool.invocations.len(), 1);
    assert_eq!(tool.invocations[0].call_id.as_deref(), Some("read-1"));
    assert_eq!(tool.invocations[0].arguments, Some(arguments()));
    let result = &tail[5];
    assert_eq!(result.role, "tool");
    assert_eq!(result.author.as_deref(), Some("read_file"));
    assert_eq!(result.content, full_result());
    assert_eq!(result.extra["data"]["toolCallId"], "read-1");
    assert_eq!(result.extra["data"]["success"], true);
    assert_eq!(
        result.extra["cass"]["referenced_tool_call_ids"],
        json!(["read-1"])
    );
    assert!(result.invocations.is_empty());
    assert_eq!(tail[6].content, TAIL);
    assert_eq!(tail[7].content, "Final user question");
    if rotated {
        assert_eq!(tail[8].content, ROTATED_TAIL);
    }
    let usage = extract_tokens_for_agent(
        "copilot_cli",
        &tail[1].extra,
        &tail[1].content,
        &tail[1].role,
    );
    assert_eq!(usage.model_name.as_deref(), Some("gpt-5"));
    let calls: u32 = conversation
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent(
                "copilot_cli",
                &message.extra,
                &message.content,
                &message.role,
            )
            .tool_call_count
        })
        .sum();
    assert_eq!(calls, 1);
    assert_compact(conversation);
}

#[test]
fn large_unrotated_and_linked_histories_preserve_tail_tools_reasoning_and_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path(), "directory-fallback");
    let head = dir.join("events.jsonl");
    write_large_source(&head);
    let connector = CopilotCliConnector::new();
    let (ctx, ticks) = progress_context(&dir);
    let before = fs::metadata(&head).unwrap();
    let original = connector.scan(&ctx).unwrap();
    assert_eq!(original.len(), 1);
    assert_large_history(&original[0], &head, false);
    assert!(
        ticks.load(Ordering::SeqCst) > 1,
        "large reads must report progress"
    );
    assert_eq!(
        fs::metadata(&head).unwrap().modified().unwrap(),
        before.modified().unwrap()
    );

    let archive = rotate(&head);
    ticks.store(0, Ordering::SeqCst);
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 2);
    assert_eq!(discovered[0].source_path, head);
    assert_eq!(discovered[0].role, DiscoveredSourceRole::PrimarySessionLog);
    assert_eq!(discovered[1].source_path, archive);
    assert_eq!(discovered[1].role, DiscoveredSourceRole::MetadataSidecar);
    assert!(discovered[1].required_for_reconstruction);
    assert_eq!(discovered[1].size_bytes, Some(before.len()));
    assert_eq!(discovered[0].origin, ctx.scan_roots[0].origin);
    let mut histories = Vec::new();
    let mut receipts = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt: &SourceCompletion| {
                    receipts.push(receipt.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                histories.push(conversation);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(histories.len(), 1);
    assert_large_history(&histories[0], &head, true);
    assert_eq!(
        serde_json::to_value(&histories[0].messages[..original[0].messages.len()]).unwrap(),
        serde_json::to_value(&original[0].messages).unwrap()
    );
    assert!(ticks.load(Ordering::SeqCst) > 1);
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].source, discovered[0]);
    assert_eq!(receipts[0].required_sidecars, discovered[1..]);
    assert_eq!(receipts[0].conversations_emitted, 1);
    assert_eq!(fs::metadata(&archive).unwrap().len(), before.len());
    assert_eq!(
        fs::metadata(&archive).unwrap().modified().unwrap(),
        before.modified().unwrap()
    );
}

#[test]
fn compact_extras_use_aggregate_chain_size_even_when_each_segment_is_small() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path(), "aggregate");
    let paths = [
        dir.join("events.0.jsonl"),
        dir.join("events.1.jsonl"),
        dir.join("events.jsonl"),
    ];
    let payload = "A".repeat(4 * 1024 * 1024);
    let mut total = 0;
    for (segment, path) in paths.iter().enumerate() {
        let mut writer = BufWriter::new(File::create(path).unwrap());
        write_record(
            &mut writer,
            &match segment {
                0 => start(),
                1 => link("events.0.jsonl"),
                _ => link("events.1.jsonl"),
            },
        );
        for offset in 0..3 {
            write_attachment(&mut writer, &payload, segment * 3 + offset);
        }
        writer.flush().unwrap();
        let size = fs::metadata(path).unwrap().len();
        assert!(size < 32 * MIB);
        total += size;
    }
    assert!(total > 32 * MIB);
    let conversations = CopilotCliConnector::new().scan(&context(&dir)).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].messages.len(), 9);
    for (index, message) in conversations[0].messages.iter().enumerate() {
        assert_eq!(message.content, attachment_text(index));
        assert_eq!(message.extra["data"]["attachments"], descriptors(index));
    }
    assert_compact(&conversations[0]);
}

fn write_healthy(root: &Path) -> (PathBuf, Value) {
    let head = session(root, "z-healthy").join("events.jsonl");
    let original = prompt("healthy-prompt", "Healthy sibling keeps raw extras");
    write_records(&head, &[start(), original.clone()]);
    (head, original)
}

#[test]
fn malformed_linked_records_never_emit_partial_history_or_receipts() {
    for corruption in ["json", "utf8", "oversized"] {
        let temp = tempfile::tempdir().unwrap();
        let dir = session(temp.path(), "a-failed");
        let archive = dir.join("events.0.jsonl");
        let head = dir.join("events.jsonl");
        write_records(
            &archive,
            &[start(), prompt("prefix", "Do not emit partial history")],
        );
        let mut file = OpenOptions::new().append(true).open(&archive).unwrap();
        match corruption {
            "json" => file
                .write_all(b"{\"type\":\"user.message\",\"data\":\n")
                .unwrap(),
            "utf8" => file.write_all(b"\xff\n").unwrap(),
            _ => file
                .set_len(file.metadata().unwrap().len() + 100 * MIB + 1)
                .unwrap(),
        }
        drop(file);
        write_records(
            &head,
            &[
                link("events.0.jsonl"),
                prompt("tail", "Uncommitted partial tail"),
            ],
        );
        let (healthy, original) = write_healthy(temp.path());
        let mut delivered = Vec::new();
        let mut receipts = Vec::new();
        let error = CopilotCliConnector::new()
            .scan_with_source_boundaries(
                &context(temp.path()),
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt| {
                        receipts.push(receipt.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    delivered.push(conversation);
                    Ok(())
                },
            )
            .unwrap_err();
        if corruption == "json" {
            assert!(format!("{error:#}").contains("invalid journal record"));
        } else {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
        if corruption == "oversized" {
            assert!(format!("{error:#}").contains("JSONL line"));
        }
        assert_eq!(delivered.len(), 1, "{corruption}");
        assert_eq!(delivered[0].source_path, healthy);
        assert_eq!(delivered[0].messages.len(), 1);
        assert_eq!(delivered[0].messages[0].extra, original);
        assert!(delivered[0].messages[0].extra.get("cass").is_none());
        assert_eq!(receipts, [healthy]);
    }
}

#[test]
fn callback_mutation_of_large_predecessor_fences_its_receipt_and_keeps_healthy_siblings() {
    let temp = tempfile::tempdir().unwrap();
    let dir = session(temp.path(), "a-large");
    let head = dir.join("events.jsonl");
    write_large_source(&head);
    let archive = rotate(&head);
    let (healthy, original) = write_healthy(temp.path());
    let (ctx, ticks) = progress_context(temp.path());
    let mut delivered = Vec::new();
    let mut receipts = Vec::new();
    let error = CopilotCliConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    receipts.push(receipt.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |conversation| {
                if conversation.source_path == head {
                    assert_large_history(&conversation, &head, true);
                    assert!(ticks.load(Ordering::SeqCst) > 1);
                    OpenOptions::new()
                        .append(true)
                        .open(&archive)?
                        .write_all(b"\n")?;
                } else {
                    assert_eq!(conversation.messages[0].extra, original);
                }
                delivered.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    assert_eq!(delivered, [head, healthy.clone()]);
    assert_eq!(receipts, [healthy]);
}
