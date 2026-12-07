//! T3 Code's SQLite conversation projections (upstream migrations 005 and 055).
//! Only the projected user/assistant text is exported. Events, provider
//! sessions, attachments and pairing state share this database.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use frankensqlite::compat::{OpenFlags, RowExt};
use frankensqlite::params;
use serde::Deserialize;
use serde_json::json;

use super::source_read::SourceFailures;
use super::sqlite_source::{SqliteSource, sidecar_path};
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use super::utils::{
    dedupe_path_key, env_var_nonempty, excluded_scan_paths_from_env, path_is_excluded,
};
use super::{
    Connector, DiscoveredSourceFile, ScanContext, ScanRoot, franken_detection_for_connector,
};
use crate::{DetectionResult, NormalizedConversation, NormalizedMessage};

const SLUG: &str = "t3code";
const DATABASES: [&str; 2] = ["statev2.sqlite", "state.sqlite"];
const THREAD_V1: &str = "projection_threads";
const MESSAGE_V1: &str = "projection_thread_messages";
const THREAD_V2: &str = "orchestration_v2_projection_threads";
const MESSAGE_V2: &str = "orchestration_v2_projection_messages";
const IMPORTS: &str = "orchestration_v2_legacy_imports";
const RUNS: &str = "orchestration_v2_projection_runs";

#[derive(Default)]
pub struct T3CodeConnector;

impl T3CodeConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn selected_db(path: &Path) -> Option<PathBuf> {
    if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
        let base = name
            .strip_suffix("-wal")
            .or_else(|| name.strip_suffix("-shm"))
            .unwrap_or(name);
        if DATABASES.contains(&base) {
            let db = path.with_file_name(base);
            return db.is_file().then_some(db);
        }
    }
    // V2 forks V1 on first launch. Choosing the current file before admission
    // prevents an exclusion or unsupported schema from restoring old messages.
    [path.join("userdata"), path.to_owned()]
        .into_iter()
        .flat_map(|dir| DATABASES.map(|name| dir.join(name)))
        .find(|p| p.is_file())
}

fn open(path: &Path) -> Result<Connection> {
    open_with_flags(
        path.to_str().context("T3 database path is not UTF-8")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("open T3 Code database {}", path.display()))
}

struct Schema {
    v1: bool,
    v2: bool,
    imports: bool,
    runs: bool,
    search_text: bool,
}

fn schema(db: &Connection) -> Result<Option<Schema>> {
    let tables: HashSet<String> = db
        .query_map_collect(
            "SELECT name FROM sqlite_master WHERE type = 'table'",
            params![],
            |r| r.get_typed(0),
        )?
        .into_iter()
        .collect();
    // Table names passed below are constants. Views cannot masquerade as
    // conversation projections or join to unrelated application content.
    let has = |name: &str, required: &[&str]| -> Result<bool> {
        if !tables.contains(name) {
            return Ok(false);
        }
        let cols: Vec<String> =
            db.query_map_collect(&format!("PRAGMA table_info({name})"), params![], |r| {
                r.get_typed(1)
            })?;
        Ok(required.iter().all(|key| cols.iter().any(|col| col == key)))
    };
    if !has(
        "projection_projects",
        &["project_id", "workspace_root", "deleted_at"],
    )? {
        return Ok(None);
    }
    let thread = &[
        "thread_id",
        "project_id",
        "title",
        "created_at",
        "updated_at",
        "deleted_at",
    ];
    let v1 = has(THREAD_V1, thread)?
        && has(
            MESSAGE_V1,
            &[
                "thread_id",
                "message_id",
                "role",
                "text",
                "created_at",
                "is_streaming",
            ],
        )?;
    let v2 = has(THREAD_V2, thread)?
        && has(THREAD_V2, &["default_provider", "payload_json"])?
        && has(
            MESSAGE_V2,
            &[
                "thread_id",
                "message_id",
                "role",
                "payload_json",
                "created_at",
                "streaming",
            ],
        )?;
    if (!v1 && !v2) || (!v2 && (tables.contains(THREAD_V2) || tables.contains(MESSAGE_V2))) {
        return Ok(None);
    }
    Ok(Some(Schema {
        v1,
        v2,
        search_text: v2 && has(MESSAGE_V2, &["search_text"])?,
        imports: has(IMPORTS, &["thread_id", "transcript_imported_at"])?,
        runs: v2
            && has(RUNS, &["run_id", "thread_id", "provider"])?
            && has(MESSAGE_V2, &["run_id"])?,
    }))
}

