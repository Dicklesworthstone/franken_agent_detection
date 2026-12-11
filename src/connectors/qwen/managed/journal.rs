//! Verified Qwen Managed Session v1 commit journals.
//!
//! Envelope rows are not messages. Only events covered by a chained,
//! content-verified commit marker are exposed to the resource projection.

use std::collections::HashSet;
use std::fmt::{self, Write as _};

use anyhow::{Context, Result, bail, ensure};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

const HEADER: &str = "managed_session_header_v1";
const EVENT: &str = "managed_session_event_v1";
const COMMIT: &str = "managed_session_commit_v1";
pub(super) const MAX_HEADER: usize = 64 * 1024;
pub(super) const MAX_LINE: usize = 1024 * 1024;
const MAX_TRANSACTION: usize = 8 * 1024 * 1024;
const MAX_EVENTS: usize = 256;
const MAX_TIME: u64 = 8_640_000_000_000_000;

#[derive(Debug)]
pub(super) struct Journal {
    pub session_id: String,
    pub session_key: Value,
    pub committed_sequence: u64,
    pub events: Vec<Value>,
    pub uncommitted_records: usize,
    pub header: Value,
}

/// Byte and envelope proofs used when restoring a physically compacted prefix.
#[derive(Debug, Default)]
pub(super) struct JournalProof {
    pub header_start: usize,
    pub header_end: usize,
    pub committed_bytes: usize,
    pub last_commit_digest: Option<String>,
    pub last_record_uuid: Option<String>,
}

#[derive(Debug)]
pub(super) struct ParsedJournal {
    pub journal: Journal,
    pub proof: JournalProof,
}

/// A final row without LF and complete events without a commit marker are
/// uncommitted. Malformed complete rows and invalid commit proofs fail closed.
pub(super) fn parse(bytes: &[u8]) -> Result<Option<Journal>> {
    Ok(parse_with_proof(bytes)?.map(|parsed| parsed.journal))
}

pub(super) fn parse_with_proof(bytes: &[u8]) -> Result<Option<ParsedJournal>> {
    let managed = bytes.split(|byte| *byte == b'\n').any(|line| {
        serde_json::from_slice::<Value>(line).is_ok_and(|record| {
            record["subtype"]
                .as_str()
                .is_some_and(|subtype| subtype.starts_with("managed_session_"))
                || (record["subtype"] == "session_execution_engine"
                    && record
                        .pointer("/systemPayload/engine")
                        .and_then(Value::as_str)
                        == Some("managed"))
        })
    });
    if !managed {
        return Ok(None);
    }
    let mut header = None;
    let mut events = Vec::new();
    let mut pending = Vec::new();
    let mut committed = 0;
    let mut previous_digest = Value::Null;
    let mut pending_bytes = 0usize;
    let mut tail = 0;
    let mut proof = JournalProof::default();
    let mut offset = 0usize;
    for (index, line) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        if !line.ends_with(b"\n") {
            tail = 1;
            break;
        }
        let start = offset;
        offset += line.len();
        let line = &line[..line.len() - 1];
        ensure!(
            !line.is_empty(),
            "qwen managed: blank journal line {}",
            index + 1
        );
        ensure!(
            line.len() <= MAX_LINE,
            "qwen managed: journal line exceeds limit"
        );
        let record = parse_json(line)
            .with_context(|| format!("qwen managed: journal line {}", index + 1))?;
        ensure!(
            record.is_object(),
            "qwen managed: journal line is not an object"
        );
        if let Some(uuid) = record["uuid"].as_str() {
            proof.last_record_uuid = Some(uuid.to_owned());
        }
        let subtype = record["subtype"].as_str().unwrap_or_default();
        let body = &record["managedSession"];
        match subtype {
            HEADER => {
                ensure!(header.is_none(), "qwen managed: repeated header");
                ensure!(
                    line.len() <= MAX_HEADER,
                    "qwen managed: header exceeds limit"
                );
                validate_header(body)?;
                header = Some(body.clone());
                proof.header_start = start;
                proof.header_end = offset;
            }
            EVENT => {
                let header: &Value = header
                    .as_ref()
                    .context("qwen managed: event precedes header")?;
                validate_event(body)?;
                ensure!(
                    body["sessionKey"] == header["sessionKey"],
                    "qwen managed: mixed session scope"
                );
                let expected = committed + u64::try_from(pending.len())? + 1;
                ensure!(
                    sequence(&body["sequence"])? == expected,
                    "qwen managed: noncontiguous event sequence"
                );
                pending_bytes = pending_bytes
                    .checked_add(line.len())
                    .context("qwen managed: transaction size overflow")?;
                ensure!(
                    pending.len() < MAX_EVENTS && pending_bytes <= MAX_TRANSACTION,
                    "qwen managed: transaction exceeds limit"
                );
                pending.push(body.clone());
            }
            COMMIT => {
                ensure!(header.is_some(), "qwen managed: commit precedes header");
                validate_commit(body)?;
                ensure!(
                    body["previousCommitDigest"] == previous_digest,
                    "qwen managed: broken commit digest chain"
                );
                let count = u64::try_from(pending.len())?;
                ensure!(
                    sequence(&body["eventCount"])? == count
                        && sequence(&body["firstSequence"])? == committed + 1
                        && sequence(&body["lastSequence"])? == committed + count,
                    "qwen managed: commit does not cover preceding events"
                );
                let digest = canonical_digest(&Value::Array(pending.clone()), MAX_TRANSACTION)?;
                ensure!(
                    body["eventsDigest"].as_str() == Some(digest.as_str()),
                    "qwen managed: committed event digest mismatch"
                );
                for event in &pending {
                    if event["kind"] == "checkpoint.committed" {
                        ensure!(
                            sequence(&event["payload"]["coveredSequence"])? <= committed,
                            "qwen managed: checkpoint covers uncommitted events"
                        );
                    }
                }
                committed += count;
                events.append(&mut pending);
                pending_bytes = 0;
                previous_digest = Value::String(canonical_digest(body, MAX_HEADER)?);
                proof.committed_bytes = offset;
            }
            _ => {
                // A compacted physical journal needs its resource-backed
                // prefix reconstructed before this reader can inspect it.
                ensure!(
                    !subtype.starts_with("managed_session_"),
                    "qwen managed: unsupported journal envelope {subtype}"
                );
                ensure!(
                    header.is_none(),
                    "qwen managed: foreign record after header"
                );
            }
        }
    }
    let header = header.context("qwen managed: journal has no complete header")?;
    proof.last_commit_digest = previous_digest.as_str().map(str::to_owned);
    let journal = Journal {
        session_id: header["sessionKey"]["sessionId"]
            .as_str()
            .expect("validated session ID")
            .to_owned(),
        session_key: header["sessionKey"].clone(),
        committed_sequence: committed,
        events,
        uncommitted_records: pending.len() + tail,
        header,
    };
    Ok(Some(ParsedJournal { journal, proof }))
}

