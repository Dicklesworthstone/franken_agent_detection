//! Bonsai's desktop store adapter (coding_agent_session_search#549).
use super::*;

mod v4;
pub(super) use v4::read_v4;

const LAYOUT: &str = "Bonsai/config/agent/sessions";

/// Bonsai stores live sessions in SQLite and historical sessions in Pi v4 JSONL.
#[derive(Default)]
pub struct BonsaiConnector;

impl BonsaiConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    #[must_use]
    pub fn store_diagnostics(&self, ctx: &ScanContext) -> Vec<DurableStoreDiagnostic> {
        diagnostics(Self::candidates(ctx))
    }
}

fn session_layout(path: &Path) -> bool {
    path.parent()
        .and_then(Path::parent)
        .is_some_and(|p| p.ends_with(LAYOUT))
}

fn is_bonsai_store(path: &Path) -> bool {
    session_layout(path) && path.extension().is_some_and(|ext| ext == "sqlite")
}

pub(super) fn is_jsonl_session(path: &Path) -> bool {
    session_layout(path)
        && path.extension().is_some_and(|ext| ext == "jsonl")
        && path.file_stem().and_then(|s| s.to_str()).is_some_and(|s| {
            let Some((stamp, id)) = s.split_once('_') else {
                return false;
            };
            stamp.len() == 24
                && chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S-%3fZ").is_ok()
                && id.len() == 36
                && id.bytes().enumerate().all(|(i, b)| {
                    if matches!(i, 8 | 13 | 18 | 23) {
                        b == b'-'
                    } else {
                        b.is_ascii_hexdigit()
                    }
                })
        })
}

pub(in crate::connectors) fn is_bonsai_source(path: &Path) -> bool {
    is_bonsai_store(path) || is_jsonl_session(path)
}

// Resolve watch events, including a removed WAL, to the database they name.
pub(super) fn database_path(path: &Path) -> Option<PathBuf> {
    let db = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix("-wal").or_else(|| n.strip_suffix("-shm")))
        .map_or_else(|| path.to_owned(), |n| path.with_file_name(n));
    is_bonsai_store(&db).then_some(db)
}

fn selected_directory(path: &Path) -> Option<PathBuf> {
    if path.ends_with(LAYOUT) || path.parent().is_some_and(|p| p.ends_with(LAYOUT)) {
        return Some(path.to_owned());
    }
    for (suffix, remaining) in [
        ("Bonsai/config/agent", "sessions"),
        ("Bonsai/config", "agent/sessions"),
        ("Bonsai", "config/agent/sessions"),
    ] {
        if path.ends_with(suffix) {
            return Some(path.join(remaining));
        }
    }
    let child = path.join(LAYOUT);
    child.is_dir().then_some(child)
}

impl DurableHost for BonsaiConnector {
    const SLUG: &'static str = "bonsai";
    // A WAL can first appear after a checkpointed database was indexed.
    // A previous database-only receipt cannot authorize skipping that store.
    const SOURCE_BOUNDARIES: bool = false;

    fn candidates(ctx: &ScanContext) -> Result<Vec<StoreCandidate>> {
        let excluded = excluded_scan_paths_from_env()?;
        let mut roots = if ctx.use_default_detection() {
            if is_jsonl_session(&ctx.data_dir)
                || database_path(&ctx.data_dir).is_some()
                || selected_directory(&ctx.data_dir).is_some()
            {
                vec![ScanRoot::local(ctx.data_dir.clone())]
            } else {
                crate::default_probe_roots(Self::SLUG)
                    .into_iter()
                    .map(ScanRoot::local)
                    .collect()
            }
        } else {
            ctx.scan_roots.clone()
        };
        // An exact file or workspace selection carries more specific provenance.
        roots.sort_by_key(|r| std::cmp::Reverse(r.path.components().count()));
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for root in roots {
            if root.origin.is_remote() || path_is_excluded(&root.path, &excluded) {
                continue;
            }
            let mut add = |path: PathBuf| {
                // A migrated database owns the logical session even when its
                // stale JSONL twin triggered the watch event or is newer.
                let path = if is_jsonl_session(&path) && path.with_extension("sqlite").is_file() {
                    path.with_extension("sqlite")
                } else {
                    path
                };
                if !path.is_file() || path_is_excluded(&path, &excluded) {
                    return;
                }
                let resolved = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if path_is_excluded(&resolved, &excluded) {
                    return;
                }
                let backend = if is_jsonl_session(&path) && is_jsonl_session(&resolved) {
                    if resolved.with_extension("sqlite").is_file() {
                        return;
                    }
                    DurableBackend::Jsonl
                } else if is_bonsai_store(&path) && is_bonsai_store(&resolved) {
                    if ["-wal", "-shm"].iter().any(|suffix| {
                        path_is_excluded(&sidecar_path(&path, suffix), &excluded)
                            || path_is_excluded(&sidecar_path(&resolved, suffix), &excluded)
                    }) {
                        return;
                    }
                    DurableBackend::Sqlite
                } else {
                    return;
                };
                if seen.insert(resolved) {
                    candidates.push(StoreCandidate {
                        slug: Self::SLUG,
                        root: root.clone(),
                        path,
                        backend,
                    });
                }
            };
            if let Some(db) = database_path(&root.path) {
                add(db);
            } else if is_jsonl_session(&root.path) {
                add(root.path.clone());
            } else if let Some(dir) = selected_directory(&root.path) {
                for entry in WalkDir::new(dir)
                    .max_depth(2)
                    .into_iter()
                    .filter_entry(|e| !path_is_excluded(e.path(), &excluded))
                    .flatten()
                {
                    if entry.file_type().is_file() && is_bonsai_source(entry.path()) {
                        add(entry.into_path());
                    }
                }
            }
        }
        candidates.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(candidates)
    }
}