fn sources(roots: &[ScanRoot], ctx: Option<&ScanContext>) -> Result<Vec<SqliteSource>> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut positions: HashMap<PathBuf, usize> = HashMap::new();
    let mut sources: Vec<SqliteSource> = Vec::new();
    for root in roots {
        if root.origin.is_remote() || path_is_excluded(&root.path, &excluded) {
            continue;
        }
        let Some(path) = selected_db(&root.path) else {
            continue;
        };
        let Some(source) = SqliteSource::new(SLUG, root.clone(), path.clone(), &excluded) else {
            continue;
        };
        let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| dedupe_path_key(&path));
        if path_is_excluded(&sidecar_path(&canonical, "-journal"), &excluded)
            || path_is_excluded(&sidecar_path(&path, "-journal"), &excluded)
        {
            continue;
        }
        // Resolve overlapping selections before freshness. The exact database
        // or sidecar event owns its provenance and workspace mapping even when
        // a broader application directory was supplied first.
        if let Some(&index) = positions.get(&canonical) {
            if root_specificity(&source.root) > root_specificity(&sources[index].root) {
                sources[index] = source;
            }
        } else {
            positions.insert(canonical, sources.len());
            sources.push(source);
        }
    }
    sources.retain(|source| ctx.is_none_or(|ctx| source.modified_since(ctx)));
    Ok(sources)
}

fn root_specificity(root: &ScanRoot) -> (bool, usize) {
    let exact = root
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            DATABASES.iter().any(|database| {
                name == *database
                    || name.strip_suffix("-wal") == Some(*database)
                    || name.strip_suffix("-shm") == Some(*database)
            })
        });
    let canonical =
        std::fs::canonicalize(&root.path).unwrap_or_else(|_| dedupe_path_key(&root.path));
    (exact, canonical.components().count())
}

pub(crate) fn detect_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let roots: Vec<_> = roots.iter().cloned().map(ScanRoot::local).collect();
    sources(&roots, None)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| {
            let path = s.database.source_path;
            open(&path)
                .and_then(|db| schema(&db))
                .ok()
                .flatten()
                .map(|_| path)
        })
        .collect()
}

fn scan_sources(ctx: &ScanContext) -> Result<Vec<SqliteSource>> {
    if ctx.use_default_detection() {
        let roots = if selected_db(&ctx.data_dir).is_some()
            || ctx.data_dir.ends_with(".t3")
            || ctx
                .data_dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| {
                    DATABASES.iter().any(|name| {
                        s == *name
                            || s.strip_suffix("-wal") == Some(*name)
                            || s.strip_suffix("-shm") == Some(*name)
                    })
                }) {
            vec![ScanRoot::local(ctx.data_dir.clone())]
        } else {
            crate::t3_home().map(ScanRoot::local).into_iter().collect()
        };
        sources(&roots, Some(ctx))
    } else {
        sources(&ctx.scan_roots, Some(ctx))
    }
}

#[derive(Debug)]
struct Thread {
    id: String,
    project: String,
    title: String,
    created: String,
    updated: String,
    hidden: bool,
    provider: Option<String>,
}

