//! Selected Pi-family snapshots preserve the scanner's complete branch archive
//! and native usage accounting with replayable, original source positions.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read};
use std::path::Path;

use franken_agent_detection::transcript::normalized::{
    CollectedNormalizedTranscript, ImportedMessage, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, NormalizedPageOptions, NormalizedTranscriptCursor,
    NormalizedTranscriptEvent, NormalizedTranscriptGap, NormalizedTranscriptOutcome,
    collect_normalized_jsonl, stream_normalized_jsonl, stream_normalized_jsonl_file_page,
    stream_normalized_jsonl_page,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptGapKind, TranscriptIdentity,
    TranscriptSource, TranscriptStatus,
};
use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, PiAgentConnector, ScanContext, ScanRoot,
    TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};

const FORMATS: [NativeTranscriptFormat; 2] = [
    NativeTranscriptFormat::PiAgent,
    NativeTranscriptFormat::OhMyPi,
];
const SESSION: &str = "selected-pi-archive";
const STAMP: &str = "2026-12-01T10:00:00Z";

fn provider(format: NativeTranscriptFormat) -> &'static str {
    match format {
        NativeTranscriptFormat::PiAgent => "pi_agent",
        NativeTranscriptFormat::OhMyPi => "omp",
        _ => panic!("not a Pi-family profile"),
    }
}

fn source(format: NativeTranscriptFormat) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "explicit-pi-snapshot".into(),
            principal_id: "archive-owner".into(),
            revision: "snapshot-1".into(),
            provider: provider(format).into(),
            provider_version: "native-contract-fixture-1".into(),
        },
        workspace: Some("/caller/selected-workspace".into()),
    }
}

fn options(format: NativeTranscriptFormat) -> NormalizedImportOptions {
    NormalizedImportOptions {
        format,
        ..NormalizedImportOptions::default()
    }
}

fn header() -> Value {
    json!({"type":"session", "version":3, "id":SESSION,
        "timestamp":STAMP, "cwd":"/native/original", "provider":"anthropic",
        "modelId":"root-model"})
}

fn entry(id: &str, parent: Option<&str>, role: &str, content: Value) -> Value {
    json!({"type":"message", "id":id, "parentId":parent, "timestamp":STAMP,
        "message":{"role":role, "content":content}})
}

fn model(id: &str, parent: &str, provider: &str, model: &str) -> Value {
    json!({"type":"model_change", "id":id, "parentId":parent,
        "timestamp":STAMP, "provider":provider, "modelId":model})
}

fn usage(input: i64, output: i64, cached: i64, written: i64) -> Value {
    json!({"input":input, "output":output, "cacheRead":cached, "cacheWrite":written,
        "totalTokens":input+output+cached+written,
        "cost":{"input":0.01, "output":0.02, "cacheRead":0.03, "cacheWrite":0.04,
            "total":0.1}})
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn simple_rows() -> Vec<Value> {
    vec![
        header(),
        entry("user", None, "user", json!("Review this archive")),
        entry("answer", Some("user"), "assistant", json!("Saved answer")),
    ]
}

fn branch_rows() -> Vec<Value> {
    vec![
        header(),
        entry(
            "system",
            None,
            "system",
            json!("SYSTEM_PROMPT_NOT_CONVERSATION"),
        ),
        entry(
            "user",
            Some("system"),
            "user",
            json!("Compare the alternatives"),
        ),
        model("model-b", "user", "google", "branch-b-model"),
        entry(
            "answer-b",
            Some("model-b"),
            "assistant",
            json!("Original B answer"),
        ),
        model("model-a", "user", "openai", "branch-a-model"),
        entry(
            "answer-a",
            Some("model-a"),
            "assistant",
            json!("Archived A answer"),
        ),
        json!({"type":"branch_summary", "id":"summary", "parentId":"answer-b",
            "timestamp":STAMP, "fromId":"answer-a", "summary":"Returned to branch B"}),
        entry(
            "continued-b",
            Some("summary"),
            "assistant",
            json!([
                {"type":"thinking", "thinking":"Inspect the selected branch"},
                {"type":"toolCall", "id":"call-read", "name":"read",
                    "arguments":{"path":"src/parser.rs", "offset":7}},
                {"type":"text", "text":"Continued B answer"}
            ]),
        ),
        json!({"type":"compaction", "id":"compact", "parentId":"continued-b",
            "timestamp":STAMP, "summary":"Kept branch B context", "firstKeptEntryId":"answer-b",
            "tokensBefore":50000, "systemMessage":{"role":"system",
                "content":"CHECKPOINT_PROMPT_NOT_CONVERSATION"}}),
        json!({"type":"custom_message", "id":"custom", "parentId":"compact",
            "timestamp":STAMP, "customType":"review.note", "content":"Injected review context",
            "display":true}),
        json!({"type":"context_edit", "id":"edit", "parentId":"custom",
            "timestamp":STAMP, "targetId":"answer-b", "replacement":null}),
        entry(
            "followup",
            Some("edit"),
            "user",
            json!("Continue with the chosen branch"),
        ),
    ]
}

fn import(format: NativeTranscriptFormat, bytes: &[u8]) -> CollectedNormalizedTranscript {
    collect_normalized_jsonl(bytes, &source(format), options(format)).unwrap()
}

fn scan(format: NativeTranscriptFormat, bytes: &[u8]) -> NormalizedConversation {
    let directory = tempfile::tempdir().unwrap();
    let marker = if format == NativeTranscriptFormat::PiAgent {
        ".pi"
    } else {
        ".omp"
    };
    let path = directory
        .path()
        .join(marker)
        .join("agent/sessions/project/2026-12-01T10-00-00_selected.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    let context = ScanContext::with_roots(
        directory.path().join("unused-index"),
        vec![ScanRoot::local(path)],
        None,
    );
    let connector: Box<dyn Connector> = if format == NativeTranscriptFormat::PiAgent {
        Box::new(PiAgentConnector::new())
    } else {
        Box::new(OmpConnector::new())
    };
    let mut conversations = connector.scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations.pop().unwrap()
}

fn assert_scanner_parity(
    format: NativeTranscriptFormat,
    bytes: &[u8],
) -> CollectedNormalizedTranscript {
    let imported = import(format, bytes);
    let native = scan(format, bytes);
    assert_eq!(
        imported.messages.len(),
        native.messages.len(),
        "gaps: {:?}",
        imported.gaps
    );
    for (imported, native) in imported.messages.iter().zip(native.messages) {
        assert_eq!(
            serde_json::to_value(&imported.message).unwrap(),
            serde_json::to_value(native).unwrap()
        );
    }
    imported
}

fn message<'a>(imported: &'a CollectedNormalizedTranscript, id: &str) -> &'a ImportedMessage {
    imported
        .messages
        .iter()
        .find(|message| message.message.extra["cass"]["entry_id"] == id)
        .unwrap()
}

fn physical_line(bytes: &[u8], offset: u64) -> u64 {
    u64::try_from(
        bytes[..usize::try_from(offset).unwrap()]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count(),
    )
    .unwrap()
        + 1
}

fn primary_value(bytes: &[u8], message: &ImportedMessage) -> Value {
    let span = message.id.record.span;
    assert!(span.start < span.end && span.end <= u64::try_from(bytes.len()).unwrap());
    assert_eq!(message.line, physical_line(bytes, span.start));
    assert_eq!(message.message.extra["cass"]["source_line"], message.line);
    serde_json::from_slice(
        &bytes[usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()],
    )
    .unwrap()
}