fn object_keys<'a>(value: &'a Value, allowed: &[&str]) -> Result<&'a Map<String, Value>> {
    let object = value.as_object().context("qwen managed: expected object")?;
    ensure!(
        object.keys().all(|key| allowed.contains(&key.as_str())),
        "qwen managed: unknown record field"
    );
    Ok(object)
}

fn bounded_text(value: &Value, limit: usize) -> Result<&str> {
    let text = value.as_str().context("qwen managed: expected text")?;
    ensure!(
        !text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control),
        "qwen managed: invalid bounded text"
    );
    Ok(text)
}

pub(super) fn stable_id(value: &Value) -> Result<&str> {
    let text = bounded_text(value, 512)?;
    ensure!(
        text.nfc().eq(text.chars()),
        "qwen managed: ID is not NFC normalized"
    );
    Ok(text)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn sequence(value: &Value) -> Result<u64> {
    let number = value.as_f64().context("qwen managed: expected sequence")?;
    ensure!(
        number.is_finite()
            && number >= 0.0
            && number.fract() == 0.0
            && number <= 9_007_199_254_740_990.0,
        "qwen managed: invalid sequence"
    );
    Ok(number as u64)
}

fn digest(value: &Value) -> Result<&str> {
    let text = value.as_str().context("qwen managed: expected digest")?;
    ensure!(
        text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "qwen managed: invalid SHA-256 digest"
    );
    Ok(text)
}

pub(super) fn validate_ref(value: &Value) -> Result<()> {
    object_keys(
        value,
        &[
            "resourceId",
            "kind",
            "schemaVersion",
            "byteLength",
            "digest",
        ],
    )?;
    stable_id(&value["resourceId"])?;
    stable_id(&value["kind"])?;
    sequence(&value["schemaVersion"])?;
    sequence(&value["byteLength"])?;
    digest(&value["digest"])?;
    Ok(())
}

fn validate_key(value: &Value) -> Result<()> {
    object_keys(value, &["tenantId", "workspaceId", "sessionId"])?;
    for field in ["tenantId", "workspaceId", "sessionId"] {
        stable_id(&value[field])?;
    }
    Ok(())
}

fn validate_header(value: &Value) -> Result<()> {
    object_keys(
        value,
        &[
            "formatVersion",
            "minimumReader",
            "sessionKey",
            "engine",
            "definitionRef",
            "rootSnapshotRef",
            "createdBy",
            "baseTranscriptProof",
        ],
    )?;
    ensure!(
        sequence(&value["formatVersion"])? == 1 && value["engine"] == "managed",
        "qwen managed: unsupported header format"
    );
    if let Some(reader) = value.get("minimumReader") {
        let version = reader
            .as_str()
            .and_then(|reader| reader.strip_prefix("managed-session/"))
            .context("qwen managed: unsupported minimum reader")?;
        ensure!(
            !version.is_empty()
                && (version == "0" || !version.starts_with('0'))
                && version.bytes().all(|byte| byte.is_ascii_digit())
                && version.parse::<u64>().is_ok_and(|version| version <= 3),
            "qwen managed: unsupported minimum reader"
        );
    }
    validate_key(&value["sessionKey"])?;
    validate_ref(&value["definitionRef"])?;
    validate_ref(&value["rootSnapshotRef"])?;
    stable_id(&value["createdBy"])?;
    if let Some(proof) = value.get("baseTranscriptProof") {
        validate_ref(proof)?;
    }
    Ok(())
}

fn validate_commit(value: &Value) -> Result<()> {
    object_keys(
        value,
        &[
            "transactionId",
            "commandId",
            "operation",
            "contentDigest",
            "firstSequence",
            "lastSequence",
            "eventCount",
            "eventsDigest",
            "previousCommitDigest",
        ],
    )?;
    stable_id(&value["transactionId"])?;
    stable_id(&value["commandId"])?;
    bounded_text(&value["operation"], 4096)?;
    digest(&value["contentDigest"])?;
    digest(&value["eventsDigest"])?;
    let previous = value
        .get("previousCommitDigest")
        .context("qwen managed: missing previous commit digest")?;
    if !previous.is_null() {
        digest(previous)?;
    }
    let first = sequence(&value["firstSequence"])?;
    let last = sequence(&value["lastSequence"])?;
    let count = sequence(&value["eventCount"])?;
    ensure!(
        first >= 1
            && count >= 1
            && count <= MAX_EVENTS as u64
            && last >= first
            && last - first + 1 == count,
        "qwen managed: invalid commit range"
    );
    Ok(())
}

fn validate_subject(value: &Value) -> Result<()> {
    match value["type"].as_str() {
        Some("activation") => {
            object_keys(value, &["type", "scopeId", "activationId", "epoch"])?;
            stable_id(&value["scopeId"])?;
            stable_id(&value["activationId"])?;
            sequence(&value["epoch"])?;
        }
        Some("turn") => {
            object_keys(value, &["type", "turnId"])?;
            stable_id(&value["turnId"])?;
        }
        Some("hook_operation") => {
            object_keys(value, &["type", "operationId", "occurrenceId"])?;
            stable_id(&value["operationId"])?;
            stable_id(&value["occurrenceId"])?;
        }
        _ => bail!("qwen managed: invalid event subject"),
    }
    Ok(())
}

/// The producer's closed v1 payload schema. A suffix ? means optional;
/// nullability is checked separately by the field kind.
pub(super) fn payload_schema(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "input.accepted" => {
            "inputId:id turnId:id source:text contentRef:ref deadline:timeOrNull admissionRef:ref notBefore?:timeOrNull"
        }
        "wake.requested" => {
            "wakeId:id reason:text subject:subject sourceEventId:id requiredSequence:sequence"
        }
        "activation.changed" => {
            "activationId:id epoch:sequence workerId:id subject:subject phase:text leaseDurationMs:sequenceOrNull expiresAt:timeOrNull installRef:refOrNull boundaryRef:refOrNull renewalSeq?:sequence"
        }
        "model.attempt" => {
            "attemptId:id routeRef:ref inputCheckpointRef:refOrNull state:text usageRef:refOrNull recoveryRef?:ref"
        }
        "message.committed" => {
            "messageId:id role:text contentRef:ref modelAttemptId?:idOrNull parentMessageId:idOrNull diagnosticsRef?:ref"
        }
        "tool.intent" => {
            "executionCallId:id batchId:id ordinal:sequence toolDefinitionRef:ref argsRef:ref outcomeSource:text diagnosticsRef?:ref"
        }
        "message.delta" => "messageId:id turnId:id role:text text:rawText",
        "message.retracted" => {
            "messageId:id turnId:id fromSequence:sequence sourceBootId?:id sourceEventEpoch?:id throughSequence?:sequence"
        }
        "hosted.batch.planned" => "batchId:id planRevision:sequence planRef:ref",
        "hosted.cleanup" => "cleanupId:id descriptorRef:ref state:text",
        "action.changed" => {
            "requestId:id kind:text source:text inputRevision:sequence optionsRef:refOrNull state:text decisionRef:refOrNull"
        }
        "tool.measured" => "executionCallId:id toolOutcomeRef:ref measurementsRef:ref",
        "tool.receipt" => {
            "executionCallId:id toolOutcomeRef:ref resultRef:refOrNull resources:refs historyRevision:sequence"
        }
        "checkpoint.committed" => {
            "checkpointId:id coveredSequence:sequence previousCheckpointId:idOrNull stateRef:ref boundary:textOrNull"
        }
        "context.compacted" => {
            "compactionId:id fromSequence:sequence toSequence:sequence summaryRef:ref replacedMessageIds:ids tokenCountsRef:refOrNull"
        }
        "cancel.requested" => "requestId:id target:json reason:text requestedBy:text",
        "turn.settled" => {
            "turnId:id outcome:text stopReason:textOrNull resultRef:refOrNull usageRef:refOrNull pendingOwnersRef:refOrNull"
        }
        "config.bound" => {
            "revision:sequence previousRevision:sequenceOrNull bundleRef:ref rootSnapshotRef:ref"
        }
        "lifecycle.changed" => {
            "operationId:id from:textOrNull to:text reason:text pendingOwnersRef:refOrNull"
        }
        "domain.committed" => "domain:text version:sequence operationId:id recordRef:ref",
        "operation.replayed" => "domain:text recordId:id revision:sequence recordRef:ref",
        _ => bail!("qwen managed: unknown event kind {kind}"),
    })
}

