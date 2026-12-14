//! Loss-aware normalization of captured Codex exec stdout.
//!
//! Wire contract: openai/codex@7c52dddf6dd18fe3e7f55c90ec95e436fe183c51,
//! codex-rs/exec/src/{exec_events,event_processor_with_jsonl_output}.rs.
//! Completed items keep completion-record order and replay keys. Latest
//! progress snapshots are retained within explicit native-state budgets. If an
//! item never completes, its useful progress is delivered at a turn boundary
//! or EOF with the original snapshot's provenance and explicit coverage.

mod items;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::NormalizedGapKind;
use super::project::{Projection, ProjectionLimit, ProjectionOrigin};
use crate::connectors::codex::{project_completed_exec_item, project_exec_snapshot};
use crate::connectors::transcript::ImportedJsonRecord;
use crate::types::NormalizedMessage;

const MAX_LABEL_BYTES: usize = 4096;
#[derive(Clone, Serialize, Deserialize)]
struct PendingSnapshot {
    raw: Value,
    origin: ProjectionOrigin,
    bytes: usize,
    messages: usize,
}

#[derive(Clone, Serialize, Deserialize)]
struct ItemState {
    kind: String,
    complete: bool,
    pending: Option<PendingSnapshot>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Projector {
    max_sessions: usize,
    max_items: usize,
    max_bytes: usize,
    per_record: usize,
    pending_bytes: usize,
    sessions: BTreeSet<Option<String>>,
    current: Option<String>,
    initialized: bool,
    observed: bool,
    turn_open: bool,
    terminal: bool,
    items: BTreeMap<String, ItemState>,
    last_error: Option<String>,
}

fn label<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    raw.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty() && text.len() <= MAX_LABEL_BYTES)
}

impl Projector {
    pub const fn new(
        max_sessions: usize,
        max_items: usize,
        max_bytes: usize,
        per_record: usize,
    ) -> Self {
        Self {
            max_sessions,
            max_items,
            max_bytes,
            per_record,
            pending_bytes: 0,
            sessions: BTreeSet::new(),
            current: None,
            initialized: false,
            observed: false,
            turn_open: false,
            terminal: false,
            items: BTreeMap::new(),
            last_error: None,
        }
    }

    pub(super) fn validate_resume(
        &self,
        max_sessions: usize,
        max_items: usize,
        max_bytes: usize,
        per_record: usize,
    ) -> Result<()> {
        if (
            self.max_sessions,
            self.max_items,
            self.max_bytes,
            self.per_record,
        ) != (max_sessions, max_items, max_bytes, per_record)
        {
            bail!("normalized transcript continuation Codex limits changed");
        }
        Ok(())
    }

    fn reserve(&mut self, out: &mut Projection) -> bool {
        if !self.sessions.contains(&out.session_id) {
            if self.sessions.len() >= self.max_sessions {
                out.limit = Some(ProjectionLimit::Sessions);
                return false;
            }
            self.sessions.insert(out.session_id.clone());
        }
        true
    }

    fn pending_items(&self) -> bool {
        // Todo lists are replacement snapshots; the terminal turn finalizes
        // their latest state even when the producer emits no item.completed.
        self.items
            .values()
            .any(|item| !item.complete && item.kind != "todo_list")
    }

    fn unfinished(&self) -> bool {
        self.observed && (!self.terminal || self.turn_open || self.pending_items())
    }

    pub fn unfinished_capture(&self) -> Vec<(Option<String>, &'static str)> {
        if !self.observed {
            vec![(
                None,
                "Codex exec capture has no thread header or terminal turn",
            )]
        } else if self.unfinished() {
            vec![(
                self.current.clone(),
                "Codex exec capture has no matching terminal turn or item completion",
            )]
        } else {
            Vec::new()
        }
    }

    fn start_thread(&mut self, raw: &Value, out: &mut Projection) {
        let Some(id) = label(raw, "thread_id") else {
            out.invalid("Codex thread.started requires a bounded nonblank thread_id");
            // A malformed new header must not route later rows to the old thread.
            self.current = None;
            self.initialized = false;
            self.observed = true;
            self.turn_open = false;
            self.terminal = false;
            self.items.clear();
            self.pending_bytes = 0;
            self.last_error = None;
            out.session_id = None;
            return;
        };
        out.session_id = Some(id.to_owned());
        if !self.reserve(out) {
            return;
        }
        if self.unfinished() {
            out.gap(
                NormalizedGapKind::IncompleteCapture,
                "A new Codex capture began before the preceding capture completed",
            );
        }
        self.current = out.session_id.clone();
        self.initialized = true;
        self.observed = true;
        self.turn_open = false;
        self.terminal = false;
        self.items.clear();
        self.pending_bytes = 0;
        self.last_error = None;
        out.metadata = json!({"native_event":"thread.started", "thread_id":id});
    }

