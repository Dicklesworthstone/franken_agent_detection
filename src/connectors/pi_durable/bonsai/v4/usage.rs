//! Format-4 usage rows are the session's accounting authority.
//!
//! Producer: earendil-works/pi@f29ea3deb298280b,
//! packages/agent/src/harness/session/{in-memory-storage-state,commit}.ts.
//! Forks copy entries but omit their usage ledger; legacy migration writes one
//! aggregate adjustment. Structural requests can charge without a transcript
//! entry. Matching or summing the repeated `entry.message.usage` is therefore
//! incorrect. Keep display data separate from these committed billing records.

use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};

const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

fn counter(value: &Value, adjustment: bool) -> Option<i64> {
    value.as_i64().filter(|count| {
        (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(count) && (adjustment || *count >= 0)
    })
}

fn usage(value: &Value, adjustment: bool) -> Result<Value> {
    let source = value.as_object().context("missing v4 usage counters")?;
    let mut out = Map::new();
    // These four fields are required by native pi-ai Usage. Missing, fractional
    // or otherwise malformed counts cannot authorize a partial billing total.
    for key in ["input", "output", "cacheRead", "cacheWrite"] {
        let count = source
            .get(key)
            .and_then(|value| counter(value, adjustment))
            .with_context(|| format!("invalid v4 usage counter {key}"))?;
        out.insert(key.into(), count.into());
    }
    // These fields describe subsets or the producer's own total. Preserve
    // them without adding them to the four disjoint extraction buckets.
    for key in ["cacheWrite1h", "reasoning", "totalTokens"] {
        if let Some(value) = source.get(key) {
            let count = counter(value, adjustment)
                .with_context(|| format!("invalid v4 usage counter {key}"))?;
            out.insert(key.into(), count.into());
        }
    }
    if let Some(cost) = source.get("cost") {
        let cost = cost.as_object().context("invalid v4 usage cost")?;
        let mut amounts = Map::new();
        for key in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            if let Some(value) = cost.get(key) {
                ensure!(
                    value
                        .as_f64()
                        .is_some_and(|amount| amount.is_finite() && (adjustment || amount >= 0.0)),
                    "invalid v4 usage cost {key}"
                );
                amounts.insert(key.into(), value.clone());
            }
        }
        out.insert("cost".into(), amounts.into());
    }
    Ok(out.into())
}

/// Project just the native accounting fields. Arbitrary `details` are not
/// model attribution and can contain application-private state.
pub(super) fn project(write: &Value, source_line: usize) -> Result<Value> {
    let id = write["id"].as_str().context("missing v4 usage ID")?;
    let seq = write["seq"]
        .as_u64()
        .filter(|seq| (1..=u64::try_from(MAX_SAFE_INTEGER).expect("positive bound")).contains(seq))
        .context("invalid v4 usage sequence")?;
    let adjustment = write["adjustment"]
        .as_bool()
        .context("missing v4 usage adjustment flag")?;
    let entry_id = write
        .get("entryId")
        .map(|id| id.as_str().context("invalid v4 usage entry ID"))
        .transpose()?;
    let mut projected = json!({
        "type":"usage", "kind":"usage", "id":id, "seq":seq,
        "adjustment":adjustment, "usage":usage(&write["usage"], adjustment)?,
        "cass":{
            "entry_kind":"usage", "source_role":"usage", "entry_id":id,
            "source_line":source_line, "token_usage_scope":"bonsai_v4_ledger",
            "usage_only":true,
            "usage_kind":if adjustment { "adjustment" } else { "ledger" },
            "on_active_branch":false, "in_active_context":false
        }
    });
    if let Some(entry_id) = entry_id {
        projected["entryId"] = entry_id.into();
    }
    Ok(projected)
}

pub(super) fn suppress_display(extra: &mut Value) {
    if !extra["cass"].is_object() {
        extra["cass"] = json!({});
    }
    extra["cass"]["token_usage_scope"] = "bonsai_v4_display".into();
}

