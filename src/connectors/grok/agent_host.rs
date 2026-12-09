//! Grok Build agent-host sessions.
//!
//! The Grok Build installed from `https://x.ai/cli/unified/install.sh` runs
//! Cursor's agent host and keeps each session in its own directory:
//!
//! ```text
//! $GROK_HOME/agent-host/sessions/<session-uuid>/
//!   meta.json       ← sessionId, title, workspacePaths, createdAtMs, updatedAtMs,
//!                     latestRootBlobIdHex, origin
//!   session.sqlite  ← cursorDiskKV: `agentKv:blob:<sha256 hex>` → blob
//!                     ItemTable:    agentHost:sessionManifest (root id),
//!                                   agentHost:turnModel ({"modelId": …})
//!   grok-*, usage.json, … (ignored)
//! ```
//!
//! The blobs form the same content-addressed DAG as a Cursor CLI `store.db`
//! (see `cursor::cli_store`). Sessions this build writes itself
//! (`"origin": "host-native"`) do not record assistant steps in the root's
//! user-facing turn projection (field 8), so this reader uses root field 1:
//! the ordered model-context messages, each a JSON `{role, content}` blob with
//! AI-SDK style parts (`text`, `reasoning`, `tool-call`, `tool-result`).
//! System prompts and the `<user_info>` environment snapshot are skipped, and
//! only the `<user_query>` of a user turn is kept. After the agent compacts a
//! session, field 1 starts at the summary, so earlier turns are not indexed.
//! Sessions migrated from the Cursor CLI (`"origin":
//! "migrated-from-renderer-cas"`) keep their Cursor ID; the Cursor connector
//! may also index the original `store.db` under the `cursor` slug.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{AGENT_SLUG, GrokConnector, source_identity};
use crate::connectors::cursor::cli_store::wire::Fields;
use crate::connectors::cursor::prompt;
use crate::connectors::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use crate::connectors::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use crate::connectors::utils::{
    MAX_SCAN_FILE_BYTES, excluded_scan_paths_from_env, flatten_content, path_is_excluded,
    read_capped,
};
use crate::connectors::{file_modified_since, parse_timestamp};
use crate::types::{
    NormalizedConversation, NormalizedInvocation, NormalizedMessage, reindex_messages,
};

const BLOB_PREFIX: &str = "agentKv:blob:";
const DATABASE: &str = "session.sqlite";
const META: &str = "meta.json";

fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::with_capacity(64), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A session directory is named by its UUID and holds both files.
fn is_session_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(uuid)
        && path.join(DATABASE).is_file()
        && path.join(META).is_file()
}

/// Resolve a scan target to session directories: a session directory, an
/// exact file event inside one, the `sessions` or `agent-host` directory, or
/// a Grok base directory (`~/.grok`).
fn session_dirs(target: &Path) -> Vec<PathBuf> {
    if !target.is_dir() {
        let name = target.file_name().and_then(|name| name.to_str());
        if matches!(name, Some(DATABASE | "session.sqlite-wal" | META))
            && let Some(dir) = target.parent()
            && is_session_dir(dir)
        {
            return vec![dir.to_path_buf()];
        }
        return Vec::new();
    }
    if is_session_dir(target) {
        return vec![target.to_path_buf()];
    }
    let store = if target.ends_with("agent-host/sessions") {
        target.to_path_buf()
    } else if target.ends_with("agent-host") {
        target.join("sessions")
    } else {
        target.join("agent-host").join("sessions")
    };
    let mut dirs: Vec<PathBuf> = fs::read_dir(&store)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_session_dir(path))
        .collect();
    dirs.sort();
    dirs
}

pub(super) struct Session {
    root: ScanRoot,
    dir: PathBuf,
}

impl Session {
    fn database(&self) -> PathBuf {
        self.dir.join(DATABASE)
    }

    fn files(&self) -> [PathBuf; 3] {
        [
            self.database(),
            self.dir.join("session.sqlite-wal"),
            self.dir.join(META),
        ]
    }
}

