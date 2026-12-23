//! MiniMax Code 0.8.3 canonical message and genuine-prompt projection.
#![cfg(feature = "connectors")]

use franken_agent_detection::token_extraction::{TokenDataSource, extract_tokens_for_agent};
use franken_agent_detection::{Connector, McodeConnector, ScanContext, ScanRoot};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const ID: &str = "mvs_00000000000000000000000000000001";

fn transcript(root: &Path, records: &[Value]) -> PathBuf {
    let dir = root
        .join("v2/sessions/2026/12/04")
        .join("08-52-31-674-session_bXZzXzAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAx");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("manifest.json"), json!({
        "schemaVersion":1, "source":"local-runtime", "layout":"v2-final-dated-session", "sessionId":ID
    }).to_string()).unwrap();
    let path = dir.join("messages.jsonl");
    fs::write(
        &path,
        records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    path
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.join("index"),
        vec![ScanRoot::local(root.to_owned())],
        None,
    )
}

fn record(id: &str, message: Value) -> Value {
    json!({"turn_id":"turn1","message_id":id,"message":message,
        "history_artifact":{"private":"SENTINEL_ARTIFACT"},
        "turn_config":{"system_prompt":"SENTINEL_SYSTEM","tools":["SENTINEL_DECLARATION"]}})
}

#[test]
fn native_calls_results_usage_and_compaction_survive_without_raw_context() {
    let home = TempDir::new().unwrap();
    transcript(
        home.path(),
        &[
            record(
                "q",
                json!({"role":"user","content":"Investigate","timestamp":1767225600000_i64}),
            ),
            record(
                "hidden",
                json!({"role":"custom","content":"SENTINEL_REMINDER","display":true}),
            ),
            record(
                "answer",
                json!({"role":"assistant","responseId":"r1","model":"MiniMax-M2.7",
            "api":"anthropic-messages","provider":"minimax","stopReason":"toolUse",
            "content":[{"type":"thinking","thinking":"Inspect the file","thinkingSignature":"SENTINEL_SIGNATURE"},
                {"type":"text","text":"Opening it now."},
                {"type":"toolCall","id":"c1","name":"Read","arguments":{"file_path":"main.rs"}}],
            "usage":{"input":120,"output":45,"cacheRead":6,"cacheWrite":0,"totalTokens":171,
                "cost":{"total":0.24,"private":"SENTINEL_COST"},"private":"SENTINEL_USAGE"}}),
            ),
            record(
                "result",
                json!({"role":"toolResult","toolName":"Read","toolCallId":"c1","isError":false,
            "content":[{"type":"text","text":"fn main() {}"},{"type":"image","data":"SENTINEL_IMAGE"}],
            "details":{"debug":"SENTINEL_DEBUG"}}),
            ),
            record(
                "summary",
                json!({"role":"compactionSummary","summary":"Reviewed main.rs","tokensBefore":43}),
            ),
            record(
                "billed",
                json!({"role":"assistant","content":[],"usage":{"input":9}}),
            ),
            record(
                "err",
                json!({"role":"assistant","content":[],"stopReason":"error","errorMessage":"request timed out"}),
            ),
            record(
                "bin",
                json!({"role":"toolResult","toolName":"Screenshot","toolCallId":"c2",
            "content":[{"type":"image","data":"SENTINEL_TOOL_IMAGE"}]}),
            ),
        ],
    );
    let conversations = McodeConnector::new().scan(&context(home.path())).unwrap();
    assert_eq!(conversations.len(), 1);
    let rows = &conversations[0].messages;
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[0].created_at, Some(1_767_225_600_000));
    assert_eq!(
        rows[1].content,
        "[Thinking] Inspect the file\nOpening it now.\n[Tool: Read]"
    );
    let call = &rows[1].invocations[0];
    assert_eq!(call.name, "Read");
    assert_eq!(call.call_id.as_deref(), Some("c1"));
    assert_eq!(call.arguments.as_ref().unwrap()["file_path"], "main.rs");
    assert_eq!(rows[1].extra["turn_id"], "turn1");
    assert_eq!(rows[1].extra["message_id"], "answer");
    assert_eq!(rows[1].extra["message"]["usage"]["cost"]["total"], 0.24);
    let usage = extract_tokens_for_agent("mcode", &rows[1].extra, &rows[1].content, &rows[1].role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.model_name.as_deref(), Some("MiniMax-M2.7"));
    assert_eq!(usage.provider.as_deref(), Some("minimax"));
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens
        ),
        (Some(120), Some(45), Some(6), Some(0))
    );
    assert_eq!(usage.tool_call_count, 1);
    assert_eq!(rows[2].role, "tool");
    assert_eq!(rows[2].extra["message"]["toolCallId"], "c1");
    assert_eq!(rows[2].content, "fn main() {}");
    assert_eq!(rows[3].role, "system");
    assert!(rows[3].content.contains("Reviewed main.rs"));
    assert_eq!(rows[4].extra["message"]["usage"]["input"], 9);
    assert!(rows[5].content.contains("request timed out"));
    assert!(rows[6].content.contains("Screenshot"));
    assert!(rows.iter().enumerate().all(|(i, m)| m.idx == i as i64));
    assert!(
        !serde_json::to_string(&conversations)
            .unwrap()
            .contains("SENTINEL")
    );
}

