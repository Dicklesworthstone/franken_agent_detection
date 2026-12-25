use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use frankensqlite::{compat::RowExt, params};
use serde_json::{Value, json};

use super::{NormalizedConversation, SLUG, ScanContext, SqliteSource, records};
use crate::connectors::source_read::SourceFailures;
use crate::connectors::sqlite_sync::{Connection, ConnectionExt};
use crate::connectors::utils::{MAX_SCAN_FILE_BYTES, env_var_nonempty};

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

pub(super) struct Schema {
    tombstones: bool,
    chunked: bool,
    metadata: HashSet<String>,
}

fn columns(db: &Connection, tables: &HashSet<String>, table: &str) -> Result<HashSet<String>> {
    if !tables.contains(table) {
        return Ok(HashSet::new());
    }
    // All names are constants. Views cannot masquerade as transcript tables.
    let names = db.query_map_collect(&format!("PRAGMA table_info({table})"), params![], |r| {
        r.get_typed(1)
    })?;
    Ok(names.into_iter().collect())
}

fn has_columns(columns: &HashSet<String>, keys: &[&str]) -> bool {
    keys.iter().all(|k| columns.contains(*k))
}

pub(super) fn schema(db: &Connection) -> Result<Option<Schema>> {
    let tables: HashSet<String> = db
        .query_map_collect(
            "SELECT name FROM sqlite_master WHERE type = 'table'",
            params![],
            |r| r.get_typed(0),
        )?
        .into_iter()
        .collect();
    let metadata = columns(db, &tables, "session_metadata")?;
    let has = |name, keys: &[&str]| -> Result<bool> {
        Ok(has_columns(&columns(db, &tables, name)?, keys))
    };
    if !has_columns(
        &metadata,
        &[
            "session_id",
            "payload_json",
            "name",
            "backend",
            "model",
            "created_at",
            "last_message_at",
        ],
    ) || !has(
        "session_messages",
        &[
            "session_id",
            "sequence",
            "message_id",
            "message_type",
            "message_ts",
            "record_json",
        ],
    )? || !has(
        "operational_schema_migrations",
        &["scope", "version", "applied_at"],
    )? {
        return Ok(None);
    }

    let tombstones = tables.contains("session_metadata_tombstones");
    let chunked = tables.contains("session_message_payloads");
    if (tombstones && !has("session_metadata_tombstones", &["session_id"])?)
        || chunked != tables.contains("session_message_chunks")
        || (chunked
            && (!has(
                "session_message_payloads",
                &["session_id", "sequence", "record_bytes", "sha256"],
            )? || !has(
                "session_message_chunks",
                &["session_id", "sequence", "chunk_index", "data", "sha256"],
            )?))
    {
        return Ok(None);
    }
    Ok(Some(Schema {
        metadata,
        tombstones,
        chunked,
    }))
}

struct Session {
    id: String,
    title: String,
    backend: String,
    model: String,
    payload: String,
    created: i64,
    updated: Option<i64>,
    parent: Option<String>,
    subagent_parent: Option<String>,
    archived: Option<i64>,
    adapter: Option<String>,
    external: Option<String>,
}

fn session(row: &frankensqlite::Row) -> Result<Session> {
    Ok(Session {
        id: row.get_typed(0)?,
        title: row.get_typed(1)?,
        backend: row.get_typed(2)?,
        model: row.get_typed(3)?,
        payload: row.get_typed(4)?,
        created: row.get_typed(5)?,
        updated: row.get_typed(6)?,
        parent: row.get_typed(7)?,
        subagent_parent: row.get_typed(8)?,
        archived: row.get_typed(9)?,
        adapter: row.get_typed(10)?,
        external: row.get_typed(11)?,
    })
}

