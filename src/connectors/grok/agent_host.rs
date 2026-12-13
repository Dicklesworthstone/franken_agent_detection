//! Read unified Grok Build's local `agent-host/sessions/<uuid>` stores.
//!
//! Format evidence: <https://github.com/Dicklesworthstone/franken_agent_detection/issues/38>.
//! The current root's field 1 is the ordered AI-SDK model context. The Cursor
//! turn projection in field 8 omits host-native assistant steps. Compaction
//! can remove older messages from field 1, so this is explicitly partial
//! history, never a claim to recover all pre-compaction turns.

mod messages;
mod paths;
mod snapshot;

use std::borrow::Cow;
use std::fs;
use std::io::Read as _;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{AGENT_SLUG, source_identity};
use crate::connectors::cursor::cli_store::wire::Fields;
use crate::connectors::parse_timestamp;
use crate::connectors::scan::{DiscoveredSourceFile, ScanContext};
use crate::connectors::source_read::{BudgetReader, SourceFailures};
use crate::connectors::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use crate::connectors::utils::MAX_SCAN_FILE_BYTES;
use crate::types::{NormalizedConversation, NormalizedMessage, reindex_messages};

use paths::{Session, selected};
use snapshot::Snapshot;

pub(super) fn is_scoped_path(path: &std::path::Path) -> bool {
    paths::is_scoped_path(path)
}

pub(super) fn is_native_selection(path: &std::path::Path) -> bool {
    paths::is_native_selection(path)
}

pub(super) fn discover(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
    let selection = selected(ctx)?;
    let mut failures = SourceFailures::default();
    for (path, error) in selection.failures {
        failures.record(&path, error);
    }
    failures.finish("grok native selection")?;
    Ok(selection
        .sessions
        .iter()
        .flat_map(Session::discovered)
        .collect())
}

const ITEM_LIMIT: u64 = 1024 * 1024;

fn digest(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Every referenced blob is verified and charged to the same session budget.
struct Blobs<'a> {
    db: &'a Connection,
    remaining: u64,
}

impl Blobs<'_> {
    fn get(&mut self, id: &str) -> Result<Option<Vec<u8>>> {
        ensure!(digest(id), "invalid Grok blob reference");
        let rows: Vec<Option<Vec<u8>>> = self.db.query_map_collect(
            "SELECT CASE WHEN length(CAST(value AS BLOB)) <= ?2 THEN CAST(value AS BLOB) ELSE NULL END \
             FROM cursorDiskKV WHERE key = ?1 LIMIT 2",
            params![format!("agentKv:blob:{}", id.to_ascii_lowercase()), i64::try_from(self.remaining)?],
            |row| row.get_typed(0),
        )?;
        ensure!(rows.len() <= 1, "ambiguous Grok blob identity");
        let Some(data) = rows.into_iter().next() else {
            return Ok(None);
        };
        let data = data.context("Grok session blob exceeds the scan size budget or is NULL")?;
        ensure!(
            hex(&Sha256::digest(&data)).eq_ignore_ascii_case(id),
            "Grok session blob digest mismatch"
        );
        let size = u64::try_from(data.len())?;
        ensure!(
            size <= self.remaining,
            "Grok session exceeds the scan size budget"
        );
        self.remaining -= size;
        Ok(Some(data))
    }

    fn message<'a>(&mut self, reference: &'a [u8]) -> Result<Cow<'a, [u8]>> {
        if reference.len() != 32 {
            return Ok(Cow::Borrowed(reference));
        }
        let id = hex(reference);
        if let Some(bytes) = self.get(&id)? {
            return Ok(Cow::Owned(bytes));
        }
        // A short inline JSON message can also be exactly 32 bytes. Only its
        // complete native shape can disambiguate it from a missing digest.
        ensure!(
            serde_json::from_slice::<Value>(reference).is_ok_and(|value| {
                value["role"].as_str().is_some() && value.get("content").is_some()
            }),
            "missing Grok session blob {id}"
        );
        Ok(Cow::Borrowed(reference))
    }
}

