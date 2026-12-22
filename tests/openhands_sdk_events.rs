//! Preserve the SDK's user-visible branch, edits, injected context and ACP tools.
#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use franken_agent_detection::{
    Connector, OpenHandsConnector, Origin, Platform, ScanContext, ScanRoot, UnreadSources,
};
use serde_json::{Value, json};

struct Fixture {
    temp: tempfile::TempDir,
    store: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join(".openhands/conversations");
        Self { temp, store }
    }

    fn session(&self, name: &str, events: &[Value]) -> PathBuf {
        let directory = self.store.join(name);
        fs::create_dir_all(directory.join("events")).unwrap();
        for (index, value) in events.iter().enumerate() {
            put_event(&directory, index, value);
        }
        directory
    }

    fn context(&self) -> ScanContext {
        ScanContext::with_roots(
            self.temp.path().join("index"),
            vec![ScanRoot::local(self.store.clone())],
            None,
        )
    }
}

fn put_event(directory: &Path, index: usize, event: &Value) -> PathBuf {
    let path = directory.join(format!("events/event-{index:05}-fixture.json"));
    fs::write(&path, event.to_string()).unwrap();
    path
}

fn message(id: &str, role: &str, text: &str) -> Value {
    json!({"kind":"MessageEvent", "id":id,
        "source":if role == "assistant" { "agent" } else { role },
        "llm_message":{"role":role,"content":[{"type":"text","text":text}]}})
}

fn edit(id: &str, target: &str, text: &str) -> Value {
    json!({"kind":"MessageEditEvent","id":id,"source":"agent","target_event_id":target,"text":text})
}

#[test]
fn acp_stream_updates_emit_one_invocation_per_message_segment_and_keep_empty_results() {
    let fixture = Fixture::new();
    fixture.session(
        "tools",
        &[
            message("user", "user", "investigate"),
            json!({"kind":"ACPToolCallEvent","id":"start","title":"run",
            "tool_call_id":"same-call","raw_input":{"command":"obsolete partial"}}),
            json!({"kind":"ACPToolCallEvent","id":"done","title":"run",
            "tool_call_id":"same-call","raw_input":"{\"command\":\"pwd\"}",
            "raw_output":{"exit_code":0},"status":"completed",
            "content":[{"type":"content","content":{"type":"text","text":"/workspace/project"}}]}),
            message("blank-boundary", "assistant", ""),
            json!({"kind":"ACPToolCallEvent","id":"reused","tool_kind":"read",
            "tool_call_id":"same-call","raw_output":false}),
            json!({"kind":"ACPToolCallEvent","id":"empty","title":"empty output",
            "tool_call_id":"empty-call","raw_output":""}),
            json!({"kind":"ACPToolCallEvent","id":"placeholder","title":"pending",
            "raw_input":null,"raw_output":null,"content":[]}),
            message("answer", "assistant", "investigated"),
        ],
    );
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    let conversation = &conversations[0];
    assert_eq!(conversation.messages.len(), 8);
    let calls: Vec<_> = conversation
        .messages
        .iter()
        .flat_map(|m| &m.invocations)
        .collect();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].arguments, Some(json!({"command":"pwd"})));
    assert_eq!(calls[0].call_id.as_deref(), Some("same-call"));
    assert_eq!(calls[1].call_id, calls[0].call_id);
    let results: Vec<_> = conversation
        .messages
        .iter()
        .filter(|m| m.role == "tool")
        .collect();
    assert_eq!(results.len(), 3);
    assert!(results[0].content.contains("/workspace/project"));
    assert_eq!(results[0].extra["raw_output"], json!({"exit_code":0}));
    assert_eq!(results[1].extra["raw_output"], false);
    assert_eq!(results[2].extra["raw_output"], "");
    assert!(!results[2].content.is_empty());
    assert!(
        results
            .iter()
            .all(|m| m.invocations.is_empty() && m.extra["cass"]["tool_call_count"] == 0)
    );
    assert!(
        !serde_json::to_string(conversation)
            .unwrap()
            .contains("obsolete partial")
    );
    assert_eq!(
        conversation.metadata["cass"]["active_leaf_event_id"],
        "answer"
    );
    assert_eq!(conversation.metadata["cass"]["archived_event_count"], 0);
    assert!(
        conversation
            .messages
            .iter()
            .enumerate()
            .all(|(idx, m)| m.idx == idx as i64)
    );
}

