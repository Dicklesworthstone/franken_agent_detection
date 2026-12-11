//! Recognize the complete legacy Harness checkpoint before following its refs.
//!
//! Producer: QwenLM/qwen-code 635a76be0bbd924ef41f606ed6e7fb63ee0af200,
//! managed-harness-checkpoint.ts, parseHarnessCheckpointObject and its helpers.
//! Invalid legacy state remains opaque to the resource closure reader.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::super::super::journal::{sequence, stable_id, validate_ref};

pub(super) fn validate(value: &Value) -> Result<()> {
    typed(value, "checkpoint")
}

fn schema(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "checkpoint" =>
            "identity:identity resume:resume continuation:continuation attempt:attempt?
             tools:tools? runtime:runtime? approval:approval? agentWait:agentWait?
             commandWait:commandWait? commandLock:commandLock? output:output followUp:followUp",
        "key" => "tenantId:id workspaceId:id sessionId:id",
        "identity" =>
            "schemaVersion:one sessionKey:key engine:=managed checkpointId:id coveredSequence:sequence
             activationId:id turnId:id? promptId:id? definitionRevision:id configRevision:id
             inputDigest:digest previousCheckpointId:id?",
        "recording" =>
            "lastCompletedUuid:id? turnParentUuids:[]id parentSessionId:id? sourceType:id?
             sourceId:id? lastAssistantModel:id? executionEngine:=managed",
        "resume" =>
            "source:=session_log throughSequence:sequence recording:recording initialTurn:sequence
             consumedNotificationIds:uniqueIds apiHistoryRef:ref? fileHistoryRef:ref? artifactRef:ref?
             goalRecordsRef:ref? goalCheckpointWindowRef:ref? tokenCountsRef:ref? uiTelemetryRef:ref?
             attributionRef:ref? goalRecoverySourceUuid:id?",
        "continuation" =>
            "phase:=before_model|model_output_committed|await_action|await_runtime|await_agent|await_command|results_ready|turn_settled
             pendingEventIds:uniqueIds",
        "attempt" =>
            "attemptId:id routeRef:ref capabilityRef:ref? samplingRef:ref?
             outputState:=started|output_committed|abandoned usageRef:ref? budgetConsumed:sequence",
        "tool" =>
            "functionCallId:id toolName:id executionCallId:id modelMessageId:id partIndex:sequence
             ordinal:sequence inputDigest:digest outcomeSource:=runtime|orchestration|domain
             state:=not_started|in_progress|settled outcomeRef:ref? consumed:bool",
        "tools" => "batchId:id? items:[]tool",
        "binding" =>
            "executionCallId:id invocationBindingId:id capabilityVersion:id policyVersion:id
             mediaVersion:id? state:=dispatch|settled|committed progressCursor:id?",
        "runtime" => "bindings:[]binding",
        "approval" =>
            "requestId:id kind:id source:=tool_call|automation_run|team_plan|user_operation
             optionsRef:ref inputRevision:id confirmationVersion:id?
             state:=requested|decided|cancelled|expired decisionRef:ref? invocationRef:ref?",
        "agentRun" => "childRunId:id functionCallId:id toolName:id modelMessageId:id consumed:bool",
        "agentWait" => "runs:[]agentRun",
        "commandRun" => "commandId:id functionCallId:id toolName:id modelMessageId:id folded:bool",
        "commandWait" => "runs:[]commandRun holdsWorkspaceMount:bool",
        "commandLock" => "turnId:id",
        "parentHistory" => "bindingId:id revision:sequence",
        "output" =>
            "llmContentRef:ref? physicalStatus:id? hookResultRef:ref? mediaRefs:[]ref parentHistory:parentHistory?",
        "followUp" =>
            "pendingInputIds:uniqueIds cancelRequestIds:uniqueIds goalPermitIds:uniqueIds
             cronIds:uniqueIds notificationIds:uniqueIds childRunIds:uniqueIds
             stopBudgetRemaining:sequence? scopeLineage:[]id",
        _ => return None,
    })
}