/// Project only the two user-visible fields from the session document. Other
/// application state and complete revision payloads never enter the index.
#[derive(Default)]
pub(super) struct SessionInfo {
    pub(super) title: Option<String>,
    pub(super) cwd: Option<String>,
}

#[cfg(feature = "pi-durable")]
pub(super) fn read_session_info(
    conn: &super::super::sqlite_sync::Connection,
    document_id: i64,
) -> Result<SessionInfo> {
    use super::super::sqlite_sync::ConnectionExt;
    use frankensqlite::compat::{ParamValue, RowExt};

    // Ignore superseded bases and any deltas predating the last base.
    let revisions = conn.query_map_collect(
        "SELECT kind, content FROM document_revisions WHERE document_id = ?1 AND seq >=
         (SELECT MAX(seq) FROM document_revisions WHERE document_id = ?1 AND kind = 'base')
         ORDER BY seq",
        &[ParamValue::from(document_id)],
        |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
    )?;
    let mut session = SessionInfo::default();
    for (kind, raw) in revisions {
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let field = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if kind == "base" {
            session.title = field(&value["name"]);
            session.cwd = field(&value["cwd"]);
        } else if let Some(operations) = value.as_array() {
            for operation in operations {
                let Some(path) = operation.get(1).and_then(Value::as_array) else {
                    continue;
                };
                if path.len() != 1 {
                    continue;
                }
                let slot = match path[0].as_str() {
                    Some("name") => &mut session.title,
                    Some("cwd") => &mut session.cwd,
                    _ => continue,
                };
                *slot = if operation.get(0).and_then(Value::as_str) == Some("s") {
                    operation.get(2).and_then(field)
                } else {
                    None
                };
            }
        }
    }
    Ok(session)
}

pub(super) fn latest_custom_field<'a>(
    entries: &[&'a Value],
    custom_type: &str,
    field: &str,
) -> Option<&'a str> {
    entries.iter().rev().find_map(|entry| {
        if entry["kind"] != "kay.custom"
            || entry.pointer("/data/customType")?.as_str()? != custom_type
        {
            return None;
        }
        entry
            .pointer("/data/data")?
            .get(field)?
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    })
}

