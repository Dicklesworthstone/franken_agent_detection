//! Explicit mixed-provider manifests preserve source scope, native profiles,
//! guarded discovery, and per-source coverage across one ordered import.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryOptions,
    collect_transcript_directories,
};
use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, ImportedMessage, ImportedObservation, NativeTranscriptFormat,
    NativeTranscriptSelection, NormalizedBatchOptions, NormalizedGapKind, NormalizedImportOptions,
    NormalizedTranscriptEvent, NormalizedTranscriptGap, NormalizedTranscriptOutcome,
    collect_normalized_jsonl, collect_normalized_jsonl_batch, stream_normalized_jsonl_batch,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity,
    TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};

const SESSION: &str = "same-native-session";
const STAMP: &str = "2026-12-01T10:00:00Z";
const FORMATS: [NativeTranscriptFormat; 6] = [
    NativeTranscriptFormat::ClaudeCodeProject,
    NativeTranscriptFormat::ClaudeCodeStream,
    NativeTranscriptFormat::CodexExec,
    NativeTranscriptFormat::CodexRollout,
    NativeTranscriptFormat::PiAgent,
    NativeTranscriptFormat::OhMyPi,
];

fn provider(format: NativeTranscriptFormat) -> &'static str {
    match format {
        NativeTranscriptFormat::ClaudeCodeProject | NativeTranscriptFormat::ClaudeCodeStream => {
            "claude_code"
        }
        NativeTranscriptFormat::CodexExec | NativeTranscriptFormat::CodexRollout => "codex",
        NativeTranscriptFormat::PiAgent => "pi_agent",
        NativeTranscriptFormat::OhMyPi => "omp",
    }
}

fn source(id: &str, format: NativeTranscriptFormat) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller-principal".into(),
            revision: "immutable-snapshot-1".into(),
            provider: provider(format).into(),
            provider_version: "selected-producer-version".into(),
        },
        workspace: Some(format!("/caller/{id}").into()),
    }
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn claude_message(session: &str, text: &str) -> Value {
    json!({"type":"user", "sessionId":session, "uuid":format!("{session}-{text}"),
        "cwd":"/native/cannot-rebind", "message":{"role":"user", "content":text}})
}

fn pi_message(id: &str, parent: Option<&str>, text: &str) -> Value {
    json!({"type":"message", "id":id, "parentId":parent, "timestamp":STAMP,
        "message":{"role":"assistant", "content":text}})
}

fn healthy_rows(format: NativeTranscriptFormat, text: &str) -> Vec<Value> {
    match format {
        NativeTranscriptFormat::ClaudeCodeProject => vec![claude_message(SESSION, text)],
        NativeTranscriptFormat::ClaudeCodeStream => vec![
            json!({"type":"system", "subtype":"init", "session_id":SESSION,
                "cwd":"/native/cannot-rebind", "model":"sdk-model"}),
            json!({"type":"result", "subtype":"success", "session_id":SESSION,
                "is_error":false, "num_turns":1, "duration_ms":20, "duration_api_ms":10,
                "usage":{"input_tokens":1, "output_tokens":1}, "result":text}),
        ],
        NativeTranscriptFormat::CodexExec => vec![
            json!({"type":"thread.started", "thread_id":SESSION}),
            json!({"type":"turn.started"}),
            json!({"type":"item.completed", "item":{"id":"answer", "type":"agent_message", "text":text}}),
            json!({"type":"turn.completed", "usage":{
                "input_tokens":1, "cached_input_tokens":0, "output_tokens":1}}),
        ],
        NativeTranscriptFormat::CodexRollout => vec![
            json!({"type":"session_meta", "timestamp":STAMP, "payload":{
                "id":SESSION, "cwd":"/native/cannot-rebind", "model_provider":"openai"}}),
            json!({"type":"turn_context", "timestamp":STAMP,
                "payload":{"turn_id":"turn", "model":"rollout-model"}}),
            json!({"type":"response_item", "timestamp":STAMP, "payload":{
                "type":"message", "id":"answer", "role":"assistant", "phase":"final_answer",
                "content":[{"type":"output_text", "text":text}]}}),
        ],
        NativeTranscriptFormat::PiAgent | NativeTranscriptFormat::OhMyPi => vec![
            json!({"type":"session", "version":3, "id":SESSION, "timestamp":STAMP,
                "cwd":"/native/cannot-rebind", "provider":"anthropic", "modelId":"pi-model"}),
            pi_message("answer", None, text),
        ],
    }
}