fn typed(value: &Value, kind: &str) -> Result<()> {
    if let Some(required) = kind.strip_suffix('?') {
        return if value.is_null() {
            Ok(())
        } else {
            typed(value, required)
        };
    }
    if let Some(element) = kind.strip_prefix("[]") {
        for item in value.as_array().context("Harness field must be an array")? {
            typed(item, element)?;
        }
        return Ok(());
    }
    if let Some(variants) = kind.strip_prefix('=') {
        ensure!(
            value
                .as_str()
                .is_some_and(|text| variants.split('|').any(|variant| variant == text)),
            "invalid Harness enum value"
        );
        return Ok(());
    }
    match kind {
        "id" => {
            stable_id(value)?;
        }
        "ref" => validate_ref(value)?,
        "sequence" => {
            sequence(value)?;
        }
        "one" => ensure!(
            sequence(value)? == 1,
            "unsupported Harness checkpoint version"
        ),
        "bool" => ensure!(value.is_boolean(), "Harness field must be boolean"),
        "digest" => ensure!(
            value.as_str().is_some_and(|text| text.len() == 64
                && text
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))),
            "invalid Harness digest"
        ),
        "uniqueIds" => {
            let values = value.as_array().context("Harness IDs must be an array")?;
            let mut seen = HashSet::new();
            for value in values {
                ensure!(seen.insert(stable_id(value)?), "duplicate Harness ID");
            }
        }
        _ => {
            fields(
                value,
                schema(kind).context("unknown internal Harness schema")?,
            )?;
            relationships(value, kind)?;
        }
    }
    Ok(())
}

fn fields(value: &Value, schema: &str) -> Result<()> {
    let object = value
        .as_object()
        .context("Harness group must be an object")?;
    ensure!(
        object.len() == schema.split_whitespace().count(),
        "Harness group fields differ"
    );
    for descriptor in schema.split_whitespace() {
        let (name, kind) = descriptor.split_once(':').expect("static Harness schema");
        let value = object
            .get(name)
            .with_context(|| format!("missing Harness field {name}"))?;
        typed(value, kind).with_context(|| format!("invalid Harness field {name}"))?;
    }
    Ok(())
}

fn unique_fields(items: &[Value], fields: &[&str]) -> Result<()> {
    for field in fields {
        let mut seen = HashSet::new();
        for item in items {
            ensure!(
                seen.insert(stable_id(&item[*field])?),
                "duplicate Harness item identity"
            );
        }
    }
    Ok(())
}

fn relationships(value: &Value, kind: &str) -> Result<()> {
    match kind {
        "attempt" => ensure!(
            value["outputState"] != "started" || value["usageRef"].is_null(),
            "started Harness attempt has usage"
        ),
        "tool" => {
            let settled = value["state"] == "settled";
            ensure!(
                settled != value["outcomeRef"].is_null(),
                "Harness tool outcome disagrees with state"
            );
            ensure!(
                value["consumed"] != true || settled,
                "unsettled Harness tool is consumed"
            );
        }
        "tools" => {
            let items = value["items"].as_array().expect("validated tools");
            unique_fields(items, &["executionCallId", "functionCallId"])?;
            let mut ordinals = HashSet::new();
            for item in items {
                ensure!(
                    ordinals.insert(sequence(&item["ordinal"])?),
                    "duplicate Harness tool ordinal"
                );
            }
        }
        "runtime" => unique_fields(
            value["bindings"].as_array().expect("validated runtime"),
            &["executionCallId", "invocationBindingId"],
        )?,
        "approval" => {
            ensure!(
                (value["state"] == "decided") != value["decisionRef"].is_null(),
                "Harness approval decision disagrees with state"
            );
            ensure!(
                value["source"] != "tool_call" || !value["invocationRef"].is_null(),
                "Harness tool approval has no invocation"
            );
            ensure!(
                value["source"] != "user_operation" || value["invocationRef"].is_null(),
                "Harness user approval has an invocation"
            );
        }
        "agentWait" | "commandWait" => {
            let runs = value["runs"].as_array().expect("validated wait runs");
            ensure!(!runs.is_empty(), "Harness wait has no runs");
            let identity = if kind == "agentWait" {
                "childRunId"
            } else {
                "commandId"
            };
            unique_fields(runs, &[identity, "functionCallId"])?;
        }
        "checkpoint" => {
            ensure!(
                sequence(&value["resume"]["throughSequence"])?
                    == sequence(&value["identity"]["coveredSequence"])?,
                "Harness resume coverage differs from identity"
            );
            runtime_matches_tools(value)?;
            phase_shape(value)?;
        }
        _ => {}
    }
    Ok(())
}

fn items<'a>(value: &'a Value, path: &str) -> &'a [Value] {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn runtime_matches_tools(value: &Value) -> Result<()> {
    let calls: HashSet<_> = items(value, "/tools/items")
        .iter()
        .map(|item| {
            item["executionCallId"]
                .as_str()
                .expect("validated tool identity")
        })
        .collect();
    ensure!(
        items(value, "/runtime/bindings").iter().all(|binding| {
            calls.contains(
                binding["executionCallId"]
                    .as_str()
                    .expect("validated binding identity"),
            )
        }),
        "Harness runtime binding has no matching tool"
    );
    Ok(())
}