#[test]
fn genuine_queries_and_utf16_ranges_exclude_runtime_context_even_when_malformed() {
    let home = TempDir::new().unwrap();
    transcript(
        home.path(),
        &[
            record(
                "hidden",
                json!({"role":"user","archonCompaction":{"schemaVersion":1},"content":"INTERNAL"}),
            ),
            record(
                "range",
                json!({"role":"user","content":[{"type":"text","text":"🔧INTERNAL\n📁Fix it!\nINTERNAL"}],
            "canonicalTextRange":{"startOffset":11,"endOffset":20},"hostMetadata":{"hidden":"INTERNAL"}}),
            ),
            record(
                "direct",
                json!({"role":"user","genuineUserQueryText":"Actual user question",
            "canonicalTextRange":{"startOffset":0,"endOffset":0},"content":"INTERNAL"}),
            ),
            record(
                "bad",
                json!({"role":"user","content":"🔧INTERNAL","canonicalTextRange":{"startOffset":1,"endOffset":9}}),
            ),
            record(
                "bad2",
                json!({"role":"user","content":"INTERNAL","genuineUserQueryText":false}),
            ),
            record(
                "bad3",
                json!({"role":"user","content":"INTERNAL","canonicalTextRange":{"startOffset":0,"endOffset":25}}),
            ),
            record(
                "bad4",
                json!({"role":"user","content":"INTERNAL","genuineUserQueryText":""}),
            ),
            record(
                "blocks",
                json!({"role":"user","content":[{"type":"text","text":"One"},{"type":"text","text":"Two"}]}),
            ),
        ],
    );
    let conversations = McodeConnector::new().scan(&context(home.path())).unwrap();
    let rows = &conversations[0].messages;
    assert_eq!(conversations[0].title.as_deref(), Some("📁Fix it!"));
    assert_eq!(
        rows.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
        ["📁Fix it!", "Actual user question", "One\nTwo"]
    );
    assert!(!serde_json::to_string(rows).unwrap().contains("INTERNAL"));
}

#[test]
fn legacy_prompts_strip_native_host_tags_and_omit_scheduled_reports() {
    let home = TempDir::new().unwrap();
    transcript(
        home.path(),
        &[
            record(
                "cron",
                json!({"role":"user","content":"[System CronTask 1] INTERNAL"}),
            ),
            record(
                "report",
                json!({"role":"user","content":"  [Cron Report - nightly] INTERNAL"}),
            ),
            record(
                "prompt",
                json!({"role":"user",
            "content":"<SYSTEM-REMINDER mode='x'>INTERNAL</system-reminder>\nAsk <code>here</code><background-task-finished id='x'/>"}),
            ),
            record(
                "literal",
                json!({"role":"user","content":"raw",
            "genuineUserQueryText":"<system-reminder>my literal example</system-reminder>"}),
            ),
        ],
    );
    let conversations = McodeConnector::new().scan(&context(home.path())).unwrap();
    let rows = &conversations[0].messages;
    assert_eq!(
        rows.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
        [
            "Ask <code>here</code>",
            "<system-reminder>my literal example</system-reminder>"
        ]
    );
    assert!(!serde_json::to_string(rows).unwrap().contains("INTERNAL"));
}

#[test]
fn a_torn_or_non_utf8_record_never_delivers_a_partial_transcript() {
    let home = TempDir::new().unwrap();
    let path = transcript(
        home.path(),
        &[record(
            "ok",
            json!({"role":"user","content":"complete prefix"}),
        )],
    );
    let valid = fs::read(&path).unwrap();
    for tail in [&b"\n{\"message_id\":"[..], &b"\n\xff"[..]] {
        let mut bytes = valid.clone();
        bytes.extend_from_slice(tail);
        fs::write(&path, bytes).unwrap();
        let mut delivered = 0;
        let result = McodeConnector::new().scan_with_callback(&context(home.path()), &mut |_| {
            delivered += 1;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(delivered, 0);
    }
}