/// Only automatic rows tied to an actual assistant entry have that entry's
/// explicit model identity. Tool charges and manual adjustments can describe
/// other models; a reference alone must not invent their attribution.
pub(super) fn attribute(projected: &mut Value, entry: &Value) {
    if projected["adjustment"] != false || entry["message"]["role"] != "assistant" {
        return;
    }
    for key in ["model", "provider"] {
        if let Some(value) = entry["message"][key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
        {
            projected["cass"][key] = value.into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Value {
        json!({"kind":"usage", "seq":4, "id":"bill", "entryId":"answer",
            "adjustment":false, "usage":{"input":11,"output":3,"cacheRead":7,"cacheWrite":2}})
    }

    #[test]
    fn native_ledger_fields_and_zero_counts_remain_explicit() {
        let mut input = row();
        input["usage"]["output"] = 0.into();
        input["details"] = json!({"provider":"untrusted","private":"never project"});
        let extra = project(&input, 3).unwrap();
        assert_eq!(extra["usage"], input["usage"]);
        assert_eq!(extra["id"], "bill");
        assert_eq!(extra["seq"], 4);
        assert_eq!(extra["entryId"], "answer");
        assert_eq!(extra["cass"]["source_line"], 3);
        assert_eq!(extra["cass"]["usage_only"], true);
        assert_eq!(extra["cass"]["in_active_context"], false);
        assert!(extra.get("details").is_none());
        assert!(extra["cass"].get("provider").is_none());
    }

    #[test]
    fn malformed_committed_counts_are_not_partial_successes() {
        for key in ["input", "output", "cacheRead", "cacheWrite"] {
            let mut missing = row();
            missing["usage"].as_object_mut().unwrap().remove(key);
            assert!(project(&missing, 1).is_err(), "{key}");
            for invalid in [
                Value::Null,
                json!("3"),
                json!(true),
                json!(1.5),
                json!(-1),
                json!(1_u64 << 53),
            ] {
                let mut input = row();
                input["usage"][key] = invalid;
                assert!(project(&input, 1).is_err(), "{input}");
            }
        }
    }

    #[test]
    fn signed_adjustments_remain_bounded_native_arithmetic() {
        let mut input = row();
        input["adjustment"] = true.into();
        input["usage"]["input"] = (-5).into();
        input["usage"]["output"] = 0.into();
        input["usage"]["cacheRead"] = (-2).into();
        let extra = project(&input, 1).unwrap();
        assert_eq!(extra["usage"]["input"], -5);
        assert_eq!(extra["cass"]["usage_kind"], "adjustment");
        input["usage"]["input"] = (-MAX_SAFE_INTEGER - 1).into();
        assert!(project(&input, 1).is_err());
    }

    #[test]
    fn usage_metadata_keeps_known_fields_without_private_payloads() {
        let mut input = row();
        input["usage"]["reasoning"] = 2.into();
        input["usage"]["cacheWrite1h"] = 1.into();
        input["usage"]["totalTokens"] = 23.into();
        input["usage"]["private"] = "omit".into();
        input["usage"]["cost"] = json!({"input":0.3,"total":0.7,"private":"omit"});
        let extra = project(&input, 1).unwrap();
        assert_eq!(extra["usage"]["reasoning"], 2);
        assert_eq!(extra["usage"]["cacheWrite1h"], 1);
        assert_eq!(extra["usage"]["totalTokens"], 23);
        assert_eq!(extra["usage"]["cost"], json!({"input":0.3,"total":0.7}));
        assert!(extra["usage"].get("private").is_none());
        input["usage"]["cost"]["input"] = "invalid".into();
        assert!(project(&input, 1).is_err());
    }

    #[test]
    fn malformed_ledger_identity_and_optional_counters_are_rejected() {
        for (key, invalid) in [
            ("adjustment", Value::Null),
            ("adjustment", json!("false")),
            ("entryId", json!(4)),
            ("id", Value::Null),
            ("seq", json!(0)),
        ] {
            let mut input = row();
            input[key] = invalid;
            assert!(project(&input, 1).is_err());
        }
        for key in ["cacheWrite1h", "reasoning", "totalTokens"] {
            let mut input = row();
            input["usage"][key] = json!(1.5);
            assert!(project(&input, 1).is_err());
        }
    }

    #[test]
    fn display_suppression_preserves_raw_data_and_other_provenance() {
        let mut extra = json!({"message":{"role":"assistant","usage":{"input":99}},
            "cass":{"model":"explicit","provider":"custom","tool_call_count":1}});
        let before = extra["message"].clone();
        suppress_display(&mut extra);
        assert_eq!(extra["message"], before);
        assert_eq!(extra["cass"]["model"], "explicit");
        assert_eq!(extra["cass"]["provider"], "custom");
        assert_eq!(extra["cass"]["tool_call_count"], 1);
        assert_eq!(extra["cass"]["token_usage_scope"], "bonsai_v4_display");
    }

    #[test]
    fn only_automatic_assistant_rows_have_linked_model_attribution() {
        let entry = json!({"message":{"role":"assistant","model":"actual","provider":"gateway"},
            "cass":{"model":"inherited","provider":"inherited"}});
        let mut extra = project(&row(), 1).unwrap();
        attribute(&mut extra, &entry);
        assert_eq!(extra["cass"]["model"], "actual");
        assert_eq!(extra["cass"]["provider"], "gateway");
        for (adjustment, role) in [(true, "assistant"), (false, "toolResult"), (false, "user")] {
            let mut input = row();
            input["adjustment"] = adjustment.into();
            let mut extra = project(&input, 1).unwrap();
            let mut source = entry.clone();
            source["message"]["role"] = role.into();
            attribute(&mut extra, &source);
            assert!(extra["cass"].get("model").is_none());
            assert!(extra["cass"].get("provider").is_none());
        }
    }
}
