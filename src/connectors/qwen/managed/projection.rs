//! Reader-facing records carried by a verified Managed Session journal.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::journal::{Journal, parse_json, sequence, stable_id, validate_ref};

const MAX_PROJECTED_BYTES: u64 = 100 * 1024 * 1024;
const MAX_PARTS: usize = 4096;

#[derive(Debug)]
pub(super) struct Projection {
    pub records: Vec<Value>,
    pub title: Option<String>,
    pub title_source: Option<String>,
    pub projected_bytes: u64,
}

/// The resource callback verifies the ref's exact bytes and records its source
/// dependency. No lock, writer lease, journal repair, or cache mutation occurs.
pub(super) fn project(
    journal: &Journal,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Projection> {
    let mut projection = Projection {
        records: Vec::new(),
        title: None,
        title_source: None,
        projected_bytes: 0,
    };
    let mut checkpoints = HashMap::<String, u64>::new();
    for event in &journal.events {
        let payload = &event["payload"];
        let remaining = MAX_PROJECTED_BYTES - projection.projected_bytes;
        let record = if event["kind"] == "checkpoint.committed" {
            branch_checkpoint(event, journal, &mut checkpoints, remaining, read)?
        } else {
            let carried = match event["kind"].as_str() {
                Some("message.committed") => Some((&payload["contentRef"], false)),
                Some("turn.settled") => Some((&payload["resultRef"], false)),
                Some("context.compacted") => Some((&payload["summaryRef"], false)),
                Some("domain.committed")
                    if matches!(
                        payload["domain"].as_str(),
                        Some("goal_state" | "file_history" | "session_source")
                    ) =>
                {
                    Some((&payload["recordRef"], true))
                }
                _ => None,
            };
            if let Some((reference, in_domain)) = carried {
                let bytes = read_message_body(reference, remaining, read)?;
                let mut body: Value = serde_json::from_slice(bytes.as_slice())
                    .context("qwen managed: invalid reader-facing resource JSON")?;
                if in_domain {
                    body = body
                        .as_object_mut()
                        .and_then(|object| object.remove("record"))
                        .context("qwen managed: domain resource has no record")?;
                }
                validate_record(&body, &journal.session_id)?;
                Some(body)
            } else {
                None
            }
        };
        if let Some(mut record) = record {
            // Original record identity/parents determine the visible branch.
            // Keep the event identity separately for source provenance.
            record["managedCommit"] = serde_json::json!({
                "eventId": event["eventId"],
                "sequence": event["sequence"],
                "kind": event["kind"],
            });
            let size = serialized_size(&record)?;
            projection.projected_bytes = projection
                .projected_bytes
                .checked_add(size)
                .context("qwen managed: projected size overflow")?;
            ensure!(
                projection.projected_bytes <= MAX_PROJECTED_BYTES,
                "qwen managed: projected history exceeds 100 MiB"
            );
            projection.records.push(record);
        }
    }

    // Producer semantics: the latest title anywhere in the journal wins,
    // independently of the active message branch. A damaged optional title
    // loses its title only; required conversation bodies above fail closed.
    if let Some(event) = journal.events.iter().rev().find(|event| {
        event["kind"] == "domain.committed" && event["payload"]["domain"] == "session_metadata"
    }) {
        let title = (|| -> Result<(Option<String>, Option<String>)> {
            let reference = &event["payload"]["recordRef"];
            validate_ref(reference)?;
            let bytes = read(reference)?;
            let value: Value = serde_json::from_slice(bytes.as_slice())?;
            let title = value["title"]
                .as_str()
                .filter(|title| !title.is_empty())
                .map(str::to_owned);
            let source = title.as_ref().and_then(|_| {
                value["titleSource"]
                    .as_str()
                    .filter(|source| matches!(*source, "auto" | "manual"))
                    .map(str::to_owned)
            });
            Ok((title, source))
        })();
        if let Ok((title, source)) = title {
            projection.title = title;
            projection.title_source = source;
        }
    }
    Ok(projection)
}

fn read_message_body(
    reference: &Value,
    remaining: u64,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Arc<Vec<u8>>> {
    validate_ref(reference)?;
    ensure!(
        sequence(&reference["byteLength"])? <= remaining,
        "qwen managed: next message body exceeds projected history budget"
    );
    let bytes = read(reference)?;
    ensure!(
        u64::try_from(bytes.len())? <= remaining,
        "qwen managed: next message body exceeds projected history budget"
    );
    if reference["kind"] != "managed-message-chunks" {
        return Ok(bytes);
    }
    let manifest: Value = serde_json::from_slice(bytes.as_slice())
        .context("qwen managed: invalid message chunk manifest")?;
    let parts = manifest["parts"]
        .as_array()
        .context("qwen managed: message manifest has no parts")?;
    ensure!(
        !parts.is_empty() && parts.len() <= MAX_PARTS,
        "qwen managed: invalid message part count"
    );
    let mut total = 0u64;
    for part in parts {
        validate_ref(part)?;
        ensure!(
            part["kind"] == "managed-message-part",
            "qwen managed: unexpected message part kind"
        );
        total = total
            .checked_add(sequence(&part["byteLength"])?)
            .context("qwen managed: message parts overflow")?;
        ensure!(
            total <= remaining,
            "qwen managed: chunked message exceeds projected history budget"
        );
    }
    let mut output = Vec::with_capacity(usize::try_from(total)?);
    for part in parts {
        let bytes = read(part)?;
        ensure!(
            u64::try_from(bytes.len())? == sequence(&part["byteLength"])?,
            "qwen managed: unexpected message part length"
        );
        output.extend_from_slice(bytes.as_slice());
    }
    // Chunks split at arbitrary byte offsets, including inside UTF-8 code
    // points. Decode the completed document, never the individual parts.
    Ok(Arc::new(output))
}

fn branch_checkpoint(
    event: &Value,
    journal: &Journal,
    checkpoints: &mut HashMap<String, u64>,
    remaining: u64,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Option<Value>> {
    let payload = &event["payload"];
    let reference = &payload["stateRef"];
    validate_ref(reference)?;
    let branch = reference["kind"] == "managed-branch-checkpoint";
    ensure!(
        sequence(&reference["schemaVersion"])? == 1
            && (branch || reference["kind"] == "managed-checkpoint"),
        "qwen managed: unknown checkpoint state format"
    );
    let id = stable_id(&payload["checkpointId"])?;
    let covered = sequence(&payload["coveredSequence"])?;
    let event_sequence = sequence(&event["sequence"])?;
    ensure!(
        !checkpoints.contains_key(id)
            && covered < event_sequence
            && covered <= journal.committed_sequence,
        "qwen managed: invalid checkpoint coverage"
    );
    if !payload["previousCheckpointId"].is_null() {
        let previous = stable_id(&payload["previousCheckpointId"])?;
        ensure!(
            checkpoints
                .get(previous)
                .is_some_and(|sequence| *sequence <= covered),
            "qwen managed: missing checkpoint predecessor"
        );
    }
    ensure!(
        !branch || (payload["boundary"].is_null() && covered == event_sequence - 1),
        "qwen managed: invalid historical branch boundary"
    );
    checkpoints.insert(id.to_owned(), event_sequence);
    if !branch {
        // Harness checkpoints carry execution state, never conversation text.
        return Ok(None);
    }
    ensure!(
        sequence(&reference["byteLength"])? <= remaining,
        "qwen managed: branch record exceeds projected history budget"
    );
    let bytes = read(reference)?;
    let record = parse_json(bytes.as_slice())?;
    validate_record(&record, &journal.session_id)?;
    ensure!(
        record["type"] == "system"
            && record["subtype"] == "branch_checkpoint"
            && record["uuid"].as_str() == Some(id)
            && (record["parentUuid"].is_null()
                || record["parentUuid"]
                    .as_str()
                    .is_some_and(|parent| !parent.is_empty())),
        "qwen managed: branch record identity mismatch"
    );
    let body = &record["systemPayload"];
    ensure!(
        sequence(&body["v"])? == 1
            && body.get("startExclusiveRecordUuid").is_some_and(
                |start| start.is_null() || start.as_str().is_some_and(|id| !id.is_empty())
            )
            && body["assistantRecordUuid"]
                .as_str()
                .is_some_and(|id| !id.is_empty()),
        "qwen managed: invalid branch checkpoint payload"
    );
    Ok(Some(record))
}

fn validate_record(record: &Value, session_id: &str) -> Result<()> {
    ensure!(
        record.is_object()
            && record["uuid"].as_str().is_some_and(|id| !id.is_empty())
            && record
                .get("parentUuid")
                .is_some_and(|parent| parent.is_null() || parent.is_string())
            && record["sessionId"].as_str() == Some(session_id),
        "qwen managed: invalid projected record identity"
    );
    ensure!(
        matches!(
            record["type"].as_str(),
            Some("user" | "assistant" | "tool_result" | "system")
        ),
        "qwen managed: unsupported projected record type"
    );
    ensure!(
        record["cwd"].is_string()
            && record["version"].is_string()
            && record["timestamp"]
                .as_str()
                .is_some_and(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok()),
        "qwen managed: missing or invalid projected record context"
    );
    if let Some(subtype) = record.get("subtype") {
        ensure!(
            subtype
                .as_str()
                .is_some_and(|subtype| RECORD_SUBTYPES.contains(&subtype)),
            "qwen managed: unknown projected record subtype"
        );
    }
    if let Some(message) = record.get("message") {
        ensure!(
            message.is_object() && message.get("parts").is_none_or(Value::is_array),
            "qwen managed: malformed projected message"
        );
    }
    Ok(())
}

const RECORD_SUBTYPES: &[&str] = &[
    "chat_compression",
    "microcompaction",
    "memory_catalog_snapshot",
    "permission_context_snapshot",
    "slash_command",
    "session_clear",
    "ui_telemetry",
    "at_command",
    "attribution_snapshot",
    "notification",
    "background_task_completed",
    "background_notification_delivery",
    "cron",
    "mid_turn_user_message",
    "realtime_message",
    "custom_title",
    "parent_session",
    "rewind",
    "agent_bootstrap",
    "agent_launch_prompt",
    "agent_retry",
    "agent_session_ready",
    "file_history_snapshot",
    "session_source",
    "session_model",
    "omni_recall",
    "session_execution_engine",
    "session_sources_snapshot",
    "generated_ui_state",
    "session_approval_mode",
    "session_workflow_mode",
    "branch_checkpoint",
    "goal_state",
    "goal_runtime",
    "goal_turn_end",
    "code_mode_tool_result",
    "tool_loop_end",
    "turn_result",
    "turn_attempt",
    "user_text_elements",
    "agent_mention",
    "agent_message",
    "session_artifact_event",
    "session_artifact_snapshot",
    "managed_session_header_v1",
    "managed_session_event_v1",
    "managed_session_commit_v1",
    "managed_session_snapshot_base_v1",
];

fn serialized_size(value: &Value) -> Result<u64> {
    struct Counter(u64);
    impl Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self
                .0
                .checked_add(u64::try_from(bytes.len()).map_err(io::Error::other)?)
                .ok_or_else(|| io::Error::other("projected size overflow"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn record(id: &str, kind: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"uuid":id,"parentUuid":parent,"sessionId":"session","type":kind,
            "timestamp":"2026-06-09T12:00:00.000Z","cwd":"/workspace","version":"1",
            "message":{"parts":[{"text":text}]}})
    }

    fn put(
        store: &mut HashMap<String, Arc<Vec<u8>>>,
        id: &str,
        kind: &str,
        bytes: Vec<u8>,
    ) -> Value {
        let reference = json!({"resourceId":id,"kind":kind,"schemaVersion":1,
            "byteLength":bytes.len(),"digest":Sha256::digest(&bytes).iter()
                .map(|byte| format!("{byte:02x}")).collect::<String>()});
        store.insert(id.to_owned(), Arc::new(bytes));
        reference
    }

    fn put_json(
        store: &mut HashMap<String, Arc<Vec<u8>>>,
        id: &str,
        kind: &str,
        value: &Value,
    ) -> Value {
        put(store, id, kind, serde_json::to_vec(value).unwrap())
    }

    fn event(sequence: u64, kind: &str, payload: Value) -> Value {
        json!({"sequence":sequence,"eventId":format!("e{sequence}"),"kind":kind,"payload":payload})
    }

    fn journal(events: Vec<Value>) -> Journal {
        Journal {
            session_id: "session".to_owned(),
            session_key: json!({}),
            header: json!({}),
            committed_sequence: events.len() as u64,
            events,
            uncommitted_records: 0,
        }
    }

    fn lookup(store: &HashMap<String, Arc<Vec<u8>>>, reference: &Value) -> Result<Arc<Vec<u8>>> {
        store
            .get(reference["resourceId"].as_str().context("missing ID")?)
            .cloned()
            .context("missing test resource")
    }

    #[test]
    fn all_reader_channels_project_in_commit_order_with_latest_title() {
        let mut store = HashMap::new();
        let user = put_json(
            &mut store,
            "user",
            "managed-message",
            &record("u", "user", None, "question"),
        );
        let mut summary = record("summary", "system", Some("u"), "compacted history");
        summary["subtype"] = json!("chat_compression");
        let summary = put_json(&mut store, "summary", "managed-message", &summary);
        let mut result = record("result", "system", Some("summary"), "turn outcome");
        result["subtype"] = json!("turn_result");
        let result = put_json(&mut store, "result", "managed-message", &result);
        let goal = put_json(
            &mut store,
            "goal",
            "managed-goal_state",
            &json!({"record":record("goal","system",Some("result"),"goal")}),
        );
        let title = put_json(
            &mut store,
            "title",
            "managed-session_metadata",
            &json!({"title":"latest title","titleSource":"manual"}),
        );
        let events = vec![
            event(1, "message.committed", json!({"contentRef":user})),
            event(
                2,
                "input.accepted",
                json!({"contentRef":{"resourceId":"not-reader-facing"}}),
            ),
            event(3, "context.compacted", json!({"summaryRef":summary})),
            event(4, "turn.settled", json!({"resultRef":result})),
            event(
                5,
                "domain.committed",
                json!({"domain":"goal_state","recordRef":goal}),
            ),
            event(
                6,
                "domain.committed",
                json!({"domain":"session_metadata","recordRef":title}),
            ),
        ];
        let projected =
            project(&journal(events), &mut |reference| lookup(&store, reference)).unwrap();
        let ids: Vec<_> = projected
            .records
            .iter()
            .map(|record| record["uuid"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["u", "summary", "result", "goal"]);
        assert_eq!(projected.records[1]["managedCommit"]["sequence"], json!(3));
        assert_eq!(projected.title.as_deref(), Some("latest title"));
        assert_eq!(projected.title_source.as_deref(), Some("manual"));
        let size: usize = projected
            .records
            .iter()
            .map(|record| serde_json::to_vec(record).unwrap().len())
            .sum();
        assert_eq!(projected.projected_bytes, size as u64);
    }

    #[test]
    fn chunked_message_reassembles_before_decoding_utf8() {
        let mut store = HashMap::new();
        let text = format!("{}🚀tail", "a".repeat(66_000));
        let mut original = record("a", "assistant", None, &text);
        original["usageMetadata"] = json!({"cost":0.125,"promptTokenCount":7});
        let bytes = serde_json::to_vec(&original).unwrap();
        let rocket = bytes
            .windows(4)
            .position(|bytes| bytes == "🚀".as_bytes())
            .unwrap();
        let left = put(
            &mut store,
            "left",
            "managed-message-part",
            bytes[..rocket + 1].to_vec(),
        );
        let right = put(
            &mut store,
            "right",
            "managed-message-part",
            bytes[rocket + 1..].to_vec(),
        );
        let manifest = put_json(
            &mut store,
            "chunks",
            "managed-message-chunks",
            &json!({"parts":[left,right]}),
        );
        let projected = project(
            &journal(vec![event(
                1,
                "message.committed",
                json!({"contentRef":manifest}),
            )]),
            &mut |reference| lookup(&store, reference),
        )
        .unwrap();
        assert_eq!(projected.records[0]["message"]["parts"][0]["text"], text);
        assert_eq!(projected.records[0]["usageMetadata"]["cost"], json!(0.125));
    }

    #[test]
    fn required_missing_or_foreign_message_body_fails_the_source() {
        let mut store = HashMap::new();
        let mut foreign = record("u", "user", None, "foreign");
        foreign["sessionId"] = json!("other-session");
        let reference = put_json(&mut store, "foreign", "managed-message", &foreign);
        let input = journal(vec![event(
            1,
            "message.committed",
            json!({"contentRef":reference}),
        )]);
        assert!(project(&input, &mut |reference| lookup(&store, reference)).is_err());
        store.clear();
        assert!(project(&input, &mut |reference| lookup(&store, reference)).is_err());
    }

    #[test]
    fn latest_optional_title_failure_does_not_discard_history_or_reuse_old_title() {
        let mut store = HashMap::new();
        let message = put_json(
            &mut store,
            "message",
            "managed-message",
            &record("u", "user", None, "retained"),
        );
        let old = put_json(
            &mut store,
            "old",
            "managed-session_metadata",
            &json!({"title":"old title"}),
        );
        let missing = put_json(
            &mut store,
            "missing",
            "managed-session_metadata",
            &json!({"title":"new title"}),
        );
        store.remove("missing");
        let input = journal(vec![
            event(1, "message.committed", json!({"contentRef":message})),
            event(
                2,
                "domain.committed",
                json!({"domain":"session_metadata","recordRef":old}),
            ),
            event(
                3,
                "domain.committed",
                json!({"domain":"session_metadata","recordRef":missing}),
            ),
        ]);
        let projection = project(&input, &mut |reference| lookup(&store, reference)).unwrap();
        assert_eq!(projection.records.len(), 1);
        assert!(projection.title.is_none());
    }

    #[test]
    fn branch_records_are_checked_and_harness_state_is_not_text() {
        let mut store = HashMap::new();
        let message = put_json(
            &mut store,
            "message",
            "managed-message",
            &record("u", "assistant", None, "answer"),
        );
        let mut branch = record("ck1", "system", Some("u"), "");
        branch["subtype"] = json!("branch_checkpoint");
        branch["systemPayload"] =
            json!({"v":1,"startExclusiveRecordUuid":null,"assistantRecordUuid":"u"});
        let branch = put_json(&mut store, "branch", "managed-branch-checkpoint", &branch);
        let harness = put_json(
            &mut store,
            "harness",
            "managed-checkpoint",
            &json!({"private":"not conversation"}),
        );
        store.remove("harness");
        let events = vec![
            event(1, "message.committed", json!({"contentRef":message})),
            event(
                2,
                "checkpoint.committed",
                json!({"checkpointId":"ck1","coveredSequence":1,
                "previousCheckpointId":null,"stateRef":branch,"boundary":null}),
            ),
            event(
                3,
                "checkpoint.committed",
                json!({"checkpointId":"ck2","coveredSequence":2,
                "previousCheckpointId":"ck1","stateRef":harness,"boundary":"turn_complete"}),
            ),
        ];
        let projection = project(&journal(events.clone()), &mut |reference| {
            lookup(&store, reference)
        })
        .unwrap();
        assert_eq!(projection.records.len(), 2);
        assert_eq!(projection.records[1]["uuid"], "ck1");
        let mut invalid = events.clone();
        invalid[2]["payload"]["previousCheckpointId"] = json!("missing");
        assert!(
            project(&journal(invalid), &mut |reference| lookup(
                &store, reference
            ))
            .is_err()
        );
    }

    #[test]
    fn oversized_declared_body_is_rejected_before_resource_read() {
        let reference = json!({"resourceId":"large","kind":"managed-message","schemaVersion":1,
            "byteLength":MAX_PROJECTED_BYTES+1,"digest":"0".repeat(64)});
        let input = journal(vec![event(
            1,
            "message.committed",
            json!({"contentRef":reference}),
        )]);
        let mut read_called = false;
        let result = project(&input, &mut |_| {
            read_called = true;
            Ok(Arc::new(Vec::new()))
        });
        assert!(result.is_err());
        assert!(!read_called);
    }

    #[test]
    fn malformed_domain_record_and_nonpart_chunks_fail_closed() {
        let mut store = HashMap::new();
        let domain = put_json(
            &mut store,
            "domain",
            "managed-goal_state",
            &json!({"state":"not a record"}),
        );
        assert!(
            project(
                &journal(vec![event(
                    1,
                    "domain.committed",
                    json!({"domain":"goal_state","recordRef":domain})
                )]),
                &mut |reference| lookup(&store, reference)
            )
            .is_err()
        );
        let nested = put_json(
            &mut store,
            "nested",
            "managed-message-chunks",
            &json!({"parts":[]}),
        );
        let chunks = put_json(
            &mut store,
            "chunks",
            "managed-message-chunks",
            &json!({"parts":[nested]}),
        );
        assert!(
            project(
                &journal(vec![event(
                    1,
                    "message.committed",
                    json!({"contentRef":chunks})
                )]),
                &mut |reference| lookup(&store, reference)
            )
            .is_err()
        );
    }
    #[test]
    fn historical_branch_requires_explicit_boundary_fields() {
        let mut store = HashMap::new();
        for missing_field in ["parentUuid", "startExclusiveRecordUuid"] {
            let mut branch = record("ck1", "system", Some("u"), "");
            branch["subtype"] = json!("branch_checkpoint");
            branch["systemPayload"] = json!({"v":1,"assistantRecordUuid":"u"});
            if missing_field == "parentUuid" {
                branch["parentUuid"] = json!("");
                branch["systemPayload"]["startExclusiveRecordUuid"] = Value::Null;
            }
            let reference = put_json(&mut store, "branch", "managed-branch-checkpoint", &branch);
            let input = Journal {
                committed_sequence: 2,
                events: vec![event(
                    2,
                    "checkpoint.committed",
                    json!({"checkpointId":"ck1","coveredSequence":1,
                    "previousCheckpointId":null,"stateRef":reference,"boundary":null}),
                )],
                ..journal(Vec::new())
            };
            assert!(
                project(&input, &mut |reference| lookup(&store, reference)).is_err(),
                "{missing_field}"
            );
        }
    }
}