/// Local sessions under each selected root, most specific root first.
/// Mirrored remote copies are not read yet: their store layout is resolved by
/// the `.grok/sessions` mirror rules in the parent module.
pub(super) fn selected(ctx: &ScanContext) -> Result<Vec<Session>> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut sessions: HashMap<PathBuf, (usize, Session)> = HashMap::new();
    for root in GrokConnector::source_roots(ctx) {
        if root.copy_boundary.is_some() || path_is_excluded(&root.root.path, &excluded) {
            continue;
        }
        let priority = source_identity(&root.root.path).components().count();
        for dir in session_dirs(&root.root.path) {
            if path_is_excluded(&dir, &excluded)
                || [DATABASE, META]
                    .iter()
                    .any(|name| path_is_excluded(&dir.join(name), &excluded))
            {
                continue;
            }
            let key = source_identity(&dir);
            if sessions.get(&key).is_some_and(|(p, _)| *p >= priority) {
                continue;
            }
            let session = Session {
                root: root.root.clone(),
                dir,
            };
            sessions.insert(key, (priority, session));
        }
    }
    let mut sessions: Vec<Session> = sessions
        .into_values()
        .map(|(_, session)| session)
        .filter(|session| {
            ctx.since_ts.is_none()
                || session
                    .files()
                    .iter()
                    .any(|path| file_modified_since(path, ctx.since_ts))
        })
        .collect();
    sessions.sort_by(|a, b| a.dir.cmp(&b.dir));
    Ok(sessions)
}

pub(super) fn discovered(session: &Session) -> Vec<DiscoveredSourceFile> {
    vec![
        DiscoveredSourceFile::new(
            AGENT_SLUG,
            &session.root,
            session.database(),
            DiscoveredSourceRole::SqliteDatabase,
            true,
        )
        .with_fs_metadata(),
        DiscoveredSourceFile::new(
            AGENT_SLUG,
            &session.root,
            session.dir.join(META),
            DiscoveredSourceRole::MetadataSidecar,
            true,
        )
        .with_fs_metadata(),
    ]
}

pub(super) fn scan(
    ctx: &ScanContext,
    failures: &mut usize,
    first_error: &mut Option<anyhow::Error>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    for session in selected(ctx)? {
        ctx.tick();
        match parse(&session.dir) {
            Ok(Some(mut conversation)) => {
                session.root.apply_workspace_rewrite(&mut conversation);
                on_conversation(conversation)
                    .with_context(|| format!("emit grok conversation {}", session.dir.display()))?;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    path = %session.dir.display(),
                    error = %format_args!("{error:#}"),
                    "grok: skipping unreadable agent-host session"
                );
                *failures += 1;
                first_error.get_or_insert(error);
            }
        }
    }
    Ok(())
}

/// Reads content-addressed blobs within one byte budget for the session.
struct Blobs<'a> {
    db: &'a Connection,
    remaining: u64,
}

impl Blobs<'_> {
    fn get(&mut self, id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(digest(id), "invalid Grok blob reference");
        let rows: Vec<Option<Vec<u8>>> = self.db.query_map_collect(
            "SELECT CASE WHEN length(value) <= ?2 THEN CAST(value AS BLOB) ELSE NULL END \
             FROM cursorDiskKV WHERE key = ?1",
            params![format!("{BLOB_PREFIX}{id}"), i64::try_from(self.remaining)?],
            |row| row.get_typed(0),
        )?;
        let Some(data) = rows.into_iter().next() else {
            return Ok(None);
        };
        let data = data.context("Grok session exceeds the scan size budget")?;
        ensure!(
            hex(&Sha256::digest(&data)).eq_ignore_ascii_case(id),
            "Grok session blob digest mismatch"
        );
        self.remaining -= u64::try_from(data.len())?;
        Ok(Some(data))
    }
}

fn item(db: &Connection, key: &str) -> Result<Option<Value>> {
    let rows: Vec<String> = db.query_map_collect(
        "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = ?1 AND length(value) <= 1048576",
        params![key],
        |row| row.get_typed(0),
    )?;
    Ok(rows
        .first()
        .and_then(|text| serde_json::from_str(text).ok()))
}

