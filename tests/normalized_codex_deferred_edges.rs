//! Deferred exec snapshots keep bounded state, completion priority and file guards.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryOptions,
    collect_transcript_directories,
};
use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, NormalizedTranscriptEvent, collect_normalized_jsonl,
    stream_discovered_normalized_jsonl_files, stream_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity, TranscriptSource,
    TranscriptSpan, TranscriptStatus,
};
use serde_json::{Value, json};

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller".into(),
            revision: "immutable-1".into(),
            provider: "codex".into(),
            provider_version: "captured-version".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn options() -> NormalizedImportOptions {
    NormalizedImportOptions {
        format: NativeTranscriptFormat::CodexExec,
        ..Default::default()
    }
}

fn header() -> Value {
    json!({"type":"thread.started","thread_id":"thread"})
}
fn start() -> Value {
    json!({"type":"turn.started"})
}
fn end() -> Value {
    json!({"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":2,"output_tokens":3}})
}
fn item(event: &str, value: Value) -> Value {
    json!({"type":event,"item":value})
}
fn text(id: &str, content: &str) -> Value {
    json!({"id":id,"type":"agent_message","text":content})
}
fn plan(id: &str, content: &str) -> Value {
    json!({"id":id,"type":"todo_list","items":[{"text":content,"completed":false}]})
}
fn command() -> Value {
    json!({"id":"command","type":"command_execution","command":"cargo test",
        "aggregated_output":"Completed tool output","exit_code":0,"status":"completed"})
}
fn bytes(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>()
        .into_bytes()
}
fn span(rows: &[Value], index: usize) -> TranscriptSpan {
    let start = rows[..index]
        .iter()
        .map(|row| row.to_string().len() as u64 + 1)
        .sum();
    TranscriptSpan {
        start,
        end: start + rows[index].to_string().len() as u64,
    }
}
fn import(rows: &[Value], settings: NormalizedImportOptions) -> CollectedNormalizedTranscript {
    collect_normalized_jsonl(&bytes(rows)[..], &source("selected"), settings).unwrap()
}
fn selected(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.into(),
        source: source(id),
    }
}
fn discover(path: &Path, id: &str) -> Vec<DiscoveredTranscriptFile> {
    let selection = SelectedTranscriptDirectory {
        path: path.into(),
        source: source(id),
    };
    let result =
        collect_transcript_directories(&[selection], TranscriptDiscoveryOptions::default())
            .unwrap();
    assert!(result.gaps.is_empty());
    result.files
}
fn pending_plans(terminal: bool) -> Vec<Value> {
    let mut rows = vec![
        header(),
        start(),
        item("item.started", plan("z-first", "First plan")),
        item("item.started", plan("a-second", "Second plan")),
    ];
    if terminal {
        rows.push(end());
    }
    rows
}
fn healthy_rows() -> Vec<Value> {
    vec![
        header(),
        start(),
        item("item.completed", text("answer", "Healthy sibling")),
        end(),
    ]
}

#[test]
fn completed_records_keep_priority_and_deferred_limits_keep_their_original_row() {
    for terminal in [false, true] {
        let mut rows = pending_plans(false);
        rows.push(item("item.completed", text("answer", "Finished answer")));
        if terminal {
            rows.push(end());
        }
        let settings = NormalizedImportOptions {
            max_messages: 2,
            max_messages_per_record: 1,
            ..options()
        };
        let imported = import(&rows, settings);
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert_eq!(imported.messages.len(), 2);
        assert_eq!(imported.messages[0].message.content, "Finished answer");
        assert_eq!(imported.messages[0].source_ordinal, 4);
        assert_eq!(imported.messages[1].message.content, "[ ] First plan");
        assert_eq!(imported.messages[1].source_ordinal, 2);
        assert_eq!(imported.messages[1].id.record.span, span(&rows, 2));
        assert_eq!(imported.messages[1].id.projection_index, 0);
        assert_eq!(imported.messages[1].message.idx, 1);
        let limits: Vec<_> = imported
            .gaps
            .iter()
            .filter(|gap| gap.kind == NormalizedGapKind::MessageLimit)
            .collect();
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].span, span(&rows, 3));
        assert_eq!(limits[0].line, 4);
    }
}

