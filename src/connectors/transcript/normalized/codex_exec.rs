//! Loss-aware normalization of captured Codex exec stdout.
//!
//! Wire contract: openai/codex@7c52dddf6dd18fe3e7f55c90ec95e436fe183c51,
//! codex-rs/exec/src/{exec_events,event_processor_with_jsonl_output}.rs.
//! Progress is observed without publishing provisional text. Completed items
//! are projected at their completion row, so source replay keys never move.

mod items;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::NormalizedGapKind;
use super::project::{Projection, ProjectionLimit};
use crate::connectors::codex::project_completed_exec_item;
use crate::types::NormalizedMessage;

const MAX_LABEL_BYTES: usize = 4096;
const MAX_ITEMS_PER_TURN: usize = 16_384;

struct ItemState {
    kind: String,
    complete: bool,
}

pub(super) struct Projector {
    max_sessions: usize,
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
    pub const fn new(max_sessions: usize) -> Self {
        Self {
            max_sessions,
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
        self.items.values().any(|item| !item.complete)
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
        self.last_error = None;
        out.metadata = json!({"native_event":"thread.started", "thread_id":id});
    }

    fn require_turn(&mut self, out: &mut Projection) {
        if !self.turn_open {
            out.invalid("Codex item has no active turn.started record");
            self.turn_open = true;
            self.terminal = false;
            self.items.clear();
            self.last_error = None;
        }
    }

    fn item(&mut self, raw: &Value, event: &str, budget: usize, out: &mut Projection) {
        self.require_turn(out);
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
            if self.items.len() >= MAX_ITEMS_PER_TURN {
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
                },
            );
        }
        let Some(needed) = items::validate(item, complete, out) else {
            return;
        };
        if !complete {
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
        self.items.get_mut(id).expect("item was admitted").complete = true;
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

    pub fn project(&mut self, raw: &Value, budget: usize) -> Projection {
        let mut out = Projection::new(self.current.clone());
        let Some(event) = label(raw, "type") else {
            out.invalid("Codex exec records require a bounded nonblank type");
            return out;
        };
        if event == "thread.started" {
            self.start_thread(raw, &mut out);
            return out;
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
            return out;
        }
        if !self.reserve(&mut out) {
            return out;
        }
        if !self.initialized {
            out.invalid("Codex exec event has no admitted thread.started header");
        }
        self.observed = true;
        out.metadata = json!({"native_event":event});
        match event {
            "turn.started" => {
                if self.turn_open || self.pending_items() {
                    out.gap(
                        NormalizedGapKind::IncompleteCapture,
                        "Codex started a new turn before the preceding turn completed",
                    );
                }
                self.items.clear();
                self.last_error = None;
                self.turn_open = true;
                self.terminal = false;
                out.metadata["turn_status"] = "in_progress".into();
            }
            "item.started" | "item.updated" | "item.completed" => {
                self.item(raw, event, budget, &mut out);
            }
            "turn.completed" => {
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
                    budget,
                    &mut out,
                );
                // An unrecoverable stream error may be the final native record;
                // a following turn.failed remains an observation, not a duplicate message.
                self.close_turn(&mut out);
                out.metadata["terminal"] = true.into();
                out.metadata["turn_status"] = "failed".into();
            }
            _ => unreachable!("known Codex event"),
        }
        out
    }
}
