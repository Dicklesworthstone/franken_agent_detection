//! Explicit JSON files written by `OpenHands` V0's `save_trajectory_path`.
//! `OpenHands/OpenHands` 0.59.0 `core/main.py` serializes the controller's entire
//! history as one array. The output name is configured by the user.

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserializer;
use serde::de::{SeqAccess, Visitor};
use serde_json::Value;

use super::super::source_read::{BudgetReader, changed_source, json_read_error};
use super::super::utils::MAX_SCAN_FILE_BYTES;
use super::v0::Timeline;
use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, GroupSnapshot, NormalizedConversation,
    OpenHandsConnector, ScanContext, ScanRoot, SourceGroupHooks, dedupe_path_key,
    file_modified_since, path_is_excluded,
};

pub(super) struct Selection {
    root: ScanRoot,
    pub(super) source: DiscoveredSourceFile,
}

impl Selection {
    pub(super) fn check(&self, snapshot: &GroupSnapshot) -> Result<()> {
        let path = &self.source.source_path;
        if self.root.mirrored_source_path.is_some()
            && self.root.mirrored_file().as_ref() != Some(path)
        {
            return Err(changed_source(
                "OpenHands trajectory mirror changed during scanning; retry required",
            ));
        }
        snapshot.check()
    }

    pub(super) fn read(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceGroupHooks<'_>,
    ) -> Result<Option<(NormalizedConversation, GroupSnapshot)>> {
        let path = &self.source.source_path;
        let snapshot = GroupSnapshot::capture(vec![self.source.clone()])?;
        // Explicit exports can have arbitrary names. Offer the candidate
        // before decoding it, but only a validated trajectory can complete.
        if !hooks.should_scan(&snapshot.group) {
            self.check(&snapshot)?;
            return Ok(None);
        }
        ctx.tick();
        self.check(&snapshot)?;
        if self
            .source
            .size_bytes
            .is_some_and(|size| size > MAX_SCAN_FILE_BYTES)
        {
            return Ok(None);
        }
        let file = fs::File::open(path)
            .with_context(|| format!("read OpenHands trajectory {}", path.display()))?;
        let reader = BufReader::new(BudgetReader::new(file, MAX_SCAN_FILE_BYTES));
        let mut deserializer = serde_json::Deserializer::from_reader(reader);
        let parsed = (&mut deserializer)
            .deserialize_seq(Trajectory)
            .and_then(|timeline| {
                deserializer.end()?;
                Ok(timeline)
            });
        self.check(&snapshot)?;
        let timeline = match parsed {
            Ok(Some(timeline)) => timeline,
            Err(error) if error.is_io() => return Err(json_read_error(error)),
            _ => return Ok(None),
        };
        // V0's JSON array has no native conversation ID; the selected file
        // itself supplies identity, including for commonly reused filenames.
        Ok(timeline
            .conversation(
                &self.root,
                path.clone(),
                None,
                None,
                "openhands-v0-trajectory",
            )
            .map(|conversation| (conversation, snapshot)))
    }
}

fn native_store_file(root: &ScanRoot, path: &Path) -> bool {
    // A targeted native event or sidecar reconstructs through the owning
    // session. Event caches can themselves contain a duplicate trajectory.
    let internal = |path: &Path| {
        let Some(parent) = path.parent() else {
            return false;
        };
        let session = if parent
            .file_name()
            .is_some_and(|name| name == "events" || name == "event_cache")
        {
            parent.parent()
        } else if path.file_name().is_some_and(|name| {
            matches!(
                name.to_str(),
                Some("metadata.json" | "base_state.json" | "init.json" | "llm_registry.json")
            )
        }) {
            Some(parent)
        } else {
            None
        };
        session.is_some_and(|dir| {
            super::v0::session_dir(dir)
                || dir.parent().is_some_and(|store| {
                    store
                        .file_name()
                        .is_some_and(|name| name == "conversations")
                        && store.parent().is_some_and(super::v0::store_base)
                })
        })
    };
    internal(path)
        || root
            .mirrored_source_path
            .as_deref()
            .is_some_and(|source| internal(Path::new(&source.replace('\\', "/"))))
}

pub(super) fn selections(ctx: &ScanContext, exclusions: &[PathBuf]) -> Vec<Selection> {
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for root in OpenHandsConnector::source_roots(ctx) {
        let path = if root.mirrored_source_path.is_some() {
            let Some(path) = root.mirrored_file() else {
                continue;
            };
            path
        } else {
            root.path.clone()
        };
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            || native_store_file(&root, &path)
            || path_is_excluded(&root.path, exclusions)
            || path_is_excluded(&path, exclusions)
            || !file_modified_since(&path, ctx.since_ts)
            || !path.is_file()
            || !seen.insert(dedupe_path_key(&path))
        {
            continue;
        }
        let source = DiscoveredSourceFile::new(
            "openhands",
            &root,
            path,
            DiscoveredSourceRole::PrimarySessionLog,
            true,
        )
        .with_fs_metadata();
        sources.push(Selection { root, source });
    }
    sources
}

struct Trajectory;

impl<'de> Visitor<'de> for Trajectory {
    type Value = Option<Timeline>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an OpenHands V0 trajectory array")
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut sequence: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut timeline = Timeline::default();
        let mut previous = None;
        let mut attributed = false;
        while let Some(event) = sequence.next_element::<Value>()? {
            let Some(id) = event["id"].as_u64() else {
                return Ok(None);
            };
            let action = event["action"].as_str();
            let observation = event["observation"].as_str();
            let envelope = match (action, observation) {
                (Some(_), None) => event["args"].is_object(),
                (None, Some(_)) => event["content"].is_string() && event["extras"].is_object(),
                _ => false,
            };
            if !envelope
                || previous.is_some_and(|prev| id <= prev)
                || !matches!(
                    event["source"].as_str(),
                    Some("user" | "agent" | "environment")
                )
            {
                return Ok(None);
            }
            previous = Some(id);
            // The versioned system event identifies OpenHands directly. Older
            // trajectories can instead identify the native ToolCallMetadata
            // envelope, including the complete LiteLLM response and call count.
            let meta = &event["tool_call_metadata"];
            attributed |= (action == Some("system")
                && event["args"]["openhands_version"]
                    .as_str()
                    .is_some_and(|v| !v.is_empty()))
                || (meta["function_name"]
                    .as_str()
                    .is_some_and(|name| !name.is_empty())
                    && meta["tool_call_id"]
                        .as_str()
                        .is_some_and(|id| !id.is_empty())
                    && meta["model_response"]["choices"].is_array()
                    && meta["total_calls_in_response"]
                        .as_u64()
                        .is_some_and(|count| count > 0));
            timeline.push(&event, id);
        }
        Ok(attributed.then_some(timeline))
    }
}
