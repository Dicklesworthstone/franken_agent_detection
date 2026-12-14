//! Guarded discovery feeds native normalization without losing import identity.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryOptions,
    collect_transcript_directories,
};
use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, NormalizedTranscriptEvent,
    collect_discovered_normalized_jsonl_files, stream_discovered_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    ImportAuthority, TranscriptGapKind, TranscriptIdentity, TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn root(path: &Path, id: &str) -> SelectedTranscriptDirectory {
    SelectedTranscriptDirectory {
        path: path.to_owned(),
        source: TranscriptSource {
            identity: TranscriptIdentity {
                source_id: id.into(),
                principal_id: "caller-principal".into(),
                revision: "immutable-snapshot-1".into(),
                provider: "claude_code".into(),
                provider_version: "2.1.0".into(),
            },
            workspace: Some(format!("/caller/{id}").into()),
        },
    }
}

fn discover(roots: &[SelectedTranscriptDirectory]) -> Vec<DiscoveredTranscriptFile> {
    collect_transcript_directories(roots, TranscriptDiscoveryOptions::default())
        .unwrap()
        .files
}

fn native(session: &str, text: &str) -> Value {
    json!({
        "type":"user","sessionId":session,"uuid":format!("{session}-{text}"),
        "cwd":"/untrusted/native-workspace",
        "message":{"role":"user","content":text},
    })
}

fn jsonl(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

#[test]
fn guarded_native_streaming_and_collecting_keep_source_qualified_sessions() {
    let first = TempDir::new().unwrap();
    let second = TempDir::new().unwrap();
    let first_bytes = jsonl(&[
        native("shared-session", "雪🙂 first"),
        native("another-session", "first archive second session"),
    ]);
    let second_bytes = jsonl(&[
        native("shared-session", "second archive"),
        native("another-session", "second archive second session"),
    ]);
    fs::write(first.path().join("same.jsonl"), &first_bytes).unwrap();
    fs::write(second.path().join("same.jsonl"), &second_bytes).unwrap();
    let files = discover(&[root(first.path(), "first"), root(second.path(), "second")]);
    let options = NormalizedImportOptions::default();
    let collected = collect_discovered_normalized_jsonl_files(&files, options).unwrap();
    assert_eq!(collected.len(), 2);
    let mut messages = Vec::new();
    let mut observations = Vec::new();
    let mut gaps = Vec::new();
    let mut ends = Vec::new();
    let outcomes = stream_discovered_normalized_jsonl_files(&files, options, &mut |event| {
        match event {
            NormalizedTranscriptEvent::Message(message) => messages.push(json!(message)),
            NormalizedTranscriptEvent::Observation(observation) => {
                observations.push(json!(observation))
            }
            NormalizedTranscriptEvent::Gap(gap) => gaps.push(gap),
            NormalizedTranscriptEvent::End(outcome) => ends.push(outcome),
        }
        Ok(())
    })
    .unwrap();
    assert!(gaps.is_empty());
    assert_eq!(outcomes, ends);
    assert_eq!(
        messages,
        collected
            .iter()
            .flat_map(|source| source.messages.iter().map(|message| json!(message)))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        observations,
        collected
            .iter()
            .flat_map(|source| source
                .observations
                .iter()
                .map(|observation| json!(observation)))
            .collect::<Vec<_>>()
    );
    for (index, source) in collected.iter().enumerate() {
        assert_eq!(source.outcome.status, TranscriptStatus::Complete);
        assert_eq!(source.messages.len(), 2);
        let bytes = if index == 0 {
            &first_bytes
        } else {
            &second_bytes
        };
        for imported in &source.messages {
            assert_eq!(imported.authority, ImportAuthority::ObserveOnly);
            assert_eq!(
                imported.workspace,
                files[index].selected_file().source.workspace
            );
            assert_eq!(
                imported.conversation.source,
                files[index].selected_file().source.identity
            );
            let span = imported.id.record.span;
            let raw: Value =
                serde_json::from_slice(&bytes[span.start as usize..span.end as usize]).unwrap();
            assert_eq!(raw["message"]["content"], imported.message.content);
        }
    }
    assert_ne!(
        collected[0].messages[0].conversation,
        collected[1].messages[0].conversation
    );
    assert_ne!(collected[0].messages[0].id, collected[1].messages[0].id);
    let first_conversations = collected[0]
        .clone()
        .into_conversations(first.path().join("same.jsonl"));
    let second_conversations = collected[1]
        .clone()
        .into_conversations(second.path().join("same.jsonl"));
    assert_eq!(first_conversations.conversations.len(), 2);
    assert_eq!(second_conversations.conversations.len(), 2);
    assert_ne!(
        first_conversations.conversations[0]
            .conversation
            .external_id,
        second_conversations.conversations[0]
            .conversation
            .external_id
    );
}

#[test]
fn stale_native_files_emit_changed_coverage_before_projection_and_keep_healthy_roots() {
    let changed = TempDir::new().unwrap();
    let healthy = TempDir::new().unwrap();
    let changed_path = changed.path().join("same.jsonl");
    fs::write(&changed_path, jsonl(&[native("shared", "old")])).unwrap();
    fs::write(
        healthy.path().join("same.jsonl"),
        jsonl(&[native("shared", "healthy")]),
    )
    .unwrap();
    let files = discover(&[
        root(changed.path(), "changed"),
        root(healthy.path(), "healthy"),
    ]);
    fs::remove_file(&changed_path).unwrap();
    fs::write(&changed_path, jsonl(&[native("shared", "must not appear")])).unwrap();
    let results =
        collect_discovered_normalized_jsonl_files(&files, NormalizedImportOptions::default())
            .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].messages.is_empty());
    assert!(results[0].observations.is_empty());
    assert_eq!(results[0].outcome.status, TranscriptStatus::Changed);
    assert_eq!(results[0].outcome.records_observed, 0);
    assert_eq!(results[0].outcome.bytes_consumed, 0);
    assert_eq!(
        results[0].gaps[0].kind,
        NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)
    );
    assert_eq!(results[1].outcome.status, TranscriptStatus::Complete);
    assert_eq!(results[1].messages[0].message.content, "healthy");
}

