//! Read the active Cursor CLI session DAG. Native format and CLI resume proof:
//! https://github.com/xhluca/cursor-session-interoperability/blob/main/docs/format.md
//! The selected root's field 8 contains the user-facing turn projection.
//! Root field 1 also references model context, system prompts and environment
//! snapshots, and is deliberately not treated as a transcript.

mod paths;
mod shell;
mod tools;
mod twins;
pub(super) use twins::TranscriptTwins;
pub(crate) mod wire;

use std::borrow::Cow;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::RowExt;
use frankensqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    Connection, ConnectionExt, CursorConnector, MAX_SCAN_FILE_BYTES, NormalizedConversation,
    NormalizedMessage, parse_timestamp, reindex_messages,
};
pub(super) use paths::{candidates, remote_id, selected};
use wire::Fields;

fn unhex(text: &str) -> Result<Vec<u8>> {
    ensure!(
        text.len().is_multiple_of(2) && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid Cursor metadata encoding"
    );
    (0..text.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?))
        .collect()
}

struct Read<'a> {
    db: &'a Connection,
    remaining: u64,
}

impl Read<'_> {
    fn blob(&mut self, id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid Cursor blob reference"
        );
        // Avoid loading an oversized blob while distinguishing it from an
        // absent hash (an exact 32-byte inline message can have that shape).
        let blobs: Vec<Option<Vec<u8>>> = self.db.query_map_collect(
            "SELECT CASE WHEN length(data) <= ?2 THEN data ELSE NULL END FROM blobs WHERE id = ?1",
            params![id, i64::try_from(self.remaining)?],
            |row| row.get_typed(0),
        )?;
        let Some(data) = blobs.into_iter().next() else {
            return Ok(None);
        };
        let data = data.context("oversized selected Cursor history blob")?;
        ensure!(
            Sha256::digest(&data).as_slice() == unhex(id)?,
            "selected Cursor history blob digest mismatch"
        );
        self.remaining -= u64::try_from(data.len())?;
        Ok(Some(data))
    }

    /// The schema distinguishes a raw text payload from attachments, binary
    /// data and nested messages. Only call this for known text/blob field pairs.
    fn text<'a>(
        &mut self,
        fields: &Fields<'a>,
        inline_tag: u64,
        blob_tag: u64,
    ) -> Result<Option<Cow<'a, str>>> {
        if let Some(text) = fields.text(inline_tag) {
            return Ok(Some(Cow::Borrowed(text)));
        }
        let Some(id) = fields.all(blob_tag).next().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        ensure!(id.len() == 32, "invalid Cursor text blob ID");
        let bytes = self.node(id, |_| false)?.into_owned();
        let text =
            String::from_utf8(bytes).context("invalid UTF-8 in selected Cursor text blob")?;
        Ok((!text.trim().is_empty() && !text.contains('\0')).then_some(Cow::Owned(text)))
    }

    fn node<'a>(
        &mut self,
        field: &'a [u8],
        inline: impl FnOnce(&Fields<'_>) -> bool,
    ) -> Result<Cow<'a, [u8]>> {
        if field.len() != 32 {
            return Ok(Cow::Borrowed(field));
        }
        use std::fmt::Write as _;
        let mut id = String::with_capacity(64);
        for byte in field {
            write!(id, "{byte:02x}")?;
        }
        if let Some(blob) = self.blob(&id)? {
            return Ok(Cow::Owned(blob));
        }
        // Length alone cannot distinguish a digest from a short embedded
        // protobuf. Only allow a missing candidate hash as a complete node
        // with the expected native field shape at this exact edge.
        ensure!(
            Fields::parse(field).is_ok_and(|f| inline(&f)),
            "missing selected Cursor history blob"
        );
        Ok(Cow::Borrowed(field))
    }
}

fn message(
    role: &str,
    author: Option<&str>,
    content: impl Into<String>,
    created_at: Option<i64>,
) -> NormalizedMessage {
    NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author: author.map(str::to_owned),
        created_at,
        content: content.into(),
        extra: json!({}),
        invocations: Vec::new(),
        snippets: Vec::new(),
    }
}