fn validate_field(value: &Value, kind: &str) -> Result<()> {
    if let Some(kind) = kind.strip_suffix("OrNull") {
        return if value.is_null() {
            Ok(())
        } else {
            validate_field(value, kind)
        };
    }
    match kind {
        "id" => {
            stable_id(value)?;
        }
        "text" => {
            bounded_text(value, 4096)?;
        }
        "sequence" => {
            sequence(value)?;
        }
        "time" => {
            ensure!(
                sequence(value)? <= MAX_TIME,
                "qwen managed: invalid timestamp"
            );
        }
        "ref" => validate_ref(value)?,
        "subject" => validate_subject(value)?,
        "ids" | "refs" => {
            for item in value
                .as_array()
                .context("qwen managed: expected field array")?
            {
                validate_field(item, if kind == "ids" { "id" } else { "ref" })?;
            }
        }
        "rawText" => {
            ensure!(
                value
                    .as_str()
                    .is_some_and(|text| !text.is_empty() && text.len() <= 4096),
                "qwen managed: invalid message delta"
            );
        }
        "json" => {}
        _ => bail!("qwen managed: invalid field schema"),
    }
    Ok(())
}

fn validate_event(value: &Value) -> Result<()> {
    object_keys(
        value,
        &[
            "v",
            "sequence",
            "eventId",
            "sessionKey",
            "kind",
            "occurredAt",
            "subject",
            "payload",
        ],
    )?;
    ensure!(
        sequence(&value["v"])? == 1 && sequence(&value["sequence"])? >= 1,
        "qwen managed: invalid event version or sequence"
    );
    stable_id(&value["eventId"])?;
    validate_key(&value["sessionKey"])?;
    ensure!(
        sequence(&value["occurredAt"])? <= MAX_TIME,
        "qwen managed: invalid event timestamp"
    );
    let kind = value["kind"]
        .as_str()
        .context("qwen managed: missing event kind")?;
    let schema = payload_schema(kind)?;
    let payload = value["payload"]
        .as_object()
        .context("qwen managed: missing event payload")?;
    let mut allowed = HashSet::new();
    for descriptor in schema.split_whitespace() {
        let (field, field_kind) = descriptor.split_once(':').expect("static schema");
        let optional = field.ends_with('?');
        let field = field.trim_end_matches('?');
        allowed.insert(field);
        if let Some(value) = payload.get(field) {
            validate_field(value, field_kind)
                .with_context(|| format!("qwen managed: invalid {kind}.{field}"))?;
        } else {
            ensure!(optional, "qwen managed: missing {kind}.{field}");
        }
    }
    ensure!(
        payload.keys().all(|key| allowed.contains(key.as_str())),
        "qwen managed: unknown payload field"
    );
    if let Some(subject) = value.get("subject") {
        validate_subject(subject)?;
        if let Some(payload_subject) = payload.get("subject") {
            ensure!(
                subject == payload_subject,
                "qwen managed: mismatched event subject"
            );
        }
    }
    if matches!(
        kind,
        "model.attempt"
            | "tool.intent"
            | "message.delta"
            | "message.retracted"
            | "hosted.batch.planned"
            | "hosted.cleanup"
            | "tool.measured"
            | "checkpoint.committed"
            | "context.compacted"
    ) {
        ensure!(
            value["subject"]["type"] == "activation",
            "qwen managed: missing activation subject"
        );
    }
    validate_payload_rules(kind, &value["payload"], &value["eventId"])
}

