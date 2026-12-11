//! Resource-backed Qwen Managed Session histories.
//!
//! Format oracle: QwenLM/qwen-code at 635a76be0bbd924ef41f606ed6e7fb63ee0af200,
//! managed-session-storage.ts and managed-session-message-projection.ts.
//! Reads committed transactions and their verified bodies without acquiring a
//! writer lease or modifying the journal.

mod journal;
mod projection;
mod resources;
mod snapshot;

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::Value;

use super::{DiscoveredSourceFile, NormalizedConversation, QwenSourceRoot, ScanContext};
use crate::connectors::source_read::{BudgetReader, SourceSnapshot};
use crate::connectors::utils::MAX_SCAN_FILE_BYTES;

// The producer admits a 1 MiB engine ownership row before its 64 KiB header.
// Read at most those two complete rows, stopping at the first Managed marker.
const PROBE_BYTES: u64 = 1024 * 1024 + 64 * 1024 + 2;

/// A native journal begins with its engine owner and Managed header. Importing
/// a legacy history before that header is not supported by the producer.
fn has_managed_marker(bytes: &[u8]) -> bool {
    bytes.split(|byte| *byte == b'\n').any(|line| {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            return false;
        };
        record["type"] == "system"
            && (record["subtype"]
                .as_str()
                .is_some_and(|subtype| subtype.starts_with("managed_session_"))
                || (record["subtype"] == "session_execution_engine"
                    && record.pointer("/systemPayload/engine") == Some(&Value::from("managed"))))
    })
}

fn probe_managed(file: &mut fs::File) -> std::io::Result<bool> {
    let mut reader = BufReader::new(file.take(PROBE_BYTES));
    let mut line = Vec::new();
    for _ in 0..2 {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if has_managed_marker(&line) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) struct Prepared {
    primary: Option<SourceSnapshot>,
    path: PathBuf,
    resources: Option<resources::ResourceReader>,
    result: Option<Result<Option<NormalizedConversation>>>,
}

impl Prepared {
    pub(super) fn files(&self) -> &[DiscoveredSourceFile] {
        self.resources
            .as_ref()
            .map_or(&[], resources::ResourceReader::files)
    }

    pub(super) fn excluded(&self) -> bool {
        self.result
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .is_some_and(|error| error.is::<resources::ExcludedResource>())
    }

    pub(super) fn modified_since(&self, ctx: &ScanContext) -> bool {
        self.files()
            .iter()
            .any(|file| crate::connectors::file_modified_since(&file.source_path, ctx.since_ts))
    }

    pub(super) fn check(&self) -> Result<()> {
        if let Some(primary) = &self.primary {
            primary.check(&self.path)?;
        }
        if let Some(resources) = &self.resources {
            resources.check()?;
        }
        Ok(())
    }

    pub(super) fn take_conversation(&mut self) -> Result<Option<NormalizedConversation>> {
        self.result.take().unwrap_or(Ok(None))
    }
}

/// Probe ordinary JSONL cheaply. Once a source identifies itself as Managed,
/// retain every failure for the scanner: a corrupt committed history must not
/// turn into a successful empty source or an incomplete legacy projection.
pub(super) fn prepare(
    root: &QwenSourceRoot,
    source: &DiscoveredSourceFile,
    excluded: &[PathBuf],
) -> Option<Prepared> {
    let layout = root.layout_for(&source.source_path);
    if !super::QwenConnector::is_native_session_file(&layout) {
        return None;
    }
    let snapshot = SourceSnapshot::capture(source);
    let mut file = fs::File::open(&source.source_path).ok()?;
    if !probe_managed(&mut file).ok()? {
        return None;
    }
    let (primary, initial_error) = match snapshot {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => (None, Some(error)),
    };
    let mut prepared = Prepared {
        primary,
        path: source.source_path.clone(),
        resources: None,
        result: None,
    };
    let result = initial_error.map_or_else(|| prepared.project(root, source, excluded, file), Err);
    prepared.result = Some(result);
    Some(prepared)
}

impl Prepared {
    fn project(
        &mut self,
        root: &QwenSourceRoot,
        source: &DiscoveredSourceFile,
        excluded: &[PathBuf],
        mut file: fs::File,
    ) -> Result<Option<NormalizedConversation>> {
        self.check()?;
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        BudgetReader::new(file, MAX_SCAN_FILE_BYTES)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read Qwen Managed journal {}", self.path.display()))?;
        let snapshot_owner = snapshot::session_id(&bytes)?;
        if let Some(session_id) = &snapshot_owner {
            self.initialize_resources(root, source, excluded, session_id)?;
        }
        let journal = snapshot::parse(&bytes, &mut |reference| self.read_resource(reference))?
            .ok_or_else(|| anyhow::anyhow!("Qwen Managed journal has no supported header"))?;
        drop(bytes);
        if snapshot_owner.is_none() {
            self.initialize_resources(root, source, excluded, &journal.session_id)?;
        }
        let projection =
            projection::project(&journal, &mut |reference| self.read_resource(reference))?;
        self.check()?;
        let history = super::read_qwen_records(projection.records.into_iter().map(Ok), None)?;
        let compact =
            projection.projected_bytes >= super::LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES;
        let Some(mut conversation) =
            super::project_qwen_history(history, &self.path, compact, None)?
        else {
            return Ok(None);
        };
        if let Some(title) = projection.title {
            conversation.title = Some(title);
        }
        conversation.metadata["format"] = Value::from("managed_jsonl_v1");
        conversation.metadata["managed_session"] = serde_json::json!({
            "format_version": journal.header["formatVersion"],
            "session_key": journal.session_key,
            "committed_sequence": journal.committed_sequence,
            "uncommitted_records": journal.uncommitted_records,
            "title_source": projection.title_source,
            "journal_storage": if snapshot_owner.is_some() {
                "snapshot_pages_v1"
            } else {
                "jsonl"
            },
        });
        Ok(Some(conversation))
    }

    fn initialize_resources(
        &mut self,
        root: &QwenSourceRoot,
        source: &DiscoveredSourceFile,
        excluded: &[PathBuf],
        session_id: &str,
    ) -> Result<()> {
        resources::validate_component(session_id)?;
        if let Some(runtime) = runtime_for(root, &source.source_path) {
            self.resources = Some(resources::ResourceReader::new(
                runtime.join("resources").join(session_id),
                root.root.clone(),
                excluded.to_vec(),
            ));
        }
        Ok(())
    }

    fn read_resource(&mut self, reference: &Value) -> Result<Arc<Vec<u8>>> {
        self.resources
            .as_mut()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Qwen Managed history requires its owning runtime/resources directory; \
                     a transcript-only copy cannot reconstruct this session"
                )
            })?
            .read(reference)
    }
}

