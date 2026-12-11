//! Resource edges declared by Qwen's Managed Session schemas.
//!
//! Kept in step with managed-session-resource-references.ts at producer commit
//! 635a76be0bbd924ef41f606ed6e7fb63ee0af200. Opaque inputs, arguments, results,
//! message Parts and reply contexts are not a recursively searchable ref bag.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::super::journal::{
    DOMAINS, Journal, parse_json, payload_schema, sequence, stable_id, validate_ref,
};

mod harness;

const MAX_REFERENCES: usize = 131_072;
const CHECKPOINT_PATHS: &[&str] = &[
    "resume.apiHistoryRef",
    "resume.fileHistoryRef",
    "resume.artifactRef",
    "resume.goalRecordsRef",
    "resume.goalCheckpointWindowRef",
    "resume.tokenCountsRef",
    "resume.uiTelemetryRef",
    "resume.attributionRef",
    "attempt.routeRef",
    "attempt.capabilityRef",
    "attempt.samplingRef",
    "attempt.usageRef",
    "tools.items.*.outcomeRef",
    "approval.optionsRef",
    "approval.decisionRef",
    "approval.invocationRef",
    "output.llmContentRef",
    "output.hookResultRef",
    "output.mediaRefs.*",
];

#[derive(Debug, PartialEq, Eq)]
struct Identity {
    kind: String,
    version: u64,
    length: u64,
    digest: String,
}

fn identity(reference: &Value) -> Result<(String, Identity)> {
    validate_ref(reference)?;
    let version = sequence(&reference["schemaVersion"])?;
    ensure!(
        version == 1,
        "qwen managed: unsupported resource reference schema version {version}"
    );
    Ok((
        stable_id(&reference["resourceId"])?.to_owned(),
        Identity {
            kind: stable_id(&reference["kind"])?.to_owned(),
            version,
            length: sequence(&reference["byteLength"])?,
            digest: reference["digest"]
                .as_str()
                .context("qwen managed: missing resource digest")?
                .to_owned(),
        },
    ))
}

/// Retained refs are the writer-sealed closure: verify their bytes without
/// reinterpreting old opaque bodies. Only new committed tail events extend it.
/// The callback owns file containment, integrity, snapshots and the cumulative
/// 100 MiB resource budget shared with manifest/pages and message projection.
pub(super) fn verify(
    manifest: &Value,
    journal: &Journal,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<()> {
    let prefix_sequence = sequence(&manifest["committedSequence"])?;
    let retained = manifest["resources"]
        .as_array()
        .context("qwen managed: snapshot resources must be an array")?;
    let mut verified = HashMap::<String, Identity>::new();
    for reference in retained {
        let (id, record) = identity(reference)?;
        if let Some(previous) = verified.get(&id) {
            ensure!(
                previous == &record,
                "qwen managed: retained resource references conflict for {id}"
            );
        } else {
            ensure!(
                verified.len() < MAX_REFERENCES,
                "qwen managed: snapshot resource closure exceeds reference limit"
            );
            read(reference)
                .with_context(|| format!("qwen managed: retained resource {id} is unavailable"))?;
            verified.insert(id, record);
        }
    }

    let mut pending = Vec::new();
    for event in &journal.events {
        if sequence(&event["sequence"])? > prefix_sequence {
            extend_refs(&mut pending, event_refs(event)?)?;
        }
    }
    while let Some(reference) = pending.pop() {
        let (id, record) = identity(&reference)?;
        if let Some(previous) = verified.get(&id) {
            ensure!(
                previous == &record,
                "qwen managed: tail resource references conflict for {id}"
            );
            continue;
        }
        ensure!(
            verified.len() < MAX_REFERENCES,
            "qwen managed: snapshot resource closure exceeds reference limit"
        );
        let bytes = read(&reference)
            .with_context(|| format!("qwen managed: tail resource {id} is unavailable"))?;
        let nested = nested_refs(&record.kind, bytes.as_slice()).with_context(|| {
            format!("qwen managed: invalid resource dependency schema for {id}")
        })?;
        verified.insert(id, record);
        extend_refs(&mut pending, nested)?;
    }
    Ok(())
}

fn event_refs(event: &Value) -> Result<Vec<Value>> {
    let kind = event["kind"]
        .as_str()
        .context("qwen managed: missing event kind")?;
    let payload = &event["payload"];
    let mut refs = Vec::new();
    for descriptor in payload_schema(kind)?.split_whitespace() {
        let (field, field_kind) = descriptor.split_once(':').expect("static event schema");
        if !matches!(field_kind, "ref" | "refOrNull" | "refs") {
            continue;
        }
        let Some(value) = payload.get(field.trim_end_matches('?')) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        if field_kind == "refs" {
            for reference in value
                .as_array()
                .context("qwen managed: event references must be an array")?
            {
                push_ref(reference, &mut refs)?;
            }
        } else {
            push_ref(value, &mut refs)?;
        }
    }
    Ok(refs)
}

fn push_ref(value: &Value, refs: &mut Vec<Value>) -> Result<()> {
    validate_ref(value)?;
    ensure!(
        refs.len() < MAX_REFERENCES,
        "qwen managed: resource dependencies exceed reference limit"
    );
    refs.push(value.clone());
    Ok(())
}

fn extend_refs(pending: &mut Vec<Value>, refs: Vec<Value>) -> Result<()> {
    ensure!(
        refs.len() <= MAX_REFERENCES && pending.len() <= MAX_REFERENCES - refs.len(),
        "qwen managed: pending resource closure exceeds reference limit"
    );
    pending.extend(refs);
    Ok(())
}

/// Follow only literal schema paths. A wildcard applies to arrays, never to
/// arbitrary object keys. Null and absent optional positions carry no edge.
fn at_path(value: &Value, path: &str, refs: &mut Vec<Value>) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    if path.is_empty() {
        return push_ref(value, refs);
    }
    let (field, rest) = path.split_once('.').unwrap_or((path, ""));
    if field == "*" {
        if let Some(values) = value.as_array() {
            for item in values {
                at_path(item, rest, refs)?;
            }
        }
    } else if let Some(value) = value.as_object().and_then(|object| object.get(field)) {
        at_path(value, rest, refs)?;
    }
    Ok(())
}

