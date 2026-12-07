//! Read Alma's 0.4.977 conversation tables inside a caller-owned read transaction.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{ParamValue, RowExt};
use frankensqlite::params;
use serde_json::{Map, Value, json};

use crate::connectors::sqlite_sync::{Connection, ConnectionExt};
use crate::connectors::utils::env_var_nonempty;
use crate::{NormalizedConversation, NormalizedMessage};

#[path = "parts.rs"]
mod parts;

fn columns(db: &Connection, table: &str) -> Result<HashSet<String>> {
    // Ordinary tables only. A view or virtual table can project keys or desktop
    // activity through otherwise plausible transcript column names.
    let ddl: Vec<String> = db.query_map_collect(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?",
        params![table],
        |r| r.get_typed(0),
    )?;
    if !ddl.first().is_some_and(|sql| {
        let mut words = sql.split_ascii_whitespace();
        words
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("CREATE"))
            && words
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("TABLE"))
    }) {
        return Ok(HashSet::new());
    }
    // All callers supply fixed schema names. No identifiers come from the DB.
    Ok(db
        .query_map_collect(&format!("PRAGMA table_info({table})"), params![], |r| {
            r.get_typed(1)
        })?
        .into_iter()
        .collect())
}

fn has(columns: &HashSet<String>, keys: &[&str]) -> bool {
    keys.iter().all(|key| columns.contains(*key))
}

pub(super) fn supports_schema(db: &Connection) -> Result<bool> {
    Ok(has(
        &columns(db, "chat_threads")?,
        &[
            "id",
            "title",
            "model",
            "metadata",
            "created_at",
            "updated_at",
            "is_incognito",
        ],
    ) && has(
        &columns(db, "chat_messages")?,
        &[
            "id",
            "thread_id",
            "parent_id",
            "depth",
            "message",
            "timestamp",
            "created_at",
            "updated_at",
        ],
    ))
}

fn millis(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|ts| ts.timestamp_millis())
}

fn nonempty(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Number(n) => n.as_i64() != Some(0),
        _ => true,
    }
}

struct Thread {
    id: String,
    title: String,
    model: Option<String>,
    metadata: String,
    created: String,
    updated: String,
    workspace: Option<String>,
}

fn threads(db: &Connection) -> Result<Vec<Thread>> {
    let has_workspace = columns(db, "chat_threads")?.contains("workspace_id")
        && has(&columns(db, "workspaces")?, &["id", "path"]);
    let (path, join) = if has_workspace {
        ("w.path", "LEFT JOIN workspaces w ON w.id = t.workspace_id")
    } else {
        ("NULL", "")
    };
    let sql = format!(
        "SELECT t.id, t.title, t.model, t.metadata, t.created_at, t.updated_at, {path}
        FROM chat_threads t {join} WHERE COALESCE(t.is_incognito, 0) = 0 ORDER BY t.id"
    );
    Ok(db.query_map_collect(&sql, params![], |r| {
        Ok(Thread {
            id: r.get_typed(0)?,
            title: r.get_typed(1)?,
            model: r.get_typed(2)?,
            metadata: r.get_typed(3)?,
            created: r.get_typed(4)?,
            updated: r.get_typed(5)?,
            workspace: r.get_typed(6)?,
        })
    })?)
}

fn channel(db: &Connection, thread: &Thread, mappings: bool) -> Result<String> {
    if mappings {
        let platforms: Vec<String> = db.query_map_collect(
            "SELECT platform FROM channel_mappings WHERE thread_id = ? AND platform <> ''
             ORDER BY is_active DESC, platform ASC LIMIT 1",
            params![thread.id.as_str()],
            |r| r.get_typed(0),
        )?;
        if let Some(platform) = platforms.into_iter().next() {
            return Ok(platform);
        }
    }
    Ok(if thread.title.starts_with("Telegram:") {
        "telegram"
    } else if thread.title.starts_with("WeChat:") || thread.title.starts_with("Weixin:") {
        "weixin"
    } else {
        "chat"
    }
    .to_owned())
}

struct Node {
    id: String,
    parent: Option<String>,
    timestamp: String,
    metadata: Value,
    body_bytes: u64,
}

impl Node {
    fn is_cron_message(&self) -> bool {
        nonempty(&self.metadata["cronRunId"]) || nonempty(&self.metadata["cronAttemptId"])
    }
}

