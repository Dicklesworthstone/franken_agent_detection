//! Select the persisted SDK head without retaining event payloads in memory.
//!
//! The lineage and ACP streaming rules follow `OpenHands/software-agent-sdk`
//! b9b1aa1edded6d011d464b5d7fb108eac77a8686: `conversation/state.py`,
//! `conversation/event_store.py`, and `event/resume_transcript.py`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;

pub(super) struct History {
    /// Readable file indices, ordered from the selected root to the active leaf.
    pub(super) event_indices: Vec<usize>,
    /// Last ACP frame per call and message-delimited streaming segment.
    pub(super) acp_terminal_indices: HashSet<usize>,
    pub(super) active_leaf_id: Option<String>,
    /// Valid events outside the active branch, including non-tree artifacts.
    /// Unreadable filename-derived stand-ins do not contribute to this count.
    pub(super) archived_event_count: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Message,
    AcpToolCall,
    Artifact,
    Unreadable,
    Other,
}

struct Event {
    file_index: usize,
    id: Option<String>,
    parent_id: Option<String>,
    kind: Kind,
    tool_call_id: Option<String>,
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Native `EVENT_NAME_RE` accepts a 5+-digit ordinal and an 8+-character
/// hexadecimal/hyphen ID. The writer uses ASCII decimal ordinals. Restrict
/// recovery to that native shape: arbitrary legacy suffixes are not IDs.
fn filename_event_id(path: &Path) -> Option<&str> {
    let name = path
        .file_name()?
        .to_str()?
        .strip_prefix("event-")?
        .strip_suffix(".json")?;
    let (ordinal, id) = name.split_once('-')?;
    (ordinal.len() >= 5
        && ordinal.bytes().all(|byte| byte.is_ascii_digit())
        && id.len() >= 8
        && id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then_some(id)
}

#[allow(clippy::too_many_lines)]
pub(super) fn select(event_files: &[PathBuf], base_state: Option<&Value>) -> Result<History> {
    let mut events = Vec::new();
    for (file_index, path) in event_files.iter().enumerate() {
        // Only format failures receive a stand-in; actual source I/O errors
        // still abort this reconstruction so the caller can request a retry.
        let value = super::OpenHandsConnector::read_json_file(path)?;
        let kind = value
            .as_ref()
            .and_then(|value| value.get("kind"))
            .and_then(Value::as_str)
            .filter(|kind| !kind.is_empty());
        let Some((value, kind)) = value.as_ref().zip(kind) else {
            // The SDK indexes native filenames before reading their bodies.
            // A corrupt ancestor therefore keeps its ID and linear parent,
            // instead of making its child fall back onto a later sibling.
            if let Some(id) = filename_event_id(path) {
                events.push(Event {
                    file_index,
                    id: Some(id.to_owned()),
                    parent_id: None,
                    kind: Kind::Unreadable,
                    tool_call_id: None,
                });
            }
            continue;
        };
        // Unknown future event kinds still participate in ancestry. Their
        // payload is deliberately left to the projection pass to interpret.
        let kind = match kind {
            "MessageEvent" => Kind::Message,
            "ACPToolCallEvent" => Kind::AcpToolCall,
            "ConversationStateUpdateEvent" | "ConversationErrorEvent" => Kind::Artifact,
            _ => Kind::Other,
        };
        let id = nonempty_string(value.get("id"));
        if id.as_deref() == Some("__root__") {
            bail!(
                "OpenHands event {} uses the reserved root parent ID as its own ID",
                path.display()
            );
        }
        events.push(Event {
            file_index,
            id,
            parent_id: nonempty_string(value.get("parent_id")),
            kind,
            tool_call_id: if kind == Kind::AcpToolCall {
                nonempty_string(value.get("tool_call_id"))
            } else {
                None
            },
        });
    }

    let mut by_id = HashMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Some(id) = event.id.as_deref()
            && let Some(previous) = by_id.insert(id, index)
        {
            bail!(
                "duplicate OpenHands event ID {id:?} in {} and {}",
                event_files[events[previous].file_index].display(),
                event_files[event.file_index].display()
            );
        }
    }

    let requested_leaf = base_state
        .and_then(|state| state.get("leaf_event_id"))
        .and_then(Value::as_str);
    let head_is_empty = base_state
        .and_then(|state| state.get("head_is_empty"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last_real_event = || {
        events
            .iter()
            .rposition(|event| !matches!(event.kind, Kind::Artifact | Kind::Unreadable))
    };
    let leaf = match requested_leaf {
        // A missing saved head has lost its own parent information. The SDK
        // repairs it to the latest surviving real event, never an artifact.
        Some(id) => by_id.get(id).copied().or_else(last_real_event),
        None if head_is_empty => None,
        None => last_real_event(),
    };
    let active_leaf_id = leaf.and_then(|index| events[index].id.clone());

    let mut branch = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = leaf;
    while let Some(index) = cursor {
        let event = &events[index];
        if !visited.insert(index) {
            bail!(
                "cycle in OpenHands event tree at {} (event ID {:?})",
                event_files[event.file_index].display(),
                event.id
            );
        }
        branch.push(index);
        cursor = match event.parent_id.as_deref() {
            Some("__root__") => None,
            // Both legacy null parents and missing explicit parents bridge to
            // the preceding indexed event, including native unreadable
            // stand-ins. Malformed non-native files have no recoverable ID.
            parent => parent
                .and_then(|id| by_id.get(id).copied())
                .or_else(|| index.checked_sub(1)),
        };
    }
    branch.reverse();

    let mut acp_terminal_indices = HashSet::new();
    let mut current_calls = HashMap::new();
    for &index in &branch {
        let event = &events[index];
        match event.kind {
            // Every message is a boundary, even if its content is blank and
            // the projection will emit no normalized message for it.
            Kind::Message => current_calls.clear(),
            Kind::AcpToolCall => {
                if let Some(call_id) = event.tool_call_id.as_deref()
                    && let Some(previous) = current_calls.insert(call_id, event.file_index)
                {
                    acp_terminal_indices.remove(&previous);
                }
                // ID-less ACP events represent independent calls.
                acp_terminal_indices.insert(event.file_index);
            }
            Kind::Artifact | Kind::Unreadable | Kind::Other => {}
        }
    }

    let readable_events = events
        .iter()
        .filter(|event| event.kind != Kind::Unreadable)
        .count();
    let event_indices: Vec<_> = branch
        .into_iter()
        .filter_map(|index| {
            (events[index].kind != Kind::Unreadable).then_some(events[index].file_index)
        })
        .collect();
    Ok(History {
        archived_event_count: readable_events - event_indices.len(),
        event_indices,
        acp_terminal_indices,
        active_leaf_id,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::{filename_event_id, select};

    #[test]
    fn only_native_filenames_supply_recovery_ids() {
        for (name, id) in [
            ("event-00000-deadBEEF.json", "deadBEEF"),
            ("event-100000-12345678-ABCD.json", "12345678-ABCD"),
        ] {
            assert_eq!(filename_event_id(std::path::Path::new(name)), Some(id));
        }
        for name in [
            "event-0000-deadbeef.json",
            "event-00000-short.json",
            "event-00000-fixture.json",
            "event-00000-not-a-uuid.json",
            "event-00000-1234567.json",
            "event-00000-deadbeef.JSON",
            "event-0000x-deadbeef.json",
            "event-00000-deadbeeG.json",
        ] {
            assert_eq!(
                filename_event_id(std::path::Path::new(name)),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn acp_terminal_frames_are_selected_per_active_message_segment() {
        let temp = tempfile::tempdir().unwrap();
        let events = [
            json!({"id":"root", "kind":"MessageEvent", "parent_id":"__root__"}),
            json!({"id":"start", "kind":"ACPToolCallEvent", "tool_call_id":"exec_1"}),
            json!({"id":"interleaved", "kind":"ACPToolCallEvent", "tool_call_id":"exec_2"}),
            json!({"id":"done", "kind":"ACPToolCallEvent", "tool_call_id":"exec_1"}),
            // A blank message must still divide call IDs reused after resume.
            json!({"id":"boundary", "kind":"MessageEvent", "llm_message":{"content":[]}}),
            json!({"id":"reused", "kind":"ACPToolCallEvent", "tool_call_id":"exec_1"}),
            json!({"id":"no-call-id", "kind":"ACPToolCallEvent"}),
            json!({"id":"empty-call-id", "kind":"ACPToolCallEvent", "tool_call_id":""}),
            // This abandoned update must not supersede the active call result.
            json!({"id":"abandoned", "parent_id":"root", "kind":"ACPToolCallEvent", "tool_call_id":"exec_1"}),
        ];
        let paths: Vec<_> = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let path = temp.path().join(format!("event-{index:05}.json"));
                fs::write(&path, event.to_string()).unwrap();
                path
            })
            .collect();
        let history = select(&paths, Some(&json!({"leaf_event_id":"empty-call-id"}))).unwrap();
        assert_eq!(history.event_indices, (0..8).collect::<Vec<_>>());
        let mut terminal: Vec<_> = history.acp_terminal_indices.into_iter().collect();
        terminal.sort_unstable();
        assert_eq!(terminal, vec![2, 3, 5, 6, 7]);
        assert_eq!(history.active_leaf_id.as_deref(), Some("empty-call-id"));
        assert_eq!(history.archived_event_count, 1);
    }
}