fn paths(value: &Value, positions: &[&str], refs: &mut Vec<Value>) -> Result<()> {
    for position in positions {
        at_path(value, position, refs)?;
    }
    Ok(())
}

fn declared_paths(kind: &str) -> &'static [&'static str] {
    match kind {
        "managed-tool_stage" => &["inputRef", "permissionRef", "resultRef"],
        "managed-history_maintenance" => &["requestRef", "candidateRef", "modelStatsRef"],
        "managed-mcp_configuration" | "managed-hook_registration" => &["catalogRef"],
        "managed-mcp_operation" => &["argsRef", "resultRef"],
        "managed-hook_execution" => &["planRef", "inputRef", "resultRef"],
        "managed-monitor_run" => &[
            "commandRef",
            "startReceiptRef",
            "outputRef",
            "lastObservationRef",
        ],
        "managed-child_run" => &[
            "commandRef",
            "startReceiptRef",
            "outputRef",
            "inputRef",
            "resultRef",
            "terminalReceiptRef",
        ],
        "managed-child_acceptance" => &["contentRef", "terminalReceiptRef"],
        "managed-channel_route" => &["policyRef"],
        "managed-channel_delivery" => &[
            "contentRef",
            "segments.*.contentRef",
            "segments.*.receipt.proofRef",
        ],
        "managed-schedule" => &["promptRef"],
        "managed-automation_run" => &["gateOutputRef"],
        "managed-session_message" | "managed-team_message" => &["contentRef"],
        "managed-session_command" => &["argsRef", "replyRef"],
        "managed-team_task" => &["descriptionRef", "metadataRef"],
        "managed-team_plan" => &["planRef", "feedbackRef"],
        "managed-definition" => &[
            "sessionSkillsRef",
            "agentDefinition.instructionsRef",
            "agentDefinition.skillsRef",
            "publicChildExtensionAgent.effectiveConfigRef",
            "publicChildExtensionAgent.extensionAgent.bundleRef",
            "publicChildExtensionAgent.extensionAgent.contributionsRef",
        ],
        "managed-action-options" => &[
            "definitionRef",
            "rootSnapshotRef",
            "assistantRef",
            "inputRef",
            "continuationRef",
            "calls.*.inputRef",
            "calls.*.definitionRef",
        ],
        "managed-hook-plan" => &["messagesRef", "inputRef"],
        "managed-hook-message-chunks"
        | "managed-hook-input-chunks"
        | "managed-tool-outcome-chunks"
        | "managed-extension-contributions" => &["parts.*"],
        "managed-tool-outcome" => &["manifestRef", "envelope.capture.manifest"],
        "managed-config_install" => &[
            "previousBundleRef",
            "restoresBundleRef",
            "bundleRef",
            "rootSnapshotRef",
            "stageAckRefs.*",
            "enableAckRefs.*",
        ],
        "managed-extension-config-bundle" => &["packages.*.contributionsRef"],
        _ => &[],
    }
}

fn object_body(bytes: &[u8], kind: &str, limit: usize) -> Result<Value> {
    ensure!(
        bytes.len() <= limit,
        "qwen managed: {kind} exceeds schema byte limit"
    );
    let value = parse_json(bytes).with_context(|| format!("qwen managed: invalid {kind} JSON"))?;
    ensure!(value.is_object(), "qwen managed: {kind} must be an object");
    Ok(value)
}

fn exact_keys(value: &Value, keys: &[&str]) -> Result<()> {
    let object = value
        .as_object()
        .context("qwen managed: expected schema object")?;
    ensure!(
        object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key)),
        "qwen managed: resource schema fields conflict"
    );
    Ok(())
}

fn has_exact_keys(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|object| {
        object.len() == keys.len() && keys.iter().all(|key| object.contains_key(*key))
    })
}

fn typed_ref(value: &Value, kind: &str, max_bytes: Option<u64>) -> Result<()> {
    validate_ref(value)?;
    ensure!(
        value["kind"] == kind && sequence(&value["schemaVersion"])? == 1,
        "qwen managed: expected {kind} resource version 1"
    );
    if let Some(limit) = max_bytes {
        let length = sequence(&value["byteLength"])?;
        ensure!(
            length > 0 && length <= limit,
            "qwen managed: resource reference exceeds schema byte limit"
        );
    }
    Ok(())
}

fn nested_refs(kind: &str, bytes: &[u8]) -> Result<Vec<Value>> {
    match kind {
        "managed-message-chunks" => message_chunk_refs(bytes),
        "managed-checkpoint-history" => checkpoint_history_refs(bytes),
        "managed-checkpoint" => checkpoint_refs(bytes),
        "managed-input" => input_refs(bytes),
        "hosted-approval-continuation" | "hosted-model-request" | "hosted-turn-cleanup" => {
            hosted_refs(kind, bytes)
        }
        "managed-tool-result-manifest" => Ok(tool_result_refs(bytes).unwrap_or_default()),
        _ => {
            let domain = kind
                .strip_prefix("managed-")
                .is_some_and(|name| DOMAINS.contains(&name));
            let positions = declared_paths(kind);
            if !domain && positions.is_empty() {
                return Ok(Vec::new());
            }
            let value =
                parse_json(bytes).with_context(|| format!("qwen managed: invalid {kind} JSON"))?;
            let mut refs = Vec::new();
            paths(&value, positions, &mut refs)?;
            if domain {
                at_path(&value, "previousRecordRef", &mut refs)?;
            }
            if kind == "managed-file_history" && sequence(&value["schemaVersion"]).ok() == Some(2) {
                match value["profile"].as_str() {
                    Some(
                        "csi-files-retirement/1"
                        | "csi-files-retirement/2"
                        | "csi-files-retirement/3",
                    ) => {
                        paths(
                            &value,
                            &[
                                "preparation.intentRef",
                                "preparation.invocations.*.inputRef",
                                "preparation.invocations.*.toolDefinitionRef",
                            ],
                            &mut refs,
                        )?;
                    }
                    _ => {}
                }
            }
            Ok(refs)
        }
    }
}