fn phase_shape(value: &Value) -> Result<()> {
    let phase = value["continuation"]["phase"]
        .as_str()
        .expect("validated phase");
    let tools = items(value, "/tools/items");
    let bindings = items(value, "/runtime/bindings");
    let in_flight = tools.iter().any(|item| item["state"] == "in_progress");
    let dispatch = bindings
        .iter()
        .any(|binding| binding["state"] == "dispatch");
    let requested = value["approval"]["state"] == "requested";
    if phase == "before_model" {
        ensure!(
            value["attempt"].is_null()
                && tools.is_empty()
                && bindings.is_empty()
                && value["approval"].is_null(),
            "before_model carries active Harness work"
        );
        return no_waits(value);
    }
    ensure!(
        !value["attempt"].is_null() && value["attempt"]["outputState"] != "started",
        "Harness phase requires a completed model attempt"
    );
    match phase {
        "model_output_committed" => {
            ensure!(
                value["attempt"]["outputState"] == "output_committed"
                    && value["approval"].is_null()
                    && !in_flight
                    && !dispatch,
                "invalid model_output_committed Harness phase"
            );
            ensure!(
                items(value, "/agentWait/runs")
                    .iter()
                    .all(|run| run["consumed"] == true)
                    && items(value, "/commandWait/runs")
                        .iter()
                        .all(|run| run["folded"] == true),
                "completed model output carries an outstanding wait"
            );
        }
        "await_action" => {
            ensure!(
                requested
                    && (value["approval"]["source"] != "user_operation" || bindings.is_empty()),
                "invalid Harness approval wait"
            );
            no_waits(value)?;
        }
        "await_runtime" => {
            ensure!(
                in_flight && dispatch && !requested,
                "invalid Harness runtime wait"
            );
            no_waits(value)?;
        }
        "await_agent" | "await_command" => {
            let (field, other, completion) = if phase == "await_agent" {
                ("agentWait", "commandWait", "consumed")
            } else {
                ("commandWait", "agentWait", "folded")
            };
            let runs = value[field]["runs"]
                .as_array()
                .context("Harness wait group missing")?;
            ensure!(
                !runs.is_empty()
                    && runs.iter().any(|run| run[completion] != true)
                    && !requested
                    && !in_flight
                    && !dispatch
                    && value[other].is_null(),
                "invalid Harness durable wait"
            );
        }
        "results_ready" => {
            ensure!(
                !tools.is_empty()
                    && tools.iter().all(|item| item["state"] == "settled")
                    && !dispatch
                    && !in_flight
                    && !requested,
                "invalid Harness ready results"
            );
            no_waits(value)?;
        }
        "turn_settled" => {
            ensure!(
                !in_flight && !dispatch && !requested,
                "settled Harness turn has active work"
            );
            no_waits(value)?;
        }
        _ => unreachable!("validated Harness phase"),
    }
    Ok(())
}