fn threads(db: &Connection, s: &Schema) -> Result<BTreeMap<String, Thread>> {
    let mut result = BTreeMap::new();
    // Include V2 tombstones in the overlay so a deleted thread cannot be
    // resurrected from the copied V1 tables.
    let skip_subagents = env_var_nonempty("CASS_SKIP_SUBAGENTS").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    });
    for (enabled, table, provider) in [
        (s.v1, THREAD_V1, "NULL"),
        (s.v2, THREAD_V2, "default_provider"),
    ] {
        if !enabled {
            continue;
        }
        let hidden = if skip_subagents && table == THREAD_V2 {
            // Read only the persisted lineage discriminator. Keep the overlay
            // row so an excluded child cannot reappear through its V1 shell.
            "CASE WHEN deleted_at IS NOT NULL THEN 1 WHEN json_valid(payload_json) THEN \
             COALESCE(json_extract(payload_json, '$.lineage.relationshipToParent') = 'subagent', 0) ELSE 0 END"
        } else {
            "deleted_at IS NOT NULL"
        };
        let sql = format!(
            "SELECT thread_id, project_id, title, created_at, updated_at, {hidden}, {provider} FROM {table}"
        );
        for thread in db.query_map_collect(&sql, params![], |r| {
            Ok(Thread {
                id: r.get_typed(0)?,
                project: r.get_typed(1)?,
                title: r.get_typed(2)?,
                created: r.get_typed(3)?,
                updated: r.get_typed(4)?,
                hidden: r.get_typed::<i64>(5)? != 0,
                provider: r.get_typed(6)?,
            })
        })? {
            result.insert(thread.id.clone(), thread);
        }
    }
    Ok(result)
}

fn millis(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp_millis())
}

// Upstream's composerContextReferences.ts compares the entire prompt. Users
// can quote the notice or start a different instruction with "Ultrathink:".
const ATTACHMENT_PLACEHOLDER: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

fn attachment_placeholder(text: &str) -> bool {
    let prefix = "Ultrathink:";
    let text = match text.split_at_checked(prefix.len()) {
        Some((start, rest)) if start.eq_ignore_ascii_case(prefix) => {
            // ECMAScript \s includes BOM but excludes the Unicode NEXT LINE.
            rest.trim_start_matches(|c: char| {
                c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
            })
        }
        _ => text,
    };
    text == ATTACHMENT_PLACEHOLDER
}

#[derive(Deserialize)]
struct ProjectedText {
    text: String,
    #[serde(rename = "createdBy", default)]
    created_by: serde_json::Value,
}

fn visible_text(role: &str, body: String, readable: Option<String>, v2: bool) -> Option<String> {
    let raw = if v2 {
        let payload = serde_json::from_str::<ProjectedText>(&body).ok()?;
        if role == "user" && !payload.created_by.is_null() && payload.created_by != "user" {
            return None;
        }
        payload.text
    } else {
        body
    };
    if attachment_placeholder(&raw) {
        return None;
    }
    readable
        .or(Some(raw))
        .filter(|text| !text.trim().is_empty())
}

fn messages(
    db: &Connection,
    s: &Schema,
    id: &str,
    imported: bool,
) -> Result<Vec<NormalizedMessage>> {
    let mut by_id = HashMap::new();
    let provider = if s.runs { "r.provider" } else { "NULL" };
    let join = if s.runs {
        "LEFT JOIN orchestration_v2_projection_runs r ON r.run_id = m.run_id AND r.thread_id = m.thread_id"
    } else {
        ""
    };
    let readable = if s.search_text {
        "m.search_text"
    } else {
        "NULL"
    };
    // Keep IDs for hidden V2 rows. Filtering the rows themselves here would
    // revive stale V1 messages while the upstream transcript import is pending.
    let settled = "m.streaming = 0 AND m.role IN ('user','assistant')";
    let v2_sql = format!(
        "SELECT m.message_id, m.role, CASE WHEN {settled} THEN m.payload_json END, \
         m.created_at, {provider}, CASE WHEN {settled} THEN {readable} END \
         FROM orchestration_v2_projection_messages m {join} WHERE m.thread_id = ?1"
    );
    let v1_sql = "SELECT message_id, role, text, created_at, NULL, NULL \
                  FROM projection_thread_messages WHERE thread_id = ?1 \
                  AND is_streaming = 0 AND role IN ('user','assistant')";
    for (enabled, sql, v2) in [
        (s.v1 && !imported, v1_sql, false),
        (s.v2, v2_sql.as_str(), true),
    ] {
        if !enabled {
            continue;
        }
        let rows = db.query_map_collect(sql, params![id], |r| {
            Ok((
                r.get_typed::<String>(0)?,
                r.get_typed::<String>(1)?,
                r.get_typed::<Option<String>>(2)?,
                r.get_typed::<String>(3)?,
                r.get_typed::<Option<String>>(4)?,
                r.get_typed::<Option<String>>(5)?,
            ))
        })?;
        for (mid, role, body, created, provider, readable) in rows {
            // Even a now-empty or non-visible V2 row supersedes the old text.
            by_id.remove(&mid);
            let Some(content) = body.and_then(|body| visible_text(&role, body, readable, v2))
            else {
                continue;
            };
            by_id.insert(
                mid.clone(),
                NormalizedMessage {
                    idx: 0,
                    role,
                    author: None,
                    content,
                    created_at: millis(&created),
                    extra: json!({"message_id":mid,"provider":provider}),
                    snippets: vec![],
                    invocations: vec![],
                },
            );
        }
    }
    let mut ordered: Vec<_> = by_id.into_iter().collect();
    ordered.sort_unstable_by(|(aid, a), (bid, b)| {
        a.created_at.cmp(&b.created_at).then_with(|| aid.cmp(bid))
    });
    Ok(ordered
        .into_iter()
        .enumerate()
        .map(|(i, (_, mut m))| {
            m.idx = i64::try_from(i).unwrap_or(i64::MAX);
            m
        })
        .collect())
}