fn supporting_lines(bytes: &[u8], message: &ImportedMessage) -> Vec<u64> {
    let mut previous = None;
    message
        .supporting_records
        .iter()
        .map(|record| {
            assert_eq!(record.source, message.id.record.source);
            assert_eq!(record.decoder_version, message.id.record.decoder_version);
            assert_ne!(record, &message.id.record);
            let position = (record.span.start, record.span.end);
            assert!(
                previous.is_none_or(|old| old < position),
                "support must be sorted and unique"
            );
            previous = Some(position);
            assert!(
                record.span.start < record.span.end
                    && record.span.end <= u64::try_from(bytes.len()).unwrap()
            );
            let _: Value = serde_json::from_slice(
                &bytes[usize::try_from(record.span.start).unwrap()
                    ..usize::try_from(record.span.end).unwrap()],
            )
            .unwrap();
            physical_line(bytes, record.span.start)
        })
        .collect()
}

#[derive(Default)]
struct Events {
    ordered: Vec<Value>,
    messages: Vec<ImportedMessage>,
    gaps: Vec<NormalizedTranscriptGap>,
    ends: Vec<NormalizedTranscriptOutcome>,
}

impl Events {
    fn accept(&mut self, event: NormalizedTranscriptEvent) -> anyhow::Result<()> {
        match event {
            NormalizedTranscriptEvent::End(outcome) => self.ends.push(outcome),
            event => {
                self.ordered.push(serde_json::to_value(&event)?);
                match event {
                    NormalizedTranscriptEvent::Message(message) => self.messages.push(message),
                    NormalizedTranscriptEvent::Gap(gap) => self.gaps.push(gap),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

fn assert_pages_match(
    bytes: &[u8],
    settings: NormalizedImportOptions,
    lines_per_page: u64,
) -> Events {
    let selected = source(settings.format);
    let mut expected = Events::default();
    let outcome = stream_normalized_jsonl(bytes, &selected, settings, &mut |event| {
        expected.accept(event)
    })
    .unwrap();
    let mut cursor: Option<NormalizedTranscriptCursor> = None;
    let mut actual = Events::default();
    let maximum_pages = bytes.iter().filter(|byte| **byte == b'\n').count() + 2;
    for _ in 0..maximum_pages {
        let page = stream_normalized_jsonl_page(
            &mut Cursor::new(bytes),
            &selected,
            NormalizedPageOptions {
                import: settings,
                lines_per_page,
            },
            cursor.as_ref(),
            &mut |event| actual.accept(event),
        )
        .unwrap();
        assert_eq!(actual.ends.last(), Some(&page.outcome));
        let Some(next) = page.continuation else {
            assert_eq!(page.outcome, outcome);
            assert_eq!(actual.ordered, expected.ordered);
            return actual;
        };
        assert_eq!(page.outcome.status, TranscriptStatus::Limited);
        assert!(!page.outcome.reached_eof);
        assert_eq!(page.outcome.messages_emitted, 0);
        assert!(
            actual.messages.is_empty(),
            "native branch selection must wait for actual EOF"
        );
        assert_eq!(next.messages_emitted(), 0);
        if let Some(previous) = &cursor {
            assert!(next.byte_offset() > previous.byte_offset());
        }
        cursor = Some(serde_json::from_slice(&serde_json::to_vec(&next).unwrap()).unwrap());
    }
    panic!("archive pagination did not reach a final outcome");
}

#[test]
fn both_profiles_preserve_native_branches_model_inheritance_and_context_reconstruction() {
    let bytes = jsonl(&branch_rows());
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(imported.outcome.reached_eof);
        assert!(imported.gaps.is_empty());
        assert_eq!(imported.messages.len(), 8);
        let archived = message(&imported, "answer-a");
        assert_eq!(archived.message.author.as_deref(), Some("branch-a-model"));
        assert_eq!(archived.message.extra["cass"]["on_active_branch"], false);
        let continued = message(&imported, "continued-b");
        assert_eq!(continued.message.author.as_deref(), Some("branch-b-model"));
        assert_eq!(continued.message.extra["cass"]["provider"], "google");
        assert_eq!(continued.message.invocations.len(), 1);
        assert_eq!(continued.message.invocations[0].name, "read");
        assert_eq!(
            continued.message.invocations[0].arguments.as_ref().unwrap()["offset"],
            7
        );
        assert_eq!(continued.message.extra["cass"]["in_active_context"], true);
        let edited = message(&imported, "answer-b");
        assert_eq!(edited.message.content, "Original B answer");
        assert_eq!(edited.message.extra["cass"]["on_active_branch"], true);
        assert_eq!(edited.message.extra["cass"]["in_active_context"], false);
        assert_eq!(edited.message.extra["cass"]["context_edit"], "omitted");
        assert_eq!(
            message(&imported, "user").message.extra["cass"]["in_active_context"],
            false
        );
        let compact = message(&imported, "compact");
        assert_eq!(compact.message.role, "system");
        assert_eq!(
            compact.message.content,
            "[compaction] Kept branch B context"
        );
        assert_eq!(compact.message.extra["cass"]["system_checkpoint"], true);
        assert!(compact.message.extra.get("systemMessage").is_none());
        for (index, message) in imported.messages.iter().enumerate() {
            assert_eq!(message.message.idx, i64::try_from(index).unwrap());
            assert_eq!(message.id.record.source, source(format).identity);
            assert_eq!(message.conversation.source, source(format).identity);
            assert_eq!(message.conversation.format, format);
            assert_eq!(
                message.conversation.native_session_id.as_deref(),
                Some(SESSION)
            );
            assert_eq!(message.workspace, source(format).workspace);
            assert_eq!(message.authority, ImportAuthority::ObserveOnly);
            assert!(!message.message.content.contains("NOT_CONVERSATION"));
            primary_value(&bytes, message);
            supporting_lines(&bytes, message);
        }
        let origins = supporting_lines(&bytes, edited);
        assert!(origins.contains(&4), "inherited model needs its supplier");
        assert!(
            origins.contains(&10),
            "context membership needs its compaction"
        );
        assert!(origins.contains(&12), "omission needs its context edit");
    }
}

#[test]
fn saved_pi_leaf_and_workdir_keep_caller_authority_and_exact_context_contributors() {
    let format = NativeTranscriptFormat::PiAgent;
    let mut selected_header = header();
    selected_header["leafId"] = json!("answer");
    let rows = [
        selected_header,
        entry("user", None, "user", json!("Selected question")),
        model("model", "user", "openai", "saved-model"),
        entry(
            "answer",
            Some("model"),
            "assistant",
            json!("Selected answer"),
        ),
        json!({"type":"label", "id":"label", "parentId":"answer",
            "targetId":"answer", "label":"Reviewed"}),
        json!({"type":"custom", "id":"binding", "parentId":"label",
            "customType":"pi.session.workdir.v1", "data":{"originalCwd":"/native/original",
                "previousCwd":"/native/original", "cwd":"/native/relocated"}}),
    ];
    let bytes = jsonl(&rows);
    let native = scan(format, &bytes);
    assert_eq!(
        native.workspace.as_deref(),
        Some(Path::new("/native/relocated"))
    );
    let imported = assert_scanner_parity(format, &bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 2);
    assert_eq!(supporting_lines(&bytes, &imported.messages[0]), [1, 4, 6]);
    assert_eq!(
        supporting_lines(&bytes, &imported.messages[1]),
        [1, 3, 5, 6]
    );
    assert_eq!(primary_value(&bytes, &imported.messages[1])["id"], "answer");
    assert_eq!(
        imported.messages[1].message.extra["cass"]["label"],
        "Reviewed"
    );
    assert!(
        imported
            .messages
            .iter()
            .all(|message| message.workspace == source(format).workspace)
    );
    assert!(imported.observations.iter().all(|observation| {
        observation.workspace == source(format).workspace
            && observation.authority == ImportAuthority::ObserveOnly
    }));
    let supporting = imported.messages[1].supporting_records.clone();
    let converted = imported.into_conversations("/display-only/selected-pi.jsonl");
    assert_eq!(converted.conversations.len(), 1);
    assert_eq!(
        converted.conversations[0].conversation.workspace,
        source(format).workspace
    );
    assert_eq!(
        converted.conversations[0].conversation.messages[1].extra["cass"]["import"]["supporting_records"],
        serde_json::to_value(supporting).unwrap(),
    );
}

#[test]
fn legacy_linear_compaction_uses_original_ordinals_including_the_header() {
    let rows = [
        json!({"type":"session", "version":1, "id":SESSION, "timestamp":STAMP}),
        json!({"type":"message", "message":{"role":"user", "content":"Old turn"}}),
        json!({"type":"message", "message":{"role":"user", "content":"Kept turn"}}),
        json!({"type":"compaction", "summary":"Historical checkpoint", "firstKeptEntryIndex":2,
            "tokensBefore":100, "timestamp":STAMP}),
        json!({"type":"message", "message":{"role":"assistant", "content":"After checkpoint"}}),
    ];
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert_eq!(imported.messages.len(), 4);
        assert_eq!(
            imported.messages[0].message.extra["cass"]["in_active_context"],
            false
        );
        assert_eq!(
            imported.messages[1].message.extra["cass"]["in_active_context"],
            true
        );
        assert_eq!(imported.messages[2].message.role, "system");
        for (index, message) in imported.messages.iter().enumerate() {
            assert_eq!(message.source_ordinal, u64::try_from(index).unwrap() + 1);
            assert_eq!(message.line, u64::try_from(index).unwrap() + 2);
            assert_eq!(message.message.extra["cass"]["on_active_branch"], true);
        }
        assert_pages_match(&bytes, options(format), 1);
    }
}

fn omp_billing_rows() -> Vec<Value> {
    let mut old = entry(
        "old",
        Some("old-model"),
        "assistant",
        json!("Archived billed reply"),
    );
    old["message"]["usage"] = usage(4, 1, 0, 0);
    let mut current = entry(
        "current",
        Some("current-model"),
        "assistant",
        json!("Current billed reply"),
    );
    current["message"]["model"] = json!("current");
    current["message"]["provider"] = json!("openai");
    current["message"]["usage"] = usage(10, 2, 3, 1);
    let mut empty = entry("empty", Some("current"), "assistant", json!([]));
    empty["message"]["usage"] = usage(7, 0, 0, 0);
    let mut aborted = entry("aborted", Some("empty"), "assistant", json!([]));
    aborted["message"]["usage"] = usage(0, 0, 0, 0);
    aborted["message"]["stopReason"] = json!("aborted");
    vec![
        header(),
        entry("user", None, "user", json!("Review the parser")),
        json!({"type":"model_change", "id":"old-model", "parentId":"user", "model":"anthropic/old"}),
        old,
        json!({"type":"model_change", "id":"current-model", "parentId":"user", "model":"openai/current"}),
        current,
        empty,
        aborted,
        json!({"type":"model_usage", "id":"title-charge", "parentId":"old",
            "activeLeafId":"current", "timestamp":STAMP, "purpose":"title",
            "provider":"anthropic", "model":"side-model", "usage":usage(8,2,1,0),
            "completion":{"prompt":"BILLING_ONLY_PROMPT", "reply":"BILLING_ONLY_REPLY"}}),
        json!({"type":"model_usage", "id":"discarded-charge", "parentId":"old",
            "activeLeafId":"current", "timestamp":STAMP, "purpose":"discarded-turn",
            "provider":"anthropic", "model":"side-model", "usage":usage(7,1,0,0),
            "stopReason":"aborted", "errorMessage":"BILLING_ONLY_ERROR"}),
    ]
}

#[test]
fn omp_auxiliary_charges_and_billed_empty_replies_preserve_accounting_and_saved_leaf() {
    let format = NativeTranscriptFormat::OhMyPi;
    let bytes = jsonl(&omp_billing_rows());
    let imported = assert_scanner_parity(format, &bytes);
    assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
    assert_eq!(imported.messages.len(), 7);
    assert_eq!(
        message(&imported, "old").message.extra["cass"]["on_active_branch"],
        false
    );
    assert_eq!(
        message(&imported, "current").message.extra["cass"]["in_active_context"],
        true
    );
    assert_eq!(
        message(&imported, "empty").message.extra["cass"]["usage_only"],
        true
    );
    assert_eq!(
        message(&imported, "aborted").message.extra["cass"]["in_active_context"],
        false
    );
    let measurements: Vec<_> = imported
        .messages
        .iter()
        .map(|message| {
            extract_tokens_for_agent(
                "omp",
                &message.message.extra,
                &message.message.content,
                &message.message.role,
            )
        })
        .filter(|usage| usage.data_source == TokenDataSource::Api)
        .collect();
    assert_eq!(measurements.len(), 6);
    assert_eq!(
        measurements
            .iter()
            .map(|usage| usage.total_tokens().unwrap())
            .sum::<i64>(),
        47
    );
    for id in ["title-charge", "discarded-charge"] {
        let charge = message(&imported, id);
        assert_eq!(charge.message.role, "system");
        assert!(charge.message.content.is_empty());
        assert!(charge.message.invocations.is_empty());
        assert_eq!(charge.message.extra["cass"]["entry_kind"], "model_usage");
        assert_eq!(charge.message.extra["cass"]["in_active_context"], false);
        assert_eq!(charge.message.extra["cass"]["on_active_branch"], false);
        let usage = extract_tokens_for_agent("omp", &charge.message.extra, "", "system");
        assert_eq!(usage.model_name.as_deref(), Some("side-model"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert_eq!(primary_value(&bytes, charge)["id"], id);
    }
    let current = message(&imported, "current");
    assert!(
        supporting_lines(&bytes, current).contains(&10),
        "late billing row selected the native active leaf"
    );
    assert!(
        imported
            .messages
            .iter()
            .all(|message| !message.message.content.contains("BILLING_ONLY"))
    );
    assert_pages_match(&bytes, options(format), 2);
}

#[test]
fn malformed_auxiliary_billing_cannot_shadow_ids_or_steer_the_native_branch() {
    let rows = omp_billing_rows();
    let baseline_bytes = jsonl(&rows);
    for format in FORMATS {
        let baseline = import(format, &baseline_bytes);
        assert_eq!(baseline.outcome.status, TranscriptStatus::Complete);
        for (field, invalid) in [
            ("purpose", Value::Null),
            ("provider", json!(false)),
            (
                "usage",
                json!({"input":-1, "output":"5", "cacheRead":null, "cacheWrite":false}),
            ),
        ] {
            let mut damaged = rows.last().unwrap().clone();
            damaged["id"] = json!("current");
            damaged["parentId"] = json!("missing-parent");
            damaged["activeLeafId"] = json!("old");
            damaged["completion"] = json!({"prompt":"PRIVATE_BILLING_PAYLOAD"});
            damaged[field] = invalid;
            let mut input = rows.clone();
            input.push(damaged);
            let bytes = jsonl(&input);
            let imported = assert_scanner_parity(format, &bytes);
            assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
            assert!(imported.outcome.reached_eof);
            assert_eq!(
                serde_json::to_value(&imported.messages).unwrap(),
                serde_json::to_value(&baseline.messages).unwrap(),
                "ignored billing must not change prior messages or their contributors: {field}"
            );
            assert!(imported.gaps.iter().any(|gap| {
                gap.kind == NormalizedGapKind::InvalidRecord
                    && gap.line == u64::try_from(input.len()).unwrap()
            }));
            assert!(imported.gaps.iter().all(|gap| {
                !gap.detail.contains("PRIVATE_BILLING_PAYLOAD")
                    && !gap.detail.contains("missing-parent")
            }));
            assert_pages_match(&bytes, options(format), 2);
        }
    }
}

#[test]
fn pi_standalone_usage_and_zero_token_assistants_remain_distinct_billable_records() {
    let mut rows = simple_rows();
    rows.push(json!({"type":"usage", "id":"warm", "parentId":"answer", "timestamp":STAMP,
        "kind":"cache_warm", "provider":"anthropic", "model":"warm-model", "usage":usage(0,0,50,0)}));
    let mut zero = entry("zero", Some("warm"), "assistant", json!([]));
    zero["message"]["usage"] = usage(0, 0, 0, 0);
    rows.push(zero);
    rows.push(entry("empty", Some("zero"), "assistant", json!([])));
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert_eq!(imported.messages.len(), 4);
        let charge = message(&imported, "warm");
        assert_eq!(charge.message.role, "system");
        assert!(charge.message.content.is_empty());
        assert_eq!(charge.message.extra["cass"]["in_active_context"], false);
        let tokens =
            extract_tokens_for_agent(provider(format), &charge.message.extra, "", "system");
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.cache_read_tokens, Some(50));
        let zero = message(&imported, "zero");
        let tokens =
            extract_tokens_for_agent(provider(format), &zero.message.extra, "", "assistant");
        assert_eq!(tokens.data_source, TokenDataSource::Api);
        assert_eq!(tokens.total_tokens(), Some(0));
        assert_eq!(zero.message.extra["cass"]["usage_only"], true);
    }
}

#[test]
fn native_media_and_tool_only_turns_survive_without_hydrating_attachment_data() {
    let payload = "OPAQUE_ATTACHMENT_BYTES_NOT_SEARCHABLE";
    let rows = [
        header(),
        entry(
            "image",
            None,
            "user",
            json!([
                {"type":"image", "mimeType":"image/png", "data":payload},
                {"type":"media", "mimeType":"audio/ogg", "name":"Review recording", "data":payload}
            ]),
        ),
        entry(
            "call",
            Some("image"),
            "assistant",
            json!([
                {"type":"toolCall", "id":"call-read", "name":"read", "arguments":{"path":"src/lib.rs"}}
            ]),
        ),
        json!({"type":"message", "id":"result", "parentId":"call", "timestamp":STAMP,
            "message":{"role":"toolResult", "toolCallId":"call-read", "toolName":"read",
                "content":[{"type":"text", "text":"Recovered source text"}], "isError":false}}),
    ];
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert_eq!(imported.messages.len(), 3);
        let media = message(&imported, "image");
        assert!(media.message.content.contains("[image: image/png]"));
        assert!(
            media
                .message
                .content
                .contains("[media: Review recording (audio/ogg)]")
        );
        assert!(!media.message.content.contains(payload));
        assert_eq!(
            media.message.extra["cass"]["attachments"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let call = message(&imported, "call");
        assert_eq!(call.message.invocations.len(), 1);
        assert_eq!(call.message.invocations[0].name, "read");
        assert_eq!(message(&imported, "result").message.role, "tool");
        assert_eq!(primary_value(&bytes, media)["id"], "image");
    }
}

#[test]
fn corrupt_and_recovered_lines_keep_exact_spans_for_repeated_identical_content() {
    let session = header();
    // Recovery from damaged lines requires a native ID to avoid promoting
    // nested JSON values. Repeated IDs still denote separate archive records.
    let repeated = entry("repeated", None, "user", json!("Repeated native text"));
    let prefix = "torn 雪 prefix ";
    let text = format!("{session}\n\nnot-json\n{prefix}{repeated}  {repeated}\r\n{repeated}\n");
    let bytes = text.as_bytes();
    for format in FORMATS {
        let imported = assert_scanner_parity(format, bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert_eq!(imported.messages.len(), 3);
        assert!(imported.gaps.len() >= 2);
        assert_eq!(
            imported
                .messages
                .iter()
                .map(|message| message.line)
                .collect::<Vec<_>>(),
            [4, 4, 5]
        );
        assert_eq!(
            imported
                .messages
                .iter()
                .map(|message| message.source_ordinal)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        for message in &imported.messages {
            assert_eq!(primary_value(bytes, message), repeated);
            supporting_lines(bytes, message);
        }
        let first = imported.messages[0].id.record.span;
        let second = imported.messages[1].id.record.span;
        let third = imported.messages[2].id.record.span;
        assert!(first.end < second.start && second.end < third.start);
        assert_ne!(imported.messages[0].id, imported.messages[1].id);
        assert_ne!(imported.messages[1].id, imported.messages[2].id);
        let recovery_gap = imported.gaps.iter().find(|gap| gap.line == 4).unwrap();
        assert_eq!(recovery_gap.span.end, first.start);
        assert_eq!(
            recovery_gap.span.end - recovery_gap.span.start,
            u64::try_from(prefix.len()).unwrap()
        );
        assert_pages_match(bytes, options(format), 1);
    }
}

#[test]
fn archive_pagination_serializes_all_native_state_without_early_canonical_messages() {
    for format in FORMATS {
        let bytes = jsonl(&branch_rows());
        for lines in [1, 3, 100] {
            let events = assert_pages_match(&bytes, options(format), lines);
            assert_eq!(events.messages.len(), 8);
        }
    }
}

#[test]
fn cancellation_during_eof_delivery_replays_identical_keys_and_contributors() {
    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        let selected = source(format);
        let settings = NormalizedPageOptions {
            import: options(format),
            lines_per_page: 2,
        };
        let mut prefix = Events::default();
        let first = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            None,
            &mut |event| prefix.accept(event),
        )
        .unwrap();
        assert!(prefix.messages.is_empty());
        let saved = serde_json::to_vec(&first.continuation.unwrap()).unwrap();
        let checkpoint: NormalizedTranscriptCursor = serde_json::from_slice(&saved).unwrap();
        let mut expected = Events::default();
        let finished = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            Some(&checkpoint),
            &mut |event| expected.accept(event),
        )
        .unwrap();
        assert!(finished.continuation.is_none());
        assert_eq!(finished.outcome.status, TranscriptStatus::Complete);
        for cancel_on_end in [false, true] {
            let mut cancelled = Events::default();
            let result = stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &selected,
                settings,
                Some(&checkpoint),
                &mut |event| {
                    let cancel = if cancel_on_end {
                        matches!(&event, NormalizedTranscriptEvent::End(_))
                    } else {
                        matches!(&event, NormalizedTranscriptEvent::Message(_))
                    };
                    cancelled.accept(event)?;
                    if cancel {
                        Err(anyhow::Error::new(io::Error::other(
                            "consumer cancelled Pi delivery",
                        )))
                    } else {
                        Ok(())
                    }
                },
            );
            let error = result.unwrap_err();
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().to_string(),
                "consumer cancelled Pi delivery"
            );
            assert_eq!(serde_json::to_vec(&checkpoint).unwrap(), saved);
            if cancel_on_end {
                assert_eq!(cancelled.messages.len(), 2);
                assert_eq!(cancelled.ends.len(), 1);
            } else {
                assert_eq!(cancelled.messages.len(), 1);
                assert!(cancelled.ends.is_empty());
            }
            let mut replay = Events::default();
            let retried = stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &selected,
                settings,
                Some(&checkpoint),
                &mut |event| replay.accept(event),
            )
            .unwrap();
            assert_eq!(retried.outcome, finished.outcome);
            assert_eq!(replay.ordered, expected.ordered);
        }
    }
}

