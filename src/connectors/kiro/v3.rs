//! Kiro's V3/KAS native archive: sessions/<bucket>/sess_<id>/messages.jsonl.
//!
//! Producer contracts: kirodotdev/KiroCrew@3a0114a4d61d6ce7312338ef704a0a9294c5e6cf,
//! dashboard/handlers/usage_sessions.py, test/test_usage_kas_sessions.py and
//! dashboard/session_transfer_layers.py. The official reader counts physical
//! rows, including repeated envelope IDs. Summarization tombstones change the
//! model's effective context, not the earlier dialogue retained in this archive.

pub(super) mod sources;

use std::collections::HashMap;
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::super::source_read::{BudgetReader, GroupSnapshot, SourceFailures};
use super::super::utils::{MAX_SCAN_FILE_BYTES, flatten_content, unwrap_skill_invocations};
use super::SourceGroupHooks;
use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, JsonlLines, NormalizedConversation,
    NormalizedInvocation, NormalizedMessage, ScanContext, file_mtime_ms, first_line_capped,
    parse_timestamp,
};

pub(super) fn belongs_to_v3(path: &Path) -> bool {
    sources::belongs_to_v3(path)
}

pub(super) fn selected_scope(path: &Path) -> bool {
    sources::scoped_root(path).is_some()
}

fn descriptor(source: &sources::Source, metadata: bool) -> DiscoveredSourceFile {
    DiscoveredSourceFile::new(
        "kiro",
        &source.root,
        if metadata {
            source
                .metadata
                .as_ref()
                .expect("metadata path was selected")
                .clone()
        } else {
            source.path.clone()
        },
        if metadata {
            DiscoveredSourceRole::MetadataSidecar
        } else {
            DiscoveredSourceRole::PrimarySessionLog
        },
        !metadata,
    )
    .with_fs_metadata()
}

struct Snapshot {
    files: GroupSnapshot,
    missing: bool,
}