fn selected(
    root: &Path,
    id: &str,
    format: NativeTranscriptFormat,
    rows: &[Value],
) -> SelectedTranscriptFile {
    let path = root.join(format!("{id}.jsonl"));
    fs::write(&path, jsonl(rows)).unwrap();
    SelectedTranscriptFile {
        path,
        source: source(id, format),
    }
}

fn discovered(
    root: &Path,
    id: &str,
    format: NativeTranscriptFormat,
    rows: &[Value],
) -> DiscoveredTranscriptFile {
    let directory = root.join(id);
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("capture.jsonl"), jsonl(rows)).unwrap();
    let result = collect_transcript_directories(
        &[SelectedTranscriptDirectory {
            path: directory,
            source: source(id, format),
        }],
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap();
    assert!(result.gaps.is_empty());
    assert_eq!(result.files.len(), 1);
    result.files.into_iter().next().unwrap()
}

fn event_source(event: &NormalizedTranscriptEvent) -> &TranscriptIdentity {
    match event {
        NormalizedTranscriptEvent::Message(message) => &message.id.record.source,
        NormalizedTranscriptEvent::Observation(observation) => &observation.id.source,
        NormalizedTranscriptEvent::Gap(gap) => &gap.source,
        NormalizedTranscriptEvent::End(outcome) => &outcome.source.identity,
    }
}

#[derive(Default)]
struct Events {
    messages: Vec<ImportedMessage>,
    observations: Vec<ImportedObservation>,
    gaps: Vec<NormalizedTranscriptGap>,
    ends: Vec<NormalizedTranscriptOutcome>,
}

impl Events {
    fn accept(&mut self, event: NormalizedTranscriptEvent) {
        match event {
            NormalizedTranscriptEvent::Message(message) => self.messages.push(message),
            NormalizedTranscriptEvent::Observation(observation) => {
                self.observations.push(observation);
            }
            NormalizedTranscriptEvent::Gap(gap) => self.gaps.push(gap),
            NormalizedTranscriptEvent::End(outcome) => self.ends.push(outcome),
        }
    }
}