#[test]
fn retained_record_and_byte_limits_are_cumulative_and_never_publish_a_tentative_archive() {
    let rows = branch_rows();
    let bytes = jsonl(&rows);
    for format in FORMATS {
        for limited in [
            NormalizedImportOptions {
                max_native_items: 3,
                ..options(format)
            },
            NormalizedImportOptions {
                max_native_bytes: serde_json::to_vec(&rows[0]).unwrap().len() + 10,
                ..options(format)
            },
        ] {
            let imported =
                collect_normalized_jsonl(bytes.as_slice(), &source(format), limited).unwrap();
            assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
            assert!(imported.messages.is_empty());
            assert!(
                imported
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == NormalizedGapKind::ItemLimit)
            );
            let events = assert_pages_match(&bytes, limited, 1);
            assert!(events.messages.is_empty());
        }
    }
}

#[test]
fn provenance_links_are_budgeted_across_all_messages_before_any_canonical_delivery() {
    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        let baseline = import(format, &bytes);
        assert_eq!(baseline.outcome.status, TranscriptStatus::Complete);
        let required: usize = baseline
            .messages
            .iter()
            .map(|message| message.supporting_records.len())
            .sum();
        assert!(
            required >= 4,
            "each row has independent header, leaf or parent contributors"
        );
        for cap in [0, required - 1, required] {
            let settings = NormalizedImportOptions {
                max_provenance_links: cap,
                ..options(format)
            };
            let imported =
                collect_normalized_jsonl(bytes.as_slice(), &source(format), settings).unwrap();
            if cap < required {
                assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
                assert!(imported.messages.is_empty());
                assert!(
                    imported
                        .gaps
                        .iter()
                        .any(|gap| gap.kind == NormalizedGapKind::ProvenanceLimit)
                );
            } else {
                assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
                assert_eq!(
                    serde_json::to_value(imported.messages).unwrap(),
                    serde_json::to_value(&baseline.messages).unwrap()
                );
            }
            assert_pages_match(&bytes, settings, 1);
        }
    }
}

