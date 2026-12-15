//! Located, bounded reconstruction of an explicitly selected Pi-family archive.
//!
//! The ordinary scanners and this entry point share `Session` and `WireTree`.
//! Origins are caller positions, never native ids or fields recovered from raw
//! `extra` metadata. Tracing records direct context suppliers, not a copy of
//! every ancestor chain for every message.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use serde_json::Value;

use super::{Session, WireEntry, WireTree, session_state};
use crate::types::NormalizedConversation;

/// A parsed document with its original positions in the selected source.
pub(crate) struct LocatedRecord {
    pub value: Value,
    /// One-based physical line. Recovered documents may share a line.
    pub line: usize,
    /// Zero-based parsed-record position, including session headers.
    pub ordinal: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub primary: usize,
    /// Unique original ordinals, in source order, excluding `primary`.
    pub supporting: Vec<usize>,
}

pub(crate) struct Output {
    /// Includes session metadata even when the source has no messages.
    pub conversation: NormalizedConversation,
    /// One origin per conversation message, in the same order.
    pub origins: Vec<Origin>,
    /// Original ordinal of a missing-parent or cycle witness, when present.
    pub integrity_source: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    ProvenanceLinks,
    InvalidLocation,
    InvalidRecord,
}

impl fmt::Display for Limit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ProvenanceLinks => "Pi-family reconstruction exceeds its provenance link limit",
            Self::InvalidLocation => "Pi-family reconstruction has invalid source positions",
            Self::InvalidRecord => "Pi-family reconstruction has an invalid record or profile",
        })
    }
}

impl std::error::Error for Limit {}

/// Reconstruct one immutable Pi or OMP archive without consulting the disk.
///
/// The caller bounds retained records/bytes and validates native coverage.
/// This function validates trusted locations and bounds supporting-source
/// links. Any error discards the private reconstruction before delivery.
pub(crate) fn parse(
    records: impl IntoIterator<Item = LocatedRecord>,
    agent_slug: &str,
    max_provenance_links: usize,
) -> Result<Output, Limit> {
    if !matches!(agent_slug, "pi_agent" | "omp") {
        return Err(Limit::InvalidRecord);
    }
    let mut session = Session::new(agent_slug, false, Some(Trace::new(max_provenance_links)));
    let mut previous: Option<(usize, usize)> = None;
    for record in records {
        if record.line == 0
            || previous
                .is_some_and(|(line, ordinal)| record.line < line || record.ordinal <= ordinal)
        {
            return Err(Limit::InvalidLocation);
        }
        if !record.value.is_object() {
            return Err(Limit::InvalidRecord);
        }
        previous = Some((record.line, record.ordinal));
        session.push(record);
    }
    session.finish(PathBuf::new(), None)
}

#[derive(Clone, Copy, Default)]
pub(super) struct ModelSources {
    pub provider: Option<usize>,
    pub model: Option<usize>,
}

/// Allocated only by explicit import. Scanner calls carry `None` instead.
pub(super) struct Trace {
    max_links: usize,
    links: usize,
    header: Option<usize>,
    timestamp_header: Option<usize>,
    title: Option<usize>,
    name: Option<usize>,
    workspace: Option<usize>,
    labels: HashMap<String, usize>,
    ordinals: Vec<usize>,
    pub selection: Option<usize>,
    pub leaf: Option<usize>,
    pub integrity: Option<usize>,
    pub edits: HashMap<usize, usize>,
    pub models: Vec<ModelSources>,
    origins: Vec<Origin>,
}

impl Trace {
    fn new(max_links: usize) -> Self {
        Self {
            max_links,
            links: 0,
            header: None,
            timestamp_header: None,
            title: None,
            name: None,
            workspace: None,
            labels: HashMap::new(),
            ordinals: Vec::new(),
            selection: None,
            leaf: None,
            integrity: None,
            edits: HashMap::new(),
            models: Vec::new(),
            origins: Vec::new(),
        }
    }