fn sessions(db: &Connection, schema: &Schema) -> Result<Vec<Result<Session>>> {
    let optional = [
        "parent_session_id",
        "subagent_parent_session_id",
        "is_archived",
        "external_adapter_id",
        "external_source_session_id",
    ]
    .map(|name| {
        if schema.metadata.contains(name) {
            name
        } else {
            "NULL"
        }
    })
    .join(",");
    let visible = if schema.tombstones {
        "WHERE NOT EXISTS (SELECT 1 FROM session_metadata_tombstones t WHERE t.session_id = s.session_id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT session_id,name,backend,model,payload_json,created_at,last_message_at,{optional}
         FROM session_metadata s {visible} ORDER BY session_id"
    );
    Ok(db.query_map_collect(&sql, params![], |r| {
        // Keep row conversion failures inside the batch: one invalid session
        // must not prevent unrelated histories in this database being read.
        let id: String = r.get_typed(0).unwrap_or_else(|_| "<invalid id>".into());
        Ok(session(r).with_context(|| format!("invalid Maka session metadata for {id}")))
    })?)
}

const CHUNK_BYTES: usize = 64 * 1024;
const MARKER: &str = r#"{"$maka":"session-message-chunks-v1"}"#;

fn read_chunks(
    db: &Connection,
    session: &str,
    seq: i64,
    bytes: i64,
    digest: &str,
) -> Result<Vec<u8>> {
    let size = usize::try_from(bytes)?;
    ensure!(
        size > CHUNK_BYTES && u64::try_from(size)? <= MAX_SCAN_FILE_BYTES,
        "unsupported Maka payload size at sequence {seq}"
    );
    let count = size.div_ceil(CHUNK_BYTES);
    let actual: i64 = db.query_row_map(
        "SELECT count(*) FROM session_message_chunks WHERE session_id=?1 AND sequence=?2",
        params![session, seq],
        |r| r.get_typed(0),
    )?;
    ensure!(
        actual == i64::try_from(count)?,
        "incomplete Maka payload at sequence {seq}"
    );

    let mut data = Vec::with_capacity(size);
    for index in 0..count {
        let length = (size - data.len()).min(CHUNK_BYTES);
        let (chunk, hash): (Vec<u8>, String) = db.query_row_map(
            "SELECT data,sha256 FROM session_message_chunks
             WHERE session_id=?1 AND sequence=?2 AND chunk_index=?3 AND length(data)=?4",
            params![session, seq, i64::try_from(index)?, i64::try_from(length)?],
            |r| Ok((r.get_typed(0)?, r.get_typed(1)?)),
        )?;
        ensure!(
            sha256_hex(&chunk) == hash,
            "Maka chunk checksum mismatch at sequence {seq}"
        );
        data.extend_from_slice(&chunk);
    }
    ensure!(
        sha256_hex(&data) == digest,
        "Maka payload checksum mismatch at sequence {seq}"
    );
    Ok(data)
}

struct Record {
    sequence: i64,
    id: String,
    kind: String,
    ts: i64,
    inline: String,
    size: Option<i64>,
    hash: Option<String>,
}