#[test]
fn output_and_session_budgets_stop_delivery_without_a_native_continuation() {
    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        for (settings, expected_gap, maximum_messages) in [
            (
                NormalizedImportOptions {
                    max_messages: 1,
                    ..options(format)
                },
                NormalizedGapKind::MessageLimit,
                1,
            ),
            (
                NormalizedImportOptions {
                    max_messages_per_record: 0,
                    ..options(format)
                },
                NormalizedGapKind::MessageLimit,
                0,
            ),
            (
                NormalizedImportOptions {
                    max_sessions: 0,
                    ..options(format)
                },
                NormalizedGapKind::SessionLimit,
                0,
            ),
        ] {
            let mut events = Events::default();
            let page = stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &source(format),
                NormalizedPageOptions {
                    import: settings,
                    lines_per_page: 100,
                },
                None,
                &mut |event| events.accept(event),
            )
            .unwrap();
            assert_eq!(page.outcome.status, TranscriptStatus::Limited);
            assert!(page.continuation.is_none());
            assert!(events.messages.len() <= maximum_messages);
            assert!(
                events.gaps.iter().any(|gap| gap.kind == expected_gap),
                "gaps: {:?}",
                events.gaps
            );
        }
    }
}

#[test]
fn framing_hard_limits_cannot_finalize_pending_native_branch_state() {
    let rows = branch_rows();
    let bytes = jsonl(&rows);
    for format in FORMATS {
        for (kind, expected_gap) in [
            (0, TranscriptGapKind::SourceByteLimit),
            (1, TranscriptGapKind::RecordLimit),
            (2, TranscriptGapKind::LineLimit),
            (3, TranscriptGapKind::RecordByteLimit),
        ] {
            let mut settings = options(format);
            match kind {
                0 => {
                    settings.transcript.limits.max_source_bytes =
                        u64::try_from(jsonl(&rows[..4]).len()).unwrap()
                }
                1 => settings.transcript.limits.max_records = 4,
                2 => settings.transcript.limits.max_lines = 4,
                _ => settings.transcript.limits.max_record_bytes = 16,
            }
            let imported =
                collect_normalized_jsonl(bytes.as_slice(), &source(format), settings).unwrap();
            assert_eq!(imported.outcome.status, TranscriptStatus::Limited);
            assert!(imported.messages.is_empty());
            assert!(
                imported
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == NormalizedGapKind::Framing(expected_gap.clone()))
            );
            assert_pages_match(&bytes, settings, 1);
        }
    }
}