fn message_chunk_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    let value = object_body(bytes, "managed-message-chunks", 64 * 1024 * 1024)?;
    let parts = value["parts"]
        .as_array()
        .context("qwen managed: message chunk parts missing")?;
    ensure!(
        !parts.is_empty(),
        "qwen managed: message chunk parts are empty"
    );
    ensure!(
        parts.len() <= MAX_REFERENCES,
        "qwen managed: message chunks exceed reference limit"
    );
    for part in parts {
        typed_ref(part, "managed-message-part", None)?;
    }
    Ok(parts.clone())
}

fn checkpoint_history_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    let value = object_body(bytes, "managed-checkpoint-history", 48 * 1024)?;
    exact_keys(
        &value,
        &[
            "storageProfile",
            "sessionKey",
            "turnId",
            "promptId",
            "previous",
            "toolCount",
            "bindingCount",
            "items",
            "bindings",
        ],
    )?;
    ensure!(
        value["storageProfile"] == "managed-checkpoint-history/1",
        "qwen managed: unsupported checkpoint history storage profile"
    );
    let items = value["items"]
        .as_array()
        .context("qwen managed: checkpoint items missing")?;
    let bindings = value["bindings"]
        .as_array()
        .context("qwen managed: checkpoint bindings missing")?;
    ensure!(
        items.len() <= 32 && bindings.len() <= 32 && items.len() + bindings.len() > 0,
        "qwen managed: checkpoint history item count conflicts"
    );
    for item in items {
        ensure!(
            item["state"] == "settled" && item["consumed"] == true,
            "qwen managed: unfinished checkpoint history item"
        );
    }
    for binding in bindings {
        ensure!(
            matches!(binding["state"].as_str(), Some("settled" | "committed")),
            "qwen managed: unfinished checkpoint history binding"
        );
    }
    sequence(&value["toolCount"])?;
    sequence(&value["bindingCount"])?;
    if !value["previous"].is_null() {
        typed_ref(
            &value["previous"],
            "managed-checkpoint-history",
            Some(48 * 1024),
        )?;
    }
    let mut refs = Vec::new();
    paths(&value, &["previous", "items.*.outcomeRef"], &mut refs)?;
    Ok(refs)
}

fn checkpoint_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    // The producer admits opaque legacy state. Only a complete Harness v1
    // checkpoint or the explicit paged storage profile declares these edges.
    if bytes.len() > 1024 * 1024 {
        return Ok(Vec::new());
    }
    let Ok(value) = parse_json(bytes) else {
        return Ok(Vec::new());
    };
    let paged = value["storageProfile"] == "managed-checkpoint-paged/1";
    if !paged && harness::validate(&value).is_err() {
        return Ok(Vec::new());
    }
    let mut refs = Vec::new();
    paths(&value, CHECKPOINT_PATHS, &mut refs)?;
    if paged {
        at_path(&value, "history.ref", &mut refs)?;
    }
    Ok(refs)
}

const CHANNEL_KEYS: &[&str] = &[
    "channelInstanceId",
    "accountId",
    "accountGeneration",
    "platformEventId",
    "semanticRevision",
    "routeId",
    "routeRevision",
    "senderId",
    "chatId",
    "threadId",
    "subject",
    "text",
    "attachments",
    "replyContext",
];

fn input_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    // managed-input has no authoritative envelope discriminator. Decoder
    // failures leave an opaque input, even if its keys resemble an envelope.
    Ok(decoded_input_refs(bytes).unwrap_or_default())
}

fn decoded_input_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    let Ok(value) = parse_json(bytes) else {
        return Ok(Vec::new());
    };
    if has_exact_keys(&value, CHANNEL_KEYS) {
        return channel_refs(&value);
    }
    if has_exact_keys(&value, &["definition", "description", "prompt"])
        || has_exact_keys(
            &value,
            &["definition", "description", "prompt", "publicLaunch"],
        )
    {
        ensure!(
            value["description"].is_string() && value["prompt"].is_string(),
            "qwen managed: invalid child launch text"
        );
        ensure!(
            value["definition"]["definitionId"].is_string()
                && value["definition"]["definitionRevision"].is_number()
                && value["definition"]["definitionDigest"].is_string(),
            "qwen managed: invalid child launch definition pin"
        );
        let Some(public) = value.get("publicLaunch") else {
            return Ok(Vec::new());
        };
        return child_refs(public);
    }
    // All other managed-input formats contain inline text or opaque arguments.
    Ok(Vec::new())
}