fn enum_value<'a>(value: &'a Value, allowed: &[&str]) -> Result<&'a str> {
    let value = value.as_str().context("qwen managed: missing enum value")?;
    ensure!(
        allowed.contains(&value),
        "qwen managed: unsupported enum value"
    );
    Ok(value)
}

#[allow(clippy::too_many_lines)]
fn validate_payload_rules(kind: &str, p: &Value, event_id: &Value) -> Result<()> {
    match kind {
        "wake.requested" => ensure!(
            sequence(&p["requiredSequence"])? > 0 && p["sourceEventId"] != *event_id,
            "qwen managed: invalid wake reference"
        ),
        "message.committed" => ensure!(
            p["parentMessageId"].is_null() || p["parentMessageId"] != p["messageId"],
            "qwen managed: self-parent message"
        ),
        "checkpoint.committed" => ensure!(
            sequence(&p["coveredSequence"])? > 0
                && (p["previousCheckpointId"].is_null()
                    || p["previousCheckpointId"] != p["checkpointId"]),
            "qwen managed: invalid checkpoint reference"
        ),
        "context.compacted" => ensure!(
            sequence(&p["fromSequence"])? > 0
                && sequence(&p["toSequence"])? >= sequence(&p["fromSequence"])?,
            "qwen managed: invalid compaction range"
        ),
        "config.bound" => ensure!(
            p["previousRevision"].is_null()
                || sequence(&p["previousRevision"])? < sequence(&p["revision"])?,
            "qwen managed: invalid config revision"
        ),
        "message.retracted" => {
            let count = ["sourceBootId", "sourceEventEpoch", "throughSequence"]
                .iter()
                .filter(|field| p.get(**field).is_some())
                .count();
            ensure!(
                (count == 0 || count == 3)
                    && sequence(&p["fromSequence"])? > 0
                    && (count == 0
                        || sequence(&p["throughSequence"])? >= sequence(&p["fromSequence"])?),
                "qwen managed: invalid retraction range"
            );
        }
        "activation.changed" => {
            ensure!(
                p["subject"]["type"] != "turn"
                    && (p["subject"]["type"] != "activation"
                        || (p["subject"]["activationId"] == p["activationId"]
                            && p["subject"]["epoch"] == p["epoch"])),
                "qwen managed: activation subject mismatch"
            );
            let phase = enum_value(
                &p["phase"],
                &["installing", "active", "released", "revoked"],
            )?;
            ensure!(
                !p["expiresAt"].is_null(),
                "qwen managed: missing activation expiry"
            );
            if matches!(phase, "installing" | "active") {
                ensure!(
                    !p["leaseDurationMs"].is_null()
                        && !p["installRef"].is_null()
                        && p["boundaryRef"].is_null(),
                    "qwen managed: invalid active lease"
                );
            } else {
                ensure!(
                    !p["boundaryRef"].is_null(),
                    "qwen managed: missing activation boundary"
                );
            }
        }
        "model.attempt" => {
            let state = enum_value(&p["state"], &["started", "output_committed", "abandoned"])?;
            ensure!(
                state != "started" || p["usageRef"].is_null(),
                "qwen managed: premature model usage"
            );
            if let Some(reference) = p.get("recoveryRef") {
                ensure!(
                    reference["kind"] == "hosted-model-request"
                        && sequence(&reference["schemaVersion"])? == 1,
                    "qwen managed: invalid model recovery reference"
                );
            }
        }
        "hosted.batch.planned" => ensure!(
            sequence(&p["planRevision"])? > 0
                && p["planRef"]["kind"] == "hosted-approval-continuation"
                && sequence(&p["planRef"]["schemaVersion"])? == 1,
            "qwen managed: invalid hosted plan"
        ),
        "hosted.cleanup" => {
            enum_value(&p["state"], &["owed", "confirmed"])?;
            ensure!(
                p["descriptorRef"]["kind"] == "hosted-turn-cleanup"
                    && sequence(&p["descriptorRef"]["schemaVersion"])? == 1,
                "qwen managed: invalid hosted cleanup"
            );
        }
        "action.changed" => {
            enum_value(
                &p["source"],
                &["tool_call", "automation_run", "team_plan", "user_operation"],
            )?;
            let state = enum_value(
                &p["state"],
                &["requested", "decided", "cancelled", "expired"],
            )?;
            ensure!(
                (state == "decided") != p["decisionRef"].is_null(),
                "qwen managed: invalid action decision"
            );
        }
        "lifecycle.changed" => {
            let to = p["to"].as_str().expect("validated text");
            let from = p["from"].as_str();
            let allowed = match from {
                None => to == "idle",
                Some("deleted") => false,
                Some("idle") => matches!(to, "active" | "closing" | "recovery_blocked"),
                Some("active") => matches!(to, "idle" | "closing" | "recovery_blocked"),
                Some("closing") => matches!(to, "closed" | "recovery_blocked"),
                Some("closed") => matches!(to, "archived" | "deleting" | "recovery_blocked"),
                Some("archived") => matches!(to, "closed" | "deleting" | "recovery_blocked"),
                Some("deleting") => matches!(to, "deleted" | "recovery_blocked"),
                Some("recovery_blocked") => matches!(
                    to,
                    "idle" | "active" | "closing" | "closed" | "archived" | "deleting"
                ),
                _ => false,
            };
            ensure!(allowed, "qwen managed: invalid lifecycle transition");
        }
        "domain.committed" | "operation.replayed" => {
            let domain = enum_value(&p["domain"], DOMAINS)?;
            ensure!(
                p["recordRef"]["kind"].as_str() == Some(format!("managed-{domain}").as_str())
                    && sequence(&p["recordRef"]["schemaVersion"])? == 1
                    && (kind != "domain.committed" || sequence(&p["version"])? == 1),
                "qwen managed: invalid domain reference"
            );
        }
        _ => {}
    }
    Ok(())
}