struct FailingRead<'a> {
    bytes: &'a [u8],
    position: usize,
    failure_at: usize,
}

impl Read for FailingRead<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.position >= self.failure_at {
            return Err(io::Error::other("Pi archive read interrupted"));
        }
        let count = output.len().min(self.failure_at - self.position);
        output[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
        self.position += count;
        Ok(count)
    }
}

#[test]
fn an_interrupted_archive_never_publishes_messages_using_an_unfinished_tree() {
    let rows = branch_rows();
    let bytes = jsonl(&rows);
    let failure_at = jsonl(&rows[..7]).len();
    for format in FORMATS {
        let imported = collect_normalized_jsonl(
            FailingRead {
                bytes: &bytes,
                position: 0,
                failure_at,
            },
            &source(format),
            options(format),
        )
        .unwrap();
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert!(!imported.outcome.reached_eof);
        assert!(imported.messages.is_empty());
        assert!(imported.gaps.iter().any(|gap| {
            gap.kind == NormalizedGapKind::Framing(TranscriptGapKind::ReadError)
                && gap.detail.contains("Pi archive read interrupted")
        }));
        let retried = assert_scanner_parity(format, &bytes);
        assert_eq!(retried.outcome.status, TranscriptStatus::Complete);
        assert_eq!(
            message(&retried, "answer-a").message.extra["cass"]["on_active_branch"],
            false
        );
    }
}

#[test]
fn headerless_history_is_usable_but_cannot_claim_a_complete_native_capture() {
    let bytes = jsonl(&[
        entry("user", None, "user", json!("Recovered question")),
        entry(
            "answer",
            Some("user"),
            "assistant",
            json!("Recovered answer"),
        ),
    ]);
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert!(imported.outcome.reached_eof);
        assert_eq!(imported.messages.len(), 2);
        assert!(
            imported
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::IncompleteCapture)
        );
        assert!(
            imported
                .messages
                .iter()
                .all(|message| message.conversation.native_session_id.is_none())
        );
        assert_pages_match(&bytes, options(format), 1);
    }
}

