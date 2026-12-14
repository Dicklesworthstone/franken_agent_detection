//! Attach one provider usage report to one assistant message in its own step.
use serde_json::{Value, json};

use crate::types::NormalizedMessage;

#[derive(Default)]
pub(super) struct StepUsage {
    start: usize,
    usage: Option<Value>,
}

impl StepUsage {
    /// Both Kimi writers report disjoint input and cache buckets. Python spells
    /// field names with underscores, while the TypeScript protocol uses camel case.
    pub(super) fn record(&mut self, block: &Value, model: Option<&str>) -> bool {
        let fields = if block.get("inputOther").is_some() {
            ["inputOther", "inputCacheRead", "inputCacheCreation"]
        } else {
            ["input_other", "input_cache_read", "input_cache_creation"]
        };
        let count = |key: &str| block.get(key).and_then(Value::as_i64).filter(|n| *n >= 0);
        let (Some(input), Some(output)) = (count(fields[0]), count("output")) else {
            return false;
        };
        let mut usage = json!({"input_other":input, "output_tokens":output, "data_source":"api"});
        for (source, target) in [
            (fields[1], "input_cache_read"),
            (fields[2], "input_cache_creation"),
        ] {
            if block.get(source).is_some() {
                let Some(value) = count(source) else {
                    return false;
                };
                usage[target] = value.into();
            }
        }
        if let Some(model) = model {
            usage["model"] = Value::from(model);
        }
        self.usage = Some(usage);
        true
    }

    pub(super) fn messages<'a>(
        &self,
        messages: &'a mut [NormalizedMessage],
    ) -> &'a mut [NormalizedMessage] {
        &mut messages[self.start..]
    }

    /// A report may precede the generated content and be repeated at step.end.
    /// Wait until the step is complete, then attach exactly one copy. A step
    /// with no assistant output cannot borrow the preceding step's message.
    pub(super) fn finish(&mut self, messages: &mut [NormalizedMessage]) {
        let owner = self
            .messages(messages)
            .iter_mut()
            .rev()
            .find(|m| m.role == "assistant");
        self.finish_owner(owner);
        self.start = messages.len();
    }

    /// Interleaved Python subagents have separate step owners in one timeline.
    /// Their owner is selected by stream identity rather than by a shared slice.
    pub(super) fn finish_owner(&mut self, owner: Option<&mut NormalizedMessage>) {
        if let Some(usage) = self.usage.take()
            && let Some(owner) = owner
        {
            let cass = &mut owner.extra["cass"];
            if cass.is_object() || cass.is_null() {
                if let Some(model) = usage.get("model") {
                    cass["model"].clone_from(model);
                }
                cass["token_usage"] = usage;
            }
        }
    }
}