    pub(super) fn record(&mut self, record: &LocatedRecord, agent_slug: &str) {
        let value = &record.value;
        match value["type"].as_str() {
            Some("session") => {
                self.header = Some(record.ordinal);
                // A later header without a timestamp leaves the old timestamp
                // intact in the shared parser. Preserve that separate source.
                if value.get("timestamp").is_some() {
                    self.timestamp_header = Some(record.ordinal);
                }
            }
            Some("title") if value["title"].as_str().is_some_and(|text| !text.is_empty()) => {
                self.title = Some(record.ordinal);
            }
            Some("session_info") => self.name = Some(record.ordinal),
            Some("label") => {
                if let Some(target) = value["targetId"].as_str() {
                    // A later empty label removes an earlier one. The removal
                    // is still a source of the final message annotation.
                    self.labels.insert(target.to_owned(), record.ordinal);
                }
            }
            _ => {}
        }
        if agent_slug == "pi_agent" && session_state::is_binding_entry(value) {
            self.workspace = Some(record.ordinal);
        }
    }

    pub(super) fn tree(&mut self, entries: &[WireEntry]) {
        self.ordinals = entries.iter().map(|entry| entry.file_index).collect();
        self.models.resize(entries.len(), ModelSources::default());
    }

    pub(super) fn root_models(&self, provider: bool, model: bool) -> ModelSources {
        ModelSources {
            provider: provider.then_some(self.header).flatten(),
            model: model.then_some(self.header).flatten(),
        }
    }

    pub(super) fn message(
        &mut self,
        index: usize,
        entry: &WireEntry,
        tree: &WireTree,
        assistant: bool,
    ) -> Result<(), Limit> {
        let primary = entry.file_index;
        let mut supporting = Vec::new();
        let mut add = |origin: Option<usize>| -> Result<(), Limit> {
            let Some(origin) = origin.filter(|origin| *origin != primary) else {
                return Ok(());
            };
            if let Err(position) = supporting.binary_search(&origin) {
                if self.links == self.max_links {
                    return Err(Limit::ProvenanceLinks);
                }
                self.links += 1;
                supporting.insert(position, origin);
            }
            Ok(())
        };
        for origin in [
            self.header,
            self.timestamp_header,
            self.title,
            self.name,
            self.workspace,
            self.selection,
            self.leaf,
            self.integrity,
            entry.parent.map(|parent| self.ordinals[parent]),
            entry
                .id
                .as_ref()
                .and_then(|id| self.labels.get(id).copied()),
            self.edits.get(&index).copied(),
        ] {
            add(origin)?;
        }
        if tree.on_active_branch[index] {
            add(tree.context_compaction.map(|index| self.ordinals[index]))?;
        }
        if assistant {
            if entry
                .value
                .pointer("/message/model")
                .and_then(Value::as_str)
                .is_none()
            {
                add(self.models[index].model)?;
            }
            if entry
                .value
                .pointer("/message/provider")
                .and_then(Value::as_str)
                .is_none()
            {
                add(self.models[index].provider)?;
            }
        }
        self.origins.push(Origin {
            primary,
            supporting,
        });
        Ok(())
    }

    pub(super) fn finish(self) -> Vec<Origin> {
        self.origins
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn records(values: &[Value]) -> impl Iterator<Item = LocatedRecord> + '_ {
        values
            .iter()
            .enumerate()
            .map(|(ordinal, value)| LocatedRecord {
                value: value.clone(),
                line: ordinal + 1,
                ordinal,
            })
    }

    fn ordinal(output: &Output, content: &str) -> usize {
        output
            .conversation
            .messages
            .iter()
            .position(|message| message.content == content)
            .expect("expected archive message")
    }

    fn assert_scanner_parity(values: &[Value], slug: &str, output: &Output) {
        let scanned = super::super::parse_session_batches_with_options(
            values.iter().map(|value| Ok([value.clone()])),
            PathBuf::new(),
            None,
            slug,
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::to_value(scanned).unwrap(),
            serde_json::to_value(&output.conversation).unwrap()
        );
    }

