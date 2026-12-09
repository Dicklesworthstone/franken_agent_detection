//! Goose's native JSON export serializes a Session with its ordered Conversation.
//! https://github.com/aaif-goose/goose/blob/5ab0e6df34e69444f6f2016de40717a9f54bf816/crates/goose-cli/src/commands/session.rs

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};

use super::super::utils::{
    dedupe_path_key, path_is_excluded, read_capped_bytes, source_file_modified_since,
};
use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, GooseConnector, GooseJsonlLine,
    NormalizedConversation, ScanContext, ScanRoot, SessionIdentity, apply_goose_lineage,
    goose_metadata_label, is_goose_subagent, normalize_goose_message, skip_goose_subagents,
};

// Only an explicitly named file is eligible. Arbitrary JSON inside a project
// or Goose profile can contain settings, recipes or another agent's history.
pub(super) fn selected_files(
    ctx: &ScanContext,
    excluded: &[PathBuf],
) -> Vec<(ScanRoot, DiscoveredSourceFile)> {
    let local;
    let roots = if ctx.use_default_detection() {
        local = ScanRoot::local(ctx.data_dir.clone());
        std::slice::from_ref(&local)
    } else {
        &ctx.scan_roots
    };
    let mut seen = HashSet::new();
    roots
        .iter()
        .filter(|root| {
            let path = &root.path;
            path.extension().is_some_and(|ext| ext == "json")
                && !path_is_excluded(path, excluded)
                && path.is_file()
                && source_file_modified_since(path, ctx.since_ts, &root.origin)
                && seen.insert((root.origin.source_id.clone(), dedupe_path_key(path)))
        })
        .map(|root| {
            let source = DiscoveredSourceFile::new(
                "goose",
                root,
                root.path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            (root.clone(), source)
        })
        .collect()
}

// Required native fields distinguish exports from other providers' selected
// JSON files. Ignore operational data such as recipes and extension settings.
#[derive(Deserialize)]
struct SessionExport<T> {
    id: String,
    working_dir: PathBuf,
    #[serde(alias = "description")]
    name: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    #[serde(rename = "extension_data")]
    _extension_data: IgnoredAny,
    #[serde(rename = "message_count")]
    _message_count: usize,
    conversation: T,
    provider_name: Option<String>,
    model_config: Option<Value>,
    session_type: Option<String>,
    parent_session_id: Option<String>,
}

fn contents(path: &Path) -> Result<Vec<u8>> {
    read_capped_bytes(path)
        .with_context(|| format!("read Goose export {}", path.display()))?
        .with_context(|| format!("Goose export exceeds scan size cap: {}", path.display()))
}

fn has_native_header(bytes: &[u8]) -> bool {
    serde_json::from_slice::<SessionExport<IgnoredAny>>(bytes)
        .is_ok_and(|header| !header.id.trim().is_empty())
}

pub(super) fn recognizes(path: &Path) -> Result<bool> {
    Ok(has_native_header(&contents(path)?))
}

pub(super) fn read_selected(
    source: &DiscoveredSourceFile,
    owned_sessions: &mut HashSet<SessionIdentity>,
) -> Result<Option<NormalizedConversation>> {
    let path = &source.source_path;
    let bytes = contents(path)?;
    let session = match serde_json::from_slice::<SessionExport<Option<Vec<GooseJsonlLine>>>>(&bytes)
    {
        Ok(session) => session,
        Err(error) if has_native_header(&bytes) => return Err(error.into()),
        Err(_) => return Ok(None),
    };
    if session.id.trim().is_empty() {
        return Ok(None);
    }
    let identity = GooseConnector::session_identity(source, session.id.clone());
    if owned_sessions.contains(&identity) {
        return Ok(None);
    }
    if is_goose_subagent(session.session_type.as_deref()) && skip_goose_subagents() {
        owned_sessions.insert(identity);
        return Ok(None);
    }
    let model = goose_metadata_label(
        session.model_config.as_ref(),
        &["/model", "/model_name"],
        None,
    );
    let mut messages = Vec::new();
    for (index, entry) in session
        .conversation
        .unwrap_or_default()
        .into_iter()
        .enumerate()
    {
        anyhow::ensure!(
            entry.role.is_some() && entry.content.is_some(),
            "missing role or content in Goose export message {index}"
        );
        if let Some(message) = normalize_goose_message(
            entry,
            &session.id,
            index,
            model.as_deref(),
            session.provider_name.as_deref(),
        ) {
            messages.push(message);
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    // A resumed or imported conversation can contain backdated messages.
    crate::types::reindex_messages(&mut messages);
    let title = if session.name.trim().is_empty() {
        messages
            .first()
            .and_then(|m| m.content.lines().next())
            .map(|s| s.chars().take(100).collect())
    } else {
        Some(session.name)
    };
    let started = session.created_at.timestamp_millis();
    let ended = messages
        .iter()
        .filter_map(|m| m.created_at)
        .max()
        .unwrap_or(started)
        .max(session.updated_at.timestamp_millis());
    let mut metadata = json!({
        "session_id": session.id,
        "provider_name": session.provider_name,
        "model_name": model,
        "session_type": session.session_type,
        "source": "json_export",
    });
    apply_goose_lineage(
        &mut metadata,
        session.session_type.as_deref(),
        session.parent_session_id.as_deref(),
    );
    owned_sessions.insert(identity);
    Ok(Some(NormalizedConversation {
        agent_slug: "goose".into(),
        external_id: Some(session.id),
        title,
        workspace: Some(session.working_dir),
        source_path: path.to_path_buf(),
        started_at: Some(started),
        ended_at: Some(ended),
        metadata,
        messages,
    }))
}