fn item(db: &Connection, key: &str) -> Result<Option<Value>> {
    let rows: Vec<Option<String>> = db.query_map_collect(
        "SELECT CASE WHEN length(CAST(value AS BLOB)) <= ?2 THEN CAST(value AS TEXT) ELSE NULL END \
         FROM ItemTable WHERE key = ?1 LIMIT 2",
        params![key, i64::try_from(ITEM_LIMIT)?],
        |row| row.get_typed(0),
    )?;
    ensure!(rows.len() <= 1, "ambiguous Grok item {key}");
    rows.into_iter()
        .next()
        .map(|text| {
            let text = text.with_context(|| format!("oversized or NULL Grok item {key}"))?;
            let value: Value =
                serde_json::from_str(&text).with_context(|| format!("invalid Grok item {key}"))?;
            ensure!(
                value.is_object(),
                "invalid Grok item {key}: expected an object"
            );
            Ok(value)
        })
        .transpose()
}

fn check_schema(db: &Connection) -> Result<()> {
    for table in ["cursorDiskKV", "ItemTable"] {
        let columns: Vec<String> =
            db.query_map_collect(&format!("PRAGMA table_info({table})"), &[], |row| {
                row.get_typed(1)
            })?;
        ensure!(
            ["key", "value"]
                .iter()
                .all(|name| columns.iter().any(|column| column == name)),
            "unsupported Grok agent-host database schema: {table}"
        );
    }
    Ok(())
}

fn read_messages(blobs: &mut Blobs<'_>, root: &[u8]) -> Result<Vec<NormalizedMessage>> {
    let mut out = Vec::new();
    let fields = Fields::parse(root)?;
    for (index, reference) in fields.all_bytes(1)?.enumerate() {
        let bytes = blobs.message(reference)?;
        let raw: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid Grok message JSON at context position {index}"))?;
        messages::append(&raw, &mut out)
            .with_context(|| format!("Grok context message {index}"))?;
    }
    reindex_messages(&mut out);
    Ok(out)
}

fn read_metadata(session: &Session) -> Result<Value> {
    let path = &session.metadata.source_path;
    let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut text = String::new();
    BudgetReader::new(file, ITEM_LIMIT)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    let meta: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    ensure!(
        meta["schemaVersion"].as_u64() == Some(1),
        "unsupported Grok metadata schema version"
    );
    let identity = source_identity(&session.dir);
    let id = meta["sessionId"]
        .as_str()
        .context("missing Grok session ID")?;
    ensure!(
        identity.file_name().and_then(std::ffi::OsStr::to_str) == Some(id),
        "Grok session ID does not match its directory"
    );
    Ok(meta)
}

fn read_database(
    session: &Session,
    meta: &Value,
) -> Result<(Vec<NormalizedMessage>, Option<String>)> {
    let database = session.dir.join("session.sqlite");
    let db = open_with_flags(
        database.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("open {}", database.display()))?;
    db.execute("PRAGMA busy_timeout = 5000;")?;
    db.read_transaction(|db| {
        check_schema(db)?;
        // A present manifest is authoritative, even when metadata lags. Invalid
        // manifests must fail instead of reviving a stale metadata root.
        let manifest = item(db, "agentHost:sessionManifest")?;
        if let Some(id) = manifest.as_ref().and_then(|value| value.get("sessionId")) {
            ensure!(
                id == &meta["sessionId"],
                "Grok manifest session ID mismatch"
            );
        }
        let root_id = manifest.as_ref().unwrap_or(meta)["latestRootBlobIdHex"]
            .as_str()
            .filter(|id| digest(id))
            .context("invalid or missing Grok session root")?;
        let mut blobs = Blobs {
            db,
            remaining: MAX_SCAN_FILE_BYTES,
        };
        let root = blobs
            .get(root_id)?
            .context("missing Grok session root blob")?;
        let model = item(db, "agentHost:turnModel")?.and_then(|value| {
            value["modelId"]
                .as_str()
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
        });
        Ok((read_messages(&mut blobs, &root)?, model))
    })
}