    #[test]
    fn physical_lines_and_original_record_indices_remain_distinct() {
        let values = [
            (4, 0, json!({"type":"session","id":"legacy"})),
            (
                10,
                1,
                json!({"type":"message","message":{"role":"user","content":"old"}}),
            ),
            (
                10,
                7,
                json!({"type":"message","message":{"role":"user","content":"kept"}}),
            ),
            (
                20,
                8,
                json!({"type":"compaction","firstKeptEntryIndex":7,"summary":"checkpoint"}),
            ),
            (
                21,
                9,
                json!({"type":"message","message":{"role":"user","content":"after"}}),
            ),
        ];
        let output = parse(
            values
                .into_iter()
                .map(|(line, ordinal, value)| LocatedRecord {
                    value,
                    line,
                    ordinal,
                }),
            "pi_agent",
            100,
        )
        .unwrap();
        assert_eq!(
            output
                .origins
                .iter()
                .map(|origin| origin.primary)
                .collect::<Vec<_>>(),
            [1, 7, 8, 9]
        );
        let messages = &output.conversation.messages;
        assert_eq!(messages[0].extra["cass"]["source_line"], 10);
        assert_eq!(messages[1].extra["cass"]["source_line"], 10);
        assert_eq!(messages[0].extra["cass"]["in_active_context"], false);
        assert_eq!(messages[1].extra["cass"]["in_active_context"], true);
        assert!(output.origins[1].supporting.contains(&8));
    }

    #[test]
    fn branch_model_labels_and_workspace_keep_their_direct_suppliers() {
        let values = [
            json!({"type":"session","version":3,"id":"session","cwd":"/old","leafId":"next"}),
            json!({"type":"message","id":"root","message":{"role":"user","content":"question"}}),
            json!({"type":"model_change","id":"model-a","parentId":"root","provider":"alpha","modelId":"a"}),
            json!({"type":"message","id":"answer-a","parentId":"model-a","message":{"role":"assistant","content":"answer A"}}),
            json!({"type":"model_change","id":"model-b","parentId":"root","provider":"beta","modelId":"b"}),
            json!({"type":"message","id":"answer-b","parentId":"model-b","message":{"role":"assistant","content":"answer B"}}),
            json!({"type":"message","id":"next","parentId":"answer-a","message":{"role":"user","content":"next"}}),
            json!({"type":"label","targetId":"answer-a","label":"retained"}),
            json!({"type":"custom","id":"workdir","parentId":"answer-b","customType":"pi.session.workdir.v1","data":{"originalCwd":"/old","previousCwd":"/old","cwd":"/new"}}),
        ];
        let output = parse(records(&values), "pi_agent", 100).unwrap();
        assert_scanner_parity(&values, "pi_agent", &output);
        let a = ordinal(&output, "answer A");
        let b = ordinal(&output, "answer B");
        assert_eq!(output.conversation.messages[a].author.as_deref(), Some("a"));
        assert_eq!(output.conversation.messages[b].author.as_deref(), Some("b"));
        assert_eq!(output.conversation.workspace, Some(PathBuf::from("/new")));
        assert_eq!(output.origins[a].primary, 3);
        assert_eq!(output.origins[a].supporting, [0, 2, 6, 7, 8]);
        assert_eq!(output.origins[b].primary, 5);
        assert_eq!(output.origins[b].supporting, [0, 4, 6, 8]);
    }