#[test]
fn a_header_only_snapshot_needs_no_agent_execution_terminal_record() {
    let bytes = jsonl(&[header()]);
    for format in FORMATS {
        let imported = import(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
        assert!(imported.outcome.reached_eof);
        assert!(imported.messages.is_empty());
        assert!(imported.gaps.is_empty());
        assert!(!imported.observations.is_empty());
        assert_pages_match(&bytes, options(format), 1);
    }
}

#[test]
fn conflicting_session_headers_poison_the_snapshot_instead_of_relabeling_earlier_history() {
    let mut rows = simple_rows();
    let mut conflicting = header();
    conflicting["id"] = json!("other-native-session");
    conflicting["modelId"] = json!("wrong-model");
    rows.push(conflicting);
    rows.push(entry("later", None, "assistant", json!("Ambiguous owner")));
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let imported = import(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert!(imported.messages.is_empty());
        assert!(
            imported
                .gaps
                .iter()
                .any(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
        );
        assert_pages_match(&bytes, options(format), 2);
    }
}

#[test]
fn future_versions_unknown_entries_and_malformed_content_produce_explicit_gaps() {
    let mut future = header();
    future["version"] = json!(999);
    let cases = [
        (
            vec![
                future,
                entry("answer", None, "assistant", json!("Future schema payload")),
            ],
            NormalizedGapKind::UnsupportedVersion,
        ),
        (
            vec![
                header(),
                entry("before", None, "assistant", json!("Earlier saved answer")),
                json!({"type":"future_branch_control", "id":"future", "parentId":null,
            "payload":"UNKNOWN_CONTROL_PAYLOAD"}),
                entry(
                    "after",
                    Some("before"),
                    "assistant",
                    json!("Later saved answer"),
                ),
            ],
            NormalizedGapKind::UnknownRecord,
        ),
        (
            vec![
                header(),
                entry(
                    "malformed",
                    None,
                    "assistant",
                    json!({"text":"MALFORMED_CONTENT_PAYLOAD"}),
                ),
            ],
            NormalizedGapKind::InvalidRecord,
        ),
        (
            vec![
                header(),
                entry(
                    "malformed",
                    None,
                    "assistant",
                    json!([{"type":"text", "text":42}]),
                ),
            ],
            NormalizedGapKind::InvalidRecord,
        ),
    ];
    for format in FORMATS {
        for (rows, expected_gap) in &cases {
            let bytes = jsonl(rows);
            let imported = import(format, &bytes);
            assert_eq!(
                imported.outcome.status,
                TranscriptStatus::Partial,
                "gaps: {:?}",
                imported.gaps
            );
            assert!(
                imported.gaps.iter().any(|gap| &gap.kind == expected_gap),
                "gaps: {:?}",
                imported.gaps
            );
            if matches!(
                expected_gap,
                NormalizedGapKind::UnsupportedVersion | NormalizedGapKind::UnknownRecord
            ) {
                assert!(
                    imported.messages.is_empty(),
                    "unknown structural controls cannot leave earlier history apparently canonical"
                );
            }
            assert!(imported.gaps.iter().all(|gap| {
                gap.detail.len() <= 512
                    && !gap.detail.contains("CONTROL_PAYLOAD")
                    && !gap.detail.contains("CONTENT_PAYLOAD")
            }));
            assert_pages_match(&bytes, options(format), 1);
        }
    }
}

#[test]
fn serialized_checkpoints_bind_the_source_profile_options_and_native_message_counts() {
    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        let selected = source(format);
        let settings = NormalizedPageOptions {
            import: options(format),
            lines_per_page: 1,
        };
        let first = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            None,
            &mut |_| Ok(()),
        )
        .unwrap();
        let encoded = serde_json::to_value(first.continuation.unwrap()).unwrap();
        let checkpoint: NormalizedTranscriptCursor =
            serde_json::from_value(encoded.clone()).unwrap();
        let mut changed_source = selected.clone();
        changed_source.identity.revision = "replacement-snapshot".into();
        assert!(
            stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &changed_source,
                settings,
                Some(&checkpoint),
                &mut |_| panic!("changed source reached delivery")
            )
            .is_err()
        );
        for case in 0..4 {
            let mut changed = settings;
            match case {
                0 => {
                    changed.import.format = if format == NativeTranscriptFormat::PiAgent {
                        NativeTranscriptFormat::OhMyPi
                    } else {
                        NativeTranscriptFormat::PiAgent
                    }
                }
                1 => changed.import.max_native_items += 1,
                2 => changed.import.max_native_bytes += 1,
                _ => changed.import.max_provenance_links += 1,
            }
            assert!(
                stream_normalized_jsonl_page(
                    &mut Cursor::new(&bytes),
                    &selected,
                    changed,
                    Some(&checkpoint),
                    &mut |_| panic!("changed options reached delivery")
                )
                .is_err()
            );
        }
        for (path, value) in [
            ("/normalizer_version", json!(999)),
            ("/native/messages", json!(1)),
        ] {
            let mut changed = encoded.clone();
            *changed.pointer_mut(path).unwrap() = value;
            let cursor: NormalizedTranscriptCursor = serde_json::from_value(changed).unwrap();
            assert!(
                stream_normalized_jsonl_page(
                    &mut Cursor::new(&bytes),
                    &selected,
                    settings,
                    Some(&cursor),
                    &mut |_| panic!("corrupt checkpoint reached delivery")
                )
                .is_err()
            );
        }
    }
}

