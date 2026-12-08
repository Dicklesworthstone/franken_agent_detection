//! Gemini CLI JSONL replay must emit the final history, not append-log versions.
//!
//! Fixtures follow google-gemini/gemini-cli at
//! 9b6e0265d16bbd29ca51e33c9e0c01dc4cec5e83, specifically
//! packages/core/src/services/chatRecordingService.ts and chatRecordingTypes.ts.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;

use franken_agent_detection::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, GeminiConnector, NormalizedConversation,
    Origin, Platform, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const COMPACT_THRESHOLD: u64 = 32 * 1024 * 1024;

struct Fixture {
    _root: TempDir,
    path: PathBuf,
    ctx: ScanContext,
    prefix: Vec<u8>,
    size: u64,
}

fn header() -> Value {
    // Current Gemini headers need not have `kind`; subagent headers share
    // the same schema and replay controls as the main conversation.
    json!({
        "sessionId": "replay-session", "projectHash": "replay-project",
        "startTime": "2026-10-09T10:00:00Z",
        "lastUpdated": "2026-10-09T10:00:10Z",
    })
}

fn message(id: &str, kind: &str, content: &str) -> Value {
    json!({
        "id": id, "type": kind, "content": content,
        "timestamp": "2026-10-09T10:00:01Z",
    })
}

fn encode(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        writeln!(bytes, "{record}").unwrap();
    }
    bytes
}

const fn padding() -> [u8; 8192] {
    let mut bytes = [b' '; 8192];
    bytes[8191] = b'\n';
    bytes
}

impl Fixture {
    fn new(records: &[Value]) -> Self {
        Self::from_bytes(encode(records), None)
    }

    fn legacy(messages: &[Value]) -> Self {
        let mut session = header();
        session["messages"] = json!(messages);
        Self::from_bytes_with_extension(serde_json::to_vec(&session).unwrap(), None, "json")
    }

    fn from_bytes(prefix: Vec<u8>, size: Option<u64>) -> Self {
        Self::from_bytes_with_extension(prefix, size, "jsonl")
    }

    fn from_bytes_with_extension(prefix: Vec<u8>, size: Option<u64>, extension: &str) -> Self {
        let root = TempDir::new().unwrap();
        let path = root
            .path()
            .join("project/chats/session-replay")
            .with_extension(extension);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let size = size.unwrap_or_else(|| u64::try_from(prefix.len()).unwrap());
        let mut remaining = usize::try_from(size).unwrap() - prefix.len();
        let mut writer = BufWriter::new(fs::File::create(&path).unwrap());
        writer.write_all(&prefix).unwrap();
        // Actual file length selects compaction without allocating a giant
        // metadata value or an unbounded physical line.
        let pad = padding();
        while remaining > 0 {
            let len = remaining.min(pad.len());
            writer.write_all(&pad[..len]).unwrap();
            remaining -= len;
        }
        writer.flush().unwrap();
        let scan_root = ScanRoot::remote(
            path.clone(),
            Origin::remote_with_host("gemini-replay-source", "fixture-host"),
            Some(Platform::Linux),
        );
        let ctx =
            ScanContext::with_roots(root.path().join("unrelated-data"), vec![scan_root], None);
        Self {
            _root: root,
            path,
            ctx,
            prefix,
            size,
        }
    }

    fn assert_unchanged(&self, before: &fs::Metadata) {
        let after = fs::metadata(&self.path).unwrap();
        assert_eq!(after.len(), before.len());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert_eq!(
            after.permissions().readonly(),
            before.permissions().readonly()
        );
        let mut reader = BufReader::new(fs::File::open(&self.path).unwrap());
        let mut actual_prefix = vec![0; self.prefix.len()];
        reader.read_exact(&mut actual_prefix).unwrap();
        assert_eq!(actual_prefix, self.prefix);
        let pad = padding();
        let mut buffer = [0; 8192];
        let mut remaining = usize::try_from(self.size).unwrap() - self.prefix.len();
        while remaining > 0 {
            let len = remaining.min(buffer.len());
            reader.read_exact(&mut buffer[..len]).unwrap();
            assert_eq!(&buffer[..len], &pad[..len]);
            remaining -= len;
        }
        assert_eq!(reader.read(&mut buffer).unwrap(), 0);
    }