fn agent_turn(
    read: &mut Read<'_>,
    fields: &Fields<'_>,
    messages: &mut Vec<NormalizedMessage>,
) -> Result<()> {
    for user in fields.all(1) {
        let node = read.node(user, |f| f.text(1).is_some())?;
        let user = Fields::parse(&node)?;
        if let Some(raw) = read.text(&user, 1, 18)? {
            let raw = raw.as_ref();
            let (text, stamp) = super::prompt::unwrap(raw).unwrap_or((raw, None));
            let time = user.timestamp(25).or_else(|| user.timestamp(26)).or(stamp);
            let mut prompt = message("user", None, text, time);
            if user.int(5).is_some_and(|flag| flag != 0) {
                prompt.extra["is_simulated_msg"] = json!(true);
                if let Some(reason) = user.int(9) {
                    prompt.extra["simulated_msg_reason"] = json!(reason);
                }
            }
            messages.push(prompt);
        }
    }
    for step in fields.all(2) {
        let node = read.node(step, |f| {
            f.all(2)
                .any(|v| Fields::parse(v).is_ok_and(|b| tools::recognized(&b)))
                || [1, 3].iter().any(|&tag| {
                    f.all(tag)
                        .any(|v| Fields::parse(v).is_ok_and(|b| b.text(1).is_some()))
                })
        })?;
        let step = Fields::parse(&node)?;
        for call in step.all(2) {
            tools::append(read, &Fields::parse(call)?, messages)?;
        }
        for (tag, author) in [(1, None), (3, Some("reasoning"))] {
            for nested in step.all(tag) {
                let block = Fields::parse(nested)?;
                if let Some(text) = block.text(1) {
                    let time = if tag == 1 {
                        block.timestamp(2)
                    } else {
                        block.timestamp(4).or_else(|| block.timestamp(3))
                    };
                    messages.push(message("assistant", author, text, time));
                }
            }
        }
    }
    Ok(())
}

fn metadata(db: &Connection, path: &Path, tables: &[String]) -> Result<Option<Value>> {
    if !["meta", "blobs"]
        .iter()
        .all(|required| tables.iter().any(|table| table == required))
    {
        return Ok(None);
    }
    // The filename and both table names are generic. Check the columns before
    // applying Cursor's key and blob queries to an explicitly selected file.
    for (sql, required) in [
        ("PRAGMA table_info(meta)", ["key", "value"]),
        ("PRAGMA table_info(blobs)", ["id", "data"]),
    ] {
        let columns: Vec<String> = db.query_map_collect(sql, &[], |row| row.get_typed(1))?;
        if !required
            .iter()
            .all(|name| columns.iter().any(|column| column == name))
        {
            return Ok(None);
        }
    }
    let records: Vec<String> = db.query_map_collect(
        "SELECT value FROM meta WHERE key = '0' AND length(value) <= 2097152",
        &[],
        |row| row.get_typed(0),
    )?;
    let Some(encoded) = records.first() else {
        return Ok(None);
    };
    let meta: Value =
        serde_json::from_slice(&unhex(encoded)?).context("invalid Cursor session metadata")?;
    let Some(id) = meta["agentId"].as_str().filter(|id| paths::uuid(id)) else {
        return Ok(None);
    };
    if path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .is_some_and(|dir| paths::uuid(dir) && dir != id)
    {
        return Ok(None);
    }
    if !meta["latestRootBlobId"]
        .as_str()
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(None);
    }
    Ok(Some(meta))
}