fn has_tables(db: &Connection) -> Result<bool> {
    for table in ["cursorDiskKV", "ItemTable"] {
        let columns: Vec<String> =
            db.query_map_collect(&format!("PRAGMA table_info({table})"), &[], |row| {
                row.get_typed(1)
            })?;
        if !["key", "value"]
            .iter()
            .all(|name| columns.iter().any(|column| column == name))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn message(role: &str, author: Option<&str>, content: String) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: author.map(str::to_owned),
        created_at: None,
        content,
        extra: json!({}),
        invocations: Vec::new(),
        snippets: Vec::new(),
    }
}

/// A user turn: keep the `<user_query>` and its timestamp; drop the harness
/// context around it (`<system_reminder>`, attached skills, environment).
/// A user message without a query (a compaction summary, a background task
/// notice) is kept and marked as simulated.
fn user(content: &Value, out: &mut Vec<NormalizedMessage>) {
    let texts: Vec<&str> = match content {
        Value::String(text) => vec![text.as_str()],
        Value::Array(parts) => parts
            .iter()
            .filter(|part| part["type"] == "text")
            .filter_map(|part| part["text"].as_str())
            .collect(),
        _ => Vec::new(),
    };
    if texts
        .first()
        .is_some_and(|t| t.trim_start().starts_with("<user_info>"))
    {
        return;
    }
    let mut queries = Vec::new();
    let mut stamp = None;
    for text in &texts {
        if let Some((query, time)) = prompt::unwrap(text) {
            stamp = stamp.or(time);
            queries.push(query);
        }
    }
    if queries.is_empty() {
        let text = texts.join("\n");
        if text.trim().is_empty() {
            return;
        }
        let mut msg = message("user", None, text.trim().to_owned());
        msg.extra["is_simulated_msg"] = json!(true);
        out.push(msg);
        return;
    }
    let mut msg = message("user", None, queries.join("\n"));
    msg.created_at = stamp;
    out.push(msg);
}

fn assistant(content: &Value, out: &mut Vec<NormalizedMessage>) {
    let Value::Array(parts) = content else {
        if let Some(text) = content.as_str().filter(|t| !t.trim().is_empty()) {
            out.push(message("assistant", None, text.to_owned()));
        }
        return;
    };
    for part in parts {
        match part["type"].as_str() {
            Some(kind @ ("text" | "reasoning")) => {
                if let Some(text) = part["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    let author = (kind == "reasoning").then_some("reasoning");
                    out.push(message("assistant", author, text.to_owned()));
                }
            }
            Some("tool-call") => {
                let name = part["toolName"].as_str().unwrap_or("unknown");
                let mut msg = message("assistant", None, format!("[Tool: {name}]"));
                msg.extra = json!({"cass": {"tool_call_count": 1}});
                msg.invocations.push(NormalizedInvocation {
                    name: name.to_owned(),
                    raw_name: None,
                    kind: "tool".to_owned(),
                    call_id: part["toolCallId"].as_str().map(str::to_owned),
                    arguments: part.get("args").filter(|v| !v.is_null()).cloned(),
                });
                out.push(msg);
            }
            _ => {}
        }
    }
}

fn tool(content: &Value, out: &mut Vec<NormalizedMessage>) {
    let Value::Array(parts) = content else {
        return;
    };
    for part in parts.iter().filter(|part| part["type"] == "tool-result") {
        let name = part["toolName"].as_str();
        let text = match &part["result"] {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => {
                let flat = flatten_content(other);
                if flat.is_empty() {
                    other.to_string()
                } else {
                    flat
                }
            }
        };
        let mut msg = message("tool", name, text);
        if let Some(id) = part["toolCallId"].as_str() {
            msg.extra["tool_call_id"] = json!(id);
        }
        out.push(msg);
    }
}