#[test]
fn all_six_profiles_mix_exact_and_discovered_sources_in_manifest_order() {
    let directory = tempfile::tempdir().unwrap();
    let exact: Vec<_> = [0, 2, 4]
        .into_iter()
        .map(|index| {
            let format = FORMATS[index];
            selected(
                directory.path(),
                &format!("selected-{index}"),
                format,
                &healthy_rows(format, &format!("native answer {index}")),
            )
        })
        .collect();
    let guarded: Vec<_> = [1, 3, 5]
        .into_iter()
        .map(|index| {
            let format = FORMATS[index];
            discovered(
                directory.path(),
                &format!("guarded-{index}"),
                format,
                &healthy_rows(format, &format!("native answer {index}")),
            )
        })
        .collect();
    let manifest = [
        NativeTranscriptSelection::selected(&exact[0], FORMATS[0]),
        NativeTranscriptSelection::discovered(&guarded[0], FORMATS[1]),
        NativeTranscriptSelection::selected(&exact[1], FORMATS[2]),
        NativeTranscriptSelection::discovered(&guarded[1], FORMATS[3]),
        NativeTranscriptSelection::selected(&exact[2], FORMATS[4]),
        NativeTranscriptSelection::discovered(&guarded[2], FORMATS[5]),
    ];
    let selections = [
        &exact[0],
        guarded[0].selected_file(),
        &exact[1],
        guarded[1].selected_file(),
        &exact[2],
        guarded[2].selected_file(),
    ];
    // Conversion preserves shared bounds while each manifest entry still
    // supplies its own wire profile, including two profiles per product.
    let shared = NormalizedImportOptions {
        format: NativeTranscriptFormat::CodexExec,
        max_messages: 1,
        max_messages_per_record: 1,
        max_sessions: 1,
        max_native_items: 8,
        max_native_bytes: 8192,
        max_provenance_links: 32,
        ..NormalizedImportOptions::default()
    };
    let settings = NormalizedBatchOptions::from(shared);
    let expected: Vec<CollectedNormalizedTranscript> = selections
        .iter()
        .zip(FORMATS)
        .map(|(selection, format)| {
            let bytes = fs::read(&selection.path).unwrap();
            collect_normalized_jsonl(
                bytes.as_slice(),
                &selection.source,
                NormalizedImportOptions { format, ..shared },
            )
            .unwrap()
        })
        .collect();
    let collected = collect_normalized_jsonl_batch(&manifest, settings).unwrap();
    assert_eq!(json!(collected), json!(expected));
    assert_eq!(collected.len(), FORMATS.len());
    for (index, imported) in collected.iter().enumerate() {
        assert_eq!(
            imported.outcome.status,
            TranscriptStatus::Complete,
            "{index}: {:?}",
            imported.gaps
        );
        assert_eq!(imported.outcome.format, FORMATS[index]);
        assert!(imported.outcome.reached_eof);
        assert!(imported.gaps.is_empty());
        assert_eq!(imported.messages.len(), 1);
        let message = &imported.messages[0];
        assert_eq!(message.message.content, format!("native answer {index}"));
        assert_eq!(message.message.idx, 0);
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some(SESSION)
        );
        assert_eq!(message.id.format, FORMATS[index]);
        assert_eq!(message.conversation.format, FORMATS[index]);
        assert_eq!(message.id.record.source, selections[index].source.identity);
        assert_eq!(message.workspace, selections[index].source.workspace);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        let bytes = fs::read(&selections[index].path).unwrap();
        let span = message.id.record.span;
        let _: Value = serde_json::from_slice(
            &bytes[usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()],
        )
        .unwrap();
        assert!(message.supporting_records.iter().all(|record| {
            record.source == selections[index].source.identity && record != &message.id.record
        }));
    }
    assert_ne!(
        collected[0].messages[0].conversation,
        collected[1].messages[0].conversation
    );
    assert_ne!(
        collected[2].messages[0].conversation,
        collected[3].messages[0].conversation
    );
    assert_eq!(
        collected[1].messages[0].message.author.as_deref(),
        Some("sdk-model")
    );

    let mut events = Events::default();
    let mut completed = 0;
    let outcomes = stream_normalized_jsonl_batch(&manifest, settings, &mut |event| {
        assert_eq!(event_source(&event), &selections[completed].source.identity);
        if matches!(&event, NormalizedTranscriptEvent::End(_)) {
            completed += 1;
        }
        events.accept(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(completed, manifest.len());
    assert_eq!(outcomes, events.ends);
    assert_eq!(
        outcomes,
        collected
            .iter()
            .map(|source| source.outcome.clone())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        json!(events.messages),
        json!(
            collected
                .iter()
                .flat_map(|source| &source.messages)
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        json!(events.observations),
        json!(
            collected
                .iter()
                .flat_map(|source| &source.observations)
                .collect::<Vec<_>>()
        )
    );
    assert!(events.gaps.is_empty());
}

#[test]
fn unavailable_and_partial_sources_keep_their_place_without_poisoning_healthy_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let claude = selected(
        directory.path(),
        "claude",
        FORMATS[0],
        &healthy_rows(FORMATS[0], "first healthy source"),
    );
    let missing = SelectedTranscriptFile {
        path: directory.path().join("missing-codex.jsonl"),
        source: source("missing-codex", NativeTranscriptFormat::CodexRollout),
    };
    let pi = discovered(
        directory.path(),
        "headerless-pi",
        FORMATS[4],
        &[pi_message("answer", None, "partial Pi history")],
    );
    let omp = discovered(
        directory.path(),
        "healthy-omp",
        FORMATS[5],
        &healthy_rows(FORMATS[5], "last healthy source"),
    );
    let manifest = [
        NativeTranscriptSelection::selected(&claude, FORMATS[0]),
        NativeTranscriptSelection::selected(&missing, FORMATS[3]),
        NativeTranscriptSelection::discovered(&pi, FORMATS[4]),
        NativeTranscriptSelection::discovered(&omp, FORMATS[5]),
    ];
    let results =
        collect_normalized_jsonl_batch(&manifest, NormalizedBatchOptions::default()).unwrap();
    assert_eq!(results.len(), 4);
    assert_eq!(
        results
            .iter()
            .map(|source| source.outcome.status)
            .collect::<Vec<_>>(),
        [
            TranscriptStatus::Complete,
            TranscriptStatus::Unavailable,
            TranscriptStatus::Partial,
            TranscriptStatus::Complete,
        ]
    );
    assert_eq!(
        results[0].messages[0].message.content,
        "first healthy source"
    );
    assert!(results[1].messages.is_empty());
    assert!(results[1].observations.is_empty());
    assert_eq!(results[1].outcome.source, missing.source);
    assert!(!results[1].outcome.reached_eof);
    assert!(
        results[1]
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::ReadError))
    );
    assert_eq!(results[2].messages[0].message.content, "partial Pi history");
    assert!(
        results[2]
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
    );
    assert_eq!(
        results[3].messages[0].message.content,
        "last healthy source"
    );
    assert_eq!(results[3].messages[0].message.idx, 0);
    assert!(results[3].gaps.is_empty());
}