#[test]
fn pending_plan_does_not_reserve_capacity_away_from_a_completed_tool_group() {
    let rows = [
        header(),
        start(),
        item("item.started", plan("plan", "Pending plan")),
        item("item.completed", command()),
        end(),
    ];
    let imported = import(
        &rows,
        NormalizedImportOptions {
            max_messages: 2,
            max_messages_per_record: 2,
            ..options()
        },
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
    assert_eq!(imported.messages.len(), 2);
    for (index, message) in imported.messages.iter().enumerate() {
        assert_eq!(message.source_ordinal, 3);
        assert_eq!(message.id.record.span, span(&rows, 3));
        assert_eq!(message.id.projection_index, index as u32);
        assert_eq!(message.message.idx, index as i64);
        assert!(
            message.message.extra["cass"]
                .get("exec_snapshot_complete")
                .is_none()
        );
    }
    let limit = imported
        .gaps
        .iter()
        .find(|gap| gap.kind == NormalizedGapKind::MessageLimit)
        .unwrap();
    assert_eq!(limit.span, span(&rows, 2));
    assert_eq!(limit.line, 3);
}

#[test]
fn refused_completed_tool_groups_are_atomic_and_cannot_fall_back_to_stale_progress() {
    let rows = [
        header(),
        start(),
        item("item.started", plan("plan", "Pending plan")),
        item("item.completed", command()),
        end(),
    ];
    for settings in [
        NormalizedImportOptions {
            max_messages: 1,
            ..options()
        },
        NormalizedImportOptions {
            max_messages_per_record: 1,
            ..options()
        },
    ] {
        let imported = import(&rows, settings);
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert!(
            imported.messages.is_empty(),
            "neither half of a refused tool pair may escape"
        );
        assert!(!imported.outcome.reached_eof);
        let limit = imported
            .gaps
            .iter()
            .find(|gap| gap.kind == NormalizedGapKind::MessageLimit)
            .unwrap();
        assert_eq!(limit.span, span(&rows, 3));
        assert_eq!(limit.line, 4);
        assert_eq!(imported.outcome.records_observed, 4);
    }
}

#[test]
fn snapshot_replacement_empty_updates_and_completion_release_retained_bytes() {
    let old = "o".repeat(128);
    let new = "n".repeat(128);
    let rows = [
        header(),
        start(),
        item("item.started", text("a", &old)),
        item("item.updated", text("a", &new)),
        item("item.completed", text("a", "")),
        item("item.started", text("b", &old)),
        item("item.updated", text("b", "")),
        item("item.started", text("c", &new)),
        item("item.completed", text("b", "")),
        item("item.completed", text("c", "Final answer")),
        end(),
    ];
    let capacity = rows[2].to_string().len();
    assert_eq!(capacity, rows[3].to_string().len());
    assert_eq!(capacity, rows[5].to_string().len());
    assert_eq!(capacity, rows[7].to_string().len());
    let imported = import(
        &rows,
        NormalizedImportOptions {
            max_messages: 1,
            max_native_items: 3,
            max_native_bytes: capacity,
            ..options()
        },
    );
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert!(imported.gaps.is_empty());
    assert_eq!(imported.messages.len(), 1);
    assert_eq!(imported.messages[0].message.content, "Final answer");
    assert_eq!(imported.messages[0].source_ordinal, 9);
    // Completed rows need no retained-snapshot reservation at all.
    let completed = import(
        &healthy_rows(),
        NormalizedImportOptions {
            max_native_bytes: 0,
            ..options()
        },
    );
    assert_eq!(completed.outcome.status, TranscriptStatus::Complete);
    assert_eq!(completed.messages.len(), 1);
}

#[test]
fn native_byte_overflow_refuses_the_whole_row_without_flushing_old_pending_state() {
    for replacement in [false, true] {
        let first = item("item.started", text("a", "Pending text"));
        let overflow = if replacement {
            item("item.updated", text("a", &"large replacement".repeat(64)))
        } else {
            item("item.started", text("b", "Pending text"))
        };
        let capacity = first.to_string().len();
        let rows = [
            header(),
            start(),
            item("item.completed", text("done", "Already completed")),
            first,
            overflow,
            end(),
        ];
        let imported = import(
            &rows,
            NormalizedImportOptions {
                max_native_bytes: capacity,
                ..options()
            },
        );
        assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
        assert_eq!(imported.messages.len(), 1);
        assert_eq!(imported.messages[0].message.content, "Already completed");
        assert_eq!(imported.outcome.records_observed, 5);
        assert!(!imported.outcome.reached_eof);
        let limit = imported
            .gaps
            .iter()
            .find(|gap| gap.kind == NormalizedGapKind::ItemLimit)
            .unwrap();
        assert!(limit.detail.contains("byte budget"));
        assert_eq!(limit.span, span(&rows, 4));
        assert_eq!(limit.line, 5);
    }
}

#[test]
fn completed_item_ids_keep_their_registry_slots_until_the_next_turn() {
    let prefix = [
        header(),
        start(),
        item("item.started", text("a", "Provisional")),
        item("item.completed", text("a", "")),
    ];
    let settings = NormalizedImportOptions {
        max_native_items: 1,
        ..options()
    };
    let mut rows = prefix.to_vec();
    rows.push(item("item.started", plan("b", "Rejected in same turn")));
    rows.push(end());
    let limited = import(&rows, settings);
    assert_eq!(limited.outcome.status, TranscriptStatus::Limited);
    assert!(limited.messages.is_empty());
    assert!(
        limited
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::ItemLimit && gap.span == span(&rows, 4))
    );
    let mut rows = prefix.to_vec();
    rows.extend([
        end(),
        start(),
        item("item.started", plan("b", "Next turn")),
        end(),
    ]);
    let reset = import(&rows, settings);
    assert_eq!(reset.outcome.status, TranscriptStatus::Complete);
    assert_eq!(reset.messages.len(), 1);
    assert_eq!(reset.messages[0].message.content, "[ ] Next turn");
    assert_eq!(reset.messages[0].source_ordinal, 6);
}