/// The source host's layout locates resources only inside a selected runtime
/// copy. An exact remote transcript cannot import adjacent transport files.
fn runtime_for(root: &QwenSourceRoot, transcript: &Path) -> Option<PathBuf> {
    if root.mirror_layout.is_some() {
        return root.managed_runtime.clone();
    }
    let chats = if transcript.parent()?.file_name()? == "archive" {
        transcript.parent()?.parent()?
    } else {
        transcript.parent()?
    };
    if chats.file_name()? != "chats" {
        return None;
    }
    let projects = chats.parent()?.parent()?;
    if projects.file_name()? != "projects" {
        return None;
    }
    let runtime = projects.parent()?.to_path_buf();
    if root.root.origin.is_remote() && !runtime.starts_with(&root.root.path) {
        return None;
    }
    Some(runtime)
}

/// Resource watcher events select only transcripts with that resource owner's
/// session ID. Missing leaves retain that scope; symlink events never widen it.
fn resource_owner(path: &Path) -> Option<(PathBuf, String)> {
    let resources = path
        .ancestors()
        .find(|ancestor| ancestor.file_name().is_some_and(|name| name == "resources"))?;
    let relative = path.strip_prefix(resources).ok()?;
    let parts: Vec<_> = relative.components().collect();
    if !(1..=3).contains(&parts.len()) {
        return None;
    }
    let id = parts[0].as_os_str().to_str()?;
    if !(32..=36).contains(&id.len())
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || parts
            .iter()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some((resources.parent()?.to_path_buf(), id.to_owned()))
}

pub(super) fn is_resource_event(path: &Path) -> bool {
    resource_owner(path).is_some()
}

pub(super) fn resource_event_sessions(path: &Path) -> Option<Vec<PathBuf>> {
    let (runtime, session) = resource_owner(path)?;
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_symlink()) {
        return Some(Vec::new());
    }
    let mut files = Vec::new();
    if let Ok(projects) = fs::read_dir(runtime.join("projects")) {
        for entry in projects.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            for directory in ["chats", "chats/archive"] {
                let file = entry
                    .path()
                    .join(directory)
                    .join(format!("{session}.jsonl"));
                if fs::symlink_metadata(&file).is_ok_and(|metadata| metadata.is_file()) {
                    files.push(file);
                }
            }
        }
    }
    files.sort();
    Some(files)
}