    fn require_turn(&mut self, out: &mut Projection) {
        if !self.turn_open {
            out.invalid("Codex item has no active turn.started record");
            self.turn_open = true;
            self.terminal = false;
            self.items.clear();
            self.pending_bytes = 0;
            self.last_error = None;
        }
    }

    fn item(
        &mut self,
        record: &ImportedJsonRecord,
        event: &str,
        budget: usize,
        out: &mut Projection,
    ) {
        self.require_turn(out);
        let raw = &record.value;
        let item = &raw["item"];
        let Some(id) = label(item, "id") else {
            out.invalid("Codex item requires a bounded nonblank id");
            return;
        };
        let Some(kind) = label(item, "type") else {
            out.invalid("Codex item requires a bounded nonblank type");
            return;
        };
        let complete = event == "item.completed";
        out.metadata["item_id"] = id.into();
        out.metadata["item_type"] = kind.into();
        out.metadata["completed"] = complete.into();
        if let Some(previous) = self.items.get(id) {
            if previous.kind != kind {
                out.invalid("Codex item identity changed its native type within one turn");
                return;
            }
            if previous.complete {
                out.invalid("Codex item was repeated after its completion");
                out.metadata["duplicate"] = true.into();
                return;
            }
            if event == "item.started" {
                out.invalid("Codex item started more than once within one turn");
            }
        } else {
            if self.items.len() >= self.max_items {
                out.limit = Some(ProjectionLimit::Items);
                return;
            }
            if event == "item.updated" {
                out.invalid("Codex item update has no matching item start");
            }
            self.items.insert(
                id.to_owned(),
                ItemState {
                    kind: kind.to_owned(),
                    complete: false,
                    pending: None,
                },
            );
        }
        let Some(needed) = items::validate(item, complete, out) else {
            return;
        };
        if !complete {
            let needed = usize::from(needed > 0);
            if needed > budget {
                out.limit = Some(ProjectionLimit::Messages);
                return;
            }
            let previous_bytes = self.items[id]
                .pending
                .as_ref()
                .map_or(0, |pending| pending.bytes);
            let bytes = if needed == 0 {
                0
            } else {
                usize::try_from(record.id.span.end.saturating_sub(record.id.span.start))
                    .unwrap_or(usize::MAX)
            };
            let retained = self
                .pending_bytes
                .saturating_sub(previous_bytes)
                .saturating_add(bytes);
            if retained > self.max_bytes {
                out.limit = Some(ProjectionLimit::Bytes);
                return;
            }
            // Check retained source bytes before cloning. Empty replacement
            // snapshots clear earlier content; they never resurrect old text.
            self.items.get_mut(id).expect("item was admitted").pending =
                (needed > 0).then(|| PendingSnapshot {
                    raw: item.clone(),
                    origin: record.into(),
                    bytes,
                    messages: needed,
                });
            self.pending_bytes = retained;
            return;
        }
        if needed > budget {
            out.limit = Some(ProjectionLimit::Messages);
            return;
        }
        out.messages = project_completed_exec_item(item);
        // Validation predicts fan-out before the shared native projector allocates.
        // A future native change must not silently overrun the importer's budget.
        if out.messages.len() > budget {
            out.messages.clear();
            out.limit = Some(ProjectionLimit::Messages);
            return;
        }
        let state = self.items.get_mut(id).expect("item was admitted");
        state.complete = true;
        if let Some(pending) = state.pending.take() {
            self.pending_bytes = self.pending_bytes.saturating_sub(pending.bytes);
        }
    }

    fn close_turn(&mut self, out: &mut Projection) {
        if !self.turn_open && self.last_error.is_none() {
            out.invalid("Codex terminal turn has no matching turn.started record");
        }
        if self.pending_items() {
            out.gap(
                NormalizedGapKind::IncompleteCapture,
                "Codex turn terminated with unfinished items",
            );
        }
        self.turn_open = false;
        self.terminal = true;
        self.items.clear();
        self.pending_bytes = 0;
    }