fn preflight_rejects(manifest: &[NativeTranscriptSelection<'_>], settings: NormalizedBatchOptions) {
    assert!(
        stream_normalized_jsonl_batch(manifest, settings, &mut |_| {
            panic!("invalid manifest reached file delivery")
        })
        .is_err()
    );
    assert!(collect_normalized_jsonl_batch(manifest, settings).is_err());
}

#[test]
fn the_whole_manifest_is_validated_before_unavailable_or_healthy_sources_are_opened() {
    let directory = tempfile::tempdir().unwrap();
    let early = SelectedTranscriptFile {
        path: directory.path().join("not-created.jsonl"),
        source: source("early", FORMATS[0]),
    };
    let mut later = SelectedTranscriptFile {
        path: directory.path().join("also-not-created.jsonl"),
        source: source("later", FORMATS[4]),
    };
    later.source.identity.provider = "codex".into();
    preflight_rejects(
        &[
            NativeTranscriptSelection::selected(&early, FORMATS[0]),
            NativeTranscriptSelection::selected(&later, FORMATS[4]),
        ],
        NormalizedBatchOptions::default(),
    );

    later.source = source("later", FORMATS[4]);
    later.source.identity.principal_id.clear();
    preflight_rejects(
        &[
            NativeTranscriptSelection::selected(&early, FORMATS[0]),
            NativeTranscriptSelection::selected(&later, FORMATS[4]),
        ],
        NormalizedBatchOptions::default(),
    );

    let manifest = [NativeTranscriptSelection::selected(&early, FORMATS[0])];
    preflight_rejects(
        &manifest,
        NormalizedBatchOptions {
            max_messages: u64::MAX,
            ..NormalizedBatchOptions::default()
        },
    );

    let guarded = discovered(
        directory.path(),
        "guarded",
        FORMATS[1],
        &healthy_rows(FORMATS[1], "valid SDK source"),
    );
    let valid_later = SelectedTranscriptFile {
        path: directory.path().join("not-opened.jsonl"),
        source: source("valid-later", FORMATS[5]),
    };
    let mixed = [
        NativeTranscriptSelection::selected(&early, FORMATS[0]),
        NativeTranscriptSelection::discovered(&guarded, FORMATS[1]),
        NativeTranscriptSelection::selected(&valid_later, FORMATS[5]),
    ];
    let mut bounded = NormalizedBatchOptions::default();
    bounded.transcript.limits.max_sources = 2;
    preflight_rejects(&mixed, bounded);
}

#[test]
fn duplicate_source_identity_is_rejected_across_profiles_and_selection_kinds() {
    let directory = tempfile::tempdir().unwrap();
    let first = selected(
        directory.path(),
        "same-owner",
        FORMATS[0],
        &healthy_rows(FORMATS[0], "must not be delivered"),
    );
    let mut duplicate = first.clone();
    duplicate.path = directory.path().join("different-path.jsonl");
    duplicate.source.workspace = Some("/different/display-workspace".into());
    preflight_rejects(
        &[
            NativeTranscriptSelection::selected(&first, FORMATS[0]),
            NativeTranscriptSelection::selected(&duplicate, FORMATS[1]),
        ],
        NormalizedBatchOptions::default(),
    );

    let guarded = discovered(
        directory.path(),
        "same-guarded-owner",
        FORMATS[0],
        &healthy_rows(FORMATS[0], "must not escape preflight"),
    );
    let alias = guarded.selected_file().clone();
    preflight_rejects(
        &[
            NativeTranscriptSelection::discovered(&guarded, FORMATS[0]),
            NativeTranscriptSelection::selected(&alias, FORMATS[1]),
        ],
        NormalizedBatchOptions::default(),
    );
}

#[test]
fn empty_manifest_never_expands_to_ambient_sources() {
    let mut settings = NormalizedBatchOptions::default();
    settings.transcript.limits.max_sources = 0;
    assert!(
        collect_normalized_jsonl_batch(&[], settings)
            .unwrap()
            .is_empty()
    );
    assert!(
        stream_normalized_jsonl_batch(&[], settings, &mut |_| {
            panic!("empty native manifest produced an event")
        })
        .unwrap()
        .is_empty()
    );
}

#[test]
fn identical_native_sessions_and_byte_spans_remain_separate_across_principals_and_products() {
    let directory = tempfile::tempdir().unwrap();
    let bytes = healthy_rows(FORMATS[4], "identical native answer");
    let mut first = selected(directory.path(), "first", FORMATS[4], &bytes);
    let mut second = selected(directory.path(), "second", FORMATS[4], &bytes);
    let mut third = selected(directory.path(), "third", FORMATS[5], &bytes);
    for selection in [&mut first, &mut second, &mut third] {
        selection.source.identity.source_id = "same-source-name".into();
    }
    first.source.identity.principal_id = "account-a".into();
    second.source.identity.principal_id = "account-b".into();
    third.source.identity.principal_id = "account-a".into();
    let manifest = [
        NativeTranscriptSelection::selected(&first, FORMATS[4]),
        NativeTranscriptSelection::selected(&second, FORMATS[4]),
        NativeTranscriptSelection::selected(&third, FORMATS[5]),
    ];
    let results = collect_normalized_jsonl_batch(
        &manifest,
        NormalizedBatchOptions {
            max_messages: 1,
            max_sessions: 1,
            ..NormalizedBatchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(results.len(), 3);
    let mut external_ids = Vec::new();
    for (result, selection) in results.iter().zip([&first, &second, &third]) {
        assert_eq!(result.outcome.status, TranscriptStatus::Complete);
        assert_eq!(result.messages.len(), 1);
        let message = &result.messages[0];
        assert_eq!(message.message.idx, 0);
        assert_eq!(
            message.conversation.native_session_id.as_deref(),
            Some(SESSION)
        );
        assert_eq!(message.id.record.source, selection.source.identity);
        assert_eq!(message.workspace, selection.source.workspace);
        assert_eq!(message.authority, ImportAuthority::ObserveOnly);
        assert!(
            message
                .supporting_records
                .iter()
                .all(|record| record.source == selection.source.identity)
        );
        let conversations = result.clone().into_conversations(&selection.path);
        assert_eq!(conversations.conversations.len(), 1);
        external_ids.push(
            conversations.conversations[0]
                .conversation
                .external_id
                .clone(),
        );
    }
    for left in 0..results.len() {
        for right in left + 1..results.len() {
            assert_eq!(
                results[left].messages[0].id.record.span,
                results[right].messages[0].id.record.span
            );
            assert_ne!(results[left].messages[0].id, results[right].messages[0].id);
            assert_ne!(
                results[left].messages[0].conversation,
                results[right].messages[0].conversation
            );
            assert_ne!(external_ids[left], external_ids[right]);
        }
    }
}

#[test]
fn native_and_framing_limits_reset_for_each_source_and_allow_healthy_siblings() {
    let mut larger_archive = healthy_rows(FORMATS[4], "first saved reply");
    larger_archive.push(pi_message("second", Some("answer"), "second saved reply"));
    let mut fanout = claude_message(SESSION, "parent text");
    fanout["message"]["content"] = json!([
        {"type":"text", "text":"parent text"},
        {"type":"tool_result", "tool_use_id":"call", "content":"tool result"}
    ]);
    let mut framing = NormalizedBatchOptions::default();
    framing.transcript.limits.max_records = 2;
    let cases = [
        (
            NormalizedBatchOptions {
                max_messages: 1,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[0],
            vec![
                claude_message(SESSION, "first"),
                claude_message(SESSION, "over limit"),
            ],
            FORMATS[5],
            NormalizedGapKind::MessageLimit,
        ),
        (
            NormalizedBatchOptions {
                max_messages_per_record: 1,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[0],
            vec![fanout],
            FORMATS[5],
            NormalizedGapKind::MessageLimit,
        ),
        (
            NormalizedBatchOptions {
                max_sessions: 1,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[0],
            vec![
                claude_message("first-session", "first"),
                claude_message("second-session", "over limit"),
            ],
            FORMATS[1],
            NormalizedGapKind::SessionLimit,
        ),
        (
            NormalizedBatchOptions {
                max_native_items: 2,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[4],
            larger_archive.clone(),
            FORMATS[5],
            NormalizedGapKind::ItemLimit,
        ),
        (
            NormalizedBatchOptions {
                max_native_bytes: 512,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[4],
            healthy_rows(FORMATS[4], &"large saved reply ".repeat(256)),
            FORMATS[5],
            NormalizedGapKind::ItemLimit,
        ),
        (
            NormalizedBatchOptions {
                max_provenance_links: 1,
                ..NormalizedBatchOptions::default()
            },
            FORMATS[4],
            larger_archive,
            FORMATS[5],
            NormalizedGapKind::ProvenanceLimit,
        ),
        (
            framing,
            FORMATS[2],
            healthy_rows(FORMATS[2], "not complete yet"),
            FORMATS[5],
            NormalizedGapKind::Framing(TranscriptGapKind::RecordLimit),
        ),
    ];
    for (index, (settings, limited_format, limited_rows, healthy_format, expected_gap)) in
        cases.into_iter().enumerate()
    {
        let directory = tempfile::tempdir().unwrap();
        let limited = selected(directory.path(), "limited", limited_format, &limited_rows);
        let healthy = discovered(
            directory.path(),
            "healthy",
            healthy_format,
            &healthy_rows(healthy_format, "healthy sibling"),
        );
        let manifest = [
            NativeTranscriptSelection::selected(&limited, limited_format),
            NativeTranscriptSelection::discovered(&healthy, healthy_format),
        ];
        let results = collect_normalized_jsonl_batch(&manifest, settings).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].outcome.status,
            TranscriptStatus::Limited,
            "case {index}: {:?}",
            results[0].gaps
        );
        assert!(
            results[0].gaps.iter().any(|gap| gap.kind == expected_gap),
            "case {index}: {:?}",
            results[0].gaps
        );
        assert_eq!(
            results[1].outcome.status,
            TranscriptStatus::Complete,
            "case {index}: {:?}",
            results[1].gaps
        );
        assert_eq!(results[1].messages.len(), 1);
        assert_eq!(results[1].messages[0].message.content, "healthy sibling");
        assert_eq!(results[1].messages[0].message.idx, 0);
        assert_eq!(results[1].outcome.source, healthy.selected_file().source);
        assert!(results[1].gaps.is_empty());
    }
}

#[test]
fn discovered_snapshot_changes_are_reported_before_projection_without_rebinding_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let prefix = selected(
        directory.path(),
        "prefix",
        FORMATS[0],
        &healthy_rows(FORMATS[0], "prefix remains healthy"),
    );
    let changed = discovered(
        directory.path(),
        "changed",
        FORMATS[4],
        &healthy_rows(FORMATS[4], "original saved reply"),
    );
    let healthy = discovered(
        directory.path(),
        "healthy",
        FORMATS[5],
        &healthy_rows(FORMATS[5], "healthy discovered reply"),
    );
    fs::write(
        &changed.selected_file().path,
        jsonl(&healthy_rows(
            FORMATS[4],
            "replacement bytes must not use the discovered identity",
        )),
    )
    .unwrap();
    let manifest = [
        NativeTranscriptSelection::selected(&prefix, FORMATS[0]),
        NativeTranscriptSelection::discovered(&changed, FORMATS[4]),
        NativeTranscriptSelection::discovered(&healthy, FORMATS[5]),
    ];
    let results =
        collect_normalized_jsonl_batch(&manifest, NormalizedBatchOptions::default()).unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].outcome.status, TranscriptStatus::Complete);
    assert_eq!(results[1].outcome.status, TranscriptStatus::Changed);
    assert_eq!(results[1].outcome.source, changed.selected_file().source);
    assert_eq!(results[1].outcome.bytes_consumed, 0);
    assert_eq!(results[1].outcome.records_observed, 0);
    assert!(results[1].messages.is_empty());
    assert!(results[1].observations.is_empty());
    assert!(
        results[1]
            .gaps
            .iter()
            .any(|gap| gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged))
    );
    assert_eq!(results[2].outcome.status, TranscriptStatus::Complete);
    assert_eq!(
        results[2].messages[0].message.content,
        "healthy discovered reply"
    );
    assert_eq!(results[2].messages[0].message.idx, 0);
}

#[test]
fn cancellation_during_deferred_messages_or_end_stops_the_batch_and_replays_exactly() {
    let directory = tempfile::tempdir().unwrap();
    let mut archive = healthy_rows(FORMATS[4], "first deferred reply");
    archive.push(pi_message("next", Some("answer"), "second deferred reply"));
    let first = selected(directory.path(), "deferred-first", FORMATS[4], &archive);
    let later = discovered(
        directory.path(),
        "sdk-later",
        FORMATS[1],
        &healthy_rows(FORMATS[1], "later source must wait"),
    );
    let manifest = [
        NativeTranscriptSelection::selected(&first, FORMATS[4]),
        NativeTranscriptSelection::discovered(&later, FORMATS[1]),
    ];
    let settings = NormalizedBatchOptions::default();
    let expected = collect_normalized_jsonl_batch(&manifest, settings).unwrap();
    assert_eq!(expected[0].messages.len(), 2);
    for cancel_on_end in [false, true] {
        let mut events = Events::default();
        let error = stream_normalized_jsonl_batch(&manifest, settings, &mut |event| {
            assert_eq!(
                event_source(&event),
                &first.source.identity,
                "cancellation reached a later source"
            );
            let cancel = if cancel_on_end {
                matches!(&event, NormalizedTranscriptEvent::End(_))
            } else {
                matches!(&event, NormalizedTranscriptEvent::Message(_))
            };
            events.accept(event);
            if cancel {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "consumer cancelled native batch",
                )
                .into())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().to_string(),
            "consumer cancelled native batch"
        );
        assert_eq!(events.messages[0].id, expected[0].messages[0].id);
        if cancel_on_end {
            assert_eq!(events.messages.len(), 2);
            assert_eq!(events.ends.len(), 1);
        } else {
            assert_eq!(events.messages.len(), 1);
            assert!(events.ends.is_empty());
        }
        let retry = collect_normalized_jsonl_batch(&manifest, settings).unwrap();
        assert_eq!(json!(retry), json!(expected));
    }
}

#[test]
fn changes_during_a_deferred_message_stop_that_source_but_keep_healthy_siblings() {
    let directory = tempfile::tempdir().unwrap();
    let mut archive = healthy_rows(FORMATS[4], "first deferred reply");
    archive.push(pi_message(
        "next",
        Some("answer"),
        "must not be delivered after mutation",
    ));
    let first = selected(directory.path(), "changing-first", FORMATS[4], &archive);
    let healthy = discovered(
        directory.path(),
        "healthy-later",
        FORMATS[5],
        &healthy_rows(FORMATS[5], "healthy after source changed"),
    );
    let manifest = [
        NativeTranscriptSelection::selected(&first, FORMATS[4]),
        NativeTranscriptSelection::discovered(&healthy, FORMATS[5]),
    ];
    let mut events = Events::default();
    let mut mutated = false;
    let outcomes =
        stream_normalized_jsonl_batch(&manifest, NormalizedBatchOptions::default(), &mut |event| {
            if let NormalizedTranscriptEvent::Message(message) = &event {
                if message.id.record.source == first.source.identity {
                    assert!(
                        !mutated,
                        "changed source delivered another canonical message"
                    );
                    let mut replacement = jsonl(&archive);
                    replacement.push(b'\n');
                    fs::write(&first.path, replacement)?;
                    mutated = true;
                }
            }
            events.accept(event);
            Ok(())
        })
        .unwrap();
    assert!(mutated);
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes, events.ends);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert_eq!(outcomes[0].messages_emitted, 1);
    assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
    assert_eq!(outcomes[1].messages_emitted, 1);
    assert_eq!(events.messages.len(), 2);
    assert_eq!(
        events.messages[1].message.content,
        "healthy after source changed"
    );
    assert_eq!(events.messages[1].message.idx, 0);
    assert_eq!(
        events.messages[1].id.record.source,
        healthy.selected_file().source.identity
    );
    assert!(
        events
            .gaps
            .iter()
            .any(|gap| gap.source == first.source.identity
                && gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged))
    );
}