#[test]
fn acp_diff_terminal_media_and_error_content_survives_without_encoded_payloads() {
    let fixture = Fixture::new();
    fixture.session(
        "content",
        &[
            json!({"kind":"ACPToolCallEvent","id":"edit","title":"Edit", "raw_input":{},
            "raw_output":0,"content":[{"type":"text","text":"changed"},
                {"type":"diff","path":"old.rs","old_text":"before","new_text":"after"},
                {"type":"diff","path":"new.rs","oldText":null,"newText":"created"},
                {"type":"terminal","terminalId":"terminal-1"},
                {"type":"content","content":{"type":"image","data":"SECRET_ENCODED_IMAGE"}},
                {"type":"audio","data":"SECRET_ENCODED_AUDIO"}]}),
            json!({"kind":"ACPToolCallEvent","id":"failure","title":"Shell","is_error":true}),
            json!({"kind":"ACPToolCallEvent","id":"empty-array","raw_output":[]}),
            json!({"kind":"ACPToolCallEvent","id":"input-only","raw_input":{"command":"waiting"}}),
        ],
    );
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 7);
    for text in [
        "changed",
        "old.rs\nafter",
        "new.rs\ncreated",
        "terminal-1",
        "[Image]",
        "[Audio]",
    ] {
        assert!(messages[1].content.contains(text), "{text}");
    }
    assert_eq!(messages[1].extra["raw_output"], 0);
    assert_eq!(messages[3].extra["is_error"], true);
    assert_eq!(messages[5].extra["raw_output"], json!([]));
    assert!(!messages[5].content.is_empty());
    assert_eq!(messages[6].role, "assistant");
    assert!(
        !serde_json::to_string(&messages)
            .unwrap()
            .contains("SECRET_ENCODED")
    );
}

#[test]
fn latest_agent_edits_replace_visible_answers_and_preserve_finish_thought_and_invocation() {
    let fixture = Fixture::new();
    let mut forged = edit("forged", "answer", "untrusted rewrite");
    forged["source"] = json!("user");
    fixture.session(
        "edits",
        &[
            message("user", "user", "original prompt"),
            message("answer", "assistant", "original answer"),
            edit("first-edit", "answer", "first replacement"),
            edit("user-edit", "user", "rewritten user prompt"),
            forged,
            json!({"kind":"ActionEvent","id":"finish","source":"agent","tool_name":"finish",
            "tool_call_id":"finish-1","thought":[{"type":"text","text":"Checked the result"}],
            "action":{"kind":"FinishAction","message":"initial final answer"}}),
            edit("finish-edit", "finish", "corrected final answer"),
            edit("last-edit", "answer", "latest replacement"),
        ],
    );
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    let conversation = &conversations[0];
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(conversation.title.as_deref(), Some("original prompt"));
    assert_eq!(conversation.messages[0].content, "original prompt");
    assert_eq!(conversation.messages[1].content, "latest replacement");
    assert_eq!(
        conversation.messages[1].extra["cass"]["edit_event_id"],
        "last-edit"
    );
    assert_eq!(
        conversation.messages[2].content,
        "Checked the result\n\ncorrected final answer"
    );
    assert_eq!(conversation.messages[2].invocations.len(), 1);
    assert_eq!(
        conversation.messages[2].invocations[0].call_id.as_deref(),
        Some("finish-1")
    );
    assert_eq!(conversation.messages[2].extra["cass"]["tool_call_count"], 1);
}

#[test]
fn blank_answers_can_be_edited_and_edits_cannot_reach_another_branch() {
    let fixture = Fixture::new();
    let mut abandoned = message("other-branch", "assistant", "abandoned answer");
    abandoned["parent_id"] = json!("user");
    let mut active = message("blank", "assistant", "");
    active["parent_id"] = json!("answer");
    let directory = fixture.session(
        "branches",
        &[
            message("user", "user", "prompt"),
            message("answer", "assistant", "original answer"),
            abandoned,
            active,
            edit("fill-blank", "blank", "new answer"),
            edit("erase", "answer", ""),
            edit("invalid-target", "other-branch", "must not appear"),
        ],
    );
    fs::write(
        directory.join("base_state.json"),
        json!({"leaf_event_id":"invalid-target"}).to_string(),
    )
    .unwrap();
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1].content, "new answer");
    assert_eq!(messages[1].idx, 1);
    assert_eq!(conversations[0].metadata["cass"]["archived_event_count"], 1);
}

#[test]
fn final_action_text_and_injected_context_are_preserved_with_correct_attribution() {
    let fixture = Fixture::new();
    let mut user = message("user", "user", "authored prompt");
    user["extended_content"] = json!([{"type":"text","text":"injected workspace facts"}]);
    let mut context_only = message("context", "user", "");
    context_only["extended_content"] = json!([{"type":"text","text":"context without user text"}]);
    let directory = fixture.session(
        "context",
        &[
            user,
            context_only,
            json!({"kind":"ActionEvent","id":"finish","source":"agent","tool_name":"finish",
            "action":{"kind":"FinishAction","message":"the final answer"}}),
        ],
    );
    fs::write(
        directory.join("base_state.json"),
        json!({"agent":{"llm":{"model":"model-1"}}}).to_string(),
    )
    .unwrap();
    let conversations = OpenHandsConnector::new().scan(&fixture.context()).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].content, "authored prompt");
    for context in &messages[1..3] {
        assert_eq!(context.role, "system");
        assert_eq!(context.extra["cass"]["is_injected_context"], true);
    }
    assert_eq!(messages[3].content, "the final answer");
    assert_eq!(messages[3].author.as_deref(), Some("model-1"));
    assert_eq!(conversations[0].title.as_deref(), Some("authored prompt"));
}