fn nodes(db: &Connection, thread_id: &str, metadata: bool) -> Result<Vec<Node>> {
    let meta_column = if metadata { "m.metadata" } else { "NULL" };
    let sql = format!(
        "SELECT m.id, m.parent_id, m.timestamp, {meta_column}, length(CAST(m.message AS BLOB))
        FROM chat_messages m JOIN chat_threads t ON m.thread_id = t.id
        WHERE t.id = ? AND COALESCE(t.is_incognito, 0) = 0
        ORDER BY m.depth, m.timestamp, m.created_at, m.id"
    );
    db.query_map_collect(&sql, params![thread_id], |r| {
        Ok((
            r.get_typed::<String>(0)?,
            r.get_typed::<Option<String>>(1)?,
            r.get_typed::<String>(2)?,
            r.get_typed::<Option<String>>(3)?,
            r.get_typed::<i64>(4)?,
        ))
    })?
    .into_iter()
    .map(|(id, parent, timestamp, raw, size)| {
        let metadata = raw
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .with_context(|| format!("invalid Alma message metadata for {id}"))?
            .unwrap_or(Value::Null);
        Ok(Node {
            id,
            parent,
            timestamp,
            metadata,
            body_bytes: u64::try_from(size)?,
        })
    })
    .collect()
}

/// Prefer the selected branch only when each node exists and its parent is
/// the preceding node. Stale selections fall back to the stored tree order.
fn active_branch<'a>(nodes: &'a [Node], path: &Value) -> Option<Vec<&'a Node>> {
    let path = path.as_array().filter(|ids| !ids.is_empty())?;
    let by_id: HashMap<_, _> = nodes.iter().map(|node| (node.id.as_str(), node)).collect();
    let mut selected = Vec::with_capacity(path.len());
    let mut parent = None;
    for id in path {
        let node = *by_id.get(id.as_str()?)?;
        if node.parent.as_deref() != parent {
            return None;
        }
        selected.push(node);
        parent = Some(node.id.as_str());
    }
    Some(selected)
}