fn channel_refs(value: &Value) -> Result<Vec<Value>> {
    for (field, limit) in [
        ("channelInstanceId", 128),
        ("accountId", 256),
        ("platformEventId", 512),
        ("routeId", 512),
        ("senderId", 256),
        ("text", 32_000),
    ] {
        bounded_text(&value[field], limit)?;
    }
    for field in ["channelInstanceId", "accountId", "platformEventId"] {
        let text = value[field].as_str().expect("checked text");
        ensure!(
            !text.is_empty() && !text.contains('\0'),
            "qwen managed: invalid channel identity separator"
        );
    }
    for field in ["accountGeneration", "semanticRevision", "routeRevision"] {
        ensure!(
            safe_integer(&value[field])? > 0,
            "qwen managed: invalid channel revision"
        );
    }
    for (field, limit) in [("chatId", 256), ("threadId", 256), ("subject", 200)] {
        if !value[field].is_null() {
            bounded_text(&value[field], limit)?;
        }
    }
    ensure!(
        serde_json::to_vec(&value["replyContext"])?.len() <= 8 * 1024,
        "qwen managed: channel reply context exceeds schema byte limit"
    );
    let attachments = value["attachments"]
        .as_array()
        .context("qwen managed: channel attachments missing")?;
    ensure!(
        attachments.len() <= 16,
        "qwen managed: too many channel attachments"
    );
    let mut refs = Vec::new();
    for attachment in attachments {
        bounded_text(&attachment["fileName"], 128)?;
        bounded_text(&attachment["mimeType"], 128)?;
        safe_integer(&attachment["byteLength"])?;
        valid_digest(&attachment["digest"])?;
        if attachment.get("omitted").is_some() {
            exact_keys(
                attachment,
                &["fileName", "mimeType", "byteLength", "digest", "omitted"],
            )?;
            ensure!(
                attachment["omitted"] == "too_large",
                "qwen managed: unsupported channel attachment omission"
            );
        } else {
            exact_keys(
                attachment,
                &["fileName", "mimeType", "byteLength", "digest", "ref"],
            )?;
            let reference = &attachment["ref"];
            validate_ref(reference)?;
            ensure!(
                sequence(&reference["byteLength"])? == safe_integer(&attachment["byteLength"])?
                    && reference["digest"] == attachment["digest"],
                "qwen managed: channel attachment reference differs from content"
            );
            refs.push(reference.clone());
        }
    }
    Ok(refs)
}

fn bounded_text(value: &Value, max_chars: usize) -> Result<&str> {
    let text = value
        .as_str()
        .context("qwen managed: resource schema requires text")?;
    ensure!(
        text.encode_utf16().count() <= max_chars,
        "qwen managed: resource text exceeds schema length"
    );
    Ok(text)
}

fn valid_digest(value: &Value) -> Result<()> {
    ensure!(
        value.as_str().is_some_and(|text| text.len() == 64
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))),
        "qwen managed: invalid resource schema digest"
    );
    Ok(())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn safe_integer(value: &Value) -> Result<u64> {
    let number = value
        .as_f64()
        .context("qwen managed: expected safe integer")?;
    ensure!(
        number.is_finite()
            && number >= 0.0
            && number.fract() == 0.0
            && number <= 9_007_199_254_740_991.0,
        "qwen managed: invalid safe integer"
    );
    Ok(number as u64)
}

fn child_refs(public: &Value) -> Result<Vec<Value>> {
    let version = sequence(&public["version"])?;
    ensure!(
        matches!(version, 1 | 2),
        "qwen managed: unsupported public child launch schema version {version}"
    );
    let mut keys = vec![
        "approvalMode",
        "approvalRevision",
        "modelId",
        "modelRevision",
        "modelRoute",
        "skillsRef",
        "sourcePromptId",
        "version",
    ];
    if version == 2 {
        keys.push("extensionAgent");
    }
    exact_keys(public, &keys)?;
    ensure!(
        !bounded_text(&public["sourcePromptId"], 144)?
            .trim()
            .is_empty()
            && !bounded_text(&public["modelId"], 128)?.trim().is_empty(),
        "qwen managed: child launch identity is empty"
    );
    ensure!(
        matches!(
            public["approvalMode"].as_str(),
            Some("default" | "auto-edit" | "yolo")
        ),
        "qwen managed: unsupported child approval mode"
    );
    safe_integer(&public["approvalRevision"])?;
    safe_integer(&public["modelRevision"])?;
    let route = &public["modelRoute"];
    let mut route_keys = vec!["authType", "endpointDigest", "providerPin"];
    if route.get("origin").is_some() {
        route_keys.push("origin");
    }
    exact_keys(route, &route_keys)?;
    child_route_fields(route)?;
    if let Some(origin) = route.get("origin") {
        exact_keys(
            origin,
            &["authType", "endpointDigest", "modelId", "providerPin"],
        )?;
        ensure!(
            !bounded_text(&origin["modelId"], 128)?.trim().is_empty(),
            "qwen managed: empty child model origin"
        );
        child_route_fields(origin)?;
    }
    let mut refs = Vec::new();
    if !public["skillsRef"].is_null() {
        typed_ref(&public["skillsRef"], "managed-agent-skills", None)?;
        refs.push(public["skillsRef"].clone());
    }
    if version == 2 {
        let extension = &public["extensionAgent"];
        exact_keys(
            extension,
            &[
                "agentName",
                "bundleRef",
                "configRevision",
                "contributionsRef",
                "pin",
                "toolNames",
            ],
        )?;
        ensure!(
            safe_integer(&extension["configRevision"])? >= 1,
            "qwen managed: invalid extension config revision"
        );
        let name = extension_name(&extension["agentName"])?;
        ensure!(
            name.as_bytes()[0].is_ascii_alphanumeric(),
            "qwen managed: invalid extension agent name"
        );
        let tools = extension["toolNames"]
            .as_array()
            .context("qwen managed: extension tools must be an array")?;
        ensure!(tools.len() <= 256, "qwen managed: too many extension tools");
        let mut names = HashSet::new();
        for tool in tools {
            ensure!(
                names.insert(extension_name(tool)?),
                "qwen managed: duplicate extension tool"
            );
        }
        let pin = &extension["pin"];
        let mut pin_keys = vec!["extensionId", "packageRevision", "packageDigest"];
        if pin.get("settingsRevision").is_some() {
            pin_keys.push("settingsRevision");
            ensure!(
                safe_integer(&pin["settingsRevision"])? >= 1,
                "qwen managed: invalid extension settings revision"
            );
        }
        exact_keys(pin, &pin_keys)?;
        extension_name(&pin["extensionId"])?;
        ensure!(
            safe_integer(&pin["packageRevision"])? >= 1,
            "qwen managed: invalid extension package revision"
        );
        valid_digest(&pin["packageDigest"])?;
        typed_ref(
            &extension["bundleRef"],
            "managed-extension-config-bundle",
            None,
        )?;
        typed_ref(
            &extension["contributionsRef"],
            "managed-extension-contributions",
            None,
        )?;
        refs.push(extension["bundleRef"].clone());
        refs.push(extension["contributionsRef"].clone());
    }
    Ok(refs)
}