#[test]
fn empty_text_snapshots_and_late_rows_cannot_resurrect_cleared_content() {
    for terminal in [false, true] {
        let mut rows = vec![
            header(),
            start(),
            item("item.started", text("answer", "Must disappear")),
            item("item.updated", text("answer", "")),
        ];
        if terminal {
            rows.push(end());
        }
        let empty = import(&rows, options());
        assert_eq!(empty.outcome.status, TranscriptStatus::Partial);
        assert!(empty.messages.is_empty());
        assert!(
            empty
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
        );
    }
    let rows = [
        header(),
        start(),
        item("item.started", text("answer", "Must disappear")),
        item("item.completed", text("answer", "")),
        item("item.updated", text("answer", "Late update")),
        item("item.started", text("answer", "Late start")),
        item("item.completed", text("answer", "Late completion")),
        end(),
    ];
    let replay = import(&rows, options());
    assert_eq!(replay.outcome.status, TranscriptStatus::Partial);
    assert!(replay.messages.is_empty());
    assert_eq!(
        replay
            .gaps
            .iter()
            .filter(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
            .count(),
        3
    );
    assert!(
        !replay
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
}

#[test]
fn plain_file_mutation_during_terminal_or_eof_snapshots_stops_the_group_and_keeps_siblings() {
    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let changed = directory.path().join("changed.jsonl");
        let healthy = directory.path().join("healthy.jsonl");
        let encoded = bytes(&pending_plans(terminal));
        fs::write(&changed, &encoded).unwrap();
        fs::write(&healthy, bytes(&healthy_rows())).unwrap();
        let selections = [selected(&changed, "changed"), selected(&healthy, "healthy")];
        let identity = selections[0].source.identity.clone();
        let mut mutated = false;
        let mut events = Vec::new();
        let outcomes = stream_normalized_jsonl_files(&selections, options(), &mut |event| {
            if let NormalizedTranscriptEvent::Message(message) = &event
                && message.id.record.source == identity
                && !mutated
            {
                let mut replacement = encoded.clone();
                replacement.push(b'\n');
                fs::write(&changed, replacement).unwrap();
                mutated = true;
            }
            events.push(event);
            Ok(())
        })
        .unwrap();
        assert!(mutated);
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
        assert_eq!(outcomes[0].messages_emitted, 1);
        if !terminal {
            assert!(
                outcomes[0].reached_eof,
                "EOF projection needs checks after framing has ended"
            );
        }
        assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
        let changed_messages: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                NormalizedTranscriptEvent::Message(message)
                    if message.id.record.source == identity =>
                {
                    Some(message)
                }
                _ => None,
            })
            .collect();
        assert_eq!(changed_messages.len(), 1);
        assert_eq!(changed_messages[0].message.content, "[ ] First plan");
        assert_eq!(changed_messages[0].source_ordinal, 2);
        assert!(events.iter().any(|event| matches!(event,
            NormalizedTranscriptEvent::Gap(gap) if gap.source == identity
                && gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged))));
        assert!(events.iter().any(|event| matches!(event,
            NormalizedTranscriptEvent::Message(message) if message.message.content == "Healthy sibling")));
    }
}

