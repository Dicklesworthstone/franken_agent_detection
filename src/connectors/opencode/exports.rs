//! Portable sessions emitted by OpenCode's export command in 1.x and 2.x.
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, MessageInfo, NormalizedConversation, PartInfo,
    ScanContext, ScanRoot, SessionInfo, dedupe_path_key, excluded_scan_paths_from_env,
    file_modified_since, normalize_opencode_timestamp, normalize_v1_message, normalize_v2_message,
    path_is_excluded,
};
use crate::connectors::source_read::{SourceFailures, SourceSnapshot};
use crate::connectors::utils::read_capped_bytes;

pub(super) struct Selection {
    pub(super) include_stores: bool,
    pub(super) exports: Vec<ScanRoot>,
    pub(super) events: Vec<ScanRoot>,
}

fn json_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn selects_json(root: &ScanRoot) -> bool {
    if root.origin.is_remote()
        && let Some(source) = &root.mirrored_source_path
    {
        return json_path(Path::new(source));
    }
    json_path(&root.path) && !root.path.is_dir()
}

impl Selection {
    pub(super) fn new(ctx: &ScanContext) -> Self {
        if ctx.scan_roots.is_empty() {
            let root = ScanRoot::local(ctx.data_dir.clone());
            return if super::legacy::events::is_event(&root) {
                Self {
                    include_stores: false,
                    exports: Vec::new(),
                    events: vec![root],
                }
            } else if selects_json(&root) {
                Self {
                    include_stores: false,
                    exports: vec![root],
                    events: Vec::new(),
                }
            } else {
                Self {
                    include_stores: true,
                    exports: Vec::new(),
                    events: Vec::new(),
                }
            };
        }
        let events: Vec<_> = ctx
            .scan_roots
            .iter()
            .filter(|root| super::legacy::events::is_event(root))
            .cloned()
            .collect();
        let exports: Vec<_> = ctx
            .scan_roots
            .iter()
            .filter(|root| selects_json(root) && !super::legacy::events::is_event(root))
            .cloned()
            .collect();
        // Store discovery must see every original origin, including remote
        // exports, when deciding whether local default databases are in scope.
        Self {
            include_stores: exports.len() + events.len() < ctx.scan_roots.len(),
            exports,
            events,
        }
    }

    pub(super) fn visit(
        &self,
        ctx: &ScanContext,
        mut emit: impl FnMut(DiscoveredSourceFile, NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        if self.exports.is_empty() {
            return Ok(());
        }
        let excluded = excluded_scan_paths_from_env()?;
        let mut seen = HashSet::new();
        let mut failures = SourceFailures::default();
        for root in &self.exports {
            let path = if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                let Some(path) = root.mirrored_file() else {
                    continue;
                };
                path
            } else {
                root.path.clone()
            };
            if path_is_excluded(&path, &excluded)
                || !seen.insert((root.origin.source_id.clone(), dedupe_path_key(&path)))
            {
                continue;
            }
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => {}
                Ok(_) => continue,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    failures.record(&path, error.into());
                    continue;
                }
            }
            if !file_modified_since(&path, ctx.since_ts) {
                continue;
            }
            ctx.tick();
            let file = DiscoveredSourceFile::new(
                "opencode",
                root,
                path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                false,
            )
            .with_fs_metadata();
            match read_export(root, &file, ctx) {
                Ok(Some(conversation)) => emit(file, conversation)?,
                Ok(None) => {}
                Err(error) => failures.record(&path, error),
            }
        }
        failures.finish("opencode")
    }
}