pub(super) const DOMAINS: &[&str] = &[
    "config_install",
    "workspace_initialization",
    "skill_activation",
    "mcp_configuration",
    "mcp_operation",
    "hook_registration",
    "hook_execution",
    "tool_stage",
    "resource",
    "publication",
    "workspace_operation",
    "history_rewind",
    "history_copy",
    "history_maintenance",
    "channel_route",
    "channel_delivery",
    "schedule",
    "automation_run",
    "child_run",
    "child_acceptance",
    "memory_job",
    "monitor_run",
    "goal_state",
    "todo_state",
    "plan_mode",
    "team_state",
    "team_task",
    "team_message",
    "team_plan",
    "session_message",
    "session_command",
    "session_metadata",
    "file_history",
    "session_source",
    "hosted_harness_release",
];

/// Reject duplicate members before they collapse into a normal Value.
/// `qwen-managed` enables `serde_json`'s exact float parsing: a journal number
/// must round to the same IEEE-754 value as the producer's `JSON.parse` before
/// its canonical bytes can be authenticated. Typed sequence/time fields still
/// apply their own safe-integer validation after this parse.
pub(super) fn parse_json(bytes: &[u8]) -> Result<Value> {
    let value = serde_json::from_slice::<UniqueValue>(bytes)?.0;
    check_depth(&value, 0)?;
    Ok(value)
}