#[test]
fn normalization_limits_and_unknown_records_remain_source_local_gaps() {
    let directory = TempDir::new().unwrap();
    fs::write(
        directory.path().join("a.jsonl"),
        jsonl(&[native("shared", "first"), native("shared", "over limit")]),
    )
    .unwrap();
    fs::write(
        directory.path().join("b.jsonl"),
        jsonl(&[
            json!({"type":"unknown_native_envelope"}),
            native("shared", "healthy second source"),
        ]),
    )
    .unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    let options = NormalizedImportOptions {
        max_messages: 1,
        ..NormalizedImportOptions::default()
    };
    let results = collect_discovered_normalized_jsonl_files(&files, options).unwrap();
    assert_eq!(results[0].outcome.status, TranscriptStatus::Limited);
    assert_eq!(results[0].messages.len(), 1);
    assert_eq!(results[0].gaps[0].kind, NormalizedGapKind::MessageLimit);
    assert_eq!(results[1].outcome.status, TranscriptStatus::Partial);
    assert_eq!(results[1].messages.len(), 1);
    assert_eq!(
        results[1].messages[0].message.content,
        "healthy second source"
    );
    assert_eq!(results[1].gaps[0].kind, NormalizedGapKind::UnknownRecord);
    assert_eq!(results[1].messages[0].message.idx, 0);
}

#[test]
fn native_cancellation_has_no_completion_and_retry_keeps_the_same_projection_ids() {
    let directory = TempDir::new().unwrap();
    fs::write(
        directory.path().join("a.jsonl"),
        jsonl(&[native("first", "one"), native("second", "two")]),
    )
    .unwrap();
    fs::write(
        directory.path().join("b.jsonl"),
        jsonl(&[native("first", "sibling")]),
    )
    .unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    let options = NormalizedImportOptions::default();
    let expected = collect_discovered_normalized_jsonl_files(&files, options).unwrap();
    let mut accepted_id = None;
    let mut message_count = 0;
    let error =
        stream_discovered_normalized_jsonl_files(&files, options, &mut |event| match event {
            NormalizedTranscriptEvent::Message(message) => {
                accepted_id = Some(message.id);
                message_count += 1;
                Err(io::Error::new(io::ErrorKind::Interrupted, "cancel native import").into())
            }
            NormalizedTranscriptEvent::Observation(_) => Ok(()),
            NormalizedTranscriptEvent::Gap(gap) => {
                panic!("unexpected gap before cancellation: {gap:?}")
            }
            NormalizedTranscriptEvent::End(_) => panic!("cancelled source cannot complete"),
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(message_count, 1);
    assert_eq!(accepted_id, Some(expected[0].messages[0].id.clone()));
    let retry = collect_discovered_normalized_jsonl_files(&files, options).unwrap();
    assert_eq!(json!(retry), json!(expected));
}

#[test]
fn guarded_sdk_sources_still_require_their_own_terminal_lifecycle() {
    let directory = TempDir::new().unwrap();
    let init = json!({"type":"system","subtype":"init","session_id":"same","cwd":"/native","model":"claude-sonnet-4-5","tools":[]});
    let message = json!({"type":"user","session_id":"same","message":{"role":"user","content":"SDK message"}});
    let terminal = json!({"type":"result","subtype":"success","session_id":"same","is_error":false,"num_turns":1,"duration_ms":1,"duration_api_ms":1,"usage":{"input_tokens":1,"output_tokens":1}});
    fs::write(
        directory.path().join("a.jsonl"),
        jsonl(&[init.clone(), message.clone()]),
    )
    .unwrap();
    fs::write(
        directory.path().join("b.jsonl"),
        jsonl(&[init, message, terminal]),
    )
    .unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    let options = NormalizedImportOptions {
        format: NativeTranscriptFormat::ClaudeCodeStream,
        ..NormalizedImportOptions::default()
    };
    let results = collect_discovered_normalized_jsonl_files(&files, options).unwrap();
    assert_eq!(results[0].outcome.status, TranscriptStatus::Partial);
    assert!(
        results[0]
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
    assert_eq!(results[1].outcome.status, TranscriptStatus::Complete);
    assert_eq!(results[0].messages.len(), 1);
    assert_eq!(results[1].messages.len(), 1);
    assert_ne!(
        results[0].messages[0].conversation,
        results[1].messages[0].conversation
    );
}