fn no_waits(value: &Value) -> Result<()> {
    ensure!(
        value["agentWait"].is_null() && value["commandWait"].is_null(),
        "Harness phase cannot carry a durable wait"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn initial() -> Value {
        // createInitialHarnessCheckpoint at the pinned producer, with explicit
        // null groups retained: absence is not the same native schema.
        json!({
            "identity":{"schemaVersion":1,"sessionKey":{"tenantId":"t","workspaceId":"w","sessionId":"s"},
                "engine":"managed","checkpointId":"ck","coveredSequence":1,"activationId":"a",
                "turnId":"turn","promptId":"prompt","definitionRevision":"d","configRevision":"c",
                "inputDigest":"0".repeat(64),"previousCheckpointId":null},
            "resume":{"source":"session_log","throughSequence":1,
                "recording":{"lastCompletedUuid":null,"turnParentUuids":[],"parentSessionId":null,
                    "sourceType":null,"sourceId":null,"lastAssistantModel":null,"executionEngine":"managed"},
                "initialTurn":0,"consumedNotificationIds":[],"apiHistoryRef":null,"fileHistoryRef":null,
                "artifactRef":null,"goalRecordsRef":null,"goalCheckpointWindowRef":null,"tokenCountsRef":null,
                "uiTelemetryRef":null,"attributionRef":null,"goalRecoverySourceUuid":null},
            "continuation":{"phase":"before_model","pendingEventIds":[]},
            "attempt":null,"tools":null,"runtime":null,"approval":null,"agentWait":null,
            "commandWait":null,"commandLock":null,
            "output":{"llmContentRef":null,"physicalStatus":null,"hookResultRef":null,"mediaRefs":[],"parentHistory":null},
            "followUp":{"pendingInputIds":[],"cancelRequestIds":[],"goalPermitIds":[],"cronIds":[],
                "notificationIds":[],"childRunIds":[],"stopBudgetRemaining":null,"scopeLineage":[]}
        })
    }

    fn reference() -> Value {
        json!({"resourceId":"body","kind":"managed-history","schemaVersion":1,"byteLength":2,"digest":"0".repeat(64)})
    }

    fn model_output() -> Value {
        let mut checkpoint = initial();
        checkpoint["continuation"]["phase"] = json!("model_output_committed");
        checkpoint["attempt"] = json!({"attemptId":"attempt","routeRef":reference(),"capabilityRef":null,
            "samplingRef":null,"outputState":"output_committed","usageRef":null,"budgetConsumed":1});
        checkpoint
    }

    #[test]
    fn complete_initial_and_model_states_are_recognized() {
        validate(&initial()).unwrap();
        let mut checkpoint = model_output();
        checkpoint["resume"]["apiHistoryRef"] = reference();
        validate(&checkpoint).unwrap();
        let opaque = json!({"identity":{"schemaVersion":1},"resume":{"apiHistoryRef":reference()}});
        assert!(validate(&opaque).is_err());
    }

    #[test]
    fn missing_fields_duplicates_and_wrong_phase_stay_opaque() {
        for path in [
            "/resume/throughSequence",
            "/identity/inputDigest",
            "/output/mediaRefs",
        ] {
            let mut checkpoint = initial();
            *checkpoint.pointer_mut(path).unwrap() = json!("invalid");
            assert!(validate(&checkpoint).is_err(), "{path}");
        }
        let mut checkpoint = initial();
        checkpoint.as_object_mut().unwrap().remove("commandLock");
        assert!(validate(&checkpoint).is_err());
        let mut checkpoint = model_output();
        checkpoint["followUp"]["childRunIds"] = json!(["repeat", "repeat"]);
        assert!(validate(&checkpoint).is_err());
        let mut checkpoint = initial();
        checkpoint["continuation"]["phase"] = json!("results_ready");
        assert!(validate(&checkpoint).is_err());
    }

    #[test]
    fn waits_advance_only_after_their_native_completion_flags() {
        let mut checkpoint = model_output();
        checkpoint["continuation"]["phase"] = json!("await_agent");
        checkpoint["agentWait"] = json!({"runs":[{"childRunId":"child","functionCallId":"call",
            "toolName":"agent","modelMessageId":"message","consumed":false}]});
        validate(&checkpoint).unwrap();
        checkpoint["agentWait"]["runs"][0]["consumed"] = json!(true);
        assert!(validate(&checkpoint).is_err());
        checkpoint["continuation"]["phase"] = json!("model_output_committed");
        validate(&checkpoint).unwrap();
        checkpoint["agentWait"] = Value::Null;
        checkpoint["continuation"]["phase"] = json!("await_command");
        checkpoint["commandWait"] = json!({"holdsWorkspaceMount":true,"runs":[{"commandId":"command",
            "functionCallId":"call","toolName":"command","modelMessageId":"message","folded":false}]});
        validate(&checkpoint).unwrap();
        checkpoint["commandWait"]["runs"][0]["folded"] = json!(true);
        assert!(validate(&checkpoint).is_err());
    }

    #[test]
    fn runtime_bindings_and_tool_outcomes_keep_the_native_state_relationships() {
        let mut checkpoint = model_output();
        checkpoint["continuation"]["phase"] = json!("await_runtime");
        checkpoint["tools"] = json!({"batchId":"batch","items":[{
            "functionCallId":"call","toolName":"shell","executionCallId":"execution",
            "modelMessageId":"message","partIndex":0,"ordinal":0,"inputDigest":"0".repeat(64),
            "outcomeSource":"runtime","state":"in_progress","outcomeRef":null,"consumed":false
        }]});
        checkpoint["runtime"] = json!({"bindings":[{
            "executionCallId":"execution","invocationBindingId":"binding","capabilityVersion":"cap",
            "policyVersion":"policy","mediaVersion":null,"state":"dispatch","progressCursor":null
        }]});
        validate(&checkpoint).unwrap();
        checkpoint["runtime"]["bindings"][0]["executionCallId"] = json!("missing");
        assert!(validate(&checkpoint).is_err());
        checkpoint["runtime"]["bindings"][0]["executionCallId"] = json!("execution");
        checkpoint["tools"]["items"][0]["state"] = json!("settled");
        assert!(validate(&checkpoint).is_err());
        checkpoint["tools"]["items"][0]["outcomeRef"] = reference();
        checkpoint["runtime"]["bindings"][0]["state"] = json!("committed");
        checkpoint["continuation"]["phase"] = json!("results_ready");
        validate(&checkpoint).unwrap();
    }
}