/// Admit identity and payload in the same SQLite snapshot. An anonymously
/// copied DB may first reveal its transcript twin through the meta row.
pub(super) fn with_session<T>(
    path: &Path,
    expected: Option<&str>,
    mut owns: impl FnMut(&str) -> bool,
    load: impl FnOnce(&Connection, &Value) -> Result<T>,
) -> Result<Option<T>> {
    let mut identified = false;
    let result = (|| {
        let db = super::open_with_flags(
            path.to_string_lossy().as_ref(),
            super::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        db.read_transaction(|db| {
            let tables: Vec<String> = db.query_map_collect(
                "SELECT name FROM sqlite_master WHERE type='table'",
                &[],
                |row| row.get_typed(0),
            )?;
            let Some(meta) = metadata(db, path, &tables)? else {
                return Ok(None);
            };
            identified = true;
            let id = meta["agentId"].as_str().expect("verified session ID");
            let parent = parent_id(&meta);
            if expected.is_some_and(|other| other != id)
                || (meta["subagentInfo"].is_object() && super::agent_transcripts::skip_subagents())
                || owns(&super::agent_transcripts::external_id(id, parent))
            {
                return Ok(None);
            }
            load(db, &meta).map(Some)
        })
    })();
    // A broken secondary store must not block an otherwise readable primary
    // transcript. Once metadata reveals a child, its parent-scoped identity is
    // authoritative even when an unrelated primary transcript has the same ID.
    if result.is_err() && !identified {
        let named = expected.or_else(|| {
            path.parent()?
                .file_name()?
                .to_str()
                .filter(|id| paths::uuid(id))
        });
        if named.is_some_and(owns) {
            return Ok(None);
        }
    }
    result
}

fn parent_id(meta: &Value) -> Option<&str> {
    meta["subagentInfo"]["parentAgentId"]
        .as_str()
        .filter(|id| paths::uuid(id))
}

pub(super) fn conversation(
    db: &Connection,
    path: &Path,
    meta: &Value,
) -> Result<Option<NormalizedConversation>> {
    let id = meta["agentId"].as_str().expect("verified session ID");
    let root_id = meta["latestRootBlobId"].as_str().expect("verified root ID");
    let mut read = Read {
        db,
        remaining: MAX_SCAN_FILE_BYTES,
    };
    let root_data = read
        .blob(root_id)?
        .context("missing selected Cursor history blob (root)")?;
    let root = Fields::parse(&root_data)?;
    let mut messages = Vec::new();
    for index in root.all(8) {
        let node = read.node(index, |f| {
            f.all(1).next().is_some() || f.all(2).next().is_some()
        })?;
        let index = Fields::parse(&node)?;
        for tag in [1, 2] {
            for reference in index.all(tag) {
                let node = read.node(reference, |f| {
                    f.all(1).next().is_some() || f.all(2).next().is_some()
                })?;
                let turn = Fields::parse(&node)?;
                match tag {
                    1 => agent_turn(&mut read, &turn, &mut messages)?,
                    _ => shell::turn(&mut read, &turn, &mut messages)?,
                }
            }
        }
    }
    if messages.is_empty() {
        return Ok(None);
    }
    let workspace = root.text(9).and_then(CursorConnector::parse_workspace_uri);
    let created = meta.get("createdAt").and_then(parse_timestamp);
    let started_at = messages
        .iter()
        .filter_map(|m| m.created_at)
        .chain(created)
        .min();
    let ended_at = messages
        .iter()
        .filter_map(|m| m.created_at)
        .max()
        .or(created);
    let title = meta["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|m| m.role == "user" && m.extra["is_simulated_msg"] != true)?
                .content
                .lines()
                .next()
                .map(|s| s.chars().take(100).collect())
        });
    reindex_messages(&mut messages);
    // Metadata may contain a blob encryption key. Only project an allowlist.
    let mut metadata = json!({"source":"cursor","cursor_format":"cli_store","session_id":id});
    let parent = parent_id(meta);
    if let Some(parent) = parent {
        metadata["is_sidechain"] = json!(true);
        metadata["parent_session_id"] = json!(parent);
        metadata["native_session_id"] = json!(id);
        let info = &meta["subagentInfo"];
        if let Some(root) = info["rootParentAgentId"]
            .as_str()
            .filter(|id| paths::uuid(id))
        {
            metadata["root_parent_session_id"] = json!(root);
        }
        if let Some(call) = info["toolCallId"].as_str().filter(|s| !s.trim().is_empty()) {
            metadata["parent_tool_call_id"] = json!(call);
        }
    }
    Ok(Some(NormalizedConversation {
        agent_slug: "cursor".to_owned(),
        external_id: Some(super::agent_transcripts::external_id(id, parent)),
        title,
        workspace,
        source_path: path.to_owned(),
        started_at,
        ended_at,
        metadata,
        messages,
    }))
}
