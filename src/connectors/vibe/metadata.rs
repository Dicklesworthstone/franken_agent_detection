//! Optional native session metadata from mistralai/mistral-vibe at 4ae5c595.
//!
//! `SessionLogger` also saves configuration, system prompts and tool schemas in
//! this file. Only the session identity, display fields and cumulative counters
//! below belong in the normalized conversation.

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use super::{VibeConnector, mirror::SessionRoot};
use crate::connectors::file_modified_since;
use crate::connectors::parse_timestamp;
use crate::connectors::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext};
use crate::connectors::source_read::{BudgetReader, SourceSnapshot, changed_source};
use crate::connectors::utils::path_is_excluded;
use crate::types::NormalizedConversation;

pub(super) const FILE_NAME: &str = "metadata.json";
const MAX_BYTES: u64 = 4 * 1024 * 1024;

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(super) struct SelectedFile {
    pub(super) primary: DiscoveredSourceFile,
    pub(super) sidecar: Option<DiscoveredSourceFile>,
    pub(super) removed_sidecar: bool,
    sidecar_path: Option<PathBuf>,
}

impl SelectedFile {
    pub(super) fn check(
        &self,
        body: &SourceSnapshot,
        sidecar: Option<&SourceSnapshot>,
    ) -> Result<()> {
        body.check(&self.primary.source_path)?;
        if let Some(path) = &self.sidecar_path {
            if let Some(snapshot) = sidecar {
                snapshot
                    .check(path)
                    .with_context(|| format!("Vibe metadata {}", path.display()))?;
            }
            if regular_file(path) != sidecar.is_some() {
                return Err(changed_source(format!(
                    "Vibe metadata {} changed during scanning; retry required",
                    path.display()
                )));
            }
        }
        Ok(())
    }
}

pub(super) fn files<'a>(
    selected: &'a SessionRoot,
    ctx: &'a ScanContext,
    excluded: &'a [PathBuf],
) -> impl Iterator<Item = SelectedFile> + 'a {
    let root = &selected.root;
    let exact_sidecar =
        root.path.file_name().is_some_and(|name| name == FILE_NAME) && !root.path.is_dir();
    let paths = if exact_sidecar {
        // A selected local metadata event reconstructs only its own transcript.
        // A remotely copied single file cannot authorize a neighboring payload.
        if root.origin.is_remote() || path_is_excluded(&root.path, excluded) {
            Vec::new()
        } else {
            let transcript = root.path.with_file_name("messages.jsonl");
            regular_file(&transcript)
                .then_some(transcript)
                .into_iter()
                .collect()
        }
    } else {
        VibeConnector::session_files(&root.path)
    };
    paths.into_iter().filter_map(move |path| {
        if path_is_excluded(&path, excluded) {
            return None;
        }
        let sidecar_path = (!(root.origin.is_remote() && root.path == path))
            .then(|| path.with_file_name(FILE_NAME))
            .filter(|path| !path_is_excluded(path, excluded));
        let existing = sidecar_path.as_ref().filter(|path| regular_file(path));
        let removed_sidecar = exact_sidecar && existing.is_none();
        let fresh = |path: &Path| file_modified_since(path, ctx.since_ts);
        if !removed_sidecar && !fresh(&path) && !existing.is_some_and(|path| fresh(path)) {
            return None;
        }
        let sidecar = existing.map(|path| {
            DiscoveredSourceFile::new(
                "vibe",
                root,
                path.clone(),
                DiscoveredSourceRole::MetadataSidecar,
                true,
            )
            .with_fs_metadata()
        });
        Some(SelectedFile {
            primary: DiscoveredSourceFile::new(
                "vibe",
                root,
                path,
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata(),
            sidecar,
            removed_sidecar,
            sidecar_path,
        })
    })
}

pub(super) struct Metadata {
    session_id: String,
    title: Option<String>,
    workspace: Option<PathBuf>,
    started_at: i64,
    ended_at: Option<i64>,
    extra: Map<String, Value>,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)?
        .as_str()
        .filter(|text| !text.trim().is_empty())
}

fn belongs_to(session_id: &str, logical_id: Option<&str>) -> bool {
    let Some(name) = logical_id.and_then(|id| id.rsplit(['/', '\\']).next()) else {
        return true;
    };
    // Native directories are <prefix>_<YYYYMMDD>_<HHMMSS>_<short_id>.
    // A directory copied under another name has no ownership discriminator.
    let mut fields = name.rsplitn(4, '_');
    let (Some(short), Some(time), Some(date), Some(prefix)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return true;
    };
    if prefix.is_empty()
        || date.len() != 8
        || time.len() != 6
        || !date
            .bytes()
            .chain(time.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return true;
    }
    short == session_id.chars().take(8).collect::<String>()
}

fn parse(value: &Value, logical_id: Option<&str>) -> Option<Metadata> {
    let session_id = text(value, "session_id")?;
    let started = value.get("start_time")?;
    if session_id != session_id.trim()
        || session_id.contains(['/', '\\', '\0'])
        || !started.is_string()
        || !value["environment"].is_object()
        || !belongs_to(session_id, logical_id)
    {
        return None;
    }
    let started_at = parse_timestamp(started)?;
    let ended_at = value.get("end_time").and_then(parse_timestamp);
    let mut extra = Map::new();
    for key in [
        "parent_session_id",
        "origin_directory",
        "git_commit",
        "git_branch",
        "title_source",
    ] {
        if let Some(text) = text(value, key) {
            extra.insert(key.to_owned(), text.into());
        }
    }
    if let Some(model) = text(&value["config"], "active_model") {
        // This is a session selection, not attribution for historical turns.
        extra.insert("active_model".into(), model.into());
    }
    let mut usage = Map::new();
    for key in [
        "session_prompt_tokens",
        "session_completion_tokens",
        "session_cached_tokens",
        "session_total_llm_tokens",
    ] {
        if let Some(count) = value["stats"][key].as_u64() {
            usage.insert(key.into(), count.into());
        }
    }
    if !usage.is_empty() {
        extra.insert("usage".into(), Value::Object(usage));
    }
    Some(Metadata {
        session_id: session_id.to_owned(),
        title: text(value, "title").map(str::to_owned),
        workspace: text(&value["environment"], "working_directory").map(PathBuf::from),
        started_at,
        ended_at,
        extra,
    })
}

pub(super) fn read(path: &Path, logical_id: Option<&str>) -> Result<Option<Metadata>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    if file.metadata()?.len() > MAX_BYTES {
        tracing::warn!(path = %path.display(), "vibe: optional metadata exceeds the size limit");
        return Ok(None);
    }
    let mut bytes = Vec::new();
    BudgetReader::new(file, MAX_BYTES)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    let metadata = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| parse(&value, logical_id));
    if metadata.is_none() {
        tracing::warn!(path = %path.display(), "vibe: ignoring malformed or foreign optional metadata");
    }
    Ok(metadata)
}

impl Metadata {
    pub(super) fn apply(self, conversation: &mut NormalizedConversation) {
        conversation.external_id = Some(self.session_id.clone());
        conversation.metadata["session_id"] = self.session_id.into();
        if let Some(title) = self.title {
            conversation.title = Some(title);
        }
        if let Some(workspace) = self.workspace {
            conversation.workspace = Some(workspace);
        }
        conversation.started_at = conversation.started_at.or(Some(self.started_at));
        conversation.ended_at = conversation.ended_at.or(self.ended_at);
        if let Some(extra) = conversation.metadata.as_object_mut() {
            extra.extend(self.extra);
        }
    }
}
