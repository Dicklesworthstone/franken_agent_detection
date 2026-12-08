//! Reconstruct membership of displayed turns, while retaining the searchable archive.
//! openai/codex@cf3c50ff app-server-protocol/src/protocol/thread_history.rs finishes
//! the current turn and drops the last N surviving turns on ThreadRolledBack.
//! This is display history; model-context compaction has a separate reducer.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::is_injected_context_message;
use crate::types::NormalizedMessage;

enum Control {
    Start(String),
    Complete(String),
    Abort(Option<String>),
    Compacted,
    Rollback(u32),
    Session(String),
}

/// Positions are in the private message array before prompt-pair filtering.
/// Controls that produce no messages still matter (including empty turns).
#[derive(Default)]
pub(super) struct Rollbacks {
    controls: Vec<(usize, Control)>,
    rollbacks: usize,
}

impl Rollbacks {
    pub(super) fn observe(&mut self, record: &Value, index: usize) -> bool {
        let payload = &record["payload"];
        let id = || {
            payload["turn_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        };
        let (control, rollback) = match (record["type"].as_str(), payload["type"].as_str()) {
            (Some("session_meta"), _) => {
                let Some(id) = payload["id"].as_str() else {
                    return false;
                };
                (Control::Session(id.to_owned()), false)
            }
            (Some("compacted"), _) => (Control::Compacted, false),
            (Some("event_msg"), Some("task_started" | "turn_started")) => {
                let Some(id) = id() else { return false };
                (Control::Start(id), false)
            }
            (Some("event_msg"), Some("task_complete" | "turn_complete")) => {
                let Some(id) = id() else { return false };
                (Control::Complete(id), false)
            }
            (Some("event_msg"), Some("turn_aborted")) => (Control::Abort(id()), false),
            (Some("event_msg"), Some("thread_rolled_back")) => {
                let Some(count) = payload["num_turns"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                else {
                    return false;
                };
                self.rollbacks += 1;
                (Control::Rollback(count), true)
            }
            _ => return false,
        };
        self.controls.push((index, control));
        rollback
    }

    pub(super) fn annotate(
        self,
        messages: &mut [NormalizedMessage],
        prompt_copies: &[usize],
    ) -> Option<Value> {
        if self.rollbacks == 0 {
            return None;
        }
        let mut replay = DisplayHistory::default();
        let mut owners = Vec::with_capacity(messages.len());
        let mut controls = self.controls.into_iter().peekable();
        let mut copies = prompt_copies.iter().copied().peekable();
        let mut generation = 0;
        for (index, message) in messages.iter().enumerate() {
            while controls.peek().is_some_and(|(at, _)| *at <= index) {
                if let Some((_, control)) = controls.next() {
                    generation += usize::from(replay.control(control));
                }
            }
            let is_copy = copies.next_if_eq(&index).is_some();
            // Native thread rollback operates on agent turns. Voice segments
            // live on a separate realtime timeline and never open a turn.
            let owner = if super::realtime::is_speech(message) {
                None
            } else {
                replay.owner(message, is_copy)
            };
            owners.push((owner, generation));
        }
        for (_, control) in controls {
            replay.control(control);
        }
        for (message, (owner, generation)) in messages.iter_mut().zip(owners) {
            if let Some(owner) = owner {
                message.extra["cass"]["rolled_back"] = Value::from(replay.turns[owner].removed);
            } else if super::realtime::is_speech(message) {
                message.extra["cass"]["rolled_back"] = Value::Bool(false);
            }
            message.extra["cass"]["rollback_generation"] = Value::from(generation);
        }
        Some(
            json!({"events": self.rollbacks, "removed_turns": replay.removed,
            "remaining_turns": replay.live.len()}),
        )
    }
}

#[derive(Default)]
struct DisplayHistory {
    turns: Vec<Turn>,
    live: Vec<usize>,
    current: Option<usize>,
    named: HashMap<String, usize>,
    removed: usize,
    session: Option<String>,
}

struct Turn {
    id: Option<String>,
    removed: bool,
    explicit: bool,
    has_rows: bool,
}

impl DisplayHistory {
    fn start(&mut self, id: Option<&str>, explicit: bool) -> usize {
        let n = self.turns.len();
        self.turns.push(Turn {
            id: id.map(str::to_owned),
            removed: false,
            explicit,
            has_rows: false,
        });
        if let Some(id) = id {
            self.named.insert(id.to_owned(), n);
        }
        self.current = Some(n);
        self.live.push(n);
        n
    }

    fn control(&mut self, control: Control) -> bool {
        match control {
            Control::Start(id) => {
                self.start(Some(&id), true);
            }
            Control::Complete(id) => {
                // An unmatched completion closes the current turn. A delayed
                // completion for an already finished turn leaves it open.
                if self
                    .named
                    .get(&id)
                    .is_none_or(|target| Some(*target) == self.current)
                {
                    self.current = None;
                }
            }
            Control::Abort(id) => {
                if self.current.is_some_and(|i| {
                    id.is_none()
                        || self.turns[i].id == id
                        || (!self.turns[i].explicit
                            && id.as_ref().is_none_or(|id| !self.named.contains_key(id)))
                }) {
                    self.current = None;
                }
            }
            Control::Compacted => {
                // The native display reducer counts even an implicit turn
                // containing only a compaction marker. The next actual prompt
                // stays in that turn if it still has no rows.
                if self.current.is_none() {
                    self.start(None, false);
                }
            }
            Control::Session(id) => {
                // A fork can contain the parent's events as a prefix. Keep
                // those turns on the stack but scope item attribution by thread.
                if self
                    .session
                    .replace(id.clone())
                    .is_some_and(|old| old != id)
                {
                    self.named.clear();
                }
            }
            Control::Rollback(count) => {
                self.current = None;
                let keep = self.live.len().saturating_sub(count as usize);
                for i in self.live.drain(keep..) {
                    self.turns[i].removed = true;
                    self.removed += 1;
                }
                return true;
            }
        }
        false
    }

    fn owner(&mut self, message: &NormalizedMessage, prompt_copy: bool) -> Option<usize> {
        if prompt_copy {
            return self.current;
        }
        let id = message
            .extra
            .pointer("/cass/turn_id")
            .and_then(Value::as_str);
        let prompt = message.role == "user" && !is_injected_context_message(&message.content);
        let named = id.and_then(|id| self.named.get(id)).copied();
        // Accounting-only rows may arrive long after the turn. They never
        // create an additional displayed turn.
        if message
            .extra
            .pointer("/cass/usage_only")
            .and_then(Value::as_bool)
            == Some(true)
        {
            return named;
        }
        let owner = if let Some(turn) = named
            && (self.current != named || !prompt || self.turns[turn].explicit)
        {
            turn
        } else if let Some(turn) = self.current
            && id.is_none_or(|id| self.turns[turn].id.as_deref() == Some(id))
            && (!prompt || self.turns[turn].explicit || !self.turns[turn].has_rows)
        {
            turn
        } else if !prompt && message.role != "assistant" && message.role != "tool" {
            // Session instructions and injected environment messages do not
            // start a displayed turn.
            return None;
        } else {
            self.start(id, false)
        };
        self.turns[owner].has_rows = true;
        Some(owner)
    }
}