fn check_depth(value: &Value, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "qwen managed: JSON exceeds maximum depth");
    match value {
        Value::Array(values) => {
            for value in values {
                check_depth(value, depth + 1)?;
            }
        }
        Value::Object(values) => {
            for value in values.values() {
                check_depth(value, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct UniqueVisitor;
        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object members")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(value)))
            }
            fn visit_i64<E: serde::de::Error>(
                self,
                value: i64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_u64<E: serde::de::Error>(
                self,
                value: u64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(value.into()))
            }
            fn visit_f64<E: serde::de::Error>(
                self,
                value: f64,
            ) -> std::result::Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|value| UniqueValue(Value::Number(value)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }
            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(
                self,
                value: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(value)))
            }
            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some((key, UniqueValue(value))) =
                    map.next_entry::<String, UniqueValue>()?
                {
                    if values.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate JSON object member"));
                    }
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(UniqueVisitor)
    }
}

pub(super) fn canonical_digest(value: &Value, limit: usize) -> Result<String> {
    let mut encoded = String::new();
    write_canonical(value, &mut encoded, limit)?;
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(encoded.as_bytes()).iter() {
        write!(&mut digest, "{byte:02x}")?;
    }
    Ok(digest)
}

/// Match the producer's `JSON.stringify` spelling, including negative zero,
/// exponent thresholds and integer literals rounded to JavaScript's `Number`.
/// The maintained Ryū implementation supplies ECMAScript's shortest decimal;
/// Rust/serde's default formatting has different notation and rounding rules.
pub(super) fn write_js_number(number: &serde_json::Number, output: &mut String) -> Result<()> {
    let number = number
        .as_f64()
        .filter(|number| number.is_finite())
        .context("qwen managed: invalid JSON number")?;
    output.push_str(ryu_js::Buffer::new().format_finite(number));
    Ok(())
}

