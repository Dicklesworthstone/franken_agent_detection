//! Per-call usage that Prime persists outside ordinary assistant content.
//!
//! Upstream `pa-core/src/session/billed_row.rs` and
//! `pa-core/src/session_engine/model_usage.rs`, revision
//! `35ca7fa9306b22c0d4c850a8c55c55edbd1fd618`, define compaction and branch
//! summary usage on their own rows and `custom:model_usage` operations.

use serde_json::{Map, Value, json};

use super::bounded_json;

/// Keep the known scalar usage fields, including a reported total or cost
/// without a token breakdown. Unknown/malformed fields never turn an empty
/// event into a billed observation, and large incidental data cannot crowd
/// the actual counters out of bounded normalized metadata. Missing counters
/// remain missing; an explicit zero is a valid observation.
pub(super) fn reported(value: Option<&Value>) -> Option<Value> {
    let value = value?;
    let mut usage = Map::new();
    for key in ["input", "output", "cacheRead", "cacheWrite", "totalTokens"] {
        if let Some(count) = value.get(key).and_then(Value::as_u64) {
            usage.insert(key.into(), json!(count));
        }
    }
    if let Some(cost) = value.get("cost") {
        let mut recorded_cost = Map::new();
        for key in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            if let Some(amount) = cost
                .get(key)
                .filter(|amount| amount.as_f64().is_some_and(|amount| amount >= 0.0))
            {
                recorded_cost.insert(key.into(), amount.clone());
            }
        }
        if !recorded_cost.is_empty() {
            usage.insert("cost".into(), Value::Object(recorded_cost));
        }
    }
    (!usage.is_empty()).then_some(Value::Object(usage))
}

/// Auxiliary calls use their own recorded serving model. They must neither
/// borrow the conversational model nor change the model of a later reply.
pub(super) fn billed_extra(
    fields: &Value,
    usage: Option<Value>,
    kind: &str,
    usage_only: bool,
) -> Map<String, Value> {
    let mut extra = Map::new();
    if let Some(usage) = usage {
        extra.insert("usage".into(), usage);
    }
    let nonblank = |key| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
    };
    // Prime's billed-row reader attributes a serving model only when both
    // halves are known. Retain usage with unknown identity rather than infer
    // a provider from a partial auxiliary model name.
    if let Some((provider, model)) = nonblank("provider").zip(nonblank("modelId")) {
        extra.insert("provider".into(), bounded_json(&json!(provider)));
        extra.insert("model".into(), bounded_json(&json!(model)));
    }
    extra.insert(
        "cass".into(),
        json!({"usage_kind": kind, "usage_only": usage_only}),
    );
    extra
}