fn messages(blobs: &mut Blobs<'_>, root: &[u8]) -> Result<Vec<NormalizedMessage>> {
    let mut out = Vec::new();
    for reference in Fields::parse(root)?.all(1) {
        let owned;
        let data: &[u8] = if reference.len() == 32 {
            let id = hex(reference);
            match blobs.get(&id)? {
                Some(blob) => {
                    owned = blob;
                    &owned
                }
                None => bail!("missing Grok session blob {id}"),
            }
        } else {
            reference
        };
        if !data.starts_with(b"{") {
            continue;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(data) else {
            continue;
        };
        match msg["role"].as_str() {
            Some("user") => user(&msg["content"], &mut out),
            Some("assistant") => assistant(&msg["content"], &mut out),
            Some("tool") => tool(&msg["content"], &mut out),
            _ => {}
        }
    }
    Ok(out)
}

pub(super) fn parse(dir: &Path) -> Result<Option<NormalizedConversation>> {
    let meta_path = dir.join(META);
    let meta: Value =
        match read_capped(&meta_path).with_context(|| format!("read {}", meta_path.display()))? {
            Some(text) => serde_json::from_str(&text)
                .with_context(|| format!("parse {}", meta_path.display()))?,
            None => bail!("oversized {}", meta_path.display()),
        };
    let dir_id = dir.file_name().and_then(|name| name.to_str()).unwrap_or("");
    let id = meta["sessionId"].as_str().unwrap_or(dir_id);
    ensure!(
        uuid(id) && id == dir_id,
        "Grok session ID does not match its directory"
    );
    let database = dir.join(DATABASE);
    let db = open_with_flags(
        database.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("open {}", database.display()))?;
    db.execute("PRAGMA busy_timeout = 5000;")?;
    let (messages, model) = db.read_transaction(|db| -> Result<_> {
        if !has_tables(db)? {
            return Ok((Vec::new(), None));
        }
        // The manifest is read in the same snapshot as the blobs it names;
        // meta.json is rewritten separately and can lag behind.
        let root_id = item(db, "agentHost:sessionManifest")?
            .and_then(|m| m["latestRootBlobIdHex"].as_str().map(str::to_owned))
            .or_else(|| meta["latestRootBlobIdHex"].as_str().map(str::to_owned))
            .filter(|id| digest(id));
        let Some(root_id) = root_id else {
            return Ok((Vec::new(), None));
        };
        let mut blobs = Blobs {
            db,
            remaining: MAX_SCAN_FILE_BYTES,
        };
        let root = blobs
            .get(&root_id)?
            .context("missing Grok session root blob")?;
        let model =
            item(db, "agentHost:turnModel")?.and_then(|m| m["modelId"].as_str().map(str::to_owned));
        Ok((messages(&mut blobs, &root)?, model))
    })?;
    let mut messages = messages;
    if messages.is_empty() {
        return Ok(None);
    }

    let created = meta.get("createdAtMs").and_then(parse_timestamp);
    let updated = meta.get("updatedAtMs").and_then(parse_timestamp);
    let stamps = || messages.iter().filter_map(|m| m.created_at);
    let started_at = stamps().chain(created).min();
    let ended_at = stamps().chain(updated).max().or(created);
    let title = meta["title"]
        .as_str()
        .filter(|t| !t.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == "user" && m.extra["is_simulated_msg"] != true)?
                .content
                .lines()
                .find(|l| !l.trim().is_empty())
                .map(|l| l.chars().take(100).collect())
        });
    let workspace = meta["workspacePaths"]
        .as_array()
        .and_then(|paths| paths.iter().find_map(Value::as_str))
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    reindex_messages(&mut messages);

    let mut metadata = Map::new();
    metadata.insert("source".into(), json!(AGENT_SLUG));
    metadata.insert("grok_format".into(), json!("agent_host"));
    metadata.insert("session_id".into(), json!(id));
    if let Some(model) = model {
        metadata.insert("model".into(), json!(model));
    }
    if let Some(origin) = meta["origin"].as_str() {
        metadata.insert("grok_session_origin".into(), json!(origin));
    }

    Ok(Some(NormalizedConversation {
        agent_slug: AGENT_SLUG.to_owned(),
        external_id: Some(id.to_owned()),
        title,
        workspace,
        source_path: database,
        started_at,
        ended_at,
        metadata: Value::Object(metadata),
        messages,
    }))
}