fn child_route_fields(value: &Value) -> Result<()> {
    let auth = bounded_text(&value["authType"], 64)?;
    ensure!(
        auth.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && auth.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-')),
        "qwen managed: invalid child route authentication type"
    );
    valid_digest(&value["endpointDigest"])?;
    valid_digest(&value["providerPin"])?;
    Ok(())
}

fn extension_name(value: &Value) -> Result<&str> {
    let name = bounded_text(value, 128)?;
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'_' | b'.' | b':' | b'-')),
        "qwen managed: invalid extension name"
    );
    Ok(name)
}

fn hosted_refs(kind: &str, bytes: &[u8]) -> Result<Vec<Value>> {
    let limit = if kind == "hosted-model-request" {
        32 * 1024 * 1024
    } else {
        64 * 1024
    };
    let value = object_body(bytes, kind, limit)?;
    ensure!(
        sequence(&value["v"])? == 1,
        "qwen managed: unsupported hosted recovery schema version"
    );
    exact_keys(
        &value["sessionKey"],
        &["tenantId", "workspaceId", "sessionId"],
    )?;
    for field in ["tenantId", "workspaceId", "sessionId"] {
        stable_id(&value["sessionKey"][field])?;
    }
    stable_id(&value["promptId"])?;
    let mut refs = Vec::new();
    for field in [
        "definitionRef",
        "rootSnapshotRef",
        "assistantRef",
        "inputRef",
        "continuationRef",
    ] {
        let reference = &value[field];
        // hostedRecoveryReferences uses JS truthiness for these optional pins.
        let present = match reference {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.is_empty(),
            Value::Number(number) => number.as_f64() != Some(0.0),
            _ => true,
        };
        if present {
            push_ref(reference, &mut refs)?;
        }
    }
    if let Some(calls) = value["calls"].as_array() {
        for call in calls
            .iter()
            .filter(|call| call.is_object() || call.is_array())
        {
            push_ref(&call["inputRef"], &mut refs)?;
            push_ref(&call["definitionRef"], &mut refs)?;
        }
    }
    Ok(refs)
}

fn one_of<'a>(value: &'a Value, values: &[&str]) -> Result<&'a str> {
    let text = value
        .as_str()
        .context("qwen managed: expected resource schema enum")?;
    ensure!(
        values.contains(&text),
        "qwen managed: unknown resource schema enum value"
    );
    Ok(text)
}

fn tool_token(value: &Value) -> Result<&str> {
    let token = bounded_text(value, 128)?;
    ensure!(
        !token.is_empty()
            && token.bytes().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-')),
        "qwen managed: invalid tool result token"
    );
    Ok(token)
}

fn tool_mime(value: &Value) -> Result<()> {
    let text = bounded_text(value, 255)?;
    let base = if let Some((base, parameters)) = text.split_once(';') {
        ensure!(
            parameters.bytes().all(|byte| (b' '..=b'~').contains(&byte)),
            "qwen managed: invalid tool result MIME parameters"
        );
        base
    } else {
        text
    };
    let (major, minor) = base
        .split_once('/')
        .context("qwen managed: invalid tool result MIME type")?;
    for part in [major, minor] {
        ensure!(
            part.as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && part.bytes().all(|byte| byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'+' | b'-')),
            "qwen managed: invalid tool result MIME type"
        );
    }
    Ok(())
}

fn tool_result_metadata(value: &Value) -> Result<&str> {
    for field in [
        "tenantId",
        "sessionId",
        "turnId",
        "executionCallId",
        "callId",
        "invocationDigest",
    ] {
        stable_id(&value[field])?;
    }
    bounded_text(&value["callId"], 128)?;
    let generation = bounded_text(&value["bindingGeneration"], 19)?;
    ensure!(
        generation
            .as_bytes()
            .first()
            .is_some_and(|byte| (b'1'..=b'9').contains(byte))
            && generation.bytes().all(|byte| byte.is_ascii_digit())
            && generation
                .parse::<u64>()
                .is_ok_and(|generation| generation <= i64::MAX as u64),
        "qwen managed: invalid tool result binding generation"
    );
    tool_token(&value["captureId"])?;
    ensure!(
        sequence(&value["revision"])? >= 1,
        "qwen managed: invalid tool result revision"
    );
    let scope = one_of(
        &value["captureScope"],
        &["process_pty", "process_pipes", "tool_native"],
    )?;
    let execution = one_of(
        &value["executionStatus"],
        &["success", "error", "cancelled", "unknown"],
    )?;
    let exit = &value["exitCode"];
    if !exit.is_null() {
        let number = exit
            .as_f64()
            .context("qwen managed: invalid tool exit code")?;
        ensure!(
            number.is_finite()
                && number.fract() == 0.0
                && (-2_147_483_648.0..=4_294_967_295.0).contains(&number),
            "qwen managed: invalid tool exit code"
        );
    }
    let signal = &value["signal"];
    if !signal.is_null() {
        let signal = signal
            .as_str()
            .and_then(|text| text.strip_prefix("SIG"))
            .context("qwen managed: invalid tool signal")?;
        ensure!(
            (1..=16).contains(&signal.len())
                && signal
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()),
            "qwen managed: invalid tool signal"
        );
    }
    ensure!(
        if scope == "tool_native" || execution == "unknown" {
            exit.is_null() && signal.is_null()
        } else {
            exit.is_null() || signal.is_null()
        },
        "qwen managed: tool result exit status conflicts"
    );
    one_of(
        &value["capturePolicy"],
        &["complete_required", "best_effort"],
    )?;
    one_of(
        &value["captureStatus"],
        &["pending", "complete", "partial", "unavailable"],
    )?;
    if !value["captureReason"].is_null() {
        one_of(
            &value["captureReason"],
            &[
                "quota_exhausted",
                "size_limit",
                "producer_lost",
                "storage_failed",
                "cancelled",
            ],
        )?;
    }
    ensure!(
        value["upstreamTruncated"].is_boolean(),
        "qwen managed: invalid tool result truncation flag"
    );
    Ok(scope)
}