fn read_export(
    root: &ScanRoot,
    file: &DiscoveredSourceFile,
    ctx: &ScanContext,
) -> Result<Option<NormalizedConversation>> {
    let snapshot = SourceSnapshot::capture(file)?;
    let Some(bytes) = read_capped_bytes(&file.source_path)? else {
        tracing::debug!(path = %file.source_path.display(), "OpenCode export candidate exceeds the scan size cap");
        return Ok(None);
    };
    let parsed =
        serde_json::from_slice::<Value>(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    snapshot.check(&file.source_path)?;
    let Ok(mut envelope) = parsed else {
        return Ok(None);
    };
    let Some(info) = envelope.get("info") else {
        return Ok(None);
    };
    if !native_id(info.get("id"), "ses_")
        || !info["projectID"].is_string()
        || !info["time"]["created"].is_i64()
        || !envelope["messages"].is_array()
    {
        return Ok(None);
    }
    let directory = info
        .pointer("/location/directory")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let info: SessionInfo = serde_json::from_value(envelope["info"].take())?;
    let rows = envelope["messages"].as_array_mut().expect("checked array");
    let mut messages = Vec::new();
    let mut legacy = None;
    for (position, row) in rows.iter_mut().enumerate() {
        if position % 1024 == 0 {
            ctx.tick();
        }
        let nested = row.get("info").is_some();
        ensure!(
            legacy.replace(nested).is_none_or(|old| old == nested),
            "mixed OpenCode export message formats"
        );
        let projected = if nested {
            ensure!(
                native_id(row.pointer("/info/id"), "msg_")
                    && row["info"]["sessionID"].as_str() == Some(&info.id)
                    && matches!(row["info"]["role"].as_str(), Some("user" | "assistant")),
                "invalid or foreign OpenCode 1.x message at index {position}"
            );
            let message: MessageInfo = serde_json::from_value(row["info"].take())?;
            let parts = row["parts"]
                .as_array_mut()
                .context("OpenCode export message missing parts")?;
            let mut parsed = Vec::with_capacity(parts.len());
            for part in parts {
                ensure!(
                    part["messageID"].as_str() == Some(&message.id)
                        && part["sessionID"].as_str() == Some(&info.id),
                    "OpenCode export part belongs to a different message or session"
                );
                parsed.push(serde_json::from_value::<PartInfo>(part.take())?);
            }
            normalize_v1_message(&message, &parsed)
        } else {
            ensure!(
                native_id(row.get("id"), "msg_"),
                "invalid OpenCode 2.x message ID at index {position}"
            );
            let kind = row["type"]
                .as_str()
                .context("OpenCode export message missing type")?;
            let id = row["id"].as_str().expect("checked id");
            normalize_v2_message(&info.id, id, kind, row["seq"].as_i64(), row, None)
        };
        if let Some(message) = projected {
            messages.push(message);
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    crate::types::reindex_messages(&mut messages);
    let time = info.time.as_ref();
    let started_at = normalize_opencode_timestamp(time.and_then(|time| time.created))
        .or_else(|| messages.iter().filter_map(|m| m.created_at).min());
    let ended_at = normalize_opencode_timestamp(time.and_then(|time| time.updated))
        .or_else(|| messages.iter().filter_map(|m| m.created_at).max())
        .or(started_at);
    let title = info.title.or_else(|| {
        messages
            .iter()
            .find(|m| m.role == "user")
            .and_then(|m| m.content.lines().next())
            .map(|s| s.chars().take(100).collect())
    });
    let mut conversation = NormalizedConversation {
        agent_slug: "opencode".into(),
        external_id: Some(info.id.clone()),
        workspace: directory.or_else(|| info.directory.map(PathBuf::from)),
        title,
        started_at,
        ended_at,
        source_path: file.source_path.clone(),
        metadata: serde_json::json!({"session_id":info.id,"project_id":info.project_id,"origin":root.origin,"source":"session_export"}),
        messages,
    };
    root.apply_workspace_rewrite(&mut conversation);
    Ok(Some(conversation))
}

fn native_id(value: Option<&Value>, prefix: &str) -> bool {
    value.and_then(Value::as_str).is_some_and(|id| {
        id.strip_prefix(prefix)
            .is_some_and(|suffix| !suffix.is_empty())
    })
}