    fn scan_all_routes(&self) -> NormalizedConversation {
        let before = fs::metadata(&self.path).unwrap();
        let connector = GeminiConnector::new();
        let discovered = connector.discover_source_files(&self.ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        let source = &discovered[0];
        assert_eq!(source.provider_slug, "gemini");
        assert_eq!(source.role, DiscoveredSourceRole::PrimarySessionLog);
        assert_eq!(source.source_path, self.path);
        assert_eq!(source.scan_root, self.path);
        assert_eq!(source.origin, self.ctx.scan_roots[0].origin);
        assert_eq!(source.platform, Some(Platform::Linux));
        assert_eq!(source.size_bytes, Some(self.size));
        assert!(source.required_for_reconstruction);

        let collected = connector.scan(&self.ctx).unwrap();
        assert_eq!(collected.len(), 1);
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&self.ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            serde_json::to_value(&streamed).unwrap(),
            serde_json::to_value(&collected).unwrap(),
        );
        let mut visited = Vec::new();
        let mut completed = Vec::new();
        let mut bounded = Vec::new();
        {
            let mut should_scan = |source: &DiscoveredSourceFile| {
                visited.push(source.clone());
                true
            };
            let mut complete = |completion: &SourceCompletion| {
                assert_eq!(completion.conversations_emitted, 1);
                assert!(completion.required_sidecars.is_empty());
                completed.push(completion.source.clone());
                Ok(())
            };
            connector
                .scan_with_source_boundaries(
                    &self.ctx,
                    &mut SourceScanHooks {
                        should_scan_source: Some(&mut should_scan),
                        on_source_complete: Some(&mut complete),
                    },
                    &mut |conversation| {
                        bounded.push(conversation);
                        Ok(())
                    },
                )
                .unwrap();
        }
        assert_eq!(visited, discovered);
        assert_eq!(completed, discovered);
        assert_eq!(
            serde_json::to_value(&bounded).unwrap(),
            serde_json::to_value(&collected).unwrap(),
        );
        let conversation = collected.into_iter().next().unwrap();
        assert_eq!(conversation.agent_slug, "gemini");
        assert_eq!(conversation.external_id.as_deref(), Some("replay-session"));
        assert_eq!(conversation.metadata["project_hash"], "replay-project");
        assert_eq!(conversation.source_path, self.path);
        for (index, message) in conversation.messages.iter().enumerate() {
            assert_eq!(message.idx, i64::try_from(index).unwrap());
        }
        self.assert_unchanged(&before);
        conversation
    }
}

fn ids(conversation: &NormalizedConversation) -> Vec<&str> {
    conversation
        .messages
        .iter()
        .map(|message| message.extra["id"].as_str().unwrap())
        .collect()
}

#[test]
fn visible_user_prompts_survive_expansion_multimodal_parts_and_replay() {
    // Gemini CLI at 8ba1fdb, useSessionBrowser.test.ts: the user sees
    // displayContent while the model receives the expanded content.
    let prompts = [
        json!({
            "id": "prompt", "type": "user", "content": [{"text": "expanded file body"}],
            "displayContent": [{"text": "Review @design.md"}, "and explain it"],
        }),
        json!({
            "id": "attachment", "type": "user",
            "content": [{"inlineData": {"data": "encoded data"}}],
            "displayContent": {"text": "Describe this attachment"},
        }),
        json!({
            "id": "fallback", "type": "user", "content": {"text": "Fallback question"},
            "displayContent": [{"inlineData": {"data": "encoded data"}}],
        }),
        json!({
            "id": "reply", "type": "gemini", "content": {"text": "Visible answer"},
            "displayContent": "Not a user prompt",
        }),
    ];
    let mut records = vec![header()];
    records.extend(prompts.iter().cloned());
    records.push(json!({"$patch": {"id": "prompt", "content": "updated model context"}}));
    for fixture in [Fixture::new(&records), Fixture::legacy(&prompts)] {
        let conversation = fixture.scan_all_routes();
        assert_eq!(conversation.title.as_deref(), Some("Review @design.md"));
        let texts: Vec<_> = conversation
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "Review @design.md\nand explain it",
                "Describe this attachment",
                "Fallback question",
                "Visible answer",
            ]
        );
    }
}

#[test]
fn main_session_uses_recorded_workspace_before_paths_mentioned_in_chat() {
    let prompt = message(
        "prompt",
        "user",
        "Review the log: Working directory: /other/project",
    );
    let dirs = json!(["/projects/primary", "/projects/additional"]);
    let mut legacy = header();
    legacy["directories"] = dirs.clone();
    legacy["messages"] = json!([prompt]);
    let records = [header(), prompt, json!({"$set": {"directories": dirs}})];

    for fixture in [
        Fixture::new(&records),
        Fixture::from_bytes_with_extension(serde_json::to_vec(&legacy).unwrap(), None, "json"),
    ] {
        let conversation = fixture.scan_all_routes();
        assert_eq!(
            conversation.workspace,
            Some(PathBuf::from("/projects/primary"))
        );
        assert_eq!(conversation.metadata["directories"], dirs);
    }
}

