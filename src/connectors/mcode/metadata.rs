//! Session metadata from the four-table MiniMax Code 0.8.3 runtime schema
//! documented in coding_agent_session_search#591. UI rows, opaque record JSON
//! and raw provider responses are never part of the projection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::RowExt;
use serde_json::{Value, json};

use crate::NormalizedConversation;
use crate::connectors::sqlite_source::mirror_guard;
use crate::connectors::sqlite_sync::{Connection, ConnectionExt};

const MARKERS: &str = "SELECT type FROM sqlite_master WHERE type IN ('table','view') AND lower(name) IN (
    'local_runtime_sessions','local_runtime_message_rows','local_runtime_token_usage','local_runtime_v2_schema_migrations')";

fn schema(db: &Connection) -> Result<bool> {
    let kinds = db.query_map_collect(MARKERS, &[], |r| r.get_typed::<String>(0))?;
    Ok(kinds.len() == 4 && kinds.iter().all(|k| k == "table"))
}

pub(super) fn is_session_database(path: &Path) -> Result<bool> {
    mirror_guard::open_read_only(path)?.read_transaction(schema)
}

/// Recognize the mixed MiniMax runtime database and its SQLite sidecars
/// before raw copying, including renamed stores with the native table markers.
/// An error means a changed, damaged or ambiguous candidate needs retry.
pub fn is_mcode_container(path: &Path) -> Result<bool> {
    mirror_guard::classify(
        path,
        "mcode",
        |owner| owner.ends_with("v2/sqlite/runtime-state.sqlite"),
        MARKERS,
        4,
    )
}

pub(super) struct SessionMeta {
    pub(super) history_relative_dir: Option<PathBuf>,
    agent_name: Option<String>,
    parent_session_id: Option<String>,
    title: Option<String>,
    workspace: Option<PathBuf>,
    session_kind: String,
    archived: bool,
    visibility: String,
    created: Option<i64>,
    updated: i64,
    usage: HashMap<String, Option<TurnUsage>>,
}

struct TurnUsage {
    model: Option<String>,
    counts: Value,
}

impl SessionMeta {
    pub(super) fn is_hidden(&self) -> bool {
        self.visibility != "visible"
    }

    pub(super) fn is_subagent(&self) -> bool {
        self.parent_session_id.is_some()
    }

    pub(super) fn apply(&self, conv: &mut NormalizedConversation) {
        if let Some(title) = &self.title {
            conv.title = Some(title.clone());
        }
        if let Some(workspace) = &self.workspace {
            conv.workspace = Some(workspace.clone());
        }
        conv.started_at = self.created.into_iter().chain(conv.started_at).min();
        conv.ended_at = Some(self.updated.max(conv.ended_at.unwrap_or(self.updated)));
        for (name, value) in [
            ("agent_name", self.agent_name.as_ref()),
            ("parent_session_id", self.parent_session_id.as_ref()),
        ] {
            if let Some(value) = value {
                conv.metadata[name] = json!(value);
            }
        }
        conv.metadata["session_kind"] = json!(self.session_kind);
        conv.metadata["archived"] = json!(self.archived);
        conv.metadata["visibility"] = json!(self.visibility);

        // A turn may issue multiple LLM calls. Only a one-to-one mapping can
        // safely repair missing usage. The JSONL message always wins.
        let mut slots = HashMap::new();
        for (idx, message) in conv
            .messages
            .iter()
            .enumerate()
            .filter(|(_, msg)| msg.role == "assistant")
        {
            if let Some(turn) = message.extra["turn_id"].as_str() {
                slots
                    .entry(turn.to_owned())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(idx));
            }
        }
        for (turn, slot) in slots {
            let (Some(idx), Some(Some(usage))) = (slot, self.usage.get(&turn)) else {
                continue;
            };
            let message = &mut conv.messages[idx];
            let native = &mut message.extra["message"];
            if let (Some(model), Some(expected)) =
                (native["model"].as_str(), usage.model.as_deref())
                && model != expected
            {
                continue;
            }
            if native["usage"].is_null() {
                native["usage"] = usage.counts.clone();
            }
            if native["model"].is_null()
                && let Some(model) = &usage.model
            {
                native["model"] = json!(model);
                message.author.get_or_insert_with(|| model.clone());
            }
        }
    }
}

fn nonempty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.trim().is_empty())
}

pub(super) fn read_sessions(path: &Path) -> Result<HashMap<String, SessionMeta>> {
    let db = mirror_guard::open_read_only(path)?;
    db.read_transaction(|db| {
        ensure!(schema(db)?, "unrecognized MiniMax runtime schema");
        // The producer reads columnar version 3. Legacy/default columns can
        // still report visible before visibility and parentage have migrated.
        let mut sessions: HashMap<_, _> = db
            .query_map_collect(
                "SELECT session_id, history_relative_dir, agent_name, parent_session_id, title,
                workspace_dir, project_workspace_dir, session_kind, archived, visibility,
                created_at_ms, updated_at_ms FROM local_runtime_sessions WHERE columnar_version = 3",
                &[],
                |r| {
                    Ok((
                        r.get_typed::<String>(0)?,
                        SessionMeta {
                            history_relative_dir: nonempty(r.get_typed(1)?).map(PathBuf::from),
                            agent_name: nonempty(r.get_typed(2)?),
                            parent_session_id: nonempty(r.get_typed(3)?),
                            title: nonempty(r.get_typed(4)?),
                            workspace: nonempty(r.get_typed(5)?)
                                .or(nonempty(r.get_typed(6)?))
                                .map(PathBuf::from),
                            session_kind: r.get_typed(7)?,
                            archived: r.get_typed::<i64>(8)? != 0,
                            visibility: r.get_typed(9)?,
                            created: r.get_typed(10)?,
                            updated: r.get_typed(11)?,
                            usage: HashMap::new(),
                        },
                    ))
                },
            )?
            .into_iter()
            .collect();
        let rows = db.query_map_collect(
            "SELECT session_id, turn_id, model, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, reasoning_tokens, cost_usd FROM local_runtime_token_usage
                WHERE turn_id IS NOT NULL",
            &[],
            |r| {
                // A damaged optional usage row may disqualify this turn.
                // Keep the canonical transcript and other sessions readable.
                let usage = decode_usage(r).ok();
                Ok((r.get_typed::<String>(0)?, r.get_typed::<String>(1)?, usage))
            },
        )?;
        for (id, turn, usage) in rows {
            if !turn.trim().is_empty()
                && let Some(session) = sessions.get_mut(&id)
            {
                session
                    .usage
                    .entry(turn)
                    .and_modify(|slot| *slot = None)
                    .or_insert(usage);
            }
        }
        Ok(sessions)
    })
    .with_context(|| format!("read MiniMax session metadata from {}", path.display()))
}

fn decode_usage(r: &frankensqlite::Row) -> Result<TurnUsage> {
    let count = |idx| -> Result<i64> {
        let value: i64 = r.get_typed(idx)?;
        ensure!(value >= 0, "negative MiniMax token count");
        Ok(value)
    };
    Ok(TurnUsage {
        model: nonempty(r.get_typed(2)?),
        counts: json!({
            "input": count(3)?, "output": count(4)?,
            "cacheRead": count(5)?, "cacheWrite": count(6)?,
            "reasoning": count(7)?, "cost": r.get_typed::<Option<f64>>(8)?,
        }),
    })
}