#[test]
fn mutation_inside_exact_or_discovered_end_callbacks_rejects_the_receipt_and_later_files() {
    for guarded_first in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut archive = healthy_rows(FORMATS[4], "first deferred reply");
        archive.push(pi_message("next", Some("answer"), "second deferred reply"));
        let plain = selected(directory.path(), "plain-first", FORMATS[4], &archive);
        let guarded = discovered(directory.path(), "guarded-first", FORMATS[4], &archive);
        let later = selected(
            directory.path(),
            "later",
            FORMATS[2],
            &healthy_rows(FORMATS[2], "must not be delivered"),
        );
        let first = if guarded_first {
            NativeTranscriptSelection::discovered(&guarded, FORMATS[4])
        } else {
            NativeTranscriptSelection::selected(&plain, FORMATS[4])
        };
        let selected = if guarded_first {
            guarded.selected_file()
        } else {
            &plain
        };
        let manifest = [
            first,
            NativeTranscriptSelection::selected(&later, FORMATS[2]),
        ];
        let mut events = Events::default();
        let mut mutated = false;
        let error = stream_normalized_jsonl_batch(
            &manifest,
            NormalizedBatchOptions::default(),
            &mut |event| {
                assert!(
                    !mutated,
                    "another event followed the rejected completion callback"
                );
                assert_eq!(
                    event_source(&event),
                    &selected.source.identity,
                    "later source was opened after a changed terminal receipt"
                );
                if let NormalizedTranscriptEvent::End(outcome) = &event {
                    assert_eq!(outcome.status, TranscriptStatus::Complete);
                    let mut replacement = jsonl(&archive);
                    replacement.push(b'\n');
                    fs::write(&selected.path, replacement)?;
                    mutated = true;
                }
                events.accept(event);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(mutated);
        assert!(
            error.to_string().contains("completion callback"),
            "{error:#}"
        );
        assert_eq!(events.messages.len(), 2);
        assert_eq!(events.ends.len(), 1);
    }
}