fn messages(
    db: &Connection,
    session: &Session,
    schema: &Schema,
) -> Result<Vec<crate::NormalizedMessage>> {
    let (join, extras) = if schema.chunked {
        (
            "LEFT JOIN session_message_payloads p ON m.session_id=p.session_id AND m.sequence=p.sequence",
            "p.record_bytes,p.sha256",
        )
    } else {
        ("", "NULL,NULL")
    };
    let sql = format!(
        "SELECT m.sequence,m.message_id,m.message_type,m.message_ts,m.record_json,{extras}
         FROM session_messages m {join} WHERE m.session_id=?1
         AND m.message_type IN ('user','assistant','tool_call','tool_result','token_usage')
         ORDER BY m.sequence"
    );
    let rows = db.query_map_collect(&sql, params![session.id.as_str()], |r| {
        Ok(Record {
            sequence: r.get_typed(0)?,
            id: r.get_typed(1)?,
            kind: r.get_typed(2)?,
            ts: r.get_typed(3)?,
            inline: r.get_typed(4)?,
            size: r.get_typed(5)?,
            hash: r.get_typed(6)?,
        })
    })?;
    let mut transcript = records::Transcript::default();
    for row in rows {
        let seq = row.sequence;
        let data = if row.inline == MARKER {
            read_chunks(
                db,
                &session.id,
                seq,
                row.size.context("missing Maka payload length")?,
                row.hash
                    .as_deref()
                    .context("missing Maka payload checksum")?,
            )?
        } else {
            ensure!(
                row.size.is_none(),
                "Maka payload marker missing at sequence {seq}"
            );
            row.inline.into_bytes()
        };
        let value: Value = serde_json::from_slice(&data)
            .with_context(|| format!("invalid Maka record at sequence {seq}"))?;
        ensure!(
            value["type"] == row.kind.as_str() && value["id"] == row.id.as_str(),
            "Maka record identity mismatch at sequence {seq}"
        );
        transcript.push(&row.kind, &row.id, row.ts, &value, &session.model);
    }
    Ok(transcript.finish())
}

fn project_session(
    db: &Connection,
    schema: &Schema,
    session: Session,
    source: &SqliteSource,
    skip_children: bool,
) -> Result<Option<NormalizedConversation>> {
    if skip_children && (session.parent.is_some() || session.subagent_parent.is_some()) {
        return Ok(None);
    }
    let payload: Value = serde_json::from_str(&session.payload)?;
    if skip_children
        && (["parentSessionId", "subagentParentSessionId"]
            .iter()
            .any(|key| payload[*key].is_string())
            || payload
                .pointer("/subagentParent/parentSessionId")
                .is_some_and(Value::is_string))
    {
        return Ok(None);
    }
    let messages = messages(db, &session, schema)?;
    if messages.is_empty() {
        return Ok(None);
    }
    let workspace = ["cwd", "workspaceRoot"]
        .into_iter()
        .find_map(|key| payload[key].as_str().filter(|s| !s.is_empty()))
        .map(PathBuf::from);
    let mut conversation = NormalizedConversation {
        agent_slug: SLUG.into(),
        external_id: Some(session.id),
        title: Some(session.title),
        workspace,
        source_path: source.database.source_path.clone(),
        started_at: Some(session.created),
        ended_at: session
            .updated
            .or_else(|| messages.iter().filter_map(|m| m.created_at).max()),
        metadata: json!({
            "origin": source.root.origin,
            "backend": session.backend,
            "model": session.model,
            "project_id": payload.get("projectId").and_then(Value::as_str),
            "is_archived": session.archived.map(|n| n != 0),
            "parent_session_id": session.parent,
            "subagent_parent_session_id": session.subagent_parent,
            "external_adapter_id": session.adapter,
            "external_source_session_id": session.external,
        }),
        messages,
    };
    source.root.apply_workspace_rewrite(&mut conversation);
    Ok(Some(conversation))
}

pub(super) fn read(
    db: &Connection,
    source: &SqliteSource,
    ctx: &ScanContext,
    emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let Some(schema) = schema(db)? else {
        return Ok(());
    };
    let skip_children = env_var_nonempty("CASS_SKIP_SUBAGENTS")
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"));
    let mut failures = SourceFailures::default();
    for row in sessions(db, &schema)? {
        ctx.tick();
        let projected = row.and_then(|session| {
            let id = session.id.clone();
            project_session(db, &schema, session, source, skip_children)
                .with_context(|| format!("Maka session {id}"))
        });
        match projected {
            // Callback cancellation must stop immediately, even if an earlier
            // session failed. Only source failures are accumulated.
            Ok(Some(conversation)) => emit(conversation)?,
            Ok(None) => {}
            Err(error) => failures.record(&source.database.source_path, error),
        }
    }
    failures.finish("maka sessions")
}