#[test]
fn mutation_of_events_head_or_membership_discards_the_changed_source_before_emission() {
    for mutation in ["replace-event", "replace-head", "new-head", "new-event"] {
        let fixture = Fixture::new();
        let first = fixture.session("a-changing", &[message("user", "user", "first")]);
        fixture.session("b-healthy", &[message("healthy", "user", "healthy")]);
        let state = first.join("base_state.json");
        if mutation == "replace-head" {
            fs::write(&state, "{\"id\":\"before\"}").unwrap();
        }
        let changed = first.clone();
        let ticks = Arc::new(AtomicUsize::new(0));
        let ctx = fixture.context().with_progress_tick(Arc::new(move || {
            if ticks.fetch_add(1, Ordering::SeqCst) != 0 {
                return;
            }
            match mutation {
                "replace-event" | "replace-head" => {
                    let path = if mutation == "replace-head" {
                        changed.join("base_state.json")
                    } else {
                        changed.join("events/event-00000-fixture.json")
                    };
                    let modified = fs::metadata(&path).unwrap().modified().unwrap();
                    let old = fs::read(&path).unwrap();
                    let replacement = path.with_extension("replacement");
                    fs::write(&replacement, old).unwrap();
                    File::options()
                        .write(true)
                        .open(&replacement)
                        .unwrap()
                        .set_times(FileTimes::new().set_modified(modified))
                        .unwrap();
                    fs::rename(replacement, path).unwrap();
                }
                "new-head" => fs::write(changed.join("base_state.json"), "{}").unwrap(),
                "new-event" => {
                    put_event(&changed, 1, &message("late", "assistant", "late answer"));
                }
                _ => unreachable!(),
            }
        }));
        let mut delivered = Vec::new();
        let error = OpenHandsConnector::new()
            .scan_with_callback(&ctx, &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("retry required"),
            "{mutation}: {error:#}"
        );
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((unread.changed.len(), unread.failed), (1, 0));
        assert_eq!(delivered, ["b-healthy"], "{mutation}");
    }
}

#[test]
fn callback_mutation_requests_retry_and_consumer_cancellation_takes_precedence() {
    for cancel in [false, true] {
        let fixture = Fixture::new();
        let first = fixture.session("a-changing", &[message("user", "user", "first")]);
        fixture.session("b-healthy", &[message("healthy", "user", "healthy")]);
        let mut delivered = Vec::new();
        let error = OpenHandsConnector::new()
            .scan_with_callback(&fixture.context(), &mut |conversation| {
                delivered.push(conversation.external_id.unwrap());
                if delivered.len() == 1 {
                    put_event(&first, 1, &message("late", "assistant", "late answer"));
                    if cancel {
                        anyhow::bail!("consumer cancelled");
                    }
                }
                Ok(())
            })
            .unwrap_err();
        if cancel {
            assert!(format!("{error:#}").contains("consumer cancelled"));
            assert_eq!(delivered, ["a-changing"]);
        } else {
            assert!(format!("{error:#}").contains("retry required"));
            let unread = error.downcast_ref::<UnreadSources>().unwrap();
            assert_eq!((unread.changed.len(), unread.failed), (1, 0));
            assert_eq!(delivered, ["a-changing", "b-healthy"]);
        }
    }
}

#[test]
fn invalid_optional_metadata_stays_tolerant_but_unreadable_metadata_requires_retry() {
    let fixture = Fixture::new();
    let first = fixture.session("a-unreadable", &[message("a", "user", "first")]);
    fs::create_dir(first.join("base_state.json")).unwrap();
    let healthy = fixture.session("b-malformed", &[message("b", "user", "healthy")]);
    fs::write(healthy.join("base_state.json"), "{partial").unwrap();
    let mut delivered = Vec::new();
    let error = OpenHandsConnector::new()
        .scan_with_callback(&fixture.context(), &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("1 OpenHands conversation source")
    );
    assert_eq!(delivered, ["b-malformed"]);
}

fn copied_root(path: &Path, source: &str) -> ScanRoot {
    ScanRoot::remote(
        path.to_path_buf(),
        Origin::remote("copied-host"),
        Some(Platform::Linux),
    )
    .with_mirrored_source_path(source)
}