fn read_store(
    db: &Connection,
    source: &SqliteSource,
    ctx: &ScanContext,
    emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let Some(s) = schema(db)? else { return Ok(()) };
    let projects: HashMap<String, String> = db
        .query_map_collect(
            "SELECT project_id, workspace_root FROM projection_projects WHERE deleted_at IS NULL",
            params![],
            |r| Ok((r.get_typed(0)?, r.get_typed(1)?)),
        )?
        .into_iter()
        .collect();
    let imported: HashSet<String> = if s.v2 && s.imports {
        db.query_map_collect(
        "SELECT thread_id FROM orchestration_v2_legacy_imports WHERE transcript_imported_at IS NOT NULL",
        params![], |r|r.get_typed(0)
    )?.into_iter().collect()
    } else {
        HashSet::new()
    };
    for thread in threads(db, &s)?.into_values() {
        let Some(workspace) = projects.get(&thread.project) else {
            continue;
        };
        if thread.hidden {
            continue;
        }
        ctx.tick();
        let messages = messages(db, &s, &thread.id, imported.contains(&thread.id))?;
        if messages.is_empty() {
            continue;
        }
        let mut conv = NormalizedConversation {
            agent_slug: SLUG.into(),
            external_id: Some(thread.id),
            title: Some(thread.title),
            workspace: Some(PathBuf::from(workspace)),
            source_path: source.database.source_path.clone(),
            started_at: millis(&thread.created),
            ended_at: millis(&thread.updated),
            metadata: json!({"project_id":thread.project,"default_provider":thread.provider,"origin":source.root.origin}),
            messages,
        };
        source.root.apply_workspace_rewrite(&mut conv);
        emit(conv)?;
    }
    Ok(())
}

impl Connector for T3CodeConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(SLUG).unwrap_or_else(DetectionResult::not_found)
    }
    fn supports_streaming_scan(&self) -> bool {
        true
    }
    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut items = Vec::new();
        self.scan_with_callback(ctx, &mut |c| {
            items.push(c);
            Ok(())
        })?;
        Ok(items)
    }
    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = SourceFailures::default();
        for source in scan_sources(ctx)? {
            ctx.tick();
            let mut callback_failed = false;
            let result = open(&source.database.source_path).and_then(|db| {
                db.read_transaction(|db| {
                    read_store(db, &source, ctx, &mut |conversation| {
                        let result = emit(conversation);
                        callback_failed = result.is_err();
                        result
                    })
                })
            });
            if let Err(error) = result {
                if callback_failed {
                    return Err(error);
                }
                failures.record(&source.database.source_path, error);
            }
        }
        failures.finish("t3code")
    }
    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut files = Vec::new();
        for source in scan_sources(ctx)? {
            if schema(&open(&source.database.source_path)?)?.is_some() {
                files.extend(source.files().cloned());
            }
        }
        Ok(files)
    }
}