#[test]
fn repeated_message_ids_replace_in_place_without_merging_distinct_replies() {
    let mut draft = message("reply", "gemini", "Draft answer");
    draft["tokens"] = json!({"input": 100, "output": 3, "total": 103});
    draft["obsolete"] = json!("must not survive full replacement");
    let mut final_reply = message("reply", "gemini", "Final answer");
    final_reply["model"] = json!("gemini-2.5-pro");
    final_reply["tokens"] = json!({"input": 100, "output": 8, "total": 108});
    let mut distinct_reply = final_reply.clone();
    distinct_reply["id"] = json!("distinct-reply");
    let fixture = Fixture::new(&[
        header(),
        message("prompt", "user", "Initial question"),
        draft,
        message("follow-up", "user", "Follow-up question"),
        final_reply.clone(),
        distinct_reply,
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(
        ids(&conversation),
        ["prompt", "reply", "follow-up", "distinct-reply"]
    );
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(conversation.messages[1].content, "Final answer");
    assert_eq!(conversation.messages[1].extra, final_reply);
    assert_eq!(conversation.messages[3].content, "Final answer");
    let total: i64 = conversation
        .messages
        .iter()
        .filter_map(|message| {
            message
                .extra
                .pointer("/tokens/total")
                .and_then(Value::as_i64)
        })
        .sum();
    assert_eq!(total, 216, "one final usage record for each distinct reply");
}

#[test]
fn content_and_tool_result_patches_preserve_unpatched_message_fields() {
    let mut reply = message("reply", "gemini", "");
    reply["model"] = json!("gemini-2.5-pro");
    reply["tokens"] = json!({"input": 20, "output": 5, "total": 25});
    reply["toolCalls"] = json!([
        {"id": "call-one", "name": "read_file", "args": {"path": "src/lib.rs"},
         "status": "success", "timestamp": "2026-10-09T10:00:02Z", "result": "before"},
        {"id": "call-two", "name": "list_directory", "args": {"path": "src"},
         "status": "success", "timestamp": "2026-10-09T10:00:03Z", "result": "before"},
    ]);
    let fixture = Fixture::new(&[
        header(),
        message("prompt", "user", "Original question"),
        reply.clone(),
        json!({"$patch": {
            "id": "reply", "content": [{"text": "Patched answer"}],
            "type": "user", "model": "ignored-model", "tokens": {"total": 999},
            "toolCalls": [
                {"id": "call-one", "result": [{"text": "updated tool result"}],
                 "name": "ignored-name", "args": {"path": "ignored"}, "status": "error"},
                {"id": "missing-call", "result": "must not create a new tool"}
            ]
        }}),
        json!({"$patch": {"updates": [
            {"id": "prompt", "content": "Revised question", "type": "gemini"},
            {"id": "reply", "toolCalls": [{"id": "call-two", "result": null}]},
            {"id": "missing-message", "content": "must not create a new message"}
        ]}}),
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["prompt", "reply"]);
    assert_eq!(conversation.title.as_deref(), Some("Revised question"));
    assert_eq!(conversation.messages[0].role, "user");
    assert_eq!(conversation.messages[1].role, "assistant");
    assert_eq!(
        conversation.messages[1].content,
        "Patched answer\n[Tool: read_file]\n[Tool result: read_file] updated tool result\n[Tool: list_directory]",
    );
    reply["content"] = json!([{"text": "Patched answer"}]);
    reply["toolCalls"][0]["result"] = json!([{"text": "updated tool result"}]);
    reply["toolCalls"][1]["result"] = Value::Null;
    assert_eq!(conversation.messages[1].extra, reply);
}

#[test]
fn batch_patches_remove_and_reorder_surviving_messages_before_reinsertion() {
    let fixture = Fixture::new(&[
        header(),
        message("a", "user", "First question"),
        message("b", "gemini", "Obsolete second message"),
        message("c", "info", "Information remains"),
        message("d", "user", "Fourth question"),
        message("e", "gemini", "Last reply"),
        json!({"$patch": {
            "id": "a", "content": "Single update runs first",
            "updates": [{"id": "a", "content": "Batch update runs second"}],
            "removeIds": ["b", "missing", null, 7],
            "orderIds": ["e", "a", "e", "missing", false]
        }}),
        message("b", "gemini", "Reinserted at the end"),
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["c", "d", "e", "a", "b"]);
    assert_eq!(conversation.messages[0].role, "system");
    assert_eq!(conversation.messages[3].content, "Batch update runs second");
    assert_eq!(conversation.messages[4].content, "Reinserted at the end");
    assert_eq!(conversation.title.as_deref(), Some("Fourth question"));
}

#[test]
fn rewinds_remove_the_target_inclusively_and_unknown_targets_reset_history() {
    for target in ["rewound-question", "unknown-target"] {
        let fixture = Fixture::new(&[
            header(),
            message("retained-question", "user", "Retained question"),
            message("retained-reply", "gemini", "Retained reply"),
            message("rewound-question", "user", "Discarded question"),
            message("discarded-reply", "gemini", "Discarded reply"),
            json!({"$rewindTo": target}),
            message("replacement", "user", "Replacement question"),
        ]);
        let conversation = fixture.scan_all_routes();
        let expected = if target == "unknown-target" {
            vec!["replacement"]
        } else {
            vec!["retained-question", "retained-reply", "replacement"]
        };
        assert_eq!(ids(&conversation), expected);
        assert!(
            conversation
                .messages
                .iter()
                .all(|message| !message.content.contains("Discarded"))
        );
    }
}

#[test]
fn partial_headers_upsert_messages_without_erasing_prior_history() {
    let fixture = Fixture::new(&[
        header(),
        message("prompt", "user", "Original question"),
        message("reply", "gemini", "Retained reply"),
        json!({
            "sessionId": "replay-session", "projectHash": "replay-project",
            "kind": "subagent", "messages": [
                message("prompt", "user", "Updated question"),
                message("later", "gemini", "Additional reply")
            ]
        }),
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["prompt", "reply", "later"]);
    assert_eq!(conversation.messages[0].content, "Updated question");
    assert_eq!(conversation.messages[1].content, "Retained reply");
}

#[test]
fn legacy_set_checkpoints_replace_history_and_accept_later_message_updates() {
    let fixture = Fixture::new(&[
        header(),
        message("obsolete", "user", "Discarded by checkpoint"),
        json!({"$set": {"messages": [
            message("checkpoint-question", "user", "First checkpoint version"),
            message("checkpoint-question", "user", "Final checkpoint question"),
            message("checkpoint-reply", "gemini", "Checkpoint reply")
        ]}}),
        json!({"$set": {"lastUpdated": "2026-10-09T10:00:20Z"}}),
        json!({"$patch": {"id": "checkpoint-reply", "content": "Patched checkpoint reply"}}),
        message("later", "user", "After checkpoint"),
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(
        ids(&conversation),
        ["checkpoint-question", "checkpoint-reply", "later"]
    );
    assert_eq!(
        conversation.messages[0].content,
        "Final checkpoint question"
    );
    assert_eq!(conversation.messages[1].content, "Patched checkpoint reply");
    assert_eq!(conversation.ended_at, Some(1_791_540_020_000));
}

#[test]
fn snapshot_and_header_messages_ignore_patch_records_and_keep_idless_history() {
    let valid = message("reply", "gemini", "Valid reply");
    for checkpoint in [false, true] {
        let snapshot = json!([
            valid.clone(),
            {"id": "reply", "type": "gemini", "content": "Invalid replacement",
             "$patch": {"content": "Not a message record"}},
            {"id": "reply", "type": "gemini", "content": "Another invalid replacement",
             "$patch": null},
            {"type": "user", "content": "Idless historical question"}
        ]);
        let record = if checkpoint {
            json!({"$set": {"messages": snapshot}})
        } else {
            json!({
                "sessionId": "replay-session", "projectHash": "replay-project",
                "messages": snapshot,
            })
        };
        let fixture = Fixture::new(&[header(), record]);
        let conversation = fixture.scan_all_routes();
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].extra, valid);
        assert_eq!(conversation.messages[0].content, "Valid reply");
        assert_eq!(conversation.messages[1].role, "user");
        assert_eq!(
            conversation.messages[1].content,
            "Idless historical question"
        );
        assert!(conversation.messages[1].extra.get("id").is_none());
    }
}

#[test]
fn malformed_utf8_and_json_lines_do_not_hide_later_replay_controls() {
    let mut bytes = encode(&[
        header(),
        message("prompt", "user", "Original question"),
        message("obsolete", "gemini", "Must be removed after damaged line"),
    ]);
    bytes.extend_from_slice(b"\xff\xfe\n{\"incomplete\":\n[]\n\n");
    bytes.extend_from_slice(&encode(&[
        json!({"$patch": {"id": "prompt", "content": "Recovered question", "removeIds": ["obsolete"]}}),
        message("reply", "gemini", "Recovered reply"),
    ]));
    // A complete final JSON record remains valid without a trailing newline.
    assert_eq!(bytes.pop(), Some(b'\n'));
    let fixture = Fixture::from_bytes(bytes, None);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["prompt", "reply"]);
    assert_eq!(conversation.messages[0].content, "Recovered question");
    assert_eq!(conversation.messages[1].content, "Recovered reply");
}

#[test]
fn replay_stays_correct_across_the_real_metadata_compaction_boundary() {
    let mut final_reply = message("reply", "gemini", "Final answer");
    final_reply["model"] = json!("gemini-2.5-pro");
    final_reply["bulky_provider_payload"] = json!("x".repeat(64 * 1024));
    let records = [
        header(),
        json!({"id": "prompt", "type": "user", "content": "expanded model prompt",
            "displayContent": [{"text": "Final question"}]}),
        message("reply", "gemini", "Obsolete draft"),
        message("obsolete", "user", "Discarded branch"),
        final_reply,
        json!({"$rewindTo": "obsolete"}),
        json!({"$patch": {"id": "reply", "content": "Final patched answer"}}),
    ];
    for size in [
        COMPACT_THRESHOLD - 1,
        COMPACT_THRESHOLD,
        COMPACT_THRESHOLD + 1,
    ] {
        let fixture = Fixture::from_bytes(encode(&records), Some(size));
        let conversation = fixture.scan_all_routes();
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(conversation.messages[0].role, "user");
        assert_eq!(conversation.messages[0].content, "Final question");
        assert_eq!(conversation.messages[1].role, "assistant");
        assert_eq!(conversation.messages[1].content, "Final patched answer");
        assert_eq!(conversation.messages[1].extra["model"], "gemini-2.5-pro");
        if size < COMPACT_THRESHOLD {
            assert_eq!(ids(&conversation), ["prompt", "reply"]);
            assert!(
                conversation.messages[1]
                    .extra
                    .get("bulky_provider_payload")
                    .is_some()
            );
        } else {
            assert!(
                conversation.messages[1]
                    .extra
                    .get("bulky_provider_payload")
                    .is_none()
            );
            assert!(
                serde_json::to_vec(&conversation.messages[1].extra)
                    .unwrap()
                    .len()
                    < 1024
            );
        }
    }
}

#[test]
fn skipped_sources_and_failed_callbacks_never_report_replay_completion() {
    let fixture = Fixture::new(&[header(), message("prompt", "user", "Question")]);
    let before = fs::metadata(&fixture.path).unwrap();
    let connector = GeminiConnector::new();
    for should_read in [false, true] {
        let mut called = 0;
        let mut completed = 0;
        let mut should_scan = |_: &DiscoveredSourceFile| should_read;
        let mut complete = |_: &SourceCompletion| {
            completed += 1;
            Ok(())
        };
        let result = connector.scan_with_source_boundaries(
            &fixture.ctx,
            &mut SourceScanHooks {
                should_scan_source: Some(&mut should_scan),
                on_source_complete: Some(&mut complete),
            },
            &mut |_| {
                called += 1;
                anyhow::bail!("replay consumer cancelled")
            },
        );
        if should_read {
            assert_eq!(result.unwrap_err().to_string(), "replay consumer cancelled");
            assert_eq!(called, 1);
        } else {
            result.unwrap();
            assert_eq!(called, 0);
        }
        assert_eq!(completed, 0);
        fixture.assert_unchanged(&before);
    }
}

#[test]
fn thought_and_tool_only_messages_survive_legacy_json_and_jsonl() {
    let plain = message("plain", "model", "  Plain text stays unchanged.\n");
    let mut thoughts = message("thoughts", "gemini", "");
    thoughts["thoughts"] = json!([
        {"subject": "Plan", "description": "Inspect the parser"},
        {"subject": "", "description": "Check the result"},
        {"subject": "Final note", "description": ""},
    ]);
    let mut tools = message("tools", "gemini", "");
    tools["toolCalls"] = json!([
        {"id": "read-call", "name": "read_file", "args": {"path": "src/lib.rs"},
         "status": "success", "timestamp": "2026-10-09T10:00:02Z",
         "result": {"functionResponse": {"id": "read-call", "name": "read_file",
                    "response": {"output": "File contents"}}}},
        {"name": "run_shell_command", "args": {"command": "cargo check"},
         "status": "success", "timestamp": "2026-10-09T10:00:03Z",
         "result": [{"text": "Command succeeded"}]},
    ]);
    let mut mixed = message("mixed", "gemini", "Final answer.");
    mixed["thoughts"] = json!([{"subject": "Review", "description": "Verify the result"}]);
    mixed["toolCalls"] = json!([
        {"id": "mixed-call", "name": "list_directory", "args": {"path": "src"}}
    ]);
    let messages = [plain, thoughts, tools, mixed];
    for legacy in [true, false] {
        let fixture = if legacy {
            Fixture::legacy(&messages)
        } else {
            let mut records = vec![header()];
            records.extend_from_slice(&messages);
            Fixture::new(&records)
        };
        let conversation = fixture.scan_all_routes();
        assert_eq!(ids(&conversation), ["plain", "thoughts", "tools", "mixed"]);
        assert_eq!(
            conversation.messages[0].content,
            "  Plain text stays unchanged.\n"
        );
        assert_eq!(conversation.messages[0].role, "assistant");
        assert!(conversation.messages[0].invocations.is_empty());
        assert_eq!(
            conversation.messages[1].content,
            "[Thinking] Plan\nInspect the parser\n[Thinking] Check the result\n[Thinking] Final note",
        );
        assert!(conversation.messages[1].invocations.is_empty());
        assert_eq!(
            conversation.messages[2].content,
            "[Tool: read_file]\n[Tool result: read_file] File contents\n[Tool: run_shell_command]\n[Tool result: run_shell_command] Command succeeded",
        );
        let calls = &conversation.messages[2].invocations;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].kind, "tool");
        assert_eq!(calls[0].name, "read_file");
        assert_eq!(calls[0].raw_name, None);
        assert_eq!(calls[0].call_id.as_deref(), Some("read-call"));
        assert_eq!(calls[0].arguments, Some(json!({"path": "src/lib.rs"})));
        assert_eq!(calls[1].name, "run_shell_command");
        assert_eq!(calls[1].call_id, None);
        assert_eq!(calls[1].arguments, Some(json!({"command": "cargo check"})));
        assert_eq!(
            conversation.messages[3].content,
            "[Thinking] Review\nVerify the result\nFinal answer.\n[Tool: list_directory]",
        );
        assert_eq!(conversation.messages[3].invocations.len(), 1);
        for (normalized, raw) in conversation.messages.iter().zip(&messages) {
            assert_eq!(&normalized.extra, raw);
        }
    }
}

#[test]
fn malformed_supplements_and_binary_results_are_not_searchable_text() {
    let mut malformed = message("malformed", "gemini", "");
    malformed["thoughts"] = json!([
        null, 17, {}, {"subject": " ", "description": "\n"},
        {"subject": false, "description": {"text": "must not stringify"}}
    ]);
    malformed["toolCalls"] = json!([
        null, false, {}, {"name": " "}, {"name": 17},
        {"id": "missing-name", "result": "must not invent a call"}
    ]);
    let mut wrong_containers = message("wrong-containers", "gemini", "");
    wrong_containers["thoughts"] = json!({"description": "not a thoughts array"});
    wrong_containers["toolCalls"] = json!("not a calls array");
    let mut user = message("empty-user", "user", "");
    user["thoughts"] = json!([{"description": "not assistant thoughts"}]);
    user["toolCalls"] = json!([{"name": "not_an_assistant_call"}]);
    let mut binary = message("binary-call", "gemini", "");
    binary["toolCalls"] = json!([
        {"id": "binary", "name": "read_file", "args": {"path": "image.png"}, "result": [
            {"inlineData": {"mimeType": "image/png", "data": "BINARY_MARKER"}},
            {"fileData": {"fileUri": "gs://bucket/private-image", "mimeType": "image/png"}},
            {"functionResponse": {"response": {"__binary_injection__": [
                {"inlineData": {"mimeType": "audio/wav", "data": "BINARY_MARKER"}}
            ]}, "parts": [{"inlineData": {"data": "BINARY_MARKER"}}]}}
        ]}
    ]);
    let mut results = message("results", "gemini", "");
    results["toolCalls"] = json!([
        {"id": "textual", "name": "run_shell_command", "args": {}, "result": [
            "Plain result", {"text": "Text part"}, [{"text": "Nested text part"}],
            {"functionResponse": {"response": {
                "output": "Partial output", "error": "Cancelled by the user",
                "__binary_injection__": [{"inlineData": {"data": "BINARY_MARKER"}}]
            }}},
            {"text": null}, {"unknown": {"output": "must not stringify"}},
            {"functionResponse": {"response": {"output": {"text": "must not guess"}}}}
        ]},
        {"id": "failed", "name": "fail_tool", "args": {},
         "result": {"functionResponse": {"response": {"error": "Tool failed"}}}}
    ]);
    let fixture = Fixture::new(&[
        header(),
        message("control", "user", "Valid question"),
        message("empty", "gemini", " \n"),
        malformed,
        wrong_containers,
        user,
        binary,
        results,
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["control", "binary-call", "results"]);
    assert_eq!(conversation.messages[1].content, "[Tool: read_file]");
    assert_eq!(conversation.messages[1].invocations.len(), 1);
    assert_eq!(
        conversation.messages[2].content,
        "[Tool: run_shell_command]\n[Tool result: run_shell_command] Plain result\nText part\nNested text part\nPartial output\n[Error] Cancelled by the user\n[Tool: fail_tool]\n[Tool result: fail_tool] [Error] Tool failed",
    );
    assert_eq!(conversation.messages[2].invocations.len(), 2);
    for message in &conversation.messages {
        assert!(!message.content.contains("BINARY_MARKER"));
        assert!(!message.content.contains("private-image"));
        assert!(!message.content.contains("must not"));
    }
}

#[test]
fn tool_only_message_replacement_and_patch_render_the_final_result_once() {
    let mut draft = message("reply", "gemini", "");
    draft["toolCalls"] = json!([
        {"id": "call", "name": "run_shell_command", "args": {"command": "old command"},
         "result": "obsolete result"}
    ]);
    let mut final_reply = draft.clone();
    final_reply["toolCalls"][0]["args"] = json!({"command": "final command"});
    final_reply["toolCalls"][0]["result"] = json!("intermediate result");
    let fixture = Fixture::new(&[
        header(),
        draft,
        final_reply,
        json!({"$patch": {"id": "reply", "toolCalls": [
            {"id": "call", "name": "must_not_replace_name", "args": {"command": "ignored"},
             "result": {"functionResponse": {"id": "call", "name": "run_shell_command",
                        "response": {"output": "Final masked output", "error": "User cancelled"}}}}
        ]}}),
    ]);
    let conversation = fixture.scan_all_routes();
    assert_eq!(ids(&conversation), ["reply"]);
    let reply = &conversation.messages[0];
    assert_eq!(reply.extra["content"], "");
    assert_eq!(
        reply.content,
        "[Tool: run_shell_command]\n[Tool result: run_shell_command] Final masked output\n[Error] User cancelled",
    );
    assert_eq!(reply.invocations.len(), 1);
    assert_eq!(reply.invocations[0].call_id.as_deref(), Some("call"));
    assert_eq!(reply.invocations[0].name, "run_shell_command");
    assert_eq!(
        reply.invocations[0].arguments,
        Some(json!({"command": "final command"}))
    );
}

#[test]
fn thought_and_tool_normalization_preserve_compaction_memory_contract() {
    let description = "Detailed thought summary. ".repeat(512);
    let output = "Readable tool output. ".repeat(512);
    let arguments = json!({"command": "argument-text ".repeat(512)});
    let plain_text = "Plain content remains intact. ".repeat(1024);
    let mut thoughts = message("thoughts", "gemini", "");
    thoughts["thoughts"] = json!([{"subject": "Plan", "description": description}]);
    let mut tools = message("tools", "gemini", "");
    tools["toolCalls"] = json!([
        {"id": "call", "name": "run_shell_command", "args": arguments,
         "result": [{"functionResponse": {"response": {"output": output,
             "__binary_injection__": [{"inlineData": {"data": "BINARY_MARKER"}}]}}}]}
    ]);
    tools["bulky_provider_payload"] = json!("z".repeat(64 * 1024));
    let mut plain = message("plain", "gemini", &plain_text);
    for record in [&mut thoughts, &mut tools, &mut plain] {
        record["model"] = json!("gemini-2.5-pro");
    }
    let records = [header(), thoughts, tools, plain];
    let expected_thoughts = format!("[Thinking] Plan\n{description}");
    let expected_tool =
        format!("[Tool: run_shell_command]\n[Tool result: run_shell_command] {output}");
    for size in [
        COMPACT_THRESHOLD - 1,
        COMPACT_THRESHOLD,
        COMPACT_THRESHOLD + 1,
    ] {
        let fixture = Fixture::from_bytes(encode(&records), Some(size));
        let conversation = fixture.scan_all_routes();
        assert_eq!(conversation.messages.len(), 3);
        assert_eq!(conversation.messages[0].content, expected_thoughts);
        assert_eq!(conversation.messages[1].content, expected_tool);
        assert_eq!(conversation.messages[2].content, plain_text);
        let calls = &conversation.messages[1].invocations;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "run_shell_command");
        assert_eq!(calls[0].call_id.as_deref(), Some("call"));
        assert_eq!(calls[0].arguments.as_ref(), Some(&arguments));
        for message in &conversation.messages {
            assert_eq!(message.role, "assistant");
            assert_eq!(message.extra["model"], "gemini-2.5-pro");
            assert!(!message.content.contains("BINARY_MARKER"));
            if size >= COMPACT_THRESHOLD {
                let expected = if message.invocations.is_empty() {
                    json!({"model": "gemini-2.5-pro"})
                } else {
                    json!({"model": "gemini-2.5-pro", "cass": {"tool_call_count": 1}})
                };
                assert_eq!(message.extra, expected);
                assert!(serde_json::to_vec(&message.extra).unwrap().len() < 1024);
            }
        }
        if size < COMPACT_THRESHOLD {
            assert_eq!(ids(&conversation), ["thoughts", "tools", "plain"]);
            assert_eq!(conversation.messages[0].extra, records[1]);
            assert_eq!(conversation.messages[1].extra, records[2]);
            assert_eq!(conversation.messages[2].extra, records[3]);
        }
    }
}

#[test]
fn modern_model_parts_preserve_native_calls_and_thoughts_in_order() {
    // convertSessionToClientHistory in gemini-cli 8ba1fdb takes function
    // calls and thoughts from content when present. toolCalls may describe
    // the very same execution as it is updated by the scheduler.
    let only_call = json!({"id": "call-only", "type": "gemini", "content": {
        "functionCall": {"id": "one", "name": "list_directory", "args": {"path": "."}}
    }});
    let mixed = json!({
        "id": "mixed", "type": "gemini",
        "content": [
            {"thought": true, "text": "Inspect the file", "thoughtSignature": "opaque"},
            {"text": "Reading now"},
            {"functionCall": {"name": "read_file", "id": "two", "args": {"path": "current.rs"}}},
            {"text": "Then compare"},
            {"functionCall": {"name": "read_file", "id": "three", "args": {"path": "next.rs"}}}
        ],
        "thoughts": [{"description": "duplicate reasoning"}],
        "toolCalls": [{"id": "two", "name": "read_file", "args": {"path": "old.rs"},
                       "result": {"functionResponse": {"response": {"output": "file contents"}}}}],
    });
    let records = [header(), only_call.clone(), mixed.clone()];
    for fixture in [
        Fixture::legacy(&[only_call, mixed]),
        Fixture::new(&records),
        Fixture::from_bytes(encode(&records), Some(COMPACT_THRESHOLD)),
    ] {
        let conv = fixture.scan_all_routes();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "[Tool: list_directory]");
        let reply = &conv.messages[1];
        assert_eq!(
            reply.content,
            "[Thinking] Inspect the file\nReading now\n[Tool: read_file]\n[Tool result: read_file] file contents\nThen compare\n[Tool: read_file]"
        );
        assert_eq!(reply.invocations.len(), 2);
        assert_eq!(reply.invocations[0].call_id.as_deref(), Some("two"));
        assert_eq!(
            reply.invocations[0].arguments,
            Some(json!({"path": "current.rs"}))
        );
        assert_eq!(reply.invocations[1].call_id.as_deref(), Some("three"));
        let usage = franken_agent_detection::token_extraction::extract_tokens_for_agent(
            "gemini",
            &reply.extra,
            &reply.content,
            &reply.role,
        );
        assert_eq!(usage.tool_call_count, 2);
    }
}

#[test]
fn recorded_function_responses_keep_tool_authorship_and_round_identity() {
    // Gemini's updateMessagesFromHistory writes these as user-role API turns.
    // convertSessionToClientHistory prefers a recorded result to the same
    // scheduler result within one model round (gemini-cli 47337ee168e8).
    let response = |id: &str, output: &str| {
        json!({
            "functionResponse":{"id":id,"name":"read_file","response":{"output":output}}
        })
    };
    let mut model = message("model-a", "gemini", "");
    model["toolCalls"] = json!([
        {"id":"a","name":"read_file","args":{"path":"a"},"result":"stale scheduler copy"},
        {"id":"b","name":"read_file","args":{"path":"b"},"result":[
            response("a", "wrong A copy"), response("b", "B fallback")
        ]}
    ]);
    let mut reply = message("result-a", "user", "");
    reply["content"] = json!([
        {"text":"Recorded attachment description"},
        response("a","current A"),
        {"inlineData":{"mimeType":"image/png","data":"MUST_REMAIN_OPAQUE"}}
    ]);
    let mut replay = reply.clone();
    replay["id"] = json!("result-a-replay");
    let mut second = message("later", "gemini", "");
    second["content"] = json!({"functionCall":{"id":"a","name":"read_file","args":{"path":"new"}}});
    let mut orphan = message("later-result", "user", "");
    orphan["content"] = response("a", "later A");
    let mut user = message("next-prompt", "user", "");
    user["displayContent"] = json!("What's next?");
    user["content"] = response("other", "internal prompt context");
    let messages = [model, reply, replay, second, orphan, user];
    let mut records = vec![header()];
    records.extend_from_slice(&messages);
    for fixture in [Fixture::legacy(&messages), Fixture::new(&records)] {
        let conversation = fixture.scan_all_routes();
        assert_eq!(
            ids(&conversation),
            [
                "model-a",
                "result-a",
                "later",
                "later-result",
                "next-prompt"
            ]
        );
        let msgs = &conversation.messages;
        assert_eq!(
            msgs[0].content,
            "[Tool: read_file]\n[Tool: read_file]\n[Tool result: read_file] B fallback"
        );
        assert_eq!(msgs[0].invocations.len(), 2);
        assert_eq!(msgs[1].role, "tool");
        assert_eq!(
            msgs[1].content,
            "Recorded attachment description\n[Tool result: read_file] current A"
        );
        assert!(msgs[1].invocations.is_empty());
        assert_eq!(
            msgs[1].extra["cass"]["referenced_tool_call_ids"],
            json!(["a"])
        );
        assert_eq!(msgs[1].extra["cass"]["tool_call_count"], 0);
        assert_eq!(msgs[3].role, "tool");
        assert_eq!(msgs[3].content, "[Tool result: read_file] later A");
        assert_eq!(msgs[4].role, "user");
        assert_eq!(msgs[4].content, "What's next?");
        assert_eq!(conversation.title.as_deref(), Some("What's next?"));
    }
}