    fn error(&mut self, raw: &Value, budget: usize, out: &mut Projection) {
        let text = raw.get("message").and_then(Value::as_str);
        let Some(text) = text.filter(|text| !text.trim().is_empty()) else {
            out.invalid("Codex execution failure requires a nonblank error message");
            return;
        };
        if self.last_error.as_deref() == Some(text) {
            return;
        }
        if budget == 0 {
            out.limit = Some(ProjectionLimit::Messages);
            return;
        }
        out.messages.push(NormalizedMessage {
            idx: 0,
            role: "system".into(),
            author: Some("error".into()),
            created_at: None,
            content: text.to_owned(),
            extra: json!({"cass":{"exec_error":true}}),
            snippets: Vec::new(),
            invocations: Vec::new(),
        });
        self.last_error = Some(text.to_owned());
    }

    fn take_pending(&mut self, mut budget: usize) -> Vec<Projection> {
        let mut snapshots: Vec<_> = self
            .items
            .values_mut()
            .filter_map(|item| item.pending.take())
            .collect();
        self.pending_bytes = 0;
        snapshots.sort_by_key(|snapshot| snapshot.origin.ordinal);
        let mut projections = Vec::new();
        for snapshot in snapshots {
            let mut out = Projection::new(self.current.clone());
            out.origin = Some(snapshot.origin);
            // Deferred groups belong to distinct original records. Check each
            // group's fan-out before projection and keep the accepted prefix.
            if snapshot.messages > budget || snapshot.messages > self.per_record {
                out.limit = Some(ProjectionLimit::Messages);
                projections.push(out);
                break;
            }
            out.messages = project_exec_snapshot(&snapshot.raw, false);
            if out.messages.len() > budget || out.messages.len() > self.per_record {
                out.messages.clear();
                out.limit = Some(ProjectionLimit::Messages);
                projections.push(out);
                break;
            }
            for message in &mut out.messages {
                message.extra["cass"]["exec_snapshot_complete"] = false.into();
            }
            budget -= out.messages.len();
            projections.push(out);
        }
        projections
    }

    pub fn finish(&mut self, budget: usize) -> Vec<Projection> {
        self.take_pending(budget)
    }

    pub fn project(&mut self, record: &ImportedJsonRecord, budget: usize) -> Vec<Projection> {
        let raw = &record.value;
        let mut out = Projection::new(self.current.clone());
        let Some(event) = label(raw, "type") else {
            out.invalid("Codex exec records require a bounded nonblank type");
            return vec![out];
        };
        if event == "thread.started" {
            let pending = self.take_pending(budget);
            self.start_thread(raw, &mut out);
            return std::iter::once(out).chain(pending).collect();
        }
        if !matches!(
            event,
            "turn.started"
                | "turn.completed"
                | "turn.failed"
                | "error"
                | "item.started"
                | "item.updated"
                | "item.completed"
        ) {
            out.unknown(
                "Unsupported Codex exec event; native rollout rows require a different profile",
            );
            return vec![out];
        }
        if !self.reserve(&mut out) {
            return vec![out];
        }
        if !self.initialized {
            out.invalid("Codex exec event has no admitted thread.started header");
        }
        self.observed = true;
        out.metadata = json!({"native_event":event});
        let mut pending = Vec::new();
        match event {
            "turn.started" => {
                if self.turn_open || self.pending_items() {
                    out.gap(
                        NormalizedGapKind::IncompleteCapture,
                        "Codex started a new turn before the preceding turn completed",
                    );
                }
                pending = self.take_pending(budget);
                self.items.clear();
                self.pending_bytes = 0;
                self.last_error = None;
                self.turn_open = true;
                self.terminal = false;
                out.metadata["turn_status"] = "in_progress".into();
            }
            "item.started" | "item.updated" | "item.completed" => {
                self.item(record, event, budget.min(self.per_record), &mut out);
            }
            "turn.completed" => {
                pending = self.take_pending(budget);
                self.close_turn(&mut out);
                out.metadata["terminal"] = true.into();
                out.metadata["turn_status"] = "completed".into();
                items::usage(&raw["usage"], &mut out);
            }
            "turn.failed" | "error" => {
                out.gap(
                    NormalizedGapKind::CaptureFailed,
                    "Codex exec reported an unrecoverable execution failure",
                );
                self.error(
                    if event == "turn.failed" {
                        &raw["error"]
                    } else {
                        raw
                    },
                    budget.min(self.per_record),
                    &mut out,
                );
                if out.limit.is_none() {
                    pending = self.take_pending(budget.saturating_sub(out.messages.len()));
                }
                // An unrecoverable stream error may be the final native record;
                // a following turn.failed remains an observation, not a duplicate message.
                self.close_turn(&mut out);
                out.metadata["terminal"] = true.into();
                out.metadata["turn_status"] = "failed".into();
            }
            _ => unreachable!("known Codex event"),
        }
        std::iter::once(out).chain(pending).collect()
    }
}