#[test]
fn pending_archive_checkpoints_cannot_relabel_or_acquire_unread_source_records() {
    let mut rows = simple_rows();
    rows.push(entry(
        "unread",
        Some("answer"),
        "assistant",
        json!("A later native record with its own source identity. ".repeat(8)),
    ));
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let selected = source(format);
        let settings = NormalizedPageOptions {
            import: options(format),
            lines_per_page: 3,
        };
        let first = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            None,
            &mut |event| {
                assert!(!matches!(event, NormalizedTranscriptEvent::Message(_)));
                Ok(())
            },
        )
        .unwrap();
        let checkpoint = first.continuation.unwrap();
        let encoded = serde_json::to_value(&checkpoint).unwrap();
        let pending = &encoded["native"]["projector"]["PiArchive"];
        assert_eq!(pending["records"].as_array().unwrap().len(), 3);
        let retained_bytes = pending["bytes"].as_u64().unwrap();
        for (path, replacement) in [
            (
                "/native/projector/PiArchive/source/principal_id",
                json!("another-principal"),
            ),
            (
                "/native/projector/PiArchive/options/max_provenance_links",
                json!(settings.import.max_provenance_links + 1),
            ),
            (
                "/native/projector/PiArchive/bytes",
                json!(retained_bytes + 1),
            ),
            ("/native/projector/PiArchive/has_header", json!(false)),
            (
                "/native/projector/PiArchive/identified_session",
                json!("another-native-session"),
            ),
            (
                "/native/projector/PiArchive/records/2/ordinal",
                json!(checkpoint.records_observed()),
            ),
            (
                "/native/projector/PiArchive/records/2/line",
                json!(checkpoint.lines_consumed() + 1),
            ),
        ] {
            let mut changed = encoded.clone();
            *changed.pointer_mut(path).unwrap() = replacement;
            let candidate: NormalizedTranscriptCursor = serde_json::from_value(changed).unwrap();
            assert!(
                stream_normalized_jsonl_page(
                    &mut Cursor::new(&bytes),
                    &selected,
                    settings,
                    Some(&candidate),
                    &mut |_| panic!("corrupt native checkpoint reached delivery: {path}")
                )
                .is_err(),
                "corrupt native checkpoint was accepted: {path}"
            );
        }

        // Keep the retained byte sum and ordering unchanged while moving the
        // final pending row into a valid but still-unread source extent.
        let mut changed = encoded.clone();
        let staged = &mut changed["native"]["projector"]["PiArchive"]["records"][2];
        let length =
            staged["span"]["end"].as_u64().unwrap() - staged["span"]["start"].as_u64().unwrap();
        staged["span"]["start"] = json!(checkpoint.byte_offset());
        staged["span"]["end"] = json!(checkpoint.byte_offset() + length);
        assert!(checkpoint.byte_offset() + length <= u64::try_from(bytes.len()).unwrap());
        let candidate: NormalizedTranscriptCursor = serde_json::from_value(changed).unwrap();
        assert!(
            stream_normalized_jsonl_page(
                &mut Cursor::new(&bytes),
                &selected,
                settings,
                Some(&candidate),
                &mut |_| panic!("unread bytes acquired normalized native provenance")
            )
            .is_err()
        );

        assert_eq!(serde_json::to_value(&checkpoint).unwrap(), encoded);
        let mut accepted = Events::default();
        let final_page = stream_normalized_jsonl_page(
            &mut Cursor::new(&bytes),
            &selected,
            settings,
            Some(&checkpoint),
            &mut |event| accepted.accept(event),
        )
        .unwrap();
        assert_eq!(final_page.outcome.status, TranscriptStatus::Complete);
        assert!(final_page.continuation.is_none());
        assert_eq!(
            serde_json::to_value(accepted.messages).unwrap(),
            serde_json::to_value(import(format, &bytes).messages).unwrap()
        );
    }
}

#[test]
fn native_session_names_never_join_different_caller_principals_sources_or_revisions() {
    struct NeverRead;
    impl Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("mismatched native provider reached source access")
        }
    }

    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        let baseline = import(format, &bytes);
        for field in 0..3 {
            let mut selected = source(format);
            match field {
                0 => selected.identity.principal_id = "separate-account".into(),
                1 => selected.identity.source_id = "separate-source".into(),
                _ => selected.identity.revision = "separate-revision".into(),
            }
            selected.workspace = Some("/other/caller-selected-workspace".into());
            let separated =
                collect_normalized_jsonl(bytes.as_slice(), &selected, options(format)).unwrap();
            assert_eq!(separated.outcome.status, TranscriptStatus::Complete);
            assert_eq!(separated.messages.len(), baseline.messages.len());
            for (message, original) in separated.messages.iter().zip(&baseline.messages) {
                assert_ne!(message.id, original.id);
                assert_ne!(message.conversation, original.conversation);
                assert_eq!(
                    message.conversation.native_session_id.as_deref(),
                    Some(SESSION)
                );
                assert_eq!(message.id.record.source, selected.identity);
                assert_eq!(message.workspace, selected.workspace);
                assert_eq!(message.authority, ImportAuthority::ObserveOnly);
                assert_eq!(
                    serde_json::to_value(&message.message).unwrap(),
                    serde_json::to_value(&original.message).unwrap()
                );
                assert!(message.supporting_records.iter().all(|record| {
                    record.source == selected.identity
                        && !original.supporting_records.contains(record)
                }));
            }
        }
        let mut mismatched = source(format);
        mismatched.identity.provider = if format == NativeTranscriptFormat::PiAgent {
            "omp"
        } else {
            "pi_agent"
        }
        .into();
        assert!(collect_normalized_jsonl(NeverRead, &mismatched, options(format)).is_err());
    }
}

#[test]
fn readable_content_survives_local_damage_with_explicit_coverage_gaps() {
    let rows = [
        header(),
        entry("user", None, "user", json!("Read the available fragments")),
        entry(
            "answer",
            Some("user"),
            "assistant",
            json!([
                {"type":"text", "text":"Readable answer"},
                {"type":"text", "text":42},
                {"type":"future_rich_block", "payload":"OPAQUE_UNSUPPORTED_CONTENT"}
            ]),
        ),
        entry(
            "later",
            Some("answer"),
            "assistant",
            json!("Later readable answer"),
        ),
    ];
    let bytes = jsonl(&rows);
    for format in FORMATS {
        let imported = assert_scanner_parity(format, &bytes);
        assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
        assert_eq!(imported.messages.len(), 3);
        assert_eq!(
            message(&imported, "answer").message.content,
            "Readable answer"
        );
        assert_eq!(
            message(&imported, "later").message.content,
            "Later readable answer"
        );
        for kind in [
            NormalizedGapKind::InvalidRecord,
            NormalizedGapKind::UnknownRecord,
        ] {
            assert!(
                imported
                    .gaps
                    .iter()
                    .any(|gap| gap.kind == kind && gap.line == 3)
            );
        }
        assert!(
            imported
                .gaps
                .iter()
                .all(|gap| !gap.detail.contains("OPAQUE_UNSUPPORTED_CONTENT"))
        );
        assert_pages_match(&bytes, options(format), 1);
    }
}