fn parse(
    session: &Session,
    ctx: &ScanContext,
    snapshot: Snapshot,
) -> Result<(Option<NormalizedConversation>, Snapshot)> {
    snapshot.check()?;
    ctx.tick();
    snapshot.check()?;
    let meta = read_metadata(session)?;
    let (messages, model) = read_database(session, &meta)?;
    snapshot.check()?;
    if messages.is_empty() {
        return Ok((None, snapshot));
    }
    let created = meta.get("createdAtMs").and_then(parse_timestamp);
    let updated = meta.get("updatedAtMs").and_then(parse_timestamp);
    let started_at = messages
        .iter()
        .filter_map(|message| message.created_at)
        .chain(created)
        .min();
    let ended_at = messages
        .iter()
        .filter_map(|message| message.created_at)
        .chain(updated)
        .max()
        .or(created);
    let title = meta["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            messages
                .iter()
                .find(|message| {
                    message.role == "user" && message.extra["cass"]["attachments"].is_null()
                })
                .or_else(|| messages.iter().find(|message| message.role == "user"))?
                .content
                .lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| line.chars().take(100).collect())
        });
    let workspace = meta["workspacePaths"]
        .as_array()
        .and_then(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .find(|path| !path.trim().is_empty())
        })
        .map(PathBuf::from);
    let mut metadata = json!({
        "source": AGENT_SLUG,
        "grok_format": "agent_host",
        "session_id": meta["sessionId"],
        "history_kind": "model_context",
        "history_complete": false,
    });
    if let Some(model) = model {
        // This is the selected session model, not proof of a model for every
        // historical message in a conversation that may have switched models.
        metadata["model"] = json!(model);
    }
    if let Some(origin) = meta["origin"].as_str() {
        metadata["grok_session_origin"] = json!(origin);
    }
    if let Some(archived) = meta["isArchived"].as_bool() {
        metadata["is_archived"] = json!(archived);
    }
    Ok((
        Some(NormalizedConversation {
            agent_slug: AGENT_SLUG.to_owned(),
            external_id: meta["sessionId"].as_str().map(str::to_owned),
            title,
            workspace,
            source_path: session.dir.join("session.sqlite"),
            started_at,
            ended_at,
            metadata,
            messages,
        }),
        snapshot,
    ))
}

pub(super) fn scan(
    ctx: &ScanContext,
    failures: &mut usize,
    first_error: &mut Option<anyhow::Error>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let selection = selected(ctx)?;
    for (path, error) in selection.failures {
        tracing::warn!(path = %path.display(), %error, "grok: agent-host selection needs retry");
        *failures += 1;
        first_error.get_or_insert_with(|| error.context(format!("Grok source {}", path.display())));
    }
    // Pin all selected generations before invoking the host. A callback for
    // an earlier session can replace a later database without changing its
    // size or mtime, so observing each source just before parsing is too late.
    let sessions: Vec<_> = selection
        .sessions
        .into_iter()
        .map(|session| {
            let snapshot = Snapshot::capture(&session);
            (session, snapshot)
        })
        .collect();
    for (session, snapshot) in sessions {
        let outcome = snapshot.and_then(|snapshot| parse(&session, ctx, snapshot));
        let error = match outcome {
            Ok((conversation, snapshot)) => {
                if let Some(mut conversation) = conversation {
                    session.root.apply_workspace_rewrite(&mut conversation);
                    // Consumer errors stop immediately; only source failures
                    // may be deferred until healthy siblings have streamed.
                    on_conversation(conversation).with_context(|| {
                        format!("emit grok conversation {}", session.dir.display())
                    })?;
                }
                snapshot.check().err()
            }
            Err(error) => Some(error),
        };
        if let Some(error) = error {
            tracing::warn!(path = %session.dir.display(), %error, "grok: agent-host source needs retry");
            *failures += 1;
            first_error.get_or_insert_with(|| {
                error.context(format!("Grok session {}", session.dir.display()))
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let db = Connection::open(":memory:").unwrap();
        db.execute("CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB)")
            .unwrap();
        db
    }

    #[test]
    fn blob_budget_counts_utf8_bytes_even_when_sqlite_stores_text() {
        let db = database();
        let text = "λλλλ";
        let id = hex(&Sha256::digest(text.as_bytes()));
        db.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            params![format!("agentKv:blob:{id}"), text],
        )
        .unwrap();
        let mut blobs = Blobs {
            db: &db,
            remaining: 6,
        };
        let error = blobs.get(&id).unwrap_err();
        assert!(error.to_string().contains("scan size budget"));
        assert_eq!(blobs.remaining, 6);
    }

    #[test]
    fn referenced_blobs_share_one_budget_and_accept_its_exact_limit() {
        let db = database();
        let bytes = b"content";
        let id = hex(&Sha256::digest(bytes));
        db.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            params![format!("agentKv:blob:{id}"), bytes.as_slice()],
        )
        .unwrap();
        let mut blobs = Blobs {
            db: &db,
            remaining: 14,
        };
        assert_eq!(blobs.get(&id).unwrap().unwrap(), bytes);
        assert_eq!(blobs.get(&id).unwrap().unwrap(), bytes);
        assert_eq!(blobs.remaining, 0);
        assert!(blobs.get(&id).is_err());
    }
}