    #[test]
    fn forward_parents_and_duplicate_ids_keep_each_original_message() {
        let values = [
            json!({"type":"session","id":"session","provider":"header","modelId":"initial","leafId":"tail"}),
            json!({"type":"message","id":"answer","parentId":"selection","message":{"role":"assistant","content":"early answer"}}),
            json!({"type":"model_change","id":"selection","provider":"old","modelId":"old-model"}),
            json!({"type":"message","id":"base","message":{"role":"user","content":"base"}}),
            json!({"type":"model_change","id":"selection","parentId":"base","provider":"selected","modelId":"selected-model"}),
            json!({"type":"message","id":"answer","parentId":"selection","message":{"role":"assistant","content":"late answer"}}),
            json!({"type":"message","id":"tail","parentId":"answer","message":{"role":"user","content":"next"}}),
        ];
        let output = parse(records(&values), "pi_agent", 100).unwrap();
        assert_scanner_parity(&values, "pi_agent", &output);
        assert_eq!(output.conversation.metadata["tree"]["integrity"], "ok");
        assert!(output.integrity_source.is_none());
        assert_eq!(
            output
                .origins
                .iter()
                .map(|origin| origin.primary)
                .collect::<Vec<_>>(),
            [1, 3, 5, 6],
            "native duplicate IDs must not collapse original archive messages"
        );
        for (content, primary, active) in [("early answer", 1, false), ("late answer", 5, true)] {
            let index = ordinal(&output, content);
            let message = &output.conversation.messages[index];
            assert_eq!(message.author.as_deref(), Some("selected-model"));
            assert_eq!(message.extra["cass"]["provider"], "selected");
            assert_eq!(message.extra["cass"]["on_active_branch"], active);
            assert_eq!(output.origins[index].primary, primary);
            assert_eq!(output.origins[index].supporting, [0, 4, 6]);
        }
    }

    #[test]
    fn late_omp_usage_selection_retains_the_selecting_record() {
        let base = [
            json!({"type":"session","id":"omp"}),
            json!({"type":"message","id":"a","message":{"role":"user","content":"branch A"}}),
            json!({"type":"message","id":"b","message":{"role":"user","content":"branch B"}}),
        ];
        for (selection, source, selected) in [
            (json!("a"), "entry_active_leaf_id", Some(1)),
            (Value::Null, "entry_root", None),
            (json!("missing"), "last_self_selected_entry", Some(2)),
        ] {
            let mut values = base.to_vec();
            values.push(json!({"type":"model_usage","id":"usage","parentId":"b","activeLeafId":selection,"purpose":"discarded","provider":"native","model":"billing","usage":{"input":1}}));
            let output = parse(records(&values), "omp", 100).unwrap();
            assert_scanner_parity(&values, "omp", &output);
            assert_eq!(
                output.conversation.metadata["tree"]["active_leaf_source"],
                source
            );
            for origin in &output.origins[..2] {
                assert!(origin.supporting.contains(&3));
                if let Some(selected) = selected.filter(|selected| *selected != origin.primary) {
                    assert!(origin.supporting.contains(&selected));
                }
            }
        }
    }