fn usage(meta: &Value) -> Option<Value> {
    let raw = meta.get("usage")?.as_object()?;
    let mut out = Map::new();
    for key in [
        "inputTokens",
        "outputTokens",
        "totalTokens",
        "cachedInputTokens",
        "reasoningTokens",
        "promptTokens",
        "completionTokens",
    ] {
        if let Some(count) = raw.get(key).and_then(Value::as_u64) {
            out.insert(key.to_owned(), count.into());
        }
    }
    for (key, fields) in [
        (
            "inputTokenDetails",
            &["noCacheTokens", "cacheReadTokens", "cacheWriteTokens"][..],
        ),
        ("outputTokenDetails", &["textTokens", "reasoningTokens"][..]),
    ] {
        let mut details = Map::new();
        for &field in fields {
            if let Some(count) = raw
                .get(key)
                .and_then(|v| v.get(field))
                .and_then(Value::as_u64)
            {
                details.insert(field.to_owned(), count.into());
            }
        }
        if !details.is_empty() {
            out.insert(key.to_owned(), Value::Object(details));
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn messages(
    db: &Connection,
    id: &str,
    mut selected: &[&Node],
    thread_cron: bool,
) -> Result<Vec<NormalizedMessage>> {
    let mut messages = Vec::new();
    // A bridge thread can have thousands of messages and inline base64 files.
    // Batch small messages by both count and bytes. A single large attachment
    // is fetched alone, so multiple base64 payloads cannot multiply peak memory.
    while !selected.is_empty() {
        let mut bytes = selected[0].body_bytes;
        let mut end = 1;
        for node in selected.iter().take(16).skip(1) {
            bytes = bytes.saturating_add(node.body_bytes);
            if bytes > 2 * 1024 * 1024 {
                break;
            }
            end += 1;
        }
        let (chunk, remaining) = selected.split_at(end);
        selected = remaining;
        let placeholders = vec!["?"; chunk.len()].join(",");
        let mut args = vec![ParamValue::from(id.to_owned())];
        args.extend(chunk.iter().map(|node| ParamValue::from(node.id.clone())));
        let sql = format!(
            "SELECT m.id, m.message FROM chat_messages m JOIN chat_threads t ON m.thread_id = t.id
            WHERE t.id = ? AND COALESCE(t.is_incognito, 0) = 0 AND m.id IN ({placeholders})"
        );
        let mut bodies: HashMap<String, String> = db
            .query_map_collect(&sql, &args, |r| Ok((r.get_typed(0)?, r.get_typed(1)?)))?
            .into_iter()
            .collect();
        for node in chunk {
            let raw = bodies
                .remove(&node.id)
                .context("missing Alma message body in read transaction")?;
            let Some(mut message) = parts::render(&raw)
                .with_context(|| format!("invalid Alma UIMessage {}", node.id))?
            else {
                continue;
            };
            message.idx = i64::try_from(messages.len())?;
            message.created_at = millis(&node.timestamp);
            message.extra["message_id"] = json!(node.id);
            message.extra["parent_id"] = json!(node.parent);
            if thread_cron || node.is_cron_message() {
                message.extra["is_cron"] = true.into();
            }
            if let Some(usage) = usage(&node.metadata) {
                message.extra["usage"] = usage;
            }
            messages.push(message);
        }
    }
    Ok(messages)
}

struct Options {
    channel_mappings: bool,
    message_meta: bool,
    include_cron: bool,
}

fn project_thread(
    db: &Connection,
    path: &Path,
    thread: Thread,
    options: &Options,
) -> Result<Option<NormalizedConversation>> {
    let meta: Value = serde_json::from_str(&thread.metadata)
        .with_context(|| format!("invalid Alma thread metadata for {}", thread.id))?;
    let thread_cron = meta["isCron"] == true
        || nonempty(&meta["cronFor"])
        || thread.title.starts_with("⏰ Cron:");
    if thread_cron && !options.include_cron {
        return Ok(None);
    }
    let all = nodes(db, &thread.id, options.message_meta)?;
    let active = active_branch(&all, &meta["activePath"]);
    let branch = if active.is_some() {
        "active_path"
    } else {
        "all_messages"
    };
    let mut selected = active.unwrap_or_else(|| all.iter().collect());
    // A scheduled run can deliver a report into an interactive bridge.
    // Classify these deliveries individually on the selected branch.
    selected.retain(|node| {
        node.metadata["isCompactionIndicator"] != true
            && (options.include_cron || !node.is_cron_message())
    });
    let messages = messages(db, &thread.id, &selected, thread_cron)?;
    if messages.is_empty() {
        return Ok(None);
    }
    let cron = thread_cron || messages.iter().all(|msg| msg.extra["is_cron"] == true);
    let channel = channel(db, &thread, options.channel_mappings)?;
    let ended_at = millis(&thread.updated)
        .into_iter()
        .chain(messages.iter().filter_map(|m| m.created_at))
        .max();
    Ok(Some(NormalizedConversation {
        agent_slug: "alma".into(),
        external_id: Some(thread.id),
        title: Some(thread.title),
        workspace: thread
            .workspace
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from),
        source_path: path.to_owned(),
        started_at: millis(&thread.created),
        ended_at,
        metadata: json!({"source":"alma","channel":channel,"branch":branch,"is_cron":cron,"model":thread.model}),
        messages,
    }))
}

pub(super) fn visit_threads(
    db: &Connection,
    path: &Path,
    emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let channel_mappings = has(
        &columns(db, "channel_mappings")?,
        &["thread_id", "platform", "is_active"],
    );
    let message_meta = columns(db, "chat_messages")?.contains("metadata");
    let include_cron = env_var_nonempty("CASS_ALMA_INCLUDE_CRON")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let options = Options {
        channel_mappings,
        message_meta,
        include_cron,
    };
    let mut first_invalid = None;
    let mut invalid_count = 0;
    for thread in threads(db)? {
        match project_thread(db, path, thread, &options) {
            Ok(Some(conversation)) => emit(conversation)?,
            Ok(None) => {}
            Err(error) if error.is::<serde_json::Error>() => {
                // Report the record's identity without copying malformed transcript
                // content from a serde diagnostic into logs or downstream errors.
                tracing::warn!(%error, "skipping malformed Alma conversation");
                first_invalid.get_or_insert_with(|| error.to_string());
                invalid_count += 1;
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(first) = first_invalid {
        anyhow::bail!("{invalid_count} malformed Alma conversation(s); first error: {first}");
    }
    Ok(())
}
