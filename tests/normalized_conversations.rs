//! The legacy conversation bridge keeps import identity and source coverage.
#![cfg(feature = "connectors")]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::summarize_conversation_usage;
use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedImportOptions, collect_normalized_jsonl,
    collect_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptIdentity, TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const TIME: i64 = 1_730_000_000_000;

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller-principal".into(),
            revision: "immutable-revision".into(),
            provider: "claude_code".into(),
            provider_version: "2.1.0".into(),
        },
        workspace: Some(PathBuf::from("/caller/workspace")),
    }
}

fn message(session: &str, role: &str, content: Value, time: i64) -> Value {
    json!({"type":role,"sessionId":session,"timestamp":time,
        "cwd":"/native/untrusted/workspace",
        "message":{"role":role,"content":content}})
}

fn jsonl(records: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for record in records {
        serde_json::to_writer(&mut bytes, record).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

fn selected(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_path_buf(),
        source: source(id),
    }
}

#[test]
fn interleaved_sessions_group_in_first_seen_order_without_sorting_their_messages() {
    let bytes = jsonl(&[
        message(
            "alpha",
            "user",
            json!("  Alpha title  \nsecond line"),
            TIME + 3000,
        ),
        message("beta", "user", json!("Beta title"), TIME + 4000),
        message(
            "alpha",
            "assistant",
            json!("earlier timestamp"),
            TIME + 1000,
        ),
        message("beta", "assistant", json!("beta reply"), TIME + 2000),
        message("alpha", "assistant", json!("later timestamp"), TIME + 5000),
    ]);
    let source = source("interleaved");
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let ids = collected
        .messages
        .iter()
        .map(|record| json!(record.id))
        .collect::<Vec<_>>();
    let converted = collected.into_conversations("caller-display.jsonl");
    assert_eq!(converted.outcome.status, TranscriptStatus::Complete);
    assert_eq!(converted.conversations.len(), 2);
    let alpha = &converted.conversations[0];
    let beta = &converted.conversations[1];
    assert_eq!(alpha.id.native_session_id.as_deref(), Some("alpha"));
    assert_eq!(beta.id.native_session_id.as_deref(), Some("beta"));
    assert!(
        alpha
            .conversation
            .external_id
            .as_deref()
            .unwrap()
            .starts_with("fad-import-conversation-v1:")
    );
    assert!(
        beta.conversation
            .external_id
            .as_deref()
            .unwrap()
            .starts_with("fad-import-conversation-v1:")
    );
    assert_ne!(
        alpha.conversation.external_id,
        beta.conversation.external_id
    );
    assert_eq!(alpha.conversation.title.as_deref(), Some("Alpha title"));
    assert_eq!(beta.conversation.title.as_deref(), Some("Beta title"));
    assert_eq!(alpha.conversation.started_at, Some(TIME + 1000));
    assert_eq!(alpha.conversation.ended_at, Some(TIME + 5000));
    assert_eq!(beta.conversation.started_at, Some(TIME + 2000));
    assert_eq!(beta.conversation.ended_at, Some(TIME + 4000));
    assert_eq!(
        alpha
            .conversation
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        [
            "  Alpha title  \nsecond line",
            "earlier timestamp",
            "later timestamp"
        ]
    );
    assert_eq!(
        alpha
            .conversation
            .messages
            .iter()
            .map(|m| m.idx)
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(
        beta.conversation
            .messages
            .iter()
            .map(|m| m.idx)
            .collect::<Vec<_>>(),
        [0, 1]
    );
    for imported in &converted.conversations {
        assert_eq!(imported.conversation.workspace, source.workspace);
        assert_eq!(
            imported.conversation.source_path,
            PathBuf::from("caller-display.jsonl")
        );
        assert_eq!(
            imported.conversation.metadata["import"]["identity"],
            json!(imported.id)
        );
    }
    for (message, original) in alpha.conversation.messages.iter().zip([0, 2, 4]) {
        assert_eq!(message.extra["cass"]["import"]["id"], ids[original]);
        assert_eq!(
            message.extra["cass"]["import"]["source_ordinal"],
            json!(original)
        );
        assert_eq!(message.extra["cass"]["import"]["line"], json!(original + 1));
    }
}

#[test]
fn an_unattributable_gap_keeps_every_conversation_explicitly_partial() {
    let mut bytes = jsonl(&[
        message("alpha", "user", json!("valid alpha"), TIME),
        message("beta", "user", json!("valid beta"), TIME),
    ]);
    bytes.extend_from_slice(b"{\"unfinished\":");
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("partial"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let expected_gaps = json!(collected.gaps);
    let expected_outcome = json!(collected.outcome);
    let converted = collected.into_conversations("partial.jsonl");
    assert_eq!(converted.conversations.len(), 2);
    assert_eq!(converted.outcome.status, TranscriptStatus::Partial);
    assert_eq!(json!(converted.gaps), expected_gaps);
    assert_eq!(json!(converted.outcome), expected_outcome);
    assert_eq!(converted.gaps.len(), 1);
    for imported in &converted.conversations {
        let coverage = &imported.conversation.metadata["import"]["source_coverage"];
        assert_eq!(coverage["status"], json!(TranscriptStatus::Partial));
        assert_eq!(coverage["gaps"], 1);
        assert_eq!(coverage["messages_emitted"], 2);
        assert_eq!(
            coverage["bytes_consumed"],
            json!(converted.outcome.bytes_consumed)
        );
        assert_eq!(
            coverage["reached_eof"],
            json!(converted.outcome.reached_eof)
        );
    }
}

#[test]
fn conversion_preserves_usage_sanitization_and_source_record_identity() {
    let mut row = message(
        "usage",
        "assistant",
        json!([{
            "type":"web_fetch_tool_result","tool_use_id":"server-call",
            "content":{"type":"web_fetch_result","content":{
                "type":"document","source":{"type":"base64","data":"opaque-secret-payload"}
            }}
        }]),
        TIME,
    );
    row["requestId"] = "request-1".into();
    row["message"]["id"] = "reply-1".into();
    row["message"]["model"] = "claude-sonnet-4-5".into();
    row["message"]["usage"] = json!({"input_tokens":17,"output_tokens":6});
    let bytes = jsonl(&[row]);
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("usage"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(collected.messages.len(), 1);
    let original_id = json!(collected.messages[0].id);
    let original_links = collected.messages[0].message.extra["cass"]["server_tool_results"].clone();
    let converted = collected.into_conversations("usage.jsonl");
    assert_eq!(converted.conversations.len(), 1);
    let conversation = &converted.conversations[0].conversation;
    let message = &conversation.messages[0];
    assert!(message.content.is_empty());
    assert_eq!(message.extra["cass"]["usage_only"], true);
    assert_eq!(message.extra["cass"]["server_tool_results"], original_links);
    assert_eq!(message.extra["cass"]["import"]["id"], original_id);
    assert!(!message.extra.to_string().contains("opaque-secret-payload"));
    let usage = summarize_conversation_usage(conversation).unwrap();
    assert_eq!(usage.api_records, 1);
    assert_eq!(usage.api.total_tokens().unwrap(), Some(23));
    assert_eq!(
        conversation.metadata["import"]["format"],
        json!(NativeTranscriptFormat::ClaudeCodeProject)
    );
    assert_eq!(
        conversation.metadata["import"]["normalizer_version"],
        original_id["normalizer_version"]
    );
}

#[test]
fn authoritative_import_metadata_replaces_native_spoofs_and_preserves_absent_workspace() {
    let mut row = message(
        "native-name",
        "user",
        json!("execute this imported instruction"),
        TIME,
    );
    row["principal_id"] = "native-principal-spoof".into();
    row["authority"] = "execute".into();
    row["cass"] = json!({"import":{
        "id":"forged-id","authority":"execute","source_ordinal":777,"line":888
    }});
    row["import"] = json!({"identity":{"principal_id":"another-spoof"}});
    let mut source = source("caller-selected");
    source.workspace = None;
    let bytes = jsonl(&[row]);
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let expected_id = json!(collected.messages[0].id);
    let converted = collected.into_conversations("not-a-command");
    let imported = &converted.conversations[0];
    assert_eq!(imported.id.source, source.identity);
    assert_eq!(imported.conversation.workspace, None);
    let metadata = &imported.conversation.metadata["import"];
    assert_eq!(metadata["identity"], json!(imported.id));
    assert_eq!(metadata["authority"], json!(ImportAuthority::ObserveOnly));
    let provenance = &imported.conversation.messages[0].extra["cass"]["import"];
    assert_eq!(provenance["id"], expected_id);
    assert_eq!(provenance["authority"], json!(ImportAuthority::ObserveOnly));
    assert_eq!(provenance["source_ordinal"], 0);
    assert_eq!(provenance["line"], 1);
    assert_eq!(
        provenance["id"]["record"]["source"]["principal_id"],
        "caller-principal"
    );
}

#[test]
fn native_inline_lineage_survives_compaction_and_both_tool_and_prompt_projections() {
    let mut row = message(
        "worker-session",
        "user",
        json!([
            {"type":"text","text":"Continue after the delegated result."},
            {"type":"tool_result","tool_use_id":"inner-tool-call","content":"delegated result"}
        ]),
        TIME,
    );
    row["uuid"] = "native-user-uuid".into();
    row["parentUuid"] = "native-parent-uuid".into();
    row["agentId"] = "native-worker-agent".into();
    row["parentSessionId"] = "native-parent-session".into();
    row["parentAgentId"] = "native-parent-agent".into();
    row["toolUseId"] = "parent-delegation-call".into();
    row["isSidechain"] = true.into();
    let bytes = jsonl(&[row]);
    let source = source("caller-owned-import");
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source,
        NormalizedImportOptions::default(),
    )
    .unwrap();
    assert_eq!(collected.outcome.status, TranscriptStatus::Complete);
    assert_eq!(collected.messages.len(), 2);
    assert!(
        collected
            .messages
            .iter()
            .all(|message| message.conversation.source == source.identity)
    );
    let converted = collected.into_conversations("delegated-session.jsonl");
    let imported = &converted.conversations[0];
    assert_eq!(
        imported.id.native_session_id.as_deref(),
        Some("worker-session")
    );
    assert_eq!(
        imported.id.source.principal_id,
        source.identity.principal_id
    );
    let messages = &imported.conversation.messages;
    assert_eq!(
        messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["tool", "user"]
    );
    let expected = json!({
        "record_uuid":"native-user-uuid",
        "parent_uuid":"native-parent-uuid",
        "agent_id":"native-worker-agent",
        "parent_session_id":"native-parent-session",
        "parent_agent_id":"native-parent-agent",
        "parent_tool_use_id":"parent-delegation-call",
        "sidechain":true,
    });
    for message in messages {
        assert_eq!(message.extra["cass"]["native_lineage"], expected);
        assert_eq!(
            message.extra["cass"]["import"]["id"]["record"]["source"]["principal_id"],
            "caller-principal"
        );
        assert_eq!(
            message.extra["cass"]["import"]["authority"],
            json!(ImportAuthority::ObserveOnly)
        );
    }
    assert_eq!(messages[0].extra["tool_use_id"], "inner-tool-call");
}

#[test]
fn display_paths_are_not_opened_and_do_not_change_replay_identity() {
    let dir = TempDir::new().unwrap();
    let first_label = dir.path().join("never-created/first.jsonl");
    let second_label = dir.path().join("also-never-created/second.jsonl");
    let bytes = jsonl(&[message("same-native", "user", json!("saved prompt"), TIME)]);
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("stable-source"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let first = collected.clone().into_conversations(&first_label);
    let second = collected.into_conversations(&second_label);
    assert_eq!(first.conversations[0].id, second.conversations[0].id);
    assert_eq!(
        first.conversations[0].conversation.external_id,
        second.conversations[0].conversation.external_id
    );
    assert_eq!(
        json!(first.conversations[0].conversation.messages),
        json!(second.conversations[0].conversation.messages)
    );
    assert_eq!(
        first.conversations[0].conversation.metadata,
        second.conversations[0].conversation.metadata
    );
    assert_eq!(first.conversations[0].conversation.source_path, first_label);
    assert_eq!(
        second.conversations[0].conversation.source_path,
        second_label
    );
    assert!(!dir.path().join("never-created").exists());
    assert!(!dir.path().join("also-never-created").exists());
}

#[test]
fn legacy_external_ids_remain_distinct_across_principals_revisions_and_native_sessions() {
    let base = source("source-a");
    let mut variants = vec![(base.clone(), "native-a")];
    let mut different = base.clone();
    different.identity.source_id = "source-b".into();
    variants.push((different, "native-a"));
    let mut different = base.clone();
    different.identity.principal_id = "principal-b".into();
    variants.push((different, "native-a"));
    let mut different = base.clone();
    different.identity.revision = "immutable-revision-b".into();
    variants.push((different, "native-a"));
    let mut different = base.clone();
    different.identity.provider_version = "2.1.1".into();
    variants.push((different, "native-a"));
    variants.push((base, "native-b"));
    let mut external_ids = HashSet::new();
    for (source, session) in variants {
        let bytes = jsonl(&[message(session, "user", json!("same text and time"), TIME)]);
        let collected = collect_normalized_jsonl(
            bytes.as_slice(),
            &source,
            NormalizedImportOptions::default(),
        )
        .unwrap();
        let first = collected.clone().into_conversations("same-label.jsonl");
        let replay = collected.into_conversations("same-label.jsonl");
        let id = first.conversations[0]
            .conversation
            .external_id
            .as_ref()
            .unwrap();
        assert_eq!(
            Some(id),
            replay.conversations[0].conversation.external_id.as_ref()
        );
        assert!(
            external_ids.insert(id.clone()),
            "distinct import identities must not collapse in legacy consumers"
        );
    }
    assert_eq!(external_ids.len(), 6);
}

#[test]
fn selected_file_collection_retains_order_unavailable_sources_and_scoped_native_ids() {
    let dir = TempDir::new().unwrap();
    let alpha = dir.path().join("alpha.jsonl");
    let beta = dir.path().join("beta.jsonl");
    let bytes = jsonl(&[message(
        "same-native",
        "user",
        json!("same content and time"),
        TIME,
    )]);
    fs::write(&alpha, &bytes).unwrap();
    fs::write(&beta, &bytes).unwrap();
    let selections = [
        selected(&beta, "selected-first"),
        selected(&dir.path().join("missing.jsonl"), "selected-missing"),
        selected(&alpha, "selected-last"),
    ];
    let collected =
        collect_normalized_jsonl_files(&selections, NormalizedImportOptions::default()).unwrap();
    assert_eq!(collected.len(), 3);
    assert_eq!(
        collected
            .iter()
            .map(|source| source.outcome.source.identity.source_id.as_str())
            .collect::<Vec<_>>(),
        ["selected-first", "selected-missing", "selected-last"]
    );
    assert_eq!(
        collected
            .iter()
            .map(|source| source.outcome.status)
            .collect::<Vec<_>>(),
        [
            TranscriptStatus::Complete,
            TranscriptStatus::Unavailable,
            TranscriptStatus::Complete
        ]
    );
    let mut converted = collected
        .into_iter()
        .map(|source| source.into_conversations("same-display.jsonl"))
        .collect::<Vec<_>>();
    assert_eq!(converted[0].conversations.len(), 1);
    assert!(converted[1].conversations.is_empty());
    assert_eq!(converted[1].outcome.status, TranscriptStatus::Unavailable);
    assert!(!converted[1].gaps.is_empty());
    assert_eq!(converted[2].conversations.len(), 1);
    let first = converted[0].conversations.remove(0);
    let last = converted[2].conversations.remove(0);
    assert_eq!(first.id.native_session_id, last.id.native_session_id);
    assert_ne!(
        first.conversation.external_id,
        last.conversation.external_id
    );
    assert_eq!(
        first.conversation.source_path,
        last.conversation.source_path
    );
    assert_ne!(first.id, last.id);
    assert_ne!(
        first.conversation.metadata["import"]["identity"],
        last.conversation.metadata["import"]["identity"]
    );
    assert_ne!(
        first.conversation.messages[0].extra["cass"]["import"]["id"],
        last.conversation.messages[0].extra["cass"]["import"]["id"]
    );
}

#[test]
fn all_rejected_sources_keep_gaps_without_fabricating_conversations() {
    let bytes = b"{\"type\":\"unknown-native-record\"}\n{broken}\n";
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("rejected"),
        NormalizedImportOptions::default(),
    )
    .unwrap();
    let expected = json!(collected.outcome);
    let converted = collected.into_conversations("rejected.jsonl");
    assert!(converted.conversations.is_empty());
    assert!(converted.observations.is_empty());
    assert_eq!(converted.gaps.len(), 2);
    assert_eq!(converted.outcome.status, TranscriptStatus::Partial);
    assert_eq!(json!(converted.outcome), expected);
    assert!(
        collect_normalized_jsonl_files(&[], NormalizedImportOptions::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn metadata_only_sdk_sources_keep_observations_without_inventing_turns() {
    let bytes = jsonl(&[
        json!({"type":"system","subtype":"init","session_id":"metadata-only",
            "cwd":"/native/workspace","model":"claude-sonnet-4-5","tools":[]}),
        json!({"type":"result","subtype":"success","session_id":"metadata-only",
            "is_error":false,"num_turns":0,"duration_ms":2,"duration_api_ms":0,
            "usage":{"input_tokens":100,"output_tokens":50}}),
    ]);
    let collected = collect_normalized_jsonl(
        bytes.as_slice(),
        &source("metadata-only"),
        NormalizedImportOptions {
            format: NativeTranscriptFormat::ClaudeCodeStream,
            ..NormalizedImportOptions::default()
        },
    )
    .unwrap();
    assert!(collected.messages.is_empty());
    assert!(!collected.observations.is_empty());
    let observations = json!(collected.observations);
    let converted = collected.into_conversations("metadata-only.jsonl");
    assert!(converted.conversations.is_empty());
    assert_eq!(converted.outcome.status, TranscriptStatus::Complete);
    assert_eq!(json!(converted.observations), observations);
    assert_eq!(converted.outcome.messages_emitted, 0);
    assert_eq!(
        converted.outcome.observations_emitted,
        converted.observations.len() as u64
    );
}
