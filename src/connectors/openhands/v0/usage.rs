//! Native V0 tool actions repeat one `LiteLLM` response for every tool call.
//!
//! `OpenHands/OpenHands@d39f7ae0e66174c50bdc714304fed4078b5e3b72`:
//! `agenthub/codeact_agent/function_calling.py`, `events/tool.py` and
//! `events/serialization/event.py`. The dynamic `response_id` property is not
//! serialized; only the embedded response ID can authorize deduplication.
//! `llm_metrics` contains cumulative agent/condenser totals and is never a bill.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Counter {
    Missing,
    Invalid,
    Count(i64),
}

impl Counter {
    fn read(value: Option<&Value>) -> Self {
        match value {
            None | Some(Value::Null) => Self::Missing,
            Some(value) => value
                .as_i64()
                .filter(|count| *count >= 0)
                .map_or(Self::Invalid, Self::Count),
        }
    }

    const fn value(self) -> Option<i64> {
        match self {
            Self::Count(count) => Some(count),
            Self::Missing | Self::Invalid => None,
        }
    }
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

fn detail(usage: &Value, container: &str, key: &str) -> Counter {
    match usage.get(container) {
        None | Some(Value::Null) => Counter::Missing,
        Some(Value::Object(fields)) => Counter::read(fields.get(key)),
        Some(_) => Counter::Invalid,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Accounting {
    model: Option<String>,
    prompt: Counter,
    completion: Counter,
    informative_total: Option<Value>,
    cached: Counter,
    written: Counter,
    reasoning: Counter,
}

impl Accounting {
    fn read(response: &Value) -> Self {
        let usage = &response["usage"];
        Self {
            model: nonblank(&response["model"]).map(str::to_owned),
            prompt: Counter::read(usage.get("prompt_tokens")),
            completion: Counter::read(usage.get("completion_tokens")),
            // LiteLLM defaults an absent total to zero, even when component
            // counts are present. Only a positive total adds information.
            informative_total: usage
                .get("total_tokens")
                .filter(|value| value.as_f64().is_some_and(|total| total > 0.0))
                .cloned(),
            cached: detail(usage, "prompt_tokens_details", "cached_tokens"),
            written: detail(usage, "prompt_tokens_details", "cache_creation_tokens"),
            reasoning: detail(usage, "completion_tokens_details", "reasoning_tokens"),
        }
    }

    fn has_usage(&self) -> bool {
        self.prompt.value().is_some()
            && self.completion.value().is_some()
            // Usage(total_tokens=N) can materialize absent components as zero.
            // That does not establish a zero bill or an input/output split.
            && !(self.prompt == Counter::Count(0)
                && self.completion == Counter::Count(0)
                && self.informative_total.is_some())
    }

    fn project(&self) -> Value {
        let mut out = json!({
            "source":"openhands_v0_model_response",
            "data_source":"estimated",
            "status":"invalid_usage"
        });
        if !self.has_usage() {
            return out;
        }
        let (Some(prompt), Some(completion)) = (self.prompt.value(), self.completion.value())
        else {
            return out;
        };
        out["data_source"] = "api".into();
        out["status"] = "recorded".into();
        out["input_tokens"] = prompt.into();
        out["output_tokens"] = completion.into();
        // LiteLLM 1.77.7 (the pinned producer's lockfile) includes both cache
        // buckets in prompt_tokens. Only explicit nested breakdowns authorize
        // splitting: older 1.74 emits top-level creation counts outside prompt.
        let cached = self.cached.value();
        let written = self.written.value();
        let split = cached
            .unwrap_or(0)
            .checked_add(written.unwrap_or(0))
            .filter(|sum| *sum <= prompt);
        if self.cached == Counter::Invalid || self.written == Counter::Invalid || split.is_none() {
            out["status"] = "invalid_cache_breakdown".into();
        } else if let Some(split) = split {
            out["input_tokens"] = (prompt - split).into();
            if let Some(cached) = cached {
                out["cache_read_tokens"] = cached.into();
            }
            if let Some(written) = written {
                out["cache_creation_tokens"] = written.into();
            }
        }
        if let Some(reasoning) = self.reasoning.value().filter(|count| *count <= completion) {
            out["thinking_tokens"] = reasoning.into();
        }
        out
    }
}

/// Small numeric metadata only: never copy choices, reasoning text, headers,
/// provider envelopes or cumulative metrics into every normalized action.
fn reported(usage: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ] {
        if let Some(value) = usage.get(key).filter(|value| value.is_number()) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    for (key, fields) in [
        (
            "prompt_tokens_details",
            &["cached_tokens", "cache_creation_tokens"][..],
        ),
        ("completion_tokens_details", &["reasoning_tokens"][..]),
    ] {
        let details: Map<String, Value> = fields
            .iter()
            .filter_map(|field| {
                usage
                    .get(key)?
                    .get(field)
                    .filter(|value| value.is_number())
                    .map(|value| ((*field).to_owned(), value.clone()))
            })
            .collect();
        if !details.is_empty() {
            out.insert(key.to_owned(), details.into());
        }
    }
    out.into()
}

pub(super) fn has_billable_response(event: &Value) -> bool {
    let response = &event["tool_call_metadata"]["model_response"];
    nonblank(&response["id"]).is_some() && Accounting::read(response).has_usage()
}

struct SeenResponse {
    accounting: Accounting,
    messages: Vec<usize>,
    conflicted: bool,
}

#[derive(Default)]
pub(super) struct Projection {
    responses: HashMap<String, SeenResponse>,
}

/// Revoke API billing while retaining the original group's single owner and
/// all its existing model/tool metadata. Repeated actions stay suppressed.
pub(super) fn invalidate(extra: &mut Value) {
    let usage = &mut extra["cass"]["openhands_usage"];
    usage["status"] = "conflicting_response_metadata".into();
    if usage["data_source"] == "api" {
        usage["data_source"] = "estimated".into();
    }
    remove_counts(usage);
}

fn remove_counts(usage: &mut Value) {
    if let Some(usage) = usage.as_object_mut() {
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_creation_tokens",
            "thinking_tokens",
        ] {
            usage.remove(key);
        }
    }
}

impl Projection {
    /// Called only for admitted agent actions. Returns earlier message indices
    /// whose accounting must also be invalidated after a conflicting copy.
    pub(super) fn annotate(
        &mut self,
        event: &Value,
        index: usize,
        extra: &mut Value,
    ) -> Vec<usize> {
        let Some(response) = event
            .pointer("/tool_call_metadata/model_response")
            .filter(|value| value.is_object())
        else {
            return Vec::new();
        };
        let accounting = Accounting::read(response);
        if let Some(model) = &accounting.model {
            extra["model"] = model.as_str().into();
        }
        if !extra["cass"].is_object() {
            extra["cass"] = json!({});
        }
        let mut projected = accounting.project();
        projected["reported"] = reported(&response["usage"]);
        let Some(id) = nonblank(&response["id"]) else {
            projected["data_source"] = "estimated".into();
            projected["status"] = "missing_response_id".into();
            // Without native identity, even valid counts cannot be assigned to
            // one of a response's potentially many persisted tool actions.
            remove_counts(&mut projected);
            extra["cass"]["openhands_usage"] = projected;
            return Vec::new();
        };
        projected["response_id"] = id.into();
        let mut invalidated = Vec::new();
        if let Some(seen) = self.responses.get_mut(id) {
            projected["data_source"] = "suppressed".into();
            projected["status"] = "duplicate_response".into();
            if seen.accounting != accounting && !seen.conflicted {
                seen.conflicted = true;
                invalidated.clone_from(&seen.messages);
            }
            if seen.conflicted {
                projected["status"] = "conflicting_response_metadata".into();
            }
            seen.messages.push(index);
        } else {
            self.responses.insert(
                id.to_owned(),
                SeenResponse {
                    accounting,
                    messages: vec![index],
                    conflicted: false,
                },
            );
        }
        // Keep normalized counters only on their authoritative API owner.
        if projected["data_source"] != "api" {
            remove_counts(&mut projected);
        }
        extra["cass"]["openhands_usage"] = projected;
        invalidated
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str) -> Value {
        json!({
            "tool_call_metadata":{"model_response":{
                "id":id,"model":"claude-recorded",
                "usage":{
                    "prompt_tokens":100,"completion_tokens":20,"total_tokens":120,
                    "prompt_tokens_details":{"cached_tokens":30,"cache_creation_tokens":10},
                    "completion_tokens_details":{"reasoning_tokens":5}
                },
                "choices":[{"private":"NEVER_COPY"}],"headers":{"private":"NEVER_COPY"}
            }},
            "llm_metrics":{"accumulated_token_usage":{"prompt_tokens":999_999}}
        })
    }

    #[test]
    fn inclusive_cache_buckets_and_reasoning_subset_preserve_native_total() {
        let mut projection = Projection::default();
        let mut extra = json!({"cass":{"tool_call_count":1}});
        assert!(projection.annotate(&event("r"), 0, &mut extra).is_empty());
        let usage = &extra["cass"]["openhands_usage"];
        assert_eq!(usage["input_tokens"], 60);
        assert_eq!(usage["output_tokens"], 20);
        assert_eq!(usage["cache_read_tokens"], 30);
        assert_eq!(usage["cache_creation_tokens"], 10);
        assert_eq!(usage["thinking_tokens"], 5);
        assert_eq!(usage["data_source"], "api");
        assert_eq!(extra["model"], "claude-recorded");
        assert_eq!(extra["cass"]["tool_call_count"], 1);
        assert!(!extra.to_string().contains("NEVER_COPY"));
        assert!(!extra.to_string().contains("999999"));
    }

    #[test]
    fn duplicate_actions_keep_metadata_without_recharging_the_response() {
        let mut projection = Projection::default();
        for index in 0..3 {
            let mut extra = json!({"cass":{"tool_call_count":1}});
            assert!(
                projection
                    .annotate(&event("r"), index, &mut extra)
                    .is_empty()
            );
            let usage = &extra["cass"]["openhands_usage"];
            assert_eq!(
                usage["data_source"],
                if index == 0 { "api" } else { "suppressed" }
            );
            assert_eq!(extra["model"], "claude-recorded");
            assert_eq!(extra["cass"]["tool_call_count"], 1);
            assert_eq!(usage.get("input_tokens").is_some(), index == 0);
        }
    }

    #[test]
    fn conflicts_revoke_the_whole_prior_group_and_keep_later_siblings_suppressed() {
        let mut projection = Projection::default();
        let mut prior = Vec::new();
        for index in 0..3 {
            let mut extra = json!({});
            projection.annotate(&event("r"), index, &mut extra);
            prior.push(extra);
        }
        let mut changed = event("r");
        changed["tool_call_metadata"]["model_response"]["usage"]["completion_tokens"] = 21.into();
        let mut extra = json!({});
        let revoked = projection.annotate(&changed, 3, &mut extra);
        assert_eq!(revoked, [0, 1, 2]);
        for index in revoked {
            invalidate(&mut prior[index]);
            assert_eq!(
                prior[index]["cass"]["openhands_usage"]["status"],
                "conflicting_response_metadata"
            );
            assert!(
                prior[index]["cass"]["openhands_usage"]
                    .get("input_tokens")
                    .is_none()
            );
        }
        assert_eq!(
            prior[0]["cass"]["openhands_usage"]["data_source"],
            "estimated"
        );
        assert_eq!(
            prior[1]["cass"]["openhands_usage"]["data_source"],
            "suppressed"
        );
        assert!(projection.annotate(&event("r"), 4, &mut extra).is_empty());
        assert_eq!(
            extra["cass"]["openhands_usage"]["status"],
            "conflicting_response_metadata"
        );
        assert_eq!(
            extra["cass"]["openhands_usage"]["data_source"],
            "suppressed"
        );
    }

    #[test]
    fn missing_identity_never_deduplicates_or_authorizes_api_billing() {
        for id in [Value::Null, json!(""), json!("  "), json!(123)] {
            let mut native = event("r");
            native["tool_call_metadata"]["model_response"]["id"] = id;
            native["response_id"] = "not-a-native-serialized-key".into();
            let mut projection = Projection::default();
            for index in 0..2 {
                let mut extra = json!({});
                projection.annotate(&native, index, &mut extra);
                assert_eq!(extra["cass"]["openhands_usage"]["data_source"], "estimated");
                assert_eq!(
                    extra["cass"]["openhands_usage"]["status"],
                    "missing_response_id"
                );
                assert!(
                    extra["cass"]["openhands_usage"]
                        .get("input_tokens")
                        .is_none()
                );
                assert!(!has_billable_response(&native));
            }
        }
    }

    #[test]
    fn absent_and_null_optional_fields_are_equivalent_but_model_changes_conflict() {
        let mut projection = Projection::default();
        let mut native = event("r");
        native["tool_call_metadata"]["model_response"]["usage"]["prompt_tokens_details"] =
            Value::Null;
        let mut extra = json!({});
        projection.annotate(&native, 0, &mut extra);
        native["tool_call_metadata"]["model_response"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("prompt_tokens_details");
        assert!(projection.annotate(&native, 1, &mut extra).is_empty());
        native["tool_call_metadata"]["model_response"]["model"] = "other-model".into();
        assert_eq!(projection.annotate(&native, 2, &mut extra), [0, 1]);
        assert_eq!(extra["model"], "other-model");
    }

    #[test]
    fn old_top_level_cache_creation_is_metadata_not_an_inferred_additive_bucket() {
        let mut native = event("r");
        let usage = &mut native["tool_call_metadata"]["model_response"]["usage"];
        usage["prompt_tokens_details"] = json!({"cached_tokens":30});
        usage["cache_creation_input_tokens"] = 10.into();
        let mut extra = json!({});
        Projection::default().annotate(&native, 0, &mut extra);
        let usage = &extra["cass"]["openhands_usage"];
        assert_eq!(usage["input_tokens"], 70);
        assert_eq!(usage["cache_read_tokens"], 30);
        assert!(usage.get("cache_creation_tokens").is_none());
        assert_eq!(usage["reported"]["cache_creation_input_tokens"], 10);
    }

    #[test]
    fn invalid_cache_subsets_preserve_inclusive_totals_and_zero_is_real_usage() {
        for cached in [json!(-1), json!(101), json!(i64::MAX), json!("invalid")] {
            let mut native = event("r");
            native["tool_call_metadata"]["model_response"]["usage"]["prompt_tokens_details"]["cached_tokens"] =
                cached;
            let mut extra = json!({});
            Projection::default().annotate(&native, 0, &mut extra);
            let usage = &extra["cass"]["openhands_usage"];
            assert_eq!(usage["input_tokens"], 100);
            assert_eq!(usage["output_tokens"], 20);
            assert_eq!(usage["data_source"], "api");
            assert_eq!(usage["status"], "invalid_cache_breakdown");
            assert!(usage.get("cache_read_tokens").is_none());
        }
        let mut native = event("zero");
        native["tool_call_metadata"]["model_response"]["usage"] =
            json!({"prompt_tokens":0,"completion_tokens":0});
        assert!(has_billable_response(&native));
        let mut extra = json!({});
        Projection::default().annotate(&native, 0, &mut extra);
        assert_eq!(extra["cass"]["openhands_usage"]["input_tokens"], 0);
        assert_eq!(extra["cass"]["openhands_usage"]["data_source"], "api");
    }

    #[test]
    fn primary_counter_corruption_does_not_become_a_partial_api_total() {
        for invalid in [
            Value::Null,
            json!(-1),
            json!(1.5),
            json!("2"),
            json!(u64::MAX),
        ] {
            let mut native = event("r");
            native["tool_call_metadata"]["model_response"]["usage"]["prompt_tokens"] = invalid;
            let mut extra = json!({});
            Projection::default().annotate(&native, 0, &mut extra);
            assert_eq!(extra["cass"]["openhands_usage"]["data_source"], "estimated");
            assert_eq!(extra["cass"]["openhands_usage"]["status"], "invalid_usage");
            assert!(
                extra["cass"]["openhands_usage"]
                    .get("output_tokens")
                    .is_none()
            );
            assert!(!has_billable_response(&native));
        }
    }
    #[test]
    fn a_total_without_components_does_not_masquerade_as_explicit_zero_usage() {
        let mut native = event("total-only");
        native["tool_call_metadata"]["model_response"]["usage"] =
            json!({"prompt_tokens":0,"completion_tokens":0,"total_tokens":120});
        let mut extra = json!({});
        Projection::default().annotate(&native, 0, &mut extra);
        assert_eq!(extra["cass"]["openhands_usage"]["data_source"], "estimated");
        assert_eq!(extra["cass"]["openhands_usage"]["status"], "invalid_usage");
        assert!(!has_billable_response(&native));

        let mut projection = Projection::default();
        native["tool_call_metadata"]["model_response"]["usage"] =
            json!({"prompt_tokens":100,"completion_tokens":20,"total_tokens":0});
        projection.annotate(&native, 0, &mut extra);
        assert_eq!(extra["cass"]["openhands_usage"]["data_source"], "api");
        native["tool_call_metadata"]["model_response"]["usage"]
            .as_object_mut()
            .unwrap()
            .remove("total_tokens");
        assert!(projection.annotate(&native, 1, &mut extra).is_empty());
        native["tool_call_metadata"]["model_response"]["usage"]["total_tokens"] = Value::Null;
        assert!(projection.annotate(&native, 2, &mut extra).is_empty());
        assert_eq!(
            extra["cass"]["openhands_usage"]["data_source"],
            "suppressed"
        );
        native["tool_call_metadata"]["model_response"]["usage"]["total_tokens"] = 120.into();
        assert_eq!(projection.annotate(&native, 3, &mut extra), [0, 1, 2]);
    }
}
