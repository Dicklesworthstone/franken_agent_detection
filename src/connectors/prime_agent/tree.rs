//! Archive projection for Prime's append-only, parent-linked session entries.
//!
//! The producer's model context uses the last entry's ancestry and the latest
//! compaction's `firstKeptEntryId`. Search keeps the other branches too. See
//! Prime's `session_store/view.rs` and `session_store/index.rs` at upstream
//! revision `35ca7fa9306b22c0d4c850a8c55c55edbd1fd618`.

use std::collections::HashMap;

use serde_json::Value;

use super::{PrimeEntry, active_branch_indices};

#[derive(Clone, Copy, Default)]
pub(super) struct ModelBinding<'a> {
    pub(super) model: Option<&'a str>,
    pub(super) provider: Option<&'a str>,
}

impl<'a> ModelBinding<'a> {
    fn with_entry(mut self, entry: &'a Value) -> Self {
        let (model, provider) = match entry.get("type").and_then(Value::as_str) {
            Some("model_change") => (entry.get("modelId"), entry.get("provider")),
            Some("message")
                if entry.pointer("/message/role").and_then(Value::as_str) == Some("assistant") =>
            {
                (
                    entry.pointer("/message/model"),
                    entry.pointer("/message/provider"),
                )
            }
            _ => (None, None),
        };
        let nonblank = |value: Option<&'a Value>| {
            value
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
        };
        let model = nonblank(model);
        let provider = nonblank(provider);
        // Partial older records must not combine a newly selected model with
        // a previous model's provider (or vice versa).
        if model.is_some() && model != self.model && provider.is_none() {
            self.provider = None;
        }
        if provider.is_some() && provider != self.provider && model.is_none() {
            self.model = None;
        }
        self.model = model.or(self.model);
        self.provider = provider.or(self.provider);
        self
    }
}

#[derive(Clone, Copy)]
enum Parent {
    Root,
    Entry(usize),
    Missing,
}

/// Each retained native entry is projected once, in file order. Shared
/// ancestors are not copied for every leaf, and a repeated ID keeps its latest
/// saved revision. Broken ancestry never borrows a sibling's model.
pub(super) struct ArchiveProjection<'a> {
    pub(super) active_branch: Vec<usize>,
    pub(super) membership_known: bool,
    pub(super) on_active_branch: Vec<bool>,
    pub(super) in_active_context: Vec<bool>,
    pub(super) retained: Vec<bool>,
    pub(super) duplicate_entry_count: usize,
    pub(super) models: Vec<ModelBinding<'a>>,
}

impl<'a> ArchiveProjection<'a> {
    pub(super) fn new(entries: &'a [PrimeEntry]) -> Self {
        let by_id: HashMap<_, _> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| entry.id.as_deref().map(|id| (id, index)))
            .collect();
        let retained: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                entry
                    .id
                    .as_deref()
                    .is_none_or(|id| by_id.get(id) == Some(&index))
            })
            .collect();
        let duplicate_entry_count = retained.iter().filter(|keep| !**keep).count();
        let parents: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| match entry.parent_id.as_deref() {
                Some(parent) => by_id
                    .get(parent)
                    .copied()
                    .map_or(Parent::Missing, Parent::Entry),
                None if by_id.is_empty() && index > 0 => Parent::Entry(index - 1),
                None => Parent::Root,
            })
            .collect();
        let active = active_branch_indices(entries);
        let membership_known = active.is_some();
        let active_branch = active.unwrap_or_default();
        let mut on_active_branch = vec![false; entries.len()];
        for &index in &active_branch {
            on_active_branch[index] = true;
        }
        let mut in_active_context = on_active_branch.clone();
        if let Some(position) = active_branch.iter().rposition(|&index| {
            entries[index].value.get("type").and_then(Value::as_str) == Some("compaction")
        }) {
            let compaction = active_branch[position];
            let first_kept = entries[compaction]
                .value
                .get("firstKeptEntryId")
                .and_then(Value::as_str);
            let mut keeping = false;
            for &index in &active_branch[..position] {
                keeping |= first_kept.is_some() && entries[index].id.as_deref() == first_kept;
                in_active_context[index] = keeping
                    && entries[index].value.get("type").and_then(Value::as_str)
                        != Some("compaction");
            }
        }
        Self {
            active_branch,
            membership_known,
            on_active_branch,
            in_active_context,
            retained,
            duplicate_entry_count,
            models: lineage_models(entries, &parents),
        }
    }
}

/// Memoized, iterative ancestry resolution. Deep histories and forward parent
/// references do not recurse or repeatedly walk the entire prefix. A cycle or
/// missing parent leaves only each affected entry's explicitly recorded model.
fn lineage_models<'a>(entries: &'a [PrimeEntry], parents: &[Parent]) -> Vec<ModelBinding<'a>> {
    let mut resolved: Vec<Option<(ModelBinding<'a>, bool)>> = vec![None; entries.len()];
    let mut visited = vec![0; entries.len()];
    for start in 0..entries.len() {
        if resolved[start].is_some() {
            continue;
        }
        let mut chain = Vec::new();
        let mut cursor = start;
        let (mut model, known) = loop {
            if let Some(state) = resolved[cursor] {
                break state;
            }
            if visited[cursor] == start + 1 {
                break (ModelBinding::default(), false);
            }
            visited[cursor] = start + 1;
            chain.push(cursor);
            match parents[cursor] {
                Parent::Entry(parent) => cursor = parent,
                Parent::Root => break (ModelBinding::default(), true),
                Parent::Missing => break (ModelBinding::default(), false),
            }
        };
        for index in chain.into_iter().rev() {
            model = if known {
                model
            } else {
                ModelBinding::default()
            }
            .with_entry(&entries[index].value);
            resolved[index] = Some((model, known));
        }
    }
    resolved
        .into_iter()
        .map(|state| state.unwrap_or_default().0)
        .collect()
}