    #[test]
    fn applied_context_controls_are_traced_and_the_link_bound_is_exact() {
        let values = [
            json!({"type":"session","id":"edited"}),
            json!({"type":"message","id":"old","message":{"role":"user","content":"old"}}),
            json!({"type":"message","id":"kept","parentId":"old","message":{"role":"user","content":"kept"}}),
            json!({"type":"compaction","id":"compact","parentId":"kept","firstKeptEntryId":"kept","summary":"checkpoint"}),
            json!({"type":"message","id":"answer","parentId":"compact","message":{"role":"assistant","content":"answer"}}),
            json!({"type":"context_edit","id":"edit","parentId":"answer","targetId":"kept","replacement":null}),
            json!({"type":"label","targetId":"answer","label":null}),
        ];
        let output = parse(records(&values), "pi_agent", 100).unwrap();
        assert_scanner_parity(&values, "pi_agent", &output);
        let kept = ordinal(&output, "kept");
        assert_eq!(
            output.conversation.messages[kept].extra["cass"]["context_edit"],
            "omitted"
        );
        assert!(output.origins[kept].supporting.contains(&3));
        assert!(output.origins[kept].supporting.contains(&5));
        assert!(
            output.origins[ordinal(&output, "answer")]
                .supporting
                .contains(&6)
        );
        let links = output
            .origins
            .iter()
            .map(|origin| origin.supporting.len())
            .sum::<usize>();
        assert!(links > 0);
        assert_eq!(
            parse(records(&values), "pi_agent", links).unwrap().origins,
            output.origins
        );
        assert!(matches!(
            parse(records(&values), "pi_agent", links - 1),
            Err(Limit::ProvenanceLinks)
        ));
        for origin in &output.origins {
            assert!(!origin.supporting.contains(&origin.primary));
            assert!(origin.supporting.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    #[test]
    fn header_only_metadata_survives_and_corrupt_locations_are_rejected() {
        let header =
            json!({"type":"session","id":"empty","cwd":"/work","title":"Header only","leafId":""});
        let output = parse(records(&[header]), "pi_agent", 0).unwrap();
        assert!(output.conversation.messages.is_empty());
        assert!(output.origins.is_empty());
        assert!(output.integrity_source.is_none());
        assert_eq!(output.conversation.metadata["session_id"], "empty");
        assert_eq!(output.conversation.title.as_deref(), Some("Header only"));
        assert_eq!(output.conversation.workspace, Some(PathBuf::from("/work")));

        let broken = parse(
            [
                LocatedRecord {
                    value: json!({"type":"session","id":"broken"}),
                    line: 4,
                    ordinal: 7,
                },
                LocatedRecord {
                    value: json!({"type":"message","id":"orphan","parentId":"missing","message":{"role":"user","content":"retained"}}),
                    line: 10,
                    ordinal: 23,
                },
            ],
            "pi_agent",
            100,
        )
        .unwrap();
        assert_eq!(broken.integrity_source, Some(23));
        assert_eq!(
            broken.conversation.metadata["tree"]["integrity"],
            "missing_parent"
        );

        let cycle = [
            json!({"type":"message","id":"a","parentId":"b","message":{"role":"user","content":"cycle A"}}),
            json!({"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":"cycle B"}}),
        ];
        let cycle_records = || {
            cycle
                .iter()
                .enumerate()
                .map(|(index, value)| LocatedRecord {
                    value: value.clone(),
                    line: 12,
                    ordinal: 11 + 6 * index,
                })
        };
        let cyclic = parse(cycle_records(), "pi_agent", 100).unwrap();
        assert_eq!(cyclic.integrity_source, Some(11));
        assert_eq!(cyclic.conversation.metadata["tree"]["integrity"], "cycle");
        assert_eq!(cyclic.origins[0].primary, 11);
        assert_eq!(cyclic.origins[1].primary, 17);
        assert!(cyclic.origins[1].supporting.contains(&11));
        let mut scanner = Session::new("pi_agent", false, None);
        for record in cycle_records() {
            scanner.push(record);
        }
        let scanned = scanner.finish(PathBuf::new(), None).unwrap();
        assert!(scanned.integrity_source.is_none());
        assert!(scanned.origins.is_empty());
        assert_eq!(
            serde_json::to_value(&scanned.conversation).unwrap(),
            serde_json::to_value(&cyclic.conversation).unwrap(),
            "tracing must not change scanner fallback semantics"
        );

        for positions in [[(1, 0), (1, 0)], [(2, 0), (1, 1)], [(0, 0), (1, 1)]] {
            assert!(matches!(
                parse(
                    positions.into_iter().map(|(line, ordinal)| LocatedRecord {
                        value: json!({"type":"session"}),
                        line,
                        ordinal
                    }),
                    "pi_agent",
                    100
                ),
                Err(Limit::InvalidLocation)
            ));
        }
        assert!(matches!(
            parse(records(&[Value::Null]), "pi_agent", 0),
            Err(Limit::InvalidRecord)
        ));
        assert!(matches!(
            parse([], "prime_agent", 0),
            Err(Limit::InvalidRecord)
        ));
    }
}