#[test]
fn exact_copied_event_ignores_neighboring_head_and_event_changes() {
    let fixture = Fixture::new();
    let copy = fixture.temp.path().join("transport");
    fs::create_dir_all(&copy).unwrap();
    let selected = copy.join("event-00000-aaaaaaaa.json");
    fs::write(
        &selected,
        message("selected-event", "user", "selected prompt").to_string(),
    )
    .unwrap();
    let changed = copy.clone();
    let ctx = ScanContext::with_roots(fixture.temp.path().join("index"), vec![copied_root(
        &copy, "~/.openhands/conversations/selected/events/event-00000-aaaaaaaa.json",
    )], None).with_progress_tick(Arc::new(move || {
        fs::write(changed.join("base_state.json"), json!({
            "id":"hijacked", "leaf_event_id":"unselected-event", "agent":{"llm":{"model":"unselected-model"}},
        }).to_string()).unwrap();
        fs::write(changed.join("event-00001-bbbbbbbb.json"),
            message("unselected-event", "assistant", "unselected answer").to_string()).unwrap();
    }));
    let conversations = OpenHandsConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
    assert_eq!(conversations[0].source_path, selected);
    assert_eq!(conversations[0].messages.len(), 1);
    assert_eq!(conversations[0].messages[0].content, "selected prompt");
    assert!(conversations[0].metadata.get("model").is_none());
}

#[test]
fn a_failed_copied_fragment_discards_the_whole_selected_conversation() {
    let fixture = Fixture::new();
    let first_dir = fixture.temp.path().join("copied-fragments");
    let last_dir = first_dir.clone();
    fs::create_dir_all(&first_dir).unwrap();
    fs::create_dir_all(&last_dir).unwrap();
    fs::write(
        first_dir.join("event-00000-aaaaaaaa.json"),
        message("first", "user", "selected prompt").to_string(),
    )
    .unwrap();
    let last = last_dir.join("event-00001-bbbbbbbb.json");
    fs::write(
        &last,
        message("last", "assistant", "selected answer").to_string(),
    )
    .unwrap();
    let healthy = fixture.session("healthy", &[message("healthy", "user", "healthy prompt")]);
    let ctx = ScanContext::with_roots(
        fixture.temp.path().join("index"),
        vec![
            copied_root(
                &first_dir,
                "~/.openhands/conversations/selected/events/event-00000-aaaaaaaa.json",
            ),
            copied_root(
                &last_dir,
                "~/.openhands/conversations/selected/events/event-00001-bbbbbbbb.json",
            ),
            ScanRoot::local(healthy),
        ],
        None,
    );
    let connector = OpenHandsConnector::new();
    let before = connector.scan(&ctx).unwrap();
    assert_eq!(before.len(), 2);
    assert_eq!(
        before
            .iter()
            .find(|c| c.external_id.as_deref() == Some("selected"))
            .unwrap()
            .messages
            .len(),
        2
    );
    let removed = last.clone();
    let ticks = Arc::new(AtomicUsize::new(0));
    let ctx = ctx.with_progress_tick(Arc::new(move || {
        if ticks.fetch_add(1, Ordering::SeqCst) == 0 {
            fs::remove_file(&removed).unwrap();
        }
    }));
    let mut delivered = Vec::new();
    let error = connector
        .scan_with_callback(&ctx, &mut |conversation| {
            delivered.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains(last.to_str().unwrap()));
    assert_eq!(delivered, ["healthy"]);
}

#[test]
fn copied_event_directory_membership_changes_require_a_complete_retry() {
    let fixture = Fixture::new();
    let copy = fixture.temp.path().join("copied-events");
    fs::create_dir_all(&copy).unwrap();
    fs::write(
        copy.join("event-00000-aaaaaaaa.json"),
        message("first", "user", "selected prompt").to_string(),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(
        fixture.temp.path().join("index"),
        vec![copied_root(
            &copy,
            "~/.openhands/conversations/selected/events/",
        )],
        None,
    );
    let changed = copy.clone();
    let changing = ctx.clone().with_progress_tick(Arc::new(move || {
        fs::write(
            changed.join("event-00001-bbbbbbbb.json"),
            message("last", "assistant", "late answer").to_string(),
        )
        .unwrap();
    }));
    let connector = OpenHandsConnector::new();
    let error = connector.scan(&changing).unwrap_err();
    assert!(format!("{error:#}").contains("retry required"));
    let unread = error.downcast_ref::<UnreadSources>().unwrap();
    assert_eq!((unread.changed.len(), unread.failed), (1, 0));
    let retry = connector.scan(&ctx).unwrap();
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].messages.len(), 2);
    assert_eq!(retry[0].messages[1].content, "late answer");
}