fn tool_result_refs(bytes: &[u8]) -> Result<Vec<Value>> {
    let value = object_body(bytes, "managed-tool-result-manifest", 64 * 1024)?;
    ensure!(
        value["toolResult"] == "managed-tool-result/1" && value["type"] == "manifest",
        "qwen managed: unsupported tool result manifest schema"
    );
    exact_keys(
        &value,
        &[
            "bindingGeneration",
            "callId",
            "captureId",
            "capturePolicy",
            "captureReason",
            "captureScope",
            "captureStatus",
            "contents",
            "executionCallId",
            "executionStatus",
            "exitCode",
            "invocationDigest",
            "revision",
            "sessionId",
            "signal",
            "tenantId",
            "toolResult",
            "turnId",
            "type",
            "upstreamTruncated",
        ],
    )?;
    let scope = tool_result_metadata(&value)?;
    let contents = value["contents"]
        .as_array()
        .context("qwen managed: tool result contents missing")?;
    ensure!(
        contents.len() <= 32,
        "qwen managed: tool result content count exceeds schema limit"
    );
    let mut refs = Vec::new();
    let mut streams = HashSet::new();
    let mut unique_roles = HashSet::new();
    let mut states = Vec::new();
    for content in contents {
        exact_keys(
            content,
            &[
                "body",
                "byteLength",
                "digest",
                "missingRanges",
                "mimeType",
                "role",
                "state",
                "streamId",
            ],
        )?;
        ensure!(
            streams.insert(tool_token(&content["streamId"])?),
            "qwen managed: duplicate tool result stream"
        );
        let role = one_of(
            &content["role"],
            &["stdout", "stderr", "pty", "result", "attachment"],
        )?;
        if role != "attachment" {
            ensure!(
                unique_roles.insert(role),
                "qwen managed: duplicate tool result role"
            );
        }
        ensure!(
            match scope {
                "process_pty" => !matches!(role, "stdout" | "stderr"),
                "process_pipes" => role != "pty",
                _ => !matches!(role, "stdout" | "stderr" | "pty"),
            },
            "qwen managed: tool result role outside capture scope"
        );
        tool_mime(&content["mimeType"])?;
        let state = one_of(&content["state"], &["open", "sealed", "incomplete"])?;
        let length = sequence(&content["byteLength"])?;
        valid_digest(&content["digest"])?;
        states.push((state, length));
        let ranges = content["missingRanges"]
            .as_array()
            .context("qwen managed: tool missing ranges must be an array")?;
        ensure!(
            ranges.len() <= usize::from(state == "incomplete"),
            "qwen managed: invalid tool result missing range count"
        );
        for range in ranges {
            exact_keys(range, &["end", "start"])?;
            ensure!(
                sequence(&range["start"])? == length,
                "qwen managed: tool missing range is not the stream tail"
            );
            if !range["end"].is_null() {
                ensure!(
                    sequence(&range["end"])? > length,
                    "qwen managed: invalid tool missing range end"
                );
            }
        }
        let body = &content["body"];
        if has_exact_keys(body, &["ref"]) {
            ensure!(
                content["state"] != "open",
                "qwen managed: open tool stream cannot use a sealed reference"
            );
            let reference = &body["ref"];
            typed_ref(reference, "managed-tool-result-content", None)?;
            ensure!(
                sequence(&reference["byteLength"])? == length
                    && reference["digest"] == content["digest"],
                "qwen managed: tool result content reference differs from stream"
            );
            refs.push(reference.clone());
        } else {
            exact_keys(body, &["pages"])?;
            let pages = body["pages"]
                .as_array()
                .context("qwen managed: tool result pages missing")?;
            ensure!(
                pages.len() <= 64,
                "qwen managed: tool result page count exceeds schema limit"
            );
            let mut total = 0_u64;
            for page in pages {
                exact_keys(page, &["byteLength", "ref", "segmentCount"])?;
                let count = sequence(&page["segmentCount"])?;
                let bytes = sequence(&page["byteLength"])?;
                ensure!(
                    (1..=1024).contains(&count)
                        && bytes >= count
                        && bytes <= count * 16 * 1024 * 1024,
                    "qwen managed: invalid tool result page extent"
                );
                total = total
                    .checked_add(bytes)
                    .context("qwen managed: tool result byte length overflow")?;
                typed_ref(&page["ref"], "managed-tool-result-page", Some(256 * 1024))?;
                refs.push(page["ref"].clone());
            }
            ensure!(
                total == length,
                "qwen managed: tool result page byte lengths conflict"
            );
        }
    }
    let status = if states.iter().any(|(state, _)| *state == "open") {
        "pending"
    } else if !states.is_empty() && states.iter().all(|(state, _)| *state == "sealed") {
        "complete"
    } else if states
        .iter()
        .all(|(state, length)| *state == "incomplete" && *length == 0)
    {
        "unavailable"
    } else {
        "partial"
    };
    ensure!(
        value["captureStatus"] == status,
        "qwen managed: tool capture status differs from streams"
    );
    ensure!(
        value["captureReason"].is_null() == matches!(status, "pending" | "complete"),
        "qwen managed: tool capture reason conflicts"
    );
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reference(id: &str, kind: &str) -> Value {
        json!({
            "resourceId": id, "kind": kind, "schemaVersion": 1,
            "byteLength": 4, "digest": "0".repeat(64),
        })
    }

    fn session_key() -> Value {
        json!({"tenantId":"local", "workspaceId":"project", "sessionId":"session"})
    }

    fn ids(kind: &str, value: &Value) -> Vec<String> {
        let mut found: Vec<_> = nested_refs(kind, &serde_json::to_vec(value).unwrap())
            .unwrap()
            .into_iter()
            .map(|value| value["resourceId"].as_str().unwrap().to_owned())
            .collect();
        found.sort();
        found
    }

    fn checkpoint() -> Value {
        // The producer's initial before_model checkpoint, with persisted API
        // history. Every non-reference group remains a reader-opaque value.
        json!({
            "identity": {
                "schemaVersion": 1, "sessionKey": session_key(), "engine":"managed",
                "checkpointId":"checkpoint", "coveredSequence":1, "activationId":"activation",
                "turnId":"turn", "promptId":"prompt", "definitionRevision":"1",
                "configRevision":"1", "inputDigest":"0".repeat(64), "previousCheckpointId":null,
            },
            "resume": {
                "source":"session_log", "throughSequence":1,
                "recording": {
                    "lastCompletedUuid":null, "turnParentUuids":[], "parentSessionId":null,
                    "sourceType":null, "sourceId":null, "lastAssistantModel":null,
                    "executionEngine":"managed",
                },
                "initialTurn":0, "consumedNotificationIds":[],
                "apiHistoryRef":reference("api", "managed-api-history"),
                "fileHistoryRef":null, "artifactRef":null, "goalRecordsRef":null,
                "goalCheckpointWindowRef":null, "tokenCountsRef":null, "uiTelemetryRef":null,
                "attributionRef":null, "goalRecoverySourceUuid":null,
            },
            "continuation":{"phase":"before_model", "pendingEventIds":[]},
            "attempt":null, "tools":null, "runtime":null, "approval":null,
            "agentWait":null, "commandWait":null, "commandLock":null,
            "output": {
                "llmContentRef":null, "physicalStatus":null, "hookResultRef":null,
                "mediaRefs":[], "parentHistory":null,
            },
            "followUp": {
                "pendingInputIds":[], "cancelRequestIds":[], "goalPermitIds":[], "cronIds":[],
                "notificationIds":[], "childRunIds":[], "stopBudgetRemaining":null, "scopeLineage":[],
            },
        })
    }

    #[test]
    fn checkpoint_pages_retain_archived_outcomes_and_fail_on_unknown_profiles() {
        let mut root = checkpoint();
        assert_eq!(ids("managed-checkpoint", &root), ["api"]);
        root["storageProfile"] = json!("managed-checkpoint-paged/1");
        root["history"] = json!({
            "ref":reference("history", "managed-checkpoint-history"),
            "toolCount":1, "bindingCount":0,
        });
        assert_eq!(ids("managed-checkpoint", &root), ["api", "history"]);

        let mut page = json!({
            "storageProfile":"managed-checkpoint-history/1", "sessionKey":session_key(),
            "turnId":"turn", "promptId":"prompt",
            "previous":reference("previous", "managed-checkpoint-history"),
            "toolCount":1, "bindingCount":0, "bindings":[],
            "items":[{
                "functionCallId":"call", "toolName":"read_file", "executionCallId":"execution",
                "modelMessageId":"message", "partIndex":0, "ordinal":0, "inputDigest":"0".repeat(64),
                "outcomeSource":"runtime", "state":"settled", "consumed":true,
                "outcomeRef":reference("outcome", "managed-tool-outcome"),
            }],
        });
        assert_eq!(
            ids("managed-checkpoint-history", &page),
            ["outcome", "previous"]
        );
        page["storageProfile"] = json!("managed-checkpoint-history/2");
        assert!(
            nested_refs(
                "managed-checkpoint-history",
                &serde_json::to_vec(&page).unwrap()
            )
            .is_err()
        );
        root["storageProfile"] = json!("managed-checkpoint-paged/2");
        assert!(ids("managed-checkpoint", &root).is_empty());
        let mut unsupported = checkpoint();
        unsupported["identity"]["schemaVersion"] = json!(2);
        assert!(ids("managed-checkpoint", &unsupported).is_empty());
        assert!(
            ids(
                "managed-checkpoint",
                &json!({
                    "identity":{"schemaVersion":1},
                    "resume":{"apiHistoryRef":reference("opaque", "managed-api-history")},
                })
            )
            .is_empty()
        );
        assert!(
            nested_refs("managed-checkpoint", b"opaque legacy checkpoint")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn channel_inputs_read_staged_attachments_and_ignore_opaque_reply_context() {
        let staged = reference("attachment", "managed-channel-attachment");
        let mut value = json!({
            "channelInstanceId":"channel", "accountId":"account", "accountGeneration":1,
            "platformEventId":"event", "semanticRevision":1, "routeId":"route", "routeRevision":1,
            "senderId":"sender", "chatId":null, "threadId":null, "subject":null, "text":"hello",
            "attachments":[
                {"fileName":"photo", "mimeType":"image/png", "byteLength":4,
                 "digest":"0".repeat(64), "ref":staged},
                {"fileName":"large", "mimeType":"image/png", "byteLength":100_000,
                 "digest":"0".repeat(64), "omitted":"too_large"},
            ],
            "replyContext":{"ref":reference("not-a-dependency", "managed-input")},
        });
        assert_eq!(ids("managed-input", &value), ["attachment"]);
        let valid = value.clone();
        value["attachments"][0]["byteLength"] = json!(5);
        assert!(ids("managed-input", &value).is_empty());
        value = valid.clone();
        value["text"] = json!(false);
        assert!(ids("managed-input", &value).is_empty());
        value = valid;
        value["channelInstanceId"] = json!("");
        assert!(ids("managed-input", &value).is_empty());
        assert!(
            ids(
                "managed-input",
                &json!({"arguments":{"attachments":[staged]}})
            )
            .is_empty()
        );
    }

    #[test]
    fn child_launches_retain_skills_and_extension_snapshots() {
        let mut value = json!({
            "definition":{"definitionId":"agent", "definitionRevision":1, "definitionDigest":"0".repeat(64)},
            "description":"review", "prompt":"check the change",
            "publicLaunch":{
                "version":2, "sourcePromptId":"prompt", "approvalMode":"default", "approvalRevision":1,
                "modelId":"model", "modelRevision":1,
                "modelRoute":{"authType":"api_key", "endpointDigest":"0".repeat(64), "providerPin":"0".repeat(64)},
                "skillsRef":reference("skills", "managed-agent-skills"),
                "extensionAgent":{
                    "configRevision":1, "agentName":"reviewer", "toolNames":["read_file"],
                    "bundleRef":reference("bundle", "managed-extension-config-bundle"),
                    "contributionsRef":reference("contributions", "managed-extension-contributions"),
                    "pin":{"extensionId":"review-tools", "packageRevision":1, "packageDigest":"0".repeat(64)},
                },
            },
        });
        assert_eq!(
            ids("managed-input", &value),
            ["bundle", "contributions", "skills"]
        );
        let valid = value.clone();
        value["publicLaunch"]["version"] = json!(3);
        assert!(ids("managed-input", &value).is_empty());
        value = valid.clone();
        value["publicLaunch"]["modelRoute"]["authType"] = json!(false);
        assert!(ids("managed-input", &value).is_empty());
        value = valid.clone();
        value["publicLaunch"]["extensionAgent"]["toolNames"] = json!(["read_file", "read_file"]);
        assert!(ids("managed-input", &value).is_empty());
        value = valid;
        value["publicLaunch"]["extensionAgent"]["pin"]["packageDigest"] = json!("invalid");
        assert!(ids("managed-input", &value).is_empty());
    }

    #[test]
    fn hosted_recovery_reads_call_pins_without_searching_arguments() {
        let mut value = json!({
            "v":1, "sessionKey":session_key(), "promptId":"prompt",
            "definitionRef":reference("definition", "managed-definition"),
            "calls":[{
                "inputRef":reference("input", "managed-input"),
                "definitionRef":reference("tool-definition", "managed-tool-definition"),
                "arguments":{"inputRef":reference("ignored", "managed-input")},
            }],
        });
        for kind in [
            "hosted-model-request",
            "hosted-turn-cleanup",
            "hosted-approval-continuation",
        ] {
            assert_eq!(
                ids(kind, &value),
                ["definition", "input", "tool-definition"]
            );
        }
        value["assistantRef"] = json!(false);
        value["rootSnapshotRef"] = json!(0);
        value["continuationRef"] = json!("");
        assert_eq!(
            ids("hosted-model-request", &value),
            ["definition", "input", "tool-definition"]
        );
        let mut invalid_call = value.clone();
        invalid_call["calls"] = json!([[]]);
        assert!(
            nested_refs(
                "hosted-model-request",
                &serde_json::to_vec(&invalid_call).unwrap()
            )
            .is_err()
        );
        value["v"] = json!(2);
        assert!(nested_refs("hosted-model-request", &serde_json::to_vec(&value).unwrap()).is_err());
    }

    #[test]
    fn tool_result_manifests_follow_sealed_content_and_paged_streams() {
        let mut value = json!({
            "toolResult":"managed-tool-result/1", "type":"manifest", "tenantId":"local", "sessionId":"session",
            "turnId":"turn", "executionCallId":"execution", "callId":"call", "invocationDigest":"digest",
            "bindingGeneration":"1", "captureId":"capture", "revision":1, "executionStatus":"success",
            "exitCode":null, "signal":null, "captureScope":"tool_native", "capturePolicy":"complete_required",
            "captureStatus":"complete", "captureReason":null, "upstreamTruncated":false,
            "contents":[
                {"streamId":"result", "role":"result", "mimeType":"text/plain", "state":"sealed",
                 "byteLength":4, "digest":"0".repeat(64), "missingRanges":[],
                 "body":{"ref":reference("content", "managed-tool-result-content")}},
                {"streamId":"attachment", "role":"attachment", "mimeType":"application/octet-stream", "state":"sealed",
                 "byteLength":3, "digest":"0".repeat(64), "missingRanges":[],
                 "body":{"pages":[{"ref":reference("page", "managed-tool-result-page"), "segmentCount":1, "byteLength":3}]}},
            ],
        });
        assert_eq!(
            ids("managed-tool-result-manifest", &value),
            ["content", "page"]
        );
        value["contents"][1]["body"]["pages"][0]["byteLength"] = json!(2);
        assert!(ids("managed-tool-result-manifest", &value).is_empty());
        value["toolResult"] = json!("managed-tool-result/2");
        assert!(ids("managed-tool-result-manifest", &value).is_empty());
    }

    #[test]
    fn file_retirement_records_follow_declared_preparations_only() {
        let mut value = json!({
            "schemaVersion":2, "profile":"csi-files-retirement/3",
            "previousRecordRef":reference("previous", "managed-file_history"),
            "preparation":{
                "intentRef":reference("intent", "managed-file-intent"),
                "invocations":[{
                    "inputRef":reference("input", "managed-input"),
                    "toolDefinitionRef":reference("definition", "managed-tool-definition"),
                    "arguments":{"inputRef":reference("ignored", "managed-input")},
                }],
            },
        });
        assert_eq!(
            ids("managed-file_history", &value),
            ["definition", "input", "intent", "previous"]
        );
        value["profile"] = json!("csi-files-retirement/4");
        assert_eq!(ids("managed-file_history", &value), ["previous"]);
    }
}