#[test]
fn damaged_parent_links_preserve_searchable_history_and_identify_the_damage_source() {
    let cases = [
        (
            vec![
                header(),
                entry("orphan", Some("absent"), "user", json!("Recovered orphan")),
                entry(
                    "reply",
                    Some("orphan"),
                    "assistant",
                    json!("Recovered reply"),
                ),
            ],
            "missing_parent",
        ),
        (
            vec![
                header(),
                entry(
                    "cycle-a",
                    Some("cycle-b"),
                    "user",
                    json!("First cyclic entry"),
                ),
                entry(
                    "cycle-b",
                    Some("cycle-a"),
                    "assistant",
                    json!("Second cyclic entry"),
                ),
                entry(
                    "reply",
                    Some("cycle-b"),
                    "assistant",
                    json!("Recovered suffix"),
                ),
            ],
            "cycle",
        ),
    ];
    for format in FORMATS {
        for (rows, integrity) in &cases {
            let bytes = jsonl(rows);
            let native = scan(format, &bytes);
            assert_eq!(native.metadata["tree"]["integrity"], *integrity);
            let imported = assert_scanner_parity(format, &bytes);
            assert_eq!(imported.outcome.status, TranscriptStatus::Partial);
            assert!(imported.outcome.reached_eof);
            assert_eq!(imported.messages.len(), rows.len() - 1);
            let gap = imported
                .gaps
                .iter()
                .find(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
                .expect("damaged ancestry needs an explicit coverage gap");
            assert_eq!(gap.line, physical_line(&bytes, gap.span.start));
            let damaged: Value = serde_json::from_slice(
                &bytes[usize::try_from(gap.span.start).unwrap()
                    ..usize::try_from(gap.span.end).unwrap()],
            )
            .unwrap();
            assert_eq!(damaged["type"], "message");
            if *integrity == "missing_parent" {
                assert_eq!(damaged["id"], "orphan");
                assert_eq!(damaged["parentId"], "absent");
                assert_eq!(gap.line, 2);
            } else {
                assert!(matches!(
                    damaged["id"].as_str(),
                    Some("cycle-a" | "cycle-b")
                ));
                assert!(matches!(gap.line, 2 | 3));
            }
            for message in &imported.messages {
                primary_value(&bytes, message);
                let support = supporting_lines(&bytes, message);
                if message.line != gap.line {
                    assert!(
                        support.contains(&gap.line),
                        "fallback must retain its integrity witness"
                    );
                }
            }
            assert_pages_match(&bytes, options(format), 1);
        }
    }
}

#[test]
fn invalid_or_future_pi_workdir_bindings_cannot_override_caller_workspace_or_claim_complete_coverage()
 {
    for (original, cwd) in [
        ("/different-native-session", "/native/relocated"),
        ("/native/original", "relative/relocation"),
    ] {
        let mut rows = simple_rows();
        rows.push(json!({"type":"custom", "id":"binding", "parentId":"answer",
            "customType":"pi.session.workdir.v1", "data":{
                "originalCwd":original, "previousCwd":"/native/original", "cwd":cwd}}));
        let bytes = jsonl(&rows);
        let pi = assert_scanner_parity(NativeTranscriptFormat::PiAgent, &bytes);
        assert_eq!(pi.outcome.status, TranscriptStatus::Partial);
        assert_eq!(pi.messages.len(), 2);
        let gap = pi
            .gaps
            .iter()
            .find(|gap| gap.kind == NormalizedGapKind::InvalidRecord)
            .expect("invalid saved-workspace semantics need a coverage gap");
        assert_eq!(gap.line, 4);
        let binding: Value = serde_json::from_slice(
            &bytes
                [usize::try_from(gap.span.start).unwrap()..usize::try_from(gap.span.end).unwrap()],
        )
        .unwrap();
        assert_eq!(binding["id"], "binding");
        for message in &pi.messages {
            assert_eq!(
                message.workspace,
                source(NativeTranscriptFormat::PiAgent).workspace
            );
            assert!(supporting_lines(&bytes, message).contains(&4));
        }
        // OMP treats Pi-specific extension state as opaque; it must not claim
        // to apply another producer's saved-workspace policy.
        let omp = assert_scanner_parity(NativeTranscriptFormat::OhMyPi, &bytes);
        assert_eq!(omp.outcome.status, TranscriptStatus::Complete);
        assert!(omp.gaps.is_empty());
        assert_pages_match(&bytes, options(NativeTranscriptFormat::PiAgent), 1);
    }

    let mut rows = simple_rows();
    rows.push(
        json!({"type":"custom", "id":"future-binding", "parentId":"answer",
        "customType":"pi.session.workdir.v2", "data":{"future":"PRIVATE_BINDING_DATA"}}),
    );
    let bytes = jsonl(&rows);
    let pi = import(NativeTranscriptFormat::PiAgent, &bytes);
    assert_eq!(pi.outcome.status, TranscriptStatus::Partial);
    assert!(pi.messages.is_empty());
    assert!(
        pi.gaps
            .iter()
            .any(|gap| { gap.kind == NormalizedGapKind::UnsupportedVersion && gap.line == 4 })
    );
    assert!(
        pi.gaps
            .iter()
            .all(|gap| !gap.detail.contains("PRIVATE_BINDING_DATA"))
    );
    let omp = assert_scanner_parity(NativeTranscriptFormat::OhMyPi, &bytes);
    assert_eq!(omp.outcome.status, TranscriptStatus::Complete);
    assert_eq!(omp.messages.len(), 2);
}

#[test]
fn empty_native_identity_and_saved_root_are_valid_archive_state() {
    for format in FORMATS {
        for id in [Value::Null, json!("")] {
            let mut rows = simple_rows();
            rows[0]["id"] = id;
            if format == NativeTranscriptFormat::PiAgent {
                rows[0]["leafId"] = json!("");
            } else {
                rows[2]["activeLeafId"] = Value::Null;
            }
            let bytes = jsonl(&rows);
            let imported = assert_scanner_parity(format, &bytes);
            assert_eq!(imported.outcome.status, TranscriptStatus::Complete);
            assert_eq!(imported.messages.len(), 2);
            assert!(imported.gaps.is_empty());
            for message in &imported.messages {
                assert!(message.conversation.native_session_id.is_none());
                assert_eq!(message.message.extra["cass"]["on_active_branch"], false);
                assert_eq!(message.message.extra["cass"]["in_active_context"], false);
                primary_value(&bytes, message);
                supporting_lines(&bytes, message);
            }
            assert_pages_match(&bytes, options(format), 1);
        }
    }
}

#[test]
fn final_file_delivery_detects_source_changes_during_messages_and_completion() {
    let bytes = jsonl(&simple_rows());
    for format in FORMATS {
        for resumed in [false, true] {
            for mutate_on_end in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let path = directory.path().join("selected-pi.jsonl");
                fs::write(&path, &bytes).unwrap();
                let selected = SelectedTranscriptFile {
                    path: path.clone(),
                    source: source(format),
                };
                let settings = NormalizedPageOptions {
                    import: options(format),
                    lines_per_page: if resumed { 2 } else { 100 },
                };
                let checkpoint = if resumed {
                    let mut prefix = Events::default();
                    let first = stream_normalized_jsonl_file_page(
                        &selected,
                        settings,
                        None,
                        &mut |event| prefix.accept(event),
                    )
                    .unwrap();
                    assert!(prefix.messages.is_empty());
                    Some(first.continuation.unwrap())
                } else {
                    None
                };
                let saved = checkpoint
                    .as_ref()
                    .map(|cursor| serde_json::to_vec(cursor).unwrap());
                let mut events = Events::default();
                let mut mutated = false;
                let result = stream_normalized_jsonl_file_page(
                    &selected,
                    settings,
                    checkpoint.as_ref(),
                    &mut |event| {
                        if mutated {
                            assert!(
                                !matches!(&event, NormalizedTranscriptEvent::Message(_)),
                                "a changed file cannot publish remaining archive messages"
                            );
                        }
                        let mutate = if mutate_on_end {
                            matches!(&event, NormalizedTranscriptEvent::End(_))
                        } else {
                            matches!(&event, NormalizedTranscriptEvent::Message(_))
                        };
                        if mutate {
                            let mut replacement = bytes.clone();
                            replacement.push(b'\n');
                            fs::write(&path, replacement)?;
                            mutated = true;
                        }
                        events.accept(event)
                    },
                );
                assert!(mutated);
                assert_eq!(events.ends.len(), 1);
                if mutate_on_end {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("completion callback")
                    );
                    assert_eq!(events.messages.len(), 2);
                } else {
                    let page = result.unwrap();
                    assert_eq!(page.outcome.status, TranscriptStatus::Changed);
                    assert!(page.continuation.is_none());
                    assert_eq!(events.messages.len(), 1);
                    assert!(events.gaps.iter().any(|gap| gap.kind
                        == NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged)));
                }
                if let Some(checkpoint) = checkpoint {
                    assert_eq!(serde_json::to_vec(&checkpoint).unwrap(), saved.unwrap());
                    assert!(
                        stream_normalized_jsonl_file_page(
                            &selected,
                            settings,
                            Some(&checkpoint),
                            &mut |_| panic!(
                                "changed file resumed from an earlier native checkpoint"
                            )
                        )
                        .is_err()
                    );
                }
            }
        }
    }
}