#[test]
fn mutation_from_terminal_observation_prevents_any_deferred_message_delivery() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("selected.jsonl");
    let encoded = bytes(&pending_plans(true));
    fs::write(&path, &encoded).unwrap();
    let mut mutated = false;
    let mut messages = 0;
    let mut changed_gaps = 0;
    let outcomes =
        stream_normalized_jsonl_files(&[selected(&path, "selected")], options(), &mut |event| {
            match event {
                NormalizedTranscriptEvent::Observation(observation)
                    if observation.metadata["terminal"] == true =>
                {
                    let mut replacement = encoded.clone();
                    replacement.push(b'\n');
                    fs::write(&path, replacement).unwrap();
                    mutated = true;
                }
                NormalizedTranscriptEvent::Message(_) => messages += 1,
                NormalizedTranscriptEvent::Gap(gap)
                    if gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged) =>
                {
                    changed_gaps += 1
                }
                _ => {}
            }
            Ok(())
        })
        .unwrap();
    assert!(mutated);
    assert_eq!(messages, 0);
    assert_eq!(changed_gaps, 1);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
}

#[cfg(unix)]
#[test]
fn deferred_discovered_delivery_keeps_directory_capability_when_display_path_still_reads_same_file()
{
    use std::os::unix::fs::{MetadataExt, symlink};

    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let changed_root = directory.path().join("selected-root");
        let parked_root = directory.path().join("moved-root");
        let healthy_root = directory.path().join("healthy-root");
        fs::create_dir(&changed_root).unwrap();
        fs::create_dir(&healthy_root).unwrap();
        let display_path = changed_root.join("capture.jsonl");
        let encoded = bytes(&pending_plans(terminal));
        fs::write(&display_path, &encoded).unwrap();
        fs::write(healthy_root.join("capture.jsonl"), bytes(&healthy_rows())).unwrap();
        let before = fs::metadata(&display_path).unwrap();
        let mut selections = discover(&changed_root, "changed");
        assert_eq!(selections.len(), 1);
        let identity = selections[0].selected_file().source.identity.clone();
        selections.extend(discover(&healthy_root, "healthy"));
        let mut mutated = false;
        let mut events = Vec::new();
        let outcomes =
            stream_discovered_normalized_jsonl_files(&selections, options(), &mut |event| {
                if let NormalizedTranscriptEvent::Message(message) = &event
                    && message.id.record.source == identity
                    && !mutated
                {
                    fs::rename(&changed_root, &parked_root).unwrap();
                    symlink(&parked_root, &changed_root).unwrap();
                    // Ambient metadata and bytes still resolve to the same leaf.
                    // Only the retained directory capability rejects this drift.
                    let after = fs::metadata(&display_path).unwrap();
                    assert_eq!(
                        (before.dev(), before.ino(), before.len()),
                        (after.dev(), after.ino(), after.len())
                    );
                    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
                    assert_eq!(fs::read(&display_path).unwrap(), encoded);
                    mutated = true;
                }
                events.push(event);
                Ok(())
            })
            .unwrap();
        assert!(mutated);
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
        assert_eq!(outcomes[0].messages_emitted, 1);
        if !terminal {
            assert!(outcomes[0].reached_eof);
        }
        assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
        let changed_messages = events
            .iter()
            .filter(|event| {
                matches!(event,
            NormalizedTranscriptEvent::Message(message) if message.id.record.source == identity)
            })
            .count();
        assert_eq!(changed_messages, 1);
        assert!(events.iter().any(|event| matches!(event,
            NormalizedTranscriptEvent::Gap(gap) if gap.source == identity
                && gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged))));
        assert!(events.iter().any(|event| matches!(event,
            NormalizedTranscriptEvent::Message(message) if message.message.content == "Healthy sibling")));
    }
}

#[test]
fn consumer_cancellation_during_deferred_terminal_or_eof_delivery_stops_all_sources() {
    for terminal in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.jsonl");
        let second = directory.path().join("second.jsonl");
        let encoded = bytes(&pending_plans(terminal));
        fs::write(&first, &encoded).unwrap();
        fs::write(&second, bytes(&healthy_rows())).unwrap();
        let mut accepted = Vec::new();
        let mut ends = 0;
        let error = stream_normalized_jsonl_files(
            &[selected(&first, "first"), selected(&second, "second")],
            options(),
            &mut |event| {
                match event {
                    NormalizedTranscriptEvent::Message(message) => {
                        accepted.push(message.id);
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "cancel deferred output",
                        )
                        .into());
                    }
                    NormalizedTranscriptEvent::End(_) => ends += 1,
                    _ => {}
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(accepted.len(), 1);
        assert_eq!(ends, 0);
        let replay = collect_normalized_jsonl(&encoded[..], &source("first"), options()).unwrap();
        assert_eq!(accepted[0], replay.messages[0].id);
        assert_eq!(replay.messages.len(), 2);
    }
}