impl Snapshot {
    fn capture(source: &sources::Source) -> Result<Self> {
        let mut files = vec![descriptor(source, false)];
        let mut missing = false;
        if let Some(path) = &source.metadata {
            match fs::metadata(path) {
                Ok(_) => files.push(descriptor(source, true)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing = true,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Self {
            files: GroupSnapshot::capture(files)?,
            missing,
        })
    }

    fn check(&self, source: &sources::Source) -> Result<()> {
        self.files.check()?;
        if self.missing
            && let Some(path) = &source.metadata
        {
            match fs::metadata(path) {
                Ok(_) => {
                    return Err(io::Error::other(
                        "Kiro V3 metadata appeared during scanning; retry required",
                    )
                    .into());
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn read_metadata(path: Option<&Path>) -> Result<Option<Value>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > MAX_SCAN_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Kiro V3 metadata exceeds the byte read limit",
        )
        .into());
    }
    let mut bytes = Vec::new();
    BudgetReader::new(file, MAX_SCAN_FILE_BYTES).read_to_end(&mut bytes)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Ok(serde_json::from_slice(bytes).ok())
}

fn nonempty_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn parse(source: &sources::Source) -> Result<Option<NormalizedConversation>> {
    let metadata = read_metadata(source.metadata.as_deref()).with_context(|| {
        format!(
            "read Kiro V3 session metadata beside {}",
            source.path.display()
        )
    })?;
    if let Some(id) = metadata
        .as_ref()
        .and_then(|meta| nonempty_string(meta.get("id")))
        && id != source.session_id
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Kiro V3 metadata session ID does not match its transcript directory",
        )
        .into());
    }
    let model = metadata
        .as_ref()
        .and_then(|meta| nonempty_string(meta.get("modelId")))
        .map(str::to_owned);
    let workspace = metadata
        .as_ref()
        .and_then(|meta| meta.get("workspacePaths"))
        .and_then(Value::as_array)
        .and_then(|paths| paths.iter().find_map(|value| nonempty_string(Some(value))))
        .map(PathBuf::from);
    let file = fs::File::open(&source.path)?;
    if file.metadata()?.len() > MAX_SCAN_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Kiro V3 transcript exceeds the byte read limit",
        )
        .into());
    }
    let mut messages = Vec::new();
    let mut tools = HashMap::new();
    let mut controls = Vec::new();
    for line in JsonlLines::with_byte_limit(BufReader::new(file), MAX_SCAN_FILE_BYTES) {
        let line = line?;
        let Ok(mut record) =
            serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}').trim())
        else {
            continue;
        };
        let Some(payload) = record.get("payload") else {
            continue;
        };
        let Some(kind) = payload.get("type").and_then(Value::as_str) else {
            continue;
        };
        let created_at = record.get("timestamp").and_then(parse_timestamp);
        let mut invocations = Vec::new();
        let (role, author, content) = match kind {
            "user" => (
                "user",
                None,
                payload
                    .get("content")
                    .map_or_else(String::new, flatten_content),
            ),
            "assistant" => {
                // KAS distinguishes the visible answer from internal reasoning.
                if !matches!(
                    payload.get("operationType").and_then(Value::as_str),
                    None | Some("Say")
                ) {
                    continue;
                }
                (
                    "assistant",
                    model.clone(),
                    payload
                        .get("content")
                        .map_or_else(String::new, flatten_content),
                )
            }
            "tool_call" => {
                let Some(name) = nonempty_string(payload.get("toolName")) else {
                    continue;
                };
                let call_id = nonempty_string(payload.get("toolCallId")).map(str::to_owned);
                if let Some(id) = &call_id {
                    tools.insert(id.clone(), name.to_owned());
                }
                let arguments = payload.get("args").cloned();
                let mut content = format!("[Tool: {name}]");
                if let Some(args) = &arguments
                    && !args.is_null()
                {
                    content.push('\n');
                    content.push_str(&args.to_string());
                }
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_owned(),
                    name: name.to_owned(),
                    raw_name: None,
                    call_id,
                    arguments,
                });
                ("assistant", model.clone(), content)
            }
            "tool_result" => {
                let call_id = nonempty_string(payload.get("toolCallId"));
                let author = call_id.and_then(|id| tools.get(id)).cloned();
                let mut content = call_id.map_or_else(
                    || "[Tool output]".to_owned(),
                    |id| format!("[Tool output: {id}]"),
                );
                let body = payload
                    .get("content")
                    .map_or_else(String::new, flatten_content);
                if !body.trim().is_empty() {
                    content.push('\n');
                    content.push_str(&body);
                }
                ("tool", author, content)
            }
            "usage_summary" | "tombstone" | "tool_revert" | "session_metadata" | "model_route"
            | "turn_end" => {
                controls.push(record);
                continue;
            }
            _ => continue,
        };
        if content.trim().is_empty() {
            continue;
        }
        unwrap_skill_invocations(&mut invocations);
        if !invocations.is_empty() {
            record["cass"] = json!({"tool_call_count": invocations.len()});
        }
        messages.push(NormalizedMessage {
            idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
            role: role.to_owned(),
            author,
            created_at,
            content,
            extra: record,
            invocations,
            snippets: Vec::new(),
        });
    }
    if messages.is_empty() {
        return Ok(None);
    }
    let title = metadata
        .as_ref()
        .and_then(|meta| nonempty_string(meta.get("title")))
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|message| message.role == "user")
                .or_else(|| messages.first())
                .map(|message| first_line_capped(&message.content))
        });
    let started_at = messages
        .iter()
        .filter_map(|message| message.created_at)
        .min()
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|meta| meta.get("createdAt"))
                .and_then(parse_timestamp)
        })
        .or_else(|| file_mtime_ms(&source.path));
    let ended_at = messages
        .iter()
        .filter_map(|message| message.created_at)
        .max()
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|meta| meta.get("lastModifiedAt"))
                .and_then(parse_timestamp)
        })
        .or(started_at);
    let parent = metadata
        .as_ref()
        .and_then(|meta| nonempty_string(meta.get("parentSessionId")))
        .map(str::to_owned);
    let mut conversation_metadata = json!({
        "source": "kiro", "format": "cli_v3", "session_id": source.session_id,
        "model_id": model, "history_mode": "archive", "session_metadata": metadata,
        "origin": source.root.origin,
    });
    if !controls.is_empty() {
        conversation_metadata["kiro_v3_events"] = Value::Array(controls);
    }
    if let Some(parent) = parent {
        conversation_metadata["parent_session_id"] = Value::String(parent);
        conversation_metadata["is_sidechain"] = Value::Bool(true);
    }
    let mut conversation = NormalizedConversation {
        agent_slug: "kiro".to_owned(),
        external_id: Some(source.session_id.clone()),
        title,
        workspace,
        source_path: source.path.clone(),
        started_at,
        ended_at,
        metadata: conversation_metadata,
        messages,
    };
    source.root.apply_workspace_rewrite(&mut conversation);
    Ok(Some(conversation))
}

#[cfg(feature = "kiro-sqlite")]
pub(super) fn readable(source: &sources::Source) -> Result<Option<NormalizedConversation>> {
    let snapshot = Snapshot::capture(source)?;
    snapshot.check(source)?;
    let conversation = parse(source)?;
    snapshot.check(source)?;
    Ok(conversation)
}

pub(super) fn scan(
    ctx: &ScanContext,
    excluded: &[PathBuf],
    failures: &mut SourceFailures,
    hooks: &mut SourceGroupHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    for source in sources::collect(ctx, excluded) {
        let snapshot = Snapshot::capture(&source);
        if let Ok(snapshot) = &snapshot
            && !hooks.should_scan(&snapshot.files.group)
        {
            if let Err(error) = snapshot.check(&source) {
                failures.record(&source.path, error);
            }
            continue;
        }
        ctx.tick();
        let parsed = snapshot.and_then(|snapshot| {
            snapshot.check(&source)?;
            let conversation = parse(&source)?;
            snapshot.check(&source)?;
            Ok((snapshot, conversation))
        });
        match parsed {
            Ok((snapshot, Some(conversation))) => {
                on_conversation(conversation)?;
                if let Err(error) = snapshot.check(&source) {
                    failures.record(&source.path, error);
                } else {
                    hooks.complete(&snapshot.files.group, 1)?;
                }
            }
            Ok((_, None)) => {}
            Err(error) => failures.record(&source.path, error),
        }
    }
    Ok(())
}

pub(super) fn discover(
    ctx: &ScanContext,
    excluded: &[PathBuf],
    out: &mut Vec<DiscoveredSourceFile>,
) {
    for source in sources::collect(ctx, excluded) {
        out.push(descriptor(&source, false));
        if source.metadata.as_ref().is_some_and(|path| path.is_file()) {
            out.push(descriptor(&source, true));
        }
    }
}