#[cfg(all(test, feature = "pi-durable"))]
pub(crate) fn write_fixture(app_data: &Path) -> PathBuf {
    let db = app_data
        .join(LAYOUT)
        .join("--workspace--")
        .join("2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    super::super::sqlite_sync::Connection::open(db.to_str().unwrap())
        .unwrap()
        .execute_batch(include_str!("../../../fixtures/bonsai/session.sql"))
        .unwrap();
    db
}

#[cfg(all(test, feature = "pi-durable"))]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn schema_v3_preserves_bonsai_session_metadata_and_fork_history() {
        let tmp = TempDir::new().unwrap();
        let db = write_fixture(tmp.path());
        let conn =
            super::super::super::sqlite_sync::Connection::open(db.to_str().unwrap()).unwrap();
        // The source fixture projects only the canonical record fields. Add the
        // indexed document strings and apply the producer's v3 representation
        // change; the kay.session record and its base/delta history stay intact.
        conn.execute_batch(
            r#"ALTER TABLE documents ADD COLUMN kind TEXT NOT NULL DEFAULT '"kay.session"';
               ALTER TABLE documents ADD COLUMN key_value TEXT NOT NULL DEFAULT '""';
               UPDATE documents SET kind = json_extract(kind, '$'),
                                    key_value = json_extract(key_value, '$');
               UPDATE durable_schema SET version = 3 WHERE singleton = 1;"#,
        )
        .unwrap();
        drop(conn);
        let before = std::fs::read(&db).unwrap();
        let ctx = ScanContext::with_roots(db.clone(), vec![ScanRoot::local(db.clone())], None);
        let sessions = BonsaiConnector::new().scan(&ctx).unwrap();
        assert_eq!(sessions.len(), 2);
        let root = &sessions[0];
        assert_eq!(root.metadata["store"]["format_version"], 3);
        assert_eq!(root.title.as_deref(), Some("Chosen name"));
        assert_eq!(root.workspace.as_deref(), Some(Path::new("/initial")));
        assert_eq!(root.messages.len(), 3);
        assert_eq!(
            root.messages[0].extra["cass"]["source_role"],
            "host_context"
        );
        assert_eq!(root.messages[2].content, "Looking now");
        assert_eq!(sessions[1].title.as_deref(), Some("Fork question"));
        assert_eq!(
            sessions[1].metadata["parent"]["external_id"],
            root.external_id.as_deref().unwrap()
        );
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }

    #[test]
    fn owns_only_native_stores_and_preserves_bonsai_roles_and_identity() {
        let tmp = TempDir::new().unwrap();
        let db = write_fixture(tmp.path());
        let ctx = |p: &Path| {
            ScanContext::with_roots(p.to_owned(), vec![ScanRoot::local(p.to_owned())], None)
        };
        let connector = BonsaiConnector::new();
        for p in [
            tmp.path(),
            db.parent().unwrap(),
            &db,
            &sidecar_path(&db, "-wal"),
        ] {
            let sessions = connector.scan(&ctx(p)).unwrap();
            assert_eq!(sessions.len(), 2);
            let root = &sessions[0];
            assert_eq!(root.title.as_deref(), Some("Chosen name"));
            assert_eq!(root.workspace.as_deref(), Some(Path::new("/initial")));
            assert_eq!(root.agent_slug, "bonsai");
            assert_eq!(root.metadata["source"], "bonsai");
            assert_eq!(
                root.external_id.as_deref(),
                Some("bonsai:2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd:1")
            );
            assert_eq!(root.messages[0].role, "system");
            assert_eq!(
                root.messages[0].extra["cass"]["source_role"],
                "host_context"
            );
            assert_eq!(root.messages[0].content, "Injected workspace primer");
            assert_eq!(root.messages[1].role, "user");
            let answer = &root.messages[2];
            let usage = crate::extract_tokens_for_agent(
                "bonsai",
                &answer.extra,
                &answer.content,
                &answer.role,
            );
            assert_eq!(usage.input_tokens, Some(15));
            assert_eq!(usage.output_tokens, Some(3));
            assert_eq!(sessions[1].title.as_deref(), Some("Fork question"));
            assert_eq!(
                sessions[1].metadata["parent"]["external_id"],
                root.external_id.as_deref().unwrap()
            );
        }

        assert!(
            PiDurableConnector::new()
                .discover_source_files(&ctx(&db))
                .unwrap()
                .is_empty()
        );
        let remote_ctx = ScanContext::with_roots(
            tmp.path().to_owned(),
            vec![ScanRoot::remote(
                db.clone(),
                crate::types::Origin::remote_with_host("host-a", "host-a.example"),
                None,
            )],
            None,
        );
        assert!(
            connector
                .discover_source_files(&remote_ctx)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&remote_ctx).unwrap().is_empty());
        let foreign = tmp.path().join("unrelated.sqlite");
        std::fs::copy(&db, &foreign).unwrap();
        assert!(connector.scan(&ctx(&foreign)).unwrap().is_empty());

        let conn =
            super::super::super::sqlite_sync::Connection::open(db.to_str().unwrap()).unwrap();
        conn.execute_batch(r#"INSERT INTO entries VALUES
            (14,'{"id":14,"conversationId":1,"kind":"kay.custom","data":{"customType":"cwd_transition","data":{"to":"/new"}}}'),
            (15,'{"id":15,"conversationId":1,"kind":"kay.custom","data":{"customType":"user_title","data":{"userTitle":"User rename"}}}')"#).unwrap();
        drop(conn);
        let sessions = connector.scan(&ctx(&db)).unwrap();
        assert_eq!(sessions[0].title.as_deref(), Some("User rename"));
        assert_eq!(sessions[0].workspace.as_deref(), Some(Path::new("/new")));
        assert_eq!(
            sessions[1].workspace.as_deref(),
            Some(Path::new("/initial"))
        );
    }
}