fn write_canonical(value: &Value, output: &mut String, limit: usize) -> Result<()> {
    match value {
        Value::Object(values) => {
            let mut keys: Vec<_> = values.keys().collect();
            // JavaScript compares UTF-16 code units, including non-BMP keys.
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            output.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key)?);
                output.push(':');
                write_canonical(&values[key], output, limit)?;
            }
            output.push('}');
        }
        Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_canonical(value, output, limit)?;
            }
            output.push(']');
        }
        Value::Number(number) => write_js_number(number, output)?,
        _ => output.push_str(&serde_json::to_string(value)?),
    }
    ensure!(
        output.len() <= limit,
        "qwen managed: canonical JSON exceeds limit"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reference() -> Value {
        json!({"resourceId":"body-1","kind":"managed-message","schemaVersion":1,
            "byteLength":16,"digest":"0".repeat(64)})
    }

    fn header() -> Value {
        json!({"formatVersion":1,"minimumReader":"managed-session/3",
            "sessionKey":{"tenantId":"tenant","workspaceId":"workspace","sessionId":"session"},
            "engine":"managed","definitionRef":reference(),"rootSnapshotRef":reference(),
            "createdBy":"cli"})
    }

    fn event() -> Value {
        json!({"v":1,"sequence":1,"eventId":"event-1",
            "sessionKey":header()["sessionKey"],"kind":"message.committed",
            "occurredAt":1_781_000_000_000_u64,
            "payload":{"messageId":"m1","role":"user","contentRef":reference(),"parentMessageId":null}})
    }

    fn marker() -> Value {
        json!({"transactionId":"tx-1","commandId":"cmd-1","operation":"record_message",
            "contentDigest":"0".repeat(64),"firstSequence":1,"lastSequence":1,"eventCount":1,
            "eventsDigest":"7f30c19abf67a4638b7969b3ce309ba99599e5247bbbde366a9fde8d98efe284",
            "previousCommitDigest":null})
    }

    fn row(subtype: &str, body: Value) -> Vec<u8> {
        let mut line =
            serde_json::to_vec(&json!({"type":"system","subtype":subtype,"managedSession":body}))
                .unwrap();
        line.push(b'\n');
        line
    }

    fn fixture() -> Vec<u8> {
        [
            row(HEADER, header()),
            row(EVENT, event()),
            row(COMMIT, marker()),
        ]
        .concat()
    }

    #[test]
    fn producer_canonical_digest_vectors_match() {
        // Calculated with the producer's JavaScript canonicalization, not with
        // this Rust encoder. UTF-16 ordering differs from BTreeMap ordering.
        assert_eq!(
            canonical_digest(&json!([event()]), MAX_TRANSACTION).unwrap(),
            "7f30c19abf67a4638b7969b3ce309ba99599e5247bbbde366a9fde8d98efe284"
        );
        assert_eq!(
            canonical_digest(&marker(), MAX_HEADER).unwrap(),
            "f0b0fe22be57f69dbcd6acb131c89675c7cb9559d19f7a8b13572b6c99a250b5"
        );
        let unicode = json!({"\u{10000}":1,"\u{e000}":2,
            "a":[0,-42,9_007_199_254_740_991_u64],"text":"héllo\n世界"});
        assert_eq!(
            canonical_digest(&unicode, MAX_HEADER).unwrap(),
            "5481923e02ba13094f32b58bc031bbbdff79b89ef9953ff5c0a022727f88af7a"
        );
    }

    #[test]
    fn only_complete_commits_are_exposed() {
        let mut bytes = fixture();
        let mut pending = event();
        pending["sequence"] = json!(2);
        pending["eventId"] = json!("event-2");
        pending["payload"]["messageId"] = json!("m2");
        bytes.extend(row(EVENT, pending));
        bytes.extend_from_slice(b"{\"incomplete\":");
        let journal = parse(&bytes).unwrap().unwrap();
        assert_eq!(journal.events.len(), 1);
        assert_eq!(journal.committed_sequence, 1);
        assert_eq!(journal.uncommitted_records, 2);
        assert_eq!(journal.session_id, "session");
        assert_eq!(journal.session_key, header()["sessionKey"]);
    }

    #[test]
    fn a_commit_without_its_newline_is_not_durable() {
        let mut bytes = fixture();
        bytes.pop();
        let journal = parse(&bytes).unwrap().unwrap();
        assert!(journal.events.is_empty());
        assert_eq!(journal.committed_sequence, 0);
        assert_eq!(journal.uncommitted_records, 2);
    }

    #[test]
    fn committed_tampering_and_mixed_scope_fail_closed() {
        for field in ["payload", "sessionKey", "sequence"] {
            let mut changed = event();
            match field {
                "payload" => changed["payload"]["messageId"] = json!("forged"),
                "sessionKey" => changed["sessionKey"]["tenantId"] = json!("other"),
                _ => changed["sequence"] = json!(2),
            }
            let bytes = [
                row(HEADER, header()),
                row(EVENT, changed),
                row(COMMIT, marker()),
            ]
            .concat();
            assert!(parse(&bytes).is_err(), "{field}");
        }
        let mut changed_marker = marker();
        changed_marker["previousCommitDigest"] = json!("0".repeat(64));
        assert!(
            parse(
                &[
                    row(HEADER, header()),
                    row(EVENT, event()),
                    row(COMMIT, changed_marker)
                ]
                .concat()
            )
            .is_err()
        );
    }

    #[test]
    fn next_transaction_must_chain_to_the_previous_marker() {
        let mut second = event();
        second["sequence"] = json!(2);
        second["eventId"] = json!("event-2");
        second["payload"]["messageId"] = json!("m2");
        let mut next = marker();
        next["transactionId"] = json!("tx-2");
        next["commandId"] = json!("cmd-2");
        next["firstSequence"] = json!(2);
        next["lastSequence"] = json!(2);
        next["previousCommitDigest"] =
            json!("f0b0fe22be57f69dbcd6acb131c89675c7cb9559d19f7a8b13572b6c99a250b5");
        next["eventsDigest"] = json!(canonical_digest(&json!([second]), MAX_TRANSACTION).unwrap());
        let mut bytes = fixture();
        bytes.extend(row(EVENT, second));
        bytes.extend(row(COMMIT, next));
        assert_eq!(parse(&bytes).unwrap().unwrap().committed_sequence, 2);
    }

    #[test]
    fn malformed_complete_rows_and_duplicate_members_are_errors() {
        let mut bytes = fixture();
        bytes.extend_from_slice(b"{bad}\n");
        assert!(parse(&bytes).is_err());
        let duplicated = String::from_utf8(fixture()).unwrap().replace(
            "\"eventId\":\"event-1\"",
            "\"eventId\":\"shadow\",\"eventId\":\"event-1\"",
        );
        assert!(parse(duplicated.as_bytes()).is_err());
        assert!(parse_json(br#"{"a":{"b":1,"b":2}}"#).is_err());
    }

    #[test]
    fn unsupported_physical_base_and_future_header_are_explicit_errors() {
        let base = row("managed_session_snapshot_base_v1", json!({}));
        assert!(parse(&[row(HEADER, header()), base].concat()).is_err());
        let mut future = header();
        future["minimumReader"] = json!("managed-session/4");
        assert!(parse(&row(HEADER, future)).is_err());
        assert!(
            parse(b"{\"type\":\"user\",\"message\":{\"parts\":[{\"text\":\"ordinary\"}]}}\n")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn finite_json_numbers_do_not_relax_typed_sequence_validation() {
        assert!(canonical_digest(&json!({"target":0.25}), MAX_HEADER).is_ok());
        assert!(canonical_digest(&json!({"target":9_007_199_254_740_992_u64}), MAX_HEADER).is_ok());
        assert!(sequence(&json!(0.25)).is_err());
        assert!(sequence(&json!(9_007_199_254_740_992_u64)).is_err());
        assert_eq!(
            canonical_digest(&json!(1.0), MAX_HEADER).unwrap(),
            canonical_digest(&json!(1), MAX_HEADER).unwrap()
        );
        assert_eq!(
            parse_json(br#"{"cost":0.25}"#).unwrap()["cost"],
            json!(0.25)
        );
    }

    #[test]
    fn canonical_numbers_match_javascript_rounding_notation_and_digests() {
        // Frozen Node output from the pinned producer's canonical encoder.
        // Input text deliberately includes decimals that need exact rounding
        // and integers that JavaScript cannot represent without rounding.
        let oracle: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/qwen_managed_numbers.json"
        )))
        .unwrap();
        for case in oracle["numbers"]
            .as_array()
            .unwrap()
            .iter()
            .chain(std::iter::once(&oracle["canonical"]))
        {
            let input = case["input"].as_str().unwrap();
            let value = parse_json(input.as_bytes()).unwrap();
            let mut encoded = String::new();
            write_canonical(&value, &mut encoded, MAX_HEADER).unwrap();
            assert_eq!(encoded, case["encoded"].as_str().unwrap(), "{input}");
            assert_eq!(
                canonical_digest(&value, MAX_HEADER).unwrap(),
                case["digest"].as_str().unwrap(),
                "{input}"
            );
        }
        // The producer rejects non-finite values, including overflow produced
        // by otherwise valid JSON number syntax. This remains an error.
        for input in ["1e400", "-1e400", "NaN", "Infinity", "-Infinity"] {
            assert!(parse_json(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn stable_ids_obey_nfc_and_control_character_contract() {
        assert!(stable_id(&json!("café")).is_ok());
        assert!(stable_id(&json!("cafe\u{301}")).is_err());
        assert!(stable_id(&json!("bad\nid")).is_err());
        assert!(stable_id(&json!("bad\u{0085}id")).is_err());
    }
}
