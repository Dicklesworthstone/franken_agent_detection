//! Thread ownership in native SessionMeta. A fork can copy other threads'
//! session_meta records after its own header (openai/codex rollout/recorder.rs).

use serde_json::{Value, json};

use super::super::utils::env_var_nonempty;

pub(super) fn skip_subagents() -> bool {
    env_var_nonempty("CASS_SKIP_SUBAGENTS")
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub(super) struct Owner {
    pub(super) is_subagent: bool,
    history_start_ordinal: Option<u64>,
    metadata: Value,
}

fn label<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

impl Owner {
    /// A native thread ID identifies the provider's thread across rollout paths.
    pub(super) fn from_header(payload: &Value) -> Option<Self> {
        let mut metadata = json!({"thread_id": label(payload, "id")?});
        for field in ["session_id", "forked_from_id", "thread_source"] {
            if let Some(value) = label(payload, field) {
                metadata[field] = value.into();
            }
        }

        let source = &payload["source"]["subagent"];
        let spawn = &source["thread_spawn"];
        let kind = match source.as_str() {
            Some(kind @ ("review" | "compact" | "memory_consolidation")) => Some(kind),
            _ if spawn.is_object() => Some("thread_spawn"),
            _ if source["other"].is_string() => Some("other"),
            _ => None,
        };
        let is_subagent = kind.is_some() || payload["thread_source"] == "subagent";
        if let Some(parent) =
            label(payload, "parent_thread_id").or_else(|| label(spawn, "parent_thread_id"))
        {
            metadata["parent_thread_id"] = parent.into();
        }
        if let Some(kind) = kind {
            metadata["subagent_kind"] = kind.into();
        }
        if is_subagent {
            if let Some(depth) = spawn["depth"].as_i64() {
                metadata["depth"] = depth.into();
            }
            for field in ["agent_nickname", "agent_path"] {
                if let Some(value) = label(payload, field).or_else(|| label(spawn, field)) {
                    metadata[field] = value.into();
                }
            }
            if let Some(role) = [payload, spawn].into_iter().find_map(|record| {
                label(record, "agent_role").or_else(|| label(record, "agent_type"))
            }) {
                metadata["agent_role"] = role.into();
            }
        }
        // Only paginated rollouts have producer-assigned record ordinals.
        let history_start_ordinal = match payload["history_mode"].as_str() {
            Some("paginated") => payload["subagent_history_start_ordinal"].as_u64(),
            _ => None,
        };
        if let Some(start) = history_start_ordinal {
            metadata["subagent_history_start_ordinal"] = start.into();
        }
        Some(Self {
            is_subagent,
            history_start_ordinal,
            metadata,
        })
    }

    /// Later copies from another thread cannot change the owner's workspace.
    pub(super) fn owns_header(&self, payload: &Value) -> bool {
        label(&self.metadata, "thread_id").is_some_and(|owner| label(payload, "id") == Some(owner))
    }

    /// The paginated projector requires a record ordinal and omits the
    /// persisted parent prefix from the child's own turns and realtime history.
    pub(super) fn excludes_record(&self, record: &Value) -> bool {
        self.history_start_ordinal.is_some_and(|start| {
            record["ordinal"]
                .as_u64()
                .is_none_or(|ordinal| ordinal < start)
        })
    }

    pub(super) fn annotate(self, conversation: &mut Value) {
        if self.is_subagent {
            conversation["is_sidechain"] = true.into();
            if let Some(parent) = self.metadata.get("parent_thread_id") {
                conversation["parent_session_id"] = parent.clone();
            }
        }
        conversation["codex"] = self.metadata;
    }
}
