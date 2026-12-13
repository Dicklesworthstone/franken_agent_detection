//! Connector for `OpenClaw` session logs.
//!
//! `OpenClaw` has two storage generations:
//!
//! **Legacy (pre-v2026.8.1)** stores JSONL sessions at:
//! - `~/.openclaw/agents/<agent-name>/sessions/*.jsonl`
//!
//! Each line has a `type` discriminator: "session", "message", "`model_change`",
//! "`thinking_level_change`", "custom". Messages are wrapped:
//! `{"type":"message","id":"...","message":{"role":"user","content":[...],...}}`
//!
//! **`OpenClaw` 2.0 (v2026.8.1+)** migrates active transcripts into a per-agent
//! SQLite store at:
//! - `~/.openclaw/agents/<agent-name>/agent/openclaw-agent.sqlite`
//!
//! The `transcript_events(session_id, seq, event_json, created_at)` table holds
//! one legacy-shaped transcript entry per row (the same "session"/"message"
//! objects that used to be JSONL lines), so both variants share one event
//! parser. Newer stores add `event_zstd` and `event_utf8_bytes`: a large
//! event is then stored with `event_json` NULL, its UTF-8 JSON compressed into
//! a Zstandard frame in `event_zstd`, and the decoded byte length recorded in
//! `event_utf8_bytes`. Such rows are decoded (bounded, length- and
//! UTF-8-checked) before the shared parser runs, and a row that cannot be
//! decoded is skipped on its own rather than failing the whole store.
//!
//! The SQLite path is behind the `openclaw-sqlite` feature, admits a
//! database by sniffing the schema (never by version strings), opens it
//! read-only so a live `OpenClaw` Gateway is undisturbed, and skips active
//! legacy JSONL migration leftovers whose session ID is owned by that native
//! store. A matching session ID does not establish ownership of an archived
//! generation; retained archives remain independently searchable.
//!
//! Retained `*.jsonl.reset.<timestamp>[.<generation>]` and `.deleted` histories
//! are independent archive generations. Their optional `.zst` encoding needs
//! `openclaw-zstd` (also enabled by `openclaw-sqlite`). Runtime trajectories,
//! compaction checkpoints, temporary files and `.bak` copies are not history.

mod archives;

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
#[cfg(feature = "openclaw-sqlite")]
use super::sqlite_source::{SqliteSource, database_for_wal};
use super::utils::{excluded_scan_paths_from_env, path_is_excluded, unwrap_skill_invocations};
use super::{Connector, flatten_content, parse_timestamp};
use crate::types::{DetectionResult, NormalizedConversation, NormalizedMessage};

use archives::TranscriptName;

pub struct OpenClawConnector;

/// Traversal belongs to the selected input. A derived agent root carries its
/// filesystem provenance independently of the SSH container it came from.
struct SessionRoot {
    root: ScanRoot,
    copied: bool,
}

impl SessionRoot {
    fn native(root: ScanRoot) -> Self {
        Self {
            root,
            copied: false,
        }
    }

    fn copied(root: ScanRoot) -> Self {
        Self { root, copied: true }
    }
}

#[cfg(feature = "openclaw-sqlite")]
struct OpenClawDatabaseSource {
    source: SqliteSource,
    emit: bool,
}

#[cfg(feature = "openclaw-sqlite")]
struct OpenClawSqliteScan {
    sessions: std::collections::HashSet<(PathBuf, String)>,
    // Keep failures deferred until healthy native and legacy sources stream.
    read_result: Result<()>,
}

impl Default for OpenClawConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenClawConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn agents_root() -> Option<PathBuf> {
        crate::openclaw_roots::state_dir().map(|home| home.join("agents"))
    }

    fn find_agent_session_dirs() -> Vec<PathBuf> {
        Self::agents_root().map_or_else(Vec::new, |agents_root| {
            Self::find_agent_session_dirs_at(&agents_root)
        })
    }

    fn find_agent_session_dirs_at(agents_root: &Path) -> Vec<PathBuf> {
        tracing::debug!(
            agents_root = %agents_root.display(),
            "openclaw: scanning agents root for sessions directories"
        );

        if !agents_root.exists() || !agents_root.is_dir() {
            return Vec::new();
        }

        let mut session_dirs: Vec<PathBuf> = Vec::new();
        let walker = WalkDir::new(agents_root)
            .follow_links(false)
            .min_depth(1)
            .max_depth(2);

        for entry_res in walker {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(err) => {
                    tracing::debug!(
                        agents_root = %agents_root.display(),
                        error = %err,
                        "openclaw: cannot read directory entry, continuing"
                    );
                    continue;
                }
            };

            if !entry.file_type().is_dir() || entry.depth() != 1 {
                continue;
            }

            let agent_name = entry.file_name().to_string_lossy().to_string();
            let sessions_dir = entry.path().join("sessions");
            let has_sessions = sessions_dir.is_dir();
            tracing::debug!(
                agent = %agent_name,
                has_sessions,
                "openclaw: found agent directory"
            );

            if has_sessions {
                session_dirs.push(sessions_dir);
            } else {
                tracing::debug!(
                    agent = %agent_name,
                    "openclaw: skipping agent directory without sessions/ subdirectory"
                );
            }
        }

        session_dirs.sort();
        session_dirs.dedup();

        let mut agent_names: Vec<String> = session_dirs
            .iter()
            .filter_map(|dir| {
                dir.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
            .collect();
        agent_names.sort();

        tracing::debug!(
            count = session_dirs.len(),
            agents = ?agent_names,
            "openclaw: discovered agent session directories"
        );

        session_dirs
    }

    /// Name of the `OpenClaw` 2.0 per-agent SQLite transcript store.
    const AGENT_DB_FILE_NAME: &'static str = "openclaw-agent.sqlite";

    /// Per-agent SQLite store for one `agents/<name>` directory, if present.
    fn agent_db_for_agent_dir(agent_dir: &Path) -> Option<PathBuf> {
        let db = agent_dir.join("agent").join(Self::AGENT_DB_FILE_NAME);
        if db.is_file() { Some(db) } else { None }
    }

    /// Discover `OpenClaw` 2.0 per-agent SQLite stores under an agents root:
    /// `agents/<agent>/agent/openclaw-agent.sqlite`.
    fn find_agent_db_paths_at(agents_root: &Path) -> Vec<PathBuf> {
        if !agents_root.is_dir() {
            return Vec::new();
        }

        let mut dbs: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir(agents_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                // Mirror the JSONL walker: only real directories, no symlinks.
                if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    continue;
                }
                if let Some(db) = Self::agent_db_for_agent_dir(&path) {
                    dbs.push(db);
                }
            }
        }

        dbs.sort();
        dbs.dedup();
        dbs
    }

    fn detect_from_agents_root(agents_root: &Path) -> DetectionResult {
        let mut roots = Self::find_agent_session_dirs_at(agents_root);
        let db_paths = Self::find_agent_db_paths_at(agents_root);
        let mut evidence = vec![
            format!("found {}", agents_root.display()),
            format!("discovered {} agent session dirs", roots.len()),
            format!("discovered {} agent sqlite stores", db_paths.len()),
        ];

        let mut names: Vec<String> = roots
            .iter()
            .filter_map(|path| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
            .chain(db_paths.iter().filter_map(|db| {
                db.parent()
                    .and_then(Path::parent)
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            }))
            .collect();
        names.sort();
        names.dedup();
        if !names.is_empty() {
            evidence.push(format!("agents: {}", names.join(", ")));
        }

        roots.extend(db_paths);

        DetectionResult {
            detected: true,
            evidence,
            root_paths: roots,
        }
    }

    fn looks_like_openclaw_storage(path: &Path) -> bool {
        let path_str = path.to_string_lossy().to_lowercase();
        (path_str.contains("openclaw") && path_str.contains("sessions"))
            || (path.file_name().is_some_and(|name| name == "sessions")
                && path
                    .parent()
                    .and_then(Path::parent)
                    .is_some_and(|parent| Self::agents_root().as_deref() == Some(parent)))
    }

    fn agents_from_scan_path(path: &Path) -> PathBuf {
        if path.file_name().is_some_and(|name| name == ".openclaw")
            || crate::openclaw_roots::state_dir().as_deref() == Some(path)
        {
            path.join("agents")
        } else if path.file_name().is_some_and(|name| name == "agents") {
            path.to_owned()
        } else {
            path.join(".openclaw/agents")
        }
    }

    fn session_root_from_candidate(path: &Path) -> Option<PathBuf> {
        let dir = if path.is_file() || (!path.is_dir() && TranscriptName::for_path(path).is_some())
        {
            path.parent().unwrap_or(path)
        } else {
            path
        };

        if dir.file_name().and_then(|n| n.to_str()) == Some("sessions") {
            return Some(dir.to_path_buf());
        }

        let sessions = dir.join("sessions");
        if sessions.is_dir() {
            Some(sessions)
        } else {
            None
        }
    }

    fn roots_from_scan_path(path: &Path) -> Vec<PathBuf> {
        let mut roots = Vec::new();

        if let Some(explicit) = Self::session_root_from_candidate(path)
            && Self::looks_like_openclaw_storage(&explicit)
        {
            // Preserve a selected file as the traversal boundary. Its parent
            // supplies agent/session identity later, never sibling admission.
            roots.push(
                if path.is_file() || (!path.is_dir() && TranscriptName::for_path(path).is_some()) {
                    path.to_path_buf()
                } else {
                    explicit
                },
            );
        }

        roots.extend(Self::find_agent_session_dirs_at(
            &Self::agents_from_scan_path(path),
        ));

        roots.sort();
        roots.dedup();
        roots
    }

    fn agent_directory_from_sessions_root(path: &Path) -> String {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("openclaw")
            .to_string()
    }

    /// Resolve aliases once per agent directory without widening its scope.
    fn agent_directory_key(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn agent_slug_for_directory(agent_dir: &str) -> String {
        if agent_dir == "openclaw" {
            "openclaw".to_string()
        } else {
            format!("openclaw/{agent_dir}")
        }
    }

    fn session_files(root: &Path, copied: bool) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if !root.exists() {
            return out;
        }

        // OpenClaw writes transcripts and their archive generations directly
        // in sessions/. A copied store may share its transport with other
        // agent directories, whose transcripts have a different owner.
        let mut walker = WalkDir::new(root);
        if copied {
            walker = walker.max_depth(1);
        }
        for entry in walker.into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            if TranscriptName::for_path(entry.path()).is_some_and(TranscriptName::supported) {
                out.push(entry.path().to_path_buf());
            }
        }

        // Keep scan order deterministic across filesystems and runs.
        out.sort();
        out
    }

    fn mirrored_agent_name(root: &ScanRoot) -> Option<String> {
        root.mirrored_source_suffix(&[".openclaw", "agents"])
            .and_then(|suffix| suffix.first().map(|name| (*name).to_string()))
            .or_else(|| {
                root.mirrored_source_suffix(&[".openclaw", "sessions"])
                    .map(|_| "openclaw".to_string())
            })
    }

    fn with_mirrored_identity(root: &ScanRoot, path: PathBuf) -> ScanRoot {
        let mut derived = root.with_path(path);
        derived
            .mirrored_source_path
            .clone_from(&root.mirrored_source_path);
        derived
    }

    fn mirrored_session_roots(root: &ScanRoot) -> Vec<ScanRoot> {
        if let Some(suffix) = root.mirrored_source_suffix(&[".openclaw", "agents"])
            && let Some(agent) = suffix.first()
        {
            // A selected agent owns its sessions tree; an agent/ SQLite
            // subtree never authorizes neighboring legacy transcripts.
            if suffix.len() != 1 && suffix.get(1) != Some(&"sessions") {
                return Vec::new();
            }
            let store = [".openclaw", "agents", *agent, "sessions"];
            return root
                .mirrored_file_in_store(&store)
                .or_else(|| {
                    root.mirrored_store(&store)
                        .map(|path| Self::with_mirrored_identity(root, path))
                })
                .into_iter()
                .collect();
        }

        let mut roots = Vec::new();
        if let Some(agents) = root.mirrored_store(&[".openclaw", "agents"]) {
            roots.extend(
                Self::find_agent_session_dirs_at(&agents)
                    .into_iter()
                    .filter(|path| {
                        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
                    })
                    .map(|path| root.with_path(path)),
            );
        }
        let sessions = root
            .mirrored_file_in_store(&[".openclaw", "sessions"])
            .or_else(|| {
                root.mirrored_store(&[".openclaw", "sessions"])
                    .map(|path| Self::with_mirrored_identity(root, path))
            });
        roots.extend(sessions);
        roots
    }

    fn source_roots(ctx: &ScanContext) -> Vec<SessionRoot> {
        let mut roots: Vec<SessionRoot> = Vec::new();
        if ctx.use_default_detection() {
            let explicit = Self::roots_from_scan_path(&ctx.data_dir);
            if !explicit.is_empty() {
                roots.extend(
                    explicit
                        .into_iter()
                        .map(ScanRoot::local)
                        .map(SessionRoot::native),
                );
            } else {
                #[cfg(feature = "openclaw-sqlite")]
                if !Self::sqlite_roots_from_scan_path(&ctx.data_dir).is_empty()
                    || ctx.data_dir.file_name().is_some_and(|name| {
                        name == Self::AGENT_DB_FILE_NAME || name == "openclaw-agent.sqlite-wal"
                    })
                {
                    // A selected native database (or its removed WAL) cannot
                    // also import unrelated JSONL stores from the live home.
                    return roots;
                }
                roots.extend(
                    Self::find_agent_session_dirs()
                        .into_iter()
                        .map(ScanRoot::local)
                        .map(SessionRoot::native),
                );
            }
        } else {
            for root in &ctx.scan_roots {
                if root.origin.is_remote()
                    && root.mirrored_source_path.is_some()
                    && !fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_file())
                {
                    roots.extend(
                        Self::mirrored_session_roots(root)
                            .into_iter()
                            .map(SessionRoot::copied),
                    );
                } else {
                    roots.extend(
                        Self::roots_from_scan_path(&root.path)
                            .into_iter()
                            .map(|path| SessionRoot::native(root.with_path(path))),
                    );
                }
            }
        }

        // A precise watcher selection owns its provenance and refreshes even
        // when the archived file retained an old mtime during a rename.
        roots.sort_by(|a, b| {
            b.root
                .path
                .components()
                .count()
                .cmp(&a.root.path.components().count())
                .then_with(|| a.root.path.cmp(&b.root.path))
        });
        roots.dedup_by(|a, b| a.root.path == b.root.path);
        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut seen_files = std::collections::HashSet::new();
        let mut out = Vec::new();

        #[cfg(feature = "openclaw-sqlite")]
        for candidate in Self::sqlite_sources(ctx, &excluded_paths) {
            out.extend(candidate.source.files().cloned());
        }

        for SessionRoot { mut root, copied } in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            let exact_file = root.path.is_file();
            let files = Self::session_files(&root.path, copied);
            if root.path.is_file() {
                let parent = root.path.parent().unwrap_or(&root.path).to_path_buf();
                root = root.with_path(parent);
            }
            for file in files {
                let Some(name) = TranscriptName::for_path(&file) else {
                    continue;
                };
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                if (!exact_file && !name.modified_since(&file, ctx.since_ts))
                    || !seen_files.insert(name.dedupe_key(&file))
                {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "openclaw",
                        &root,
                        file,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        Ok(out)
    }

    /// Agent directory name for a per-agent SQLite store path
    /// (`.../agents/<agent>/agent/openclaw-agent.sqlite`).
    #[cfg(feature = "openclaw-sqlite")]
    fn agent_directory_from_db_path(db: &Path) -> String {
        let parent = db.parent();
        if parent.and_then(|p| p.file_name()).and_then(|n| n.to_str()) == Some("agent") {
            parent
                .and_then(Path::parent)
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .map_or_else(|| "openclaw".to_string(), String::from)
        } else {
            "openclaw".to_string()
        }
    }

    /// SQLite store candidates reachable from one scan path.
    #[cfg(feature = "openclaw-sqlite")]
    fn sqlite_roots_from_scan_path(path: &Path) -> Vec<PathBuf> {
        let mut roots = Vec::new();

        if let Some(database) = database_for_wal(path)
            && database.file_name().and_then(|name| name.to_str()) == Some(Self::AGENT_DB_FILE_NAME)
        {
            // An exact watcher event, even after WAL removal, names only
            // its owning database. Do not search sibling agents.
            if database.is_file() {
                roots.push(database);
            }
            return roots;
        }

        if path.is_file() {
            if path.file_name().and_then(|n| n.to_str()) == Some(Self::AGENT_DB_FILE_NAME) {
                roots.push(path.to_path_buf());
            }
        } else {
            // `path` may be an agent directory (agents/<name>) …
            if let Some(db) = Self::agent_db_for_agent_dir(path) {
                roots.push(db);
            }
            // … or its agent/ subdirectory.
            let inner = path.join(Self::AGENT_DB_FILE_NAME);
            if inner.is_file() {
                roots.push(inner);
            }
        }

        roots.extend(Self::find_agent_db_paths_at(&Self::agents_from_scan_path(
            path,
        )));

        roots.sort();
        roots.dedup();
        roots
    }

    /// Select native stores before applying incremental emission. A fresh
    /// legacy migration copy still needs the unchanged native store's session
    /// ownership, or it could replace authoritative SQLite history.
    #[cfg(feature = "openclaw-sqlite")]
    fn sqlite_sources(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
    ) -> Vec<OpenClawDatabaseSource> {
        let mut legacy_agents = std::collections::HashSet::new();
        for SessionRoot { root, copied } in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            let sessions = if root.path.is_file() {
                root.path.parent().unwrap_or(&root.path)
            } else {
                &root.path
            };
            if Self::session_files(&root.path, copied).iter().any(|file| {
                !path_is_excluded(file, excluded_paths)
                    && TranscriptName::for_path(file).is_some_and(|name| {
                        name.archive.is_none()
                            && (root.path.is_file() || name.modified_since(file, ctx.since_ts))
                    })
            }) && let Some(agent) = sessions.parent()
            {
                legacy_agents.insert(Self::agent_directory_key(agent));
            }
        }

        let mut seen = std::collections::HashSet::new();
        Self::sqlite_source_roots(ctx)
            .into_iter()
            .filter_map(|root| {
                let database = root.path.clone();
                let source = SqliteSource::new("openclaw", root, database, excluded_paths)?;
                if !seen.insert(super::utils::dedupe_path_key(&source.database.source_path)) {
                    return None;
                }
                let emit = source.modified_since(ctx);
                let owns_legacy = Self::migration_agent_directory(&source.database.source_path)
                    .is_some_and(|directory| legacy_agents.contains(&directory));
                (emit || owns_legacy).then_some(OpenClawDatabaseSource { source, emit })
            })
            .collect()
    }

    #[cfg(feature = "openclaw-sqlite")]
    fn migration_agent_directory(db: &Path) -> Option<PathBuf> {
        // Bare database selections have no documented sibling sessions store.
        db.parent()
            .filter(|parent| parent.file_name().is_some_and(|name| name == "agent"))
            .and_then(Path::parent)
            .map(Self::agent_directory_key)
    }

    #[cfg(feature = "openclaw-sqlite")]
    fn mirrored_sqlite_roots(root: &ScanRoot) -> Vec<ScanRoot> {
        if let Some(suffix) = root.mirrored_source_suffix(&[".openclaw", "agents"])
            && let Some(agent) = suffix.first()
        {
            let store = [".openclaw", "agents", *agent, "agent"];
            let database = match suffix.as_slice() {
                [_] | [_, "agent"] => root.mirrored_store(&store).and_then(|directory| {
                    let database = directory.join(Self::AGENT_DB_FILE_NAME);
                    fs::symlink_metadata(&database)
                        .is_ok_and(|metadata| metadata.is_file())
                        .then(|| Self::with_mirrored_identity(root, database))
                }),
                [_, "agent", "openclaw-agent.sqlite"] => root.mirrored_file_in_store(&store),
                [_, "agent", "openclaw-agent.sqlite-wal"] => root
                    .mirrored_source_path
                    .as_deref()
                    .and_then(|source| source.strip_suffix("-wal"))
                    .and_then(|source| {
                        root.clone()
                            .with_mirrored_source_path(source)
                            .mirrored_file_in_store(&store)
                    }),
                _ => None,
            };
            return database.into_iter().collect();
        }

        root.mirrored_store(&[".openclaw", "agents"])
            .into_iter()
            .flat_map(|agents| Self::find_agent_db_paths_at(&agents))
            .filter(|database| {
                database.parent().is_some_and(|parent| {
                    fs::symlink_metadata(parent).is_ok_and(|metadata| metadata.is_dir())
                }) && fs::symlink_metadata(database).is_ok_and(|metadata| metadata.is_file())
            })
            .map(|database| root.with_path(database))
            .collect()
    }

    /// SQLite store roots for this scan context (mirrors [`Self::source_roots`]).
    #[cfg(feature = "openclaw-sqlite")]
    fn sqlite_source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        if ctx.use_default_detection() {
            let scoped_to_jsonl = Self::session_root_from_candidate(&ctx.data_dir)
                .is_some_and(|p| Self::looks_like_openclaw_storage(&p));
            let from_data = Self::sqlite_roots_from_scan_path(&ctx.data_dir);
            let scoped_to_database = ctx.data_dir.file_name().is_some_and(|name| {
                name == Self::AGENT_DB_FILE_NAME || name == "openclaw-agent.sqlite-wal"
            });
            if scoped_to_jsonl || scoped_to_database || !from_data.is_empty() {
                // data_dir names one specific OpenClaw store: stay scoped to
                // it and never mix in the machine's real ~/.openclaw stores.
                roots.extend(from_data.into_iter().map(ScanRoot::local));
            } else if let Some(agents_root) = Self::agents_root() {
                roots.extend(
                    Self::find_agent_db_paths_at(&agents_root)
                        .into_iter()
                        .map(ScanRoot::local),
                );
            }
        } else {
            for root in &ctx.scan_roots {
                let exact_file =
                    fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_file());
                let exact_wal = !root.path.is_dir() && database_for_wal(&root.path).is_some();
                if root.origin.is_remote()
                    && root.mirrored_source_path.is_some()
                    && !exact_file
                    && !exact_wal
                {
                    roots.extend(Self::mirrored_sqlite_roots(root));
                } else {
                    roots.extend(
                        Self::sqlite_roots_from_scan_path(&root.path)
                            .into_iter()
                            .map(|path| root.with_path(path)),
                    );
                }
            }
        }

        roots.sort_by(|a, b| a.path.cmp(&b.path));
        roots.dedup_by(|a, b| a.path == b.path);
        roots
    }

    /// Scan every discovered SQLite store, emitting conversations via
    /// `on_conversation` and returning its physical migration keys with any
    /// deferred read failure. Callback errors stop immediately. Native history
    /// suppresses only its own physical migration leftovers.
    #[cfg(feature = "openclaw-sqlite")]
    fn scan_sqlite_stores(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<OpenClawSqliteScan> {
        let mut seen = std::collections::HashSet::new();
        let mut first_read_error: Option<anyhow::Error> = None;
        let mut read_failure_count = 0usize;
        for candidate in Self::sqlite_sources(ctx, excluded_paths) {
            let db = &candidate.source.database.source_path;
            ctx.tick();
            let agent_directory = Self::mirrored_agent_name(&candidate.source.root)
                .unwrap_or_else(|| Self::agent_directory_from_db_path(db));
            let migration_agent_directory = Self::migration_agent_directory(db);
            match sqlite_store::extract_from_sqlite(db, &agent_directory) {
                Ok(db_convs) => {
                    tracing::debug!(
                        agent = %agent_directory,
                        sessions = db_convs.len(),
                        path = %db.display(),
                        "openclaw: scanned sqlite transcript store"
                    );
                    for mut conv in db_convs {
                        if let (Some(directory), Some(sid)) = (
                            migration_agent_directory.as_ref(),
                            conv.metadata.get("session_id").and_then(|v| v.as_str()),
                        ) {
                            seen.insert((directory.clone(), sid.to_string()));
                        }
                        if candidate.emit {
                            candidate.source.root.apply_workspace_rewrite(&mut conv);
                            on_conversation(conv)?;
                        }
                    }
                }
                Err(err) => {
                    tracing::debug!(
                        path = %db.display(),
                        error = %err,
                        "openclaw: failed to read selected sqlite store"
                    );
                    read_failure_count += 1;
                    if first_read_error.is_none() {
                        first_read_error = Some(err.context(format!(
                            "failed to read OpenClaw SQLite store: {}",
                            db.display()
                        )));
                    }
                }
            }
        }
        let read_result = first_read_error.map_or(Ok(()), |error| {
            Err(error.context(format!(
                "openclaw: failed to read {read_failure_count} selected SQLite store(s)"
            )))
        });
        Ok(OpenClawSqliteScan {
            sessions: seen,
            read_result,
        })
    }

    /// Flatten `OpenClaw` content blocks into a single string.
    /// Content is an array of blocks: text, toolCall, thinking.
    fn flatten_openclaw_content(content: &Value) -> String {
        match content {
            Value::String(s) => s.clone(),
            Value::Array(arr) => {
                let parts: Vec<String> = arr
                    .iter()
                    .filter_map(|block| {
                        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        match block_type {
                            "text" => block.get("text").and_then(|t| t.as_str()).map(String::from),
                            "toolCall" => {
                                let name = block
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("tool_call");
                                Some(format!("[tool: {name}]"))
                            }
                            "thinking" => {
                                block.get("text").and_then(|t| t.as_str()).map(String::from)
                            }
                            _ => block.get("text").and_then(|t| t.as_str()).map(String::from),
                        }
                    })
                    .collect();
                parts.join("\n")
            }
            _ => flatten_content(content),
        }
    }

    fn parse_session_reader(
        root: &Path,
        file: &Path,
        agent_directory: &str,
        agent_slug: &str,
        reader: impl std::io::BufRead,
    ) -> std::io::Result<Option<NormalizedConversation>> {
        let source_path = file.to_path_buf();
        let name = TranscriptName::for_path(file);
        let external_id = source_path
            .strip_prefix(root)
            .ok()
            .and_then(|rel| {
                name.map_or_else(
                    || rel.with_extension(""),
                    |name| rel.with_file_name(name.identity),
                )
                .to_str()
                .map(std::string::ToString::to_string)
            })
            .or_else(|| {
                name.map(|name| name.identity.to_string()).or_else(|| {
                    source_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(std::string::ToString::to_string)
                })
            });

        let external_id = if agent_directory == "openclaw" {
            external_id
        } else {
            external_id.map(|id| format!("{agent_directory}/{id}"))
        };

        let mut acc = SessionEventAccumulator::default();
        for line_res in JsonlLines::new(reader) {
            let line = match line_res {
                Ok(line) => line,
                Err(error) => {
                    tracing::debug!(
                        path = %file.display(),
                        error = %error,
                        "openclaw: discarding incomplete session after read error"
                    );
                    return Err(error);
                }
            };
            if line.trim().is_empty() {
                continue;
            }

            let val: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            acc.apply_event(val, None);
        }

        if acc.messages.is_empty() {
            return Ok(None);
        }

        let title = acc.title();
        let workspace = acc.session_cwd.as_ref().map(PathBuf::from);

        let mut metadata = serde_json::json!({
            "source": "openclaw",
            "cwd": acc.session_cwd,
            "agent_directory": agent_directory,
        });
        if let Some(name) = name
            && let Some(archive) = name.archive
        {
            metadata["session_id"] =
                serde_json::json!(acc.session_id.as_deref().unwrap_or(name.session_id));
            metadata["archive"] = serde_json::json!({
                "reason": archive.reason,
                "timestamp": archive.timestamp,
                "archived_at_ms": archive.archived_at_ms,
                "generation": archive.generation,
                "encoding": if name.compressed { "zstd" } else { "identity" },
            });
        }

        Ok(Some(NormalizedConversation {
            agent_slug: agent_slug.to_string(),
            external_id,
            title,
            workspace,
            source_path,
            started_at: acc.started_at,
            ended_at: acc.ended_at,
            metadata,
            messages: acc.messages,
        }))
    }
}

/// Accumulates one session's transcript events into normalized messages.
///
/// Both storage variants feed this: legacy JSONL feeds one parsed line per
/// call, and the `OpenClaw` 2.0 SQLite store feeds one `event_json` row per
/// call (the rows carry the same "session"/"message" objects the JSONL lines
/// used to).
#[derive(Default)]
struct SessionEventAccumulator {
    messages: Vec<NormalizedMessage>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    session_cwd: Option<String>,
    session_id: Option<String>,
}

impl SessionEventAccumulator {
    /// Apply one transcript event. `fallback_created_at` supplies a storage
    /// timestamp (e.g. the SQLite `created_at` column, already in epoch ms)
    /// used when the event itself carries none.
    fn apply_event(&mut self, val: Value, fallback_created_at: Option<i64>) {
        let line_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

        match line_type {
            "session" => {
                // Extract session metadata
                self.session_id = val.get("id").and_then(Value::as_str).map(String::from);
                self.session_cwd = val.get("cwd").and_then(|v| v.as_str()).map(String::from);
                if let Some(ts) = val
                    .get("timestamp")
                    .and_then(parse_timestamp)
                    .or(fallback_created_at)
                {
                    self.started_at = Some(self.started_at.map_or(ts, |curr| curr.min(ts)));
                }
            }
            "message" => {
                // Messages are wrapped: {type:"message", message:{role, content, ...}}
                let Some(msg) = val.get("message") else {
                    return;
                };

                let role = msg
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("assistant");

                let content = msg
                    .get("content")
                    .map(OpenClawConnector::flatten_openclaw_content)
                    .unwrap_or_default();

                if content.trim().is_empty() {
                    return;
                }

                // Timestamps can be on the wrapper or inner message
                let created = val
                    .get("timestamp")
                    .and_then(parse_timestamp)
                    .or_else(|| msg.get("timestamp").and_then(parse_timestamp))
                    .or(fallback_created_at);

                self.started_at = match (self.started_at, created) {
                    (Some(curr), Some(ts)) => Some(curr.min(ts)),
                    (None, Some(ts)) => Some(ts),
                    (other, None) => other,
                };
                self.ended_at = match (self.ended_at, created) {
                    (Some(curr), Some(ts)) => Some(curr.max(ts)),
                    (None, Some(ts)) => Some(ts),
                    (other, None) => other,
                };

                let mut invocations = msg
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|block| {
                                block.get("type").and_then(|t| t.as_str()) == Some("toolCall")
                            })
                            .map(|block| {
                                let name = block
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("unknown")
                                    .to_string();
                                crate::types::NormalizedInvocation {
                                    kind: "tool".to_string(),
                                    name,
                                    raw_name: None,
                                    call_id: block
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .map(String::from),
                                    arguments: block
                                        .get("arguments")
                                        .or_else(|| block.get("input"))
                                        .cloned(),
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                unwrap_skill_invocations(&mut invocations);

                let idx = i64::try_from(self.messages.len()).unwrap_or(i64::MAX);
                let author = msg.get("model").and_then(|v| v.as_str()).map(String::from);
                self.messages.push(NormalizedMessage {
                    idx,
                    role: role.to_string(),
                    author,
                    created_at: created,
                    content,
                    extra: val,
                    invocations,
                    snippets: Vec::new(),
                });
            }
            // Skip model_change, thinking_level_change, custom, etc.
            _ => {}
        }
    }

    /// Session title: first line of the first user message, else of the first
    /// message.
    fn title(&self) -> Option<String> {
        self.messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| {
                m.content
                    .lines()
                    .next()
                    .unwrap_or(&m.content)
                    .chars()
                    .take(100)
                    .collect::<String>()
            })
            .or_else(|| {
                self.messages
                    .first()
                    .and_then(|m| m.content.lines().next())
                    .map(|s| s.chars().take(100).collect())
            })
    }
}

#[cfg(feature = "openclaw-sqlite")]
mod sqlite_store {
    //! Schema-sniffing reader for the `OpenClaw` 2.0 per-agent SQLite store.

    use std::path::Path;

    use anyhow::{Context, Result};
    use frankensqlite::compat::{OpenFlags, ParamValue, RowExt};
    use frankensqlite::{Row, SqliteValue};
    use serde_json::Value;

    use super::super::parse_timestamp;
    use super::super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
    use super::{OpenClawConnector, SessionEventAccumulator};
    use crate::types::NormalizedConversation;

    /// Columns this reader actually consumes; their presence admits the
    /// database regardless of what other columns/tables a future `OpenClaw`
    /// adds. Version strings are deliberately not consulted.
    const REQUIRED_EVENT_COLS: &[&str] = &["session_id", "seq", "event_json", "created_at"];

    /// Columns of the compressed payload encoding. Both must be present for
    /// compressed rows to be decodable; older stores have neither.
    const COMPRESSED_EVENT_COLS: &[&str] = &["event_zstd", "event_utf8_bytes"];

    /// `OpenClaw`'s own ceiling for both the stored frame and the decoded
    /// event (`MAX_COMPRESSED_EVENT_BYTES`). Anything larger is not a frame
    /// the writer could have produced, so it is rejected before allocating.
    pub(super) const MAX_COMPRESSED_EVENT_BYTES: usize = 4 * 1024 * 1024;

    /// What [`admit`] learned about a store's schema.
    struct AdmittedStore {
        conn: Connection,
        /// `event_zstd` and `event_utf8_bytes` both exist.
        has_compressed_payloads: bool,
    }

    fn admit(db_path: &Path) -> Result<Option<AdmittedStore>> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open read-only: {}", db_path.display()))?;

        // A live OpenClaw Gateway may hold a writer on this database.
        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| "failed to set busy_timeout")?;
        // Belt-and-braces on top of the read-only open flag.
        for pragma in ["PRAGMA query_only = ON;", "PRAGMA trusted_schema = OFF;"] {
            if let Err(err) = conn.execute(pragma) {
                tracing::debug!("openclaw sqlite: best-effort {pragma} failed: {err}");
            }
        }

        // Schema sniff: the transcript table must be a real table (not a
        // view hiding arbitrary SQL) and expose the consumed columns.
        let kinds: Vec<String> = conn
            .query_map_collect(
                "SELECT type FROM sqlite_master WHERE name = 'transcript_events'",
                &[],
                |row| row.get_typed::<String>(0),
            )
            .with_context(|| "failed to read sqlite schema")?;
        if !kinds.first().is_some_and(|kind| kind == "table") {
            tracing::debug!(
                path = %db_path.display(),
                kind = ?kinds.first(),
                "openclaw: unsupported transcript_events schema"
            );
            return Ok(None);
        }

        let cols: Vec<String> = conn
            .query_map_collect("PRAGMA table_info(transcript_events)", &[], |row| {
                row.get_typed::<String>(1)
            })
            .with_context(|| "failed to read transcript_events columns")?;
        for required in REQUIRED_EVENT_COLS {
            if !cols.iter().any(|c| c == required) {
                tracing::debug!(
                    path = %db_path.display(),
                    column = required,
                    "openclaw: unsupported transcript_events schema"
                );
                return Ok(None);
            }
        }
        let has_compressed_payloads = COMPRESSED_EVENT_COLS
            .iter()
            .all(|wanted| cols.iter().any(|c| c == wanted));

        Ok(Some(AdmittedStore {
            conn,
            has_compressed_payloads,
        }))
    }

    fn non_null(row: &Row, index: usize) -> Option<&SqliteValue> {
        row.get(index)
            .filter(|value| !matches!(value, SqliteValue::Null))
    }

    /// Why one transcript row could not be turned into event JSON text.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum PayloadError {
        /// Neither `event_json` nor a compressed frame is present.
        Missing,
        /// `event_json` holds a number, or a blob that is not UTF-8.
        IdentityNotText,
        /// The compressed frame or its recorded length is absent, of the
        /// wrong type, or outside `OpenClaw`'s bounds.
        InvalidBounds,
        /// The frame is corrupt or decodes to more than the recorded length.
        Decompress,
        /// The frame decoded to a different number of bytes than recorded.
        LengthMismatch { recorded: usize, decoded: usize },
        /// The decoded bytes are not UTF-8.
        NotUtf8,
    }

    /// Resolve one row's event JSON text the way `OpenClaw` reads it:
    /// `coalesce(event_json, decode(event_zstd, event_utf8_bytes))`.
    ///
    /// The decoder mirrors the writer's checks: the frame must be a non-empty
    /// blob of at most 4 MiB, the recorded length an integer in
    /// `1..=4 MiB`, the frame must decode to exactly that many bytes (the
    /// output buffer is capped at the recorded length, so a frame that would
    /// expand further fails instead of allocating), and the result must be
    /// UTF-8.
    pub(super) fn event_json_text(
        event_json: Option<&SqliteValue>,
        event_zstd: Option<&SqliteValue>,
        event_utf8_bytes: Option<&SqliteValue>,
    ) -> std::result::Result<String, PayloadError> {
        match event_json {
            Some(SqliteValue::Text(text)) => return Ok(text.to_string()),
            // SQLite's column affinity is advisory; a writer binding bytes
            // leaves a blob in a TEXT column. Accept it only as UTF-8.
            Some(SqliteValue::Blob(bytes)) => {
                return String::from_utf8(bytes.to_vec())
                    .map_err(|_| PayloadError::IdentityNotText);
            }
            Some(_) => return Err(PayloadError::IdentityNotText),
            None => {}
        }

        let frame = match event_zstd {
            None => return Err(PayloadError::Missing),
            Some(SqliteValue::Blob(frame))
                if !frame.is_empty() && frame.len() <= MAX_COMPRESSED_EVENT_BYTES =>
            {
                frame
            }
            Some(_) => return Err(PayloadError::InvalidBounds),
        };
        let recorded = match event_utf8_bytes {
            Some(SqliteValue::Integer(n)) => usize::try_from(*n)
                .ok()
                .filter(|n| (1..=MAX_COMPRESSED_EVENT_BYTES).contains(n))
                .ok_or(PayloadError::InvalidBounds)?,
            _ => return Err(PayloadError::InvalidBounds),
        };

        let decoded =
            zstd::bulk::decompress(frame, recorded).map_err(|_| PayloadError::Decompress)?;
        if decoded.len() != recorded {
            return Err(PayloadError::LengthMismatch {
                recorded,
                decoded: decoded.len(),
            });
        }
        String::from_utf8(decoded).map_err(|_| PayloadError::NotUtf8)
    }

    /// Replay one session's rows, in `seq` order, into an accumulator.
    /// Returns it with the highest `seq` seen (decodable or not).
    fn read_session_events(
        conn: &Connection,
        events_sql: &str,
        session_id: &str,
        db_path: &Path,
    ) -> Result<(SessionEventAccumulator, Option<i64>)> {
        // Rows are decoded one at a time in Rust so that a single unreadable
        // payload costs that event only, never the query (and with it every
        // session in the store).
        let rows: Vec<(i64, Option<i64>, std::result::Result<String, PayloadError>)> = conn
            .query_map_collect(events_sql, &[ParamValue::from(session_id)], |row| {
                Ok((
                    row.get_typed::<i64>(0)?,
                    row.get_typed::<Option<i64>>(2).ok().flatten(),
                    event_json_text(non_null(row, 1), non_null(row, 3), non_null(row, 4)),
                ))
            })?;

        let mut acc = SessionEventAccumulator::default();
        let mut last_seq: Option<i64> = None;
        let mut undecodable = 0_usize;
        for (seq, created_at, event_json) in rows {
            last_seq = Some(seq);
            let event_json = match event_json {
                Ok(text) => text,
                Err(err) => {
                    undecodable += 1;
                    tracing::debug!(
                        "openclaw sqlite: skipping undecodable event {session_id}#{seq} in {}: \
                         {err:?}",
                        db_path.display()
                    );
                    continue;
                }
            };
            let Ok(val) = serde_json::from_str::<Value>(&event_json) else {
                continue;
            };
            acc.apply_event(
                val,
                created_at.and_then(|ms| parse_timestamp(&Value::from(ms))),
            );
        }
        if undecodable > 0 {
            tracing::warn!(
                "openclaw sqlite: skipped {undecodable} undecodable transcript event(s) in \
                 session {session_id} of {}",
                db_path.display()
            );
        }
        Ok((acc, last_seq))
    }

    /// Extract normalized conversations from one per-agent SQLite store.
    pub(super) fn extract_from_sqlite(
        db_path: &Path,
        agent_directory: &str,
    ) -> Result<Vec<NormalizedConversation>> {
        let Some(AdmittedStore {
            conn,
            has_compressed_payloads,
        }) = admit(db_path)?
        else {
            // A readable, unsupported schema is an intentional admission skip.
            return Ok(Vec::new());
        };
        // Legacy stores lack the compressed columns; select NULLs in their
        // place so both shapes share one row decoder.
        let events_sql = if has_compressed_payloads {
            "SELECT seq, event_json, created_at, event_zstd, event_utf8_bytes \
             FROM transcript_events WHERE session_id = ?1 ORDER BY seq ASC"
        } else {
            "SELECT seq, event_json, created_at, NULL, NULL \
             FROM transcript_events WHERE session_id = ?1 ORDER BY seq ASC"
        };
        conn.read_transaction(|conn| -> Result<Vec<NormalizedConversation>> {
            // Filesystem freshness selected this store before opening it.
            // Provider activity timestamps can predate a newly committed
            // append, so they cannot prove a session unchanged. Return every
            // complete session and let the host reconcile it idempotently.
            // Normalize activity units for metadata only, not admission.
            let sessions: Vec<(String, i64)> = conn.query_map_collect(
                "SELECT session_id, MAX(created_at) FROM transcript_events \
                 GROUP BY session_id ORDER BY session_id",
                &[],
                |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<i64>(1)?)),
            )?;

            let mut convs = Vec::new();
            for (session_id, last_raw) in sessions {
                let last_at = parse_timestamp(&Value::from(last_raw));
                let (acc, last_seq) = read_session_events(conn, events_sql, &session_id, db_path)?;

                if acc.messages.is_empty() {
                    continue;
                }

                let external_id = if agent_directory == "openclaw" {
                    session_id.clone()
                } else {
                    format!("{agent_directory}/{session_id}")
                };
                let title = acc.title();
                let workspace = acc.session_cwd.as_ref().map(std::path::PathBuf::from);
                let metadata = serde_json::json!({
                    "source": "openclaw",
                    "storage": "sqlite",
                    "session_id": session_id,
                    "cwd": acc.session_cwd,
                    "agent_directory": agent_directory,
                    // Session observations for provenance. Activity time is
                    // not a transaction commit clock and cannot establish
                    // whether the provider source is unchanged.
                    "last_event_seq": last_seq,
                    "last_event_at": last_at,
                });

                convs.push(NormalizedConversation {
                    agent_slug: OpenClawConnector::agent_slug_for_directory(agent_directory),
                    external_id: Some(external_id),
                    title,
                    workspace,
                    source_path: db_path.to_path_buf(),
                    started_at: acc.started_at,
                    ended_at: acc.ended_at,
                    metadata,
                    messages: acc.messages,
                });
            }
            Ok(convs)
        })
    }
}

impl Connector for OpenClawConnector {
    fn detect(&self) -> DetectionResult {
        // Use OpenClaw-specific multi-agent detection instead of the generic
        // franken probe, which only checks for directory existence and doesn't
        // walk the agents/<name>/sessions/ layout.
        match Self::agents_root() {
            Some(agents_root) if agents_root.is_dir() => {
                Self::detect_from_agents_root(&agents_root)
            }
            _ => DetectionResult::not_found(),
        }
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            convs.push(conversation);
            Ok(())
        })?;
        Ok(convs)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), on_conversation)
    }

    fn supports_source_boundaries(&self) -> bool {
        // SQLite authority spans native and legacy files, and a WAL can first
        // appear after a database-only receipt. The current receipt contract
        // cannot prove either dependency unchanged.
        !cfg!(feature = "openclaw-sqlite")
    }

    #[allow(clippy::too_many_lines)]
    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        #[cfg(feature = "openclaw-sqlite")]
        let hooks = {
            let _ = hooks;
            &mut SourceScanHooks::default()
        };

        // OpenClaw 2.0 SQLite stores first: sessions they cover must not be
        // double-indexed from leftover/partially-migrated JSONL files.
        #[cfg(feature = "openclaw-sqlite")]
        let OpenClawSqliteScan {
            sessions: sqlite_sessions,
            read_result,
        } = Self::scan_sqlite_stores(ctx, &excluded_paths, on_conversation)?;
        #[cfg(not(feature = "openclaw-sqlite"))]
        let sqlite_sessions: std::collections::HashSet<(PathBuf, String)> =
            std::collections::HashSet::new();

        let roots = Self::source_roots(ctx);

        let mut scanned_agents = 0usize;
        let mut total_sessions = 0usize;
        let mut seen_files = std::collections::HashSet::new();
        let mut source_failures = SourceFailures::default();

        for SessionRoot { mut root, copied } in roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            let mirrored_agent = Self::mirrored_agent_name(&root);
            let exact_file = root.path.is_file();
            let files = Self::session_files(&root.path, copied);
            if root.path.is_file() {
                let parent = root.path.parent().unwrap_or(&root.path).to_path_buf();
                root = root.with_path(parent);
            }

            let agent_directory = mirrored_agent
                .unwrap_or_else(|| Self::agent_directory_from_sessions_root(&root.path));
            let agent_slug = Self::agent_slug_for_directory(&agent_directory);
            let migration_agent_directory = if sqlite_sessions.is_empty() {
                None
            } else {
                root.path.parent().map(Self::agent_directory_key)
            };
            let mut agent_file_count = 0usize;
            let mut agent_session_count = 0usize;
            let mut agent_error_count = 0usize;
            tracing::debug!(
                agent = %agent_directory,
                file_count = files.len(),
                "openclaw: scanning agent directory"
            );
            for file in files {
                let Some(name) = TranscriptName::for_path(&file) else {
                    continue;
                };
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                agent_file_count += 1;
                if (!exact_file && !name.modified_since(&file, ctx.since_ts))
                    || !seen_files.insert(name.dedupe_key(&file))
                {
                    continue;
                }

                // A native session ID owns its active migration leftovers, but
                // cannot prove that an archived historical generation is covered.
                if name.archive.is_none()
                    && !sqlite_sessions.is_empty()
                    && migration_agent_directory.as_ref().is_some_and(|directory| {
                        sqlite_sessions.contains(&(directory.clone(), name.session_id.to_string()))
                    })
                {
                    tracing::debug!(
                        agent = %agent_directory,
                        path = %file.display(),
                        "openclaw: skipping JSONL session already covered by sqlite store"
                    );
                    continue;
                }

                let discovered = DiscoveredSourceFile::new(
                    "openclaw",
                    &root,
                    file.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                let snapshot = SourceSnapshot::capture(&discovered);
                if !hooks.should_scan(&discovered) {
                    continue;
                }
                ctx.tick();

                let parsed = snapshot.and_then(|snapshot| {
                    snapshot.check(&file)?;
                    let reader = archives::open(&file, name, ctx.progress_tick.as_ref())?;
                    let conversation = Self::parse_session_reader(
                        &root.path,
                        &file,
                        &agent_directory,
                        &agent_slug,
                        reader,
                    )?;
                    snapshot.check(&file)?;
                    Ok((conversation, snapshot))
                });
                match parsed {
                    Ok((Some(mut conv), snapshot)) => {
                        root.apply_workspace_rewrite(&mut conv);
                        on_conversation(conv)?;
                        if let Err(error) = snapshot.check(&file) {
                            source_failures.record(&file, error);
                            agent_error_count += 1;
                        } else {
                            hooks.complete(&SourceCompletion {
                                source: discovered,
                                required_sidecars: Vec::new(),
                                conversations_emitted: 1,
                            })?;
                        }
                        agent_session_count += 1;
                        total_sessions += 1;
                    }
                    Ok((None, _)) => {}
                    Err(error) => {
                        source_failures.record(&file, error);
                        agent_error_count += 1;
                    }
                }
            }

            scanned_agents += 1;
            tracing::debug!(
                agent = %agent_directory,
                files = agent_file_count,
                sessions = agent_session_count,
                errors = agent_error_count,
                "openclaw: completed agent scan"
            );
        }

        tracing::debug!(
            agents = scanned_agents,
            sessions = total_sessions,
            "openclaw: completed multi-agent scan"
        );

        #[cfg(feature = "openclaw-sqlite")]
        read_result?;
        source_failures.finish("openclaw")
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_session(root: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = root.join(name);
        let content = lines.join("\n");
        fs::write(&path, content).unwrap();
        path
    }

    fn write_minimal_openclaw_session(
        sessions_root: &Path,
        file_name: &str,
        cwd: &str,
        user_text: &str,
    ) -> PathBuf {
        write_session(
            sessions_root,
            file_name,
            &[
                &format!(
                    r#"{{"type":"session","id":"s1","timestamp":"2026-02-01T16:00:00.000Z","cwd":"{cwd}"}}"#
                ),
                &format!(
                    r#"{{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"{user_text}"}}]}}}}"#
                ),
            ],
        )
    }

    fn ctx_with_root(root: &Path) -> ScanContext {
        ScanContext::with_roots(
            root.to_path_buf(),
            vec![super::super::ScanRoot::local(root.to_path_buf())],
            None,
        )
    }

    const MIRROR_AGENT_LAYOUTS: [(&str, &str); 6] = [
        ("~/.openclaw", ".openclaw/agents"),
        ("~/.openclaw/", ".openclaw/agents"),
        ("~/.openclaw/", "agents"),
        ("~/.openclaw/agents", "agents"),
        ("~/.openclaw/agents/", "agents"),
        ("~/.openclaw/agents/", ""),
    ];

    fn mirrored_test_root(container: &Path, source: &str) -> ScanRoot {
        ScanRoot::remote(
            container.to_path_buf(),
            crate::types::Origin::remote_with_host("laptop", "user@laptop"),
            Some(crate::types::Platform::Linux),
        )
        .with_mirrored_source_path(source)
        .with_rewrite("/work", "/local/work")
    }

    fn source_snapshot(paths: &[PathBuf]) -> Vec<Option<(Vec<u8>, std::time::SystemTime)>> {
        paths
            .iter()
            .map(|path| match fs::read(path) {
                Ok(bytes) => Some((bytes, fs::metadata(path).unwrap().modified().unwrap())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("cannot snapshot {}: {error}", path.display()),
            })
            .collect()
    }

    #[test]
    fn mirrored_agents_roots_preserve_jsonl_scope_and_provenance() {
        for (source, relative_agents) in MIRROR_AGENT_LAYOUTS {
            let temp = TempDir::new().unwrap();
            let container = temp.path().join("opaque_selected");
            let sessions = container.join(relative_agents).join("alice/sessions");
            fs::create_dir_all(&sessions).unwrap();
            let selected = write_minimal_openclaw_session(
                &sessions,
                "selected.jsonl",
                "/work/project",
                "selected mirrored history",
            );
            let other_sessions = temp.path().join("unselected/agents/alice/sessions");
            fs::create_dir_all(&other_sessions).unwrap();
            let other = write_minimal_openclaw_session(
                &other_sessions,
                "other.jsonl",
                "/other",
                "unselected mirrored history",
            );
            // A resolved mirror must not be unioned with structural siblings.
            let decoy = container.join("openclaw-agent.sqlite");
            fs::write(&decoy, b"unselected native sibling").unwrap();
            let paths = [selected.clone(), other, decoy];
            let before = source_snapshot(&paths);
            let root = mirrored_test_root(&container, source);
            let ctx = ScanContext::with_roots(
                temp.path().join("state"),
                vec![root.clone(), root.clone()],
                None,
            );
            let derived = OpenClawConnector::source_roots(&ctx);
            assert_eq!(derived.len(), 1, "{source} -> {relative_agents}");
            assert!(derived[0].copied);
            let selected_root = &derived[0].root;
            assert_eq!(selected_root.path, sessions);
            assert_eq!(selected_root.origin, root.origin);
            assert_eq!(selected_root.platform, root.platform);
            assert!(selected_root.mirrored_source_path.is_none());
            assert_eq!(
                selected_root.rewrite_workspace("/work/project", Some("openclaw/alice")),
                "/local/work/project"
            );
            let connector = OpenClawConnector::new();
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(sources.len(), 1, "{source} -> {relative_agents}");
            assert_eq!(sources[0].source_path, selected);
            assert_eq!(sources[0].role, DiscoveredSourceRole::PrimarySessionLog);
            assert_eq!(sources[0].origin, root.origin);
            assert_eq!(sources[0].platform, root.platform);
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].source_path, selected);
            assert_eq!(conversations[0].agent_slug, "openclaw/alice");
            assert_eq!(
                conversations[0].external_id.as_deref(),
                Some("alice/selected")
            );
            assert_eq!(
                conversations[0].messages[0].content,
                "selected mirrored history"
            );
            assert_eq!(
                serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
                serde_json::to_value(&conversations).unwrap()
            );
            assert_eq!(source_snapshot(&paths), before);
        }
    }

    #[test]
    fn opaque_mirrors_require_owned_identity_and_keep_empty_selection_empty() {
        let temp = TempDir::new().unwrap();
        let container = temp.path().join("opaque");
        let sessions = container.join("agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let selected = write_minimal_openclaw_session(
            &sessions,
            "selected.jsonl",
            "/work",
            "must remain unselected",
        );
        let db = container.join("agents/alice/agent/openclaw-agent.sqlite");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, b"unselected native store").unwrap();
        let before = source_snapshot(&[selected.clone(), db.clone()]);
        let connector = OpenClawConnector::new();
        for source in [
            "~/agents",
            "~/.other/agents",
            "~/.openclaw-backup/agents",
            "~/.openclaw/agents-extra",
            "~/.openclaw/agents/../agents",
            "~/.openclaw/./agents",
            "~/.openclaw/\nagents",
            "~/.openclaw/agents/alice",
        ] {
            let root = mirrored_test_root(&container, source);
            let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
            assert!(
                connector.discover_source_files(&ctx).unwrap().is_empty(),
                "{source}"
            );
            assert!(connector.scan(&ctx).unwrap().is_empty(), "{source}");
        }
        for root in [
            ScanRoot::local(container.clone()).with_mirrored_source_path("~/.openclaw/agents"),
            ScanRoot::remote(
                container.clone(),
                crate::types::Origin::remote("laptop"),
                None,
            ),
            mirrored_test_root(&temp.path().join("missing"), "~/.openclaw/agents"),
        ] {
            let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
        assert_eq!(source_snapshot(&[selected, db]), before);

        let empty_container = temp.path().join("openclaw_empty_mirror");
        fs::create_dir_all(empty_container.join("agents")).unwrap();
        let decoy_sessions = empty_container.join("sessions");
        fs::create_dir_all(&decoy_sessions).unwrap();
        let decoy = write_minimal_openclaw_session(
            &decoy_sessions,
            "decoy.jsonl",
            "/other",
            "outside selected agents",
        );
        let native_decoy = empty_container.join("openclaw-agent.sqlite");
        fs::write(&native_decoy, b"outside selected agents").unwrap();
        let paths = [decoy, native_decoy];
        let before = source_snapshot(&paths);
        let ctx = ScanContext::with_roots(
            temp.path().join("state"),
            vec![mirrored_test_root(&empty_container, "~/.openclaw/agents")],
            None,
        );
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
        assert_eq!(source_snapshot(&paths), before);
    }

    #[test]
    fn selected_jsonl_file_does_not_expand_from_mirror_metadata() {
        let temp = TempDir::new().unwrap();
        let sessions = temp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let selected = write_minimal_openclaw_session(&sessions, "a.jsonl", "/a", "selected");
        let sibling = write_minimal_openclaw_session(&sessions, "b.jsonl", "/b", "sibling");
        let db = sessions
            .parent()
            .unwrap()
            .join("agent/openclaw-agent.sqlite");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, b"unselected native sibling").unwrap();
        let paths = [selected.clone(), sibling, db];
        let before = source_snapshot(&paths);
        let ctx = ScanContext::with_roots(
            temp.path().join("state"),
            vec![mirrored_test_root(&selected, "~/.openclaw/agents")],
            None,
        );
        let connector = OpenClawConnector::new();
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, selected);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(conversations[0].messages[0].content, "selected");
        assert_eq!(source_snapshot(&paths), before);
    }

    #[cfg(unix)]
    #[test]
    fn opaque_agent_mirrors_reject_boundary_and_inferred_directory_links() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let real = temp.path().join("real");
        let sessions = real.join("agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let source = write_minimal_openclaw_session(
            &sessions,
            "outside.jsonl",
            "/outside",
            "outside selected boundary",
        );
        let boundary = temp.path().join("linked_boundary");
        symlink(&real, &boundary).unwrap();
        let inferred = temp.path().join("opaque");
        fs::create_dir_all(&inferred).unwrap();
        symlink(real.join("agents"), inferred.join("agents")).unwrap();
        let paths = [source];
        let before = source_snapshot(&paths);
        let connector = OpenClawConnector::new();
        for container in [&boundary, &inferred] {
            let ctx = ScanContext::with_roots(
                temp.path().join("state"),
                vec![mirrored_test_root(container, "~/.openclaw/agents")],
                None,
            );
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
        assert_eq!(source_snapshot(&paths), before);
    }

    #[test]
    fn per_agent_contents_mirror_preserves_remote_agent_identity() {
        let temp = TempDir::new().unwrap();
        let container = temp.path().join("opaque_agent_contents");
        let sessions = container.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let file = write_minimal_openclaw_session(
            &sessions,
            "existing.jsonl",
            "/work/project",
            "existing structural history",
        );
        let root = mirrored_test_root(&container, "~/.openclaw/agents/alice/");
        let connector = OpenClawConnector::new();
        let before = source_snapshot(std::slice::from_ref(&file));
        let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, file);
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].agent_slug, "openclaw/alice");
        assert_eq!(
            conversations[0].external_id.as_deref(),
            Some("alice/existing")
        );
        assert_eq!(conversations[0].source_path, file);
        assert_eq!(
            conversations[0].messages[0].content,
            "existing structural history"
        );
        assert_eq!(source_snapshot(&[file]), before);
    }

    #[test]
    fn scan_parses_openclaw_wrapped_messages() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/openclaw/sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "session.jsonl",
            &[
                r#"{"type":"session","id":"abc","timestamp":"2026-02-01T16:00:00.000Z","cwd":"/home/user/project","version":"0.1.0"}"#,
                r#"{"type":"message","id":"m1","parentId":"abc","timestamp":"2026-02-01T16:00:00.828Z","message":{"role":"user","content":[{"type":"text","text":"Hello OpenClaw"}],"timestamp":1769961600827}}"#,
                r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-02-01T16:00:06.672Z","message":{"role":"assistant","content":[{"type":"text","text":"Hi there!"},{"type":"toolCall","id":"tc1","name":"exec","arguments":{}}],"api":"anthropic-messages","provider":"anthropic","model":"claude-opus-4-5"}}"#,
            ],
        );

        let connector = OpenClawConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "openclaw");
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].title, Some("Hello OpenClaw".to_string()));
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert!(convs[0].messages[1].content.contains("Hi there!"));
        assert!(convs[0].messages[1].content.contains("[tool: exec]"));
        assert_eq!(
            convs[0].messages[1].author,
            Some("claude-opus-4-5".to_string())
        );
        assert!(convs[0].workspace.is_some());
        assert!(convs[0].started_at.is_some());
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_skips_non_message_types() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/openclaw/sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "session2.jsonl",
            &[
                r#"{"type":"session","id":"s1","timestamp":"2026-02-01T16:00:00.000Z","cwd":"/"}"#,
                r#"{"type":"model_change","model":"gpt-5"}"#,
                r#"{"type":"thinking_level_change","level":"high"}"#,
                r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:01.000Z","message":{"role":"user","content":"Only message"}}"#,
                r#"{"type":"custom","data":"something"}"#,
            ],
        );

        let connector = OpenClawConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Only message");
    }

    #[test]
    fn scan_handles_empty_and_invalid_lines() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/openclaw/sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "bad.jsonl",
            &[
                "",
                "not-json",
                r#"{"type":"message","id":"m1","timestamp":"2026-02-01T16:00:00.000Z","message":{"role":"user","content":"Valid"}}"#,
                r#"{"type":"message","id":"m2","message":{"role":"assistant","content":""}}"#,
            ],
        );

        let connector = OpenClawConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        // Only the valid non-empty message should appear
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "Valid");
    }

    #[test]
    fn scan_skips_invalid_utf8_records_and_keeps_later_messages() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/openclaw/sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("session.jsonl"),
            b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"Before\"}}\n\xff\xfe\n{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"After\"}}\n",
        )
        .unwrap();

        let convs = OpenClawConnector::new()
            .scan(&ScanContext::local_default(sessions, None))
            .unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Before");
        assert_eq!(convs[0].messages[1].content, "After");
        assert_eq!(convs[0].messages[1].idx, 1);
    }

    #[test]
    fn find_dirs_empty_root() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(&agents_root).unwrap();
        tracing::debug!("Scanning agents root: {}", agents_root.display());
        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        assert!(dirs.is_empty());
    }

    #[test]
    fn find_dirs_no_sessions_subdir() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(agents_root.join("alice")).unwrap();
        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        assert!(dirs.is_empty());
    }

    #[test]
    fn find_dirs_one_agent() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        let alice = agents_root.join("alice").join("sessions");
        fs::create_dir_all(&alice).unwrap();

        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        assert_eq!(dirs, vec![alice]);
    }

    #[test]
    fn find_dirs_multiple_agents_sorted() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(agents_root.join("charlie").join("sessions")).unwrap();
        fs::create_dir_all(agents_root.join("alice").join("sessions")).unwrap();
        fs::create_dir_all(agents_root.join("bob").join("sessions")).unwrap();

        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        let discovered: Vec<String> = dirs
            .iter()
            .filter_map(|p| {
                p.parent()
                    .and_then(|pp| pp.file_name())
                    .and_then(|n| n.to_str())
                    .map(String::from)
            })
            .collect();
        assert_eq!(
            discovered,
            vec![
                "alice".to_string(),
                "bob".to_string(),
                "charlie".to_string()
            ]
        );
    }

    #[test]
    fn find_dirs_max_depth_ignores_deep_nesting() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(agents_root.join("alice").join("sessions")).unwrap();
        fs::create_dir_all(
            agents_root
                .join("nested")
                .join("too")
                .join("deep")
                .join("sessions"),
        )
        .unwrap();

        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].to_string_lossy().contains(&format!(
            "{}alice{}",
            std::path::MAIN_SEPARATOR,
            std::path::MAIN_SEPARATOR
        )));
    }

    #[test]
    fn session_files_are_sorted_for_deterministic_scan_order() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_session(
            &sessions,
            "z-last.jsonl",
            &[r#"{"type":"message","message":{"role":"user","content":"z"}}"#],
        );
        write_session(
            &sessions,
            "a-first.jsonl",
            &[r#"{"type":"message","message":{"role":"user","content":"a"}}"#],
        );

        let files = OpenClawConnector::session_files(&sessions, false);
        let file_names: Vec<String> = files
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .collect();

        assert_eq!(
            file_names,
            vec!["a-first.jsonl".to_string(), "z-last.jsonl".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn find_dirs_symlink_skipped() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        let real_agent = tmp.path().join("real_alice");
        fs::create_dir_all(real_agent.join("sessions")).unwrap();
        fs::create_dir_all(&agents_root).unwrap();
        symlink(&real_agent, agents_root.join("alice_link")).unwrap();

        let dirs = OpenClawConnector::find_agent_session_dirs_at(&agents_root);
        assert!(dirs.is_empty());
    }

    #[test]
    fn detect_reports_agent_names() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(agents_root.join("alice").join("sessions")).unwrap();
        fs::create_dir_all(agents_root.join("bob").join("sessions")).unwrap();

        let detection = OpenClawConnector::detect_from_agents_root(&agents_root);
        assert!(detection.detected);
        assert_eq!(detection.root_paths.len(), 2);
        let joined = detection.evidence.join(" | ");
        assert!(joined.contains("discovered 2 agent session dirs"));
        assert!(joined.contains("alice"));
        assert!(joined.contains("bob"));
    }

    #[test]
    fn detect_zero_agents() {
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        fs::create_dir_all(&agents_root).unwrap();

        let detection = OpenClawConnector::detect_from_agents_root(&agents_root);
        assert!(detection.detected);
        assert!(detection.root_paths.is_empty());
        assert!(
            detection
                .evidence
                .iter()
                .any(|line| line.contains("discovered 0 agent session dirs"))
        );
    }

    #[test]
    fn scan_multiple_agents() {
        let tmp = TempDir::new().unwrap();
        let alice_sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        let bob_sessions = tmp.path().join(".openclaw/agents/bob/sessions");
        fs::create_dir_all(&alice_sessions).unwrap();
        fs::create_dir_all(&bob_sessions).unwrap();
        write_minimal_openclaw_session(&alice_sessions, "alice.jsonl", "/tmp/alice", "hello alice");
        write_minimal_openclaw_session(&bob_sessions, "bob.jsonl", "/tmp/bob", "hello bob");

        let connector = OpenClawConnector::new();
        let ctx = ctx_with_root(tmp.path());
        let mut convs = connector.scan(&ctx).unwrap();
        convs.sort_by(|a, b| a.agent_slug.cmp(&b.agent_slug));

        assert_eq!(convs.len(), 2);
        assert_eq!(convs[0].agent_slug, "openclaw/alice");
        assert_eq!(convs[1].agent_slug, "openclaw/bob");
    }

    #[test]
    fn scan_agent_identity_preserved() {
        let tmp = TempDir::new().unwrap();
        let alice_sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&alice_sessions).unwrap();
        write_minimal_openclaw_session(&alice_sessions, "s1.jsonl", "/tmp/alice", "from alice");

        let connector = OpenClawConnector::new();
        let ctx = ctx_with_root(tmp.path());
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "openclaw/alice");
        assert_eq!(convs[0].external_id.as_deref(), Some("alice/s1"));
    }

    #[test]
    fn scan_agent_metadata_present() {
        let tmp = TempDir::new().unwrap();
        let alice_sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&alice_sessions).unwrap();
        write_minimal_openclaw_session(
            &alice_sessions,
            "meta.jsonl",
            "/tmp/alice",
            "metadata check",
        );

        let connector = OpenClawConnector::new();
        let ctx = ctx_with_root(tmp.path());
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0]
                .metadata
                .get("agent_directory")
                .and_then(|v| v.as_str()),
            Some("alice")
        );
    }

    #[test]
    fn scan_mixed_valid_invalid_across_agents() {
        let tmp = TempDir::new().unwrap();
        let alice_sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        let bob_sessions = tmp.path().join(".openclaw/agents/bob/sessions");
        fs::create_dir_all(&alice_sessions).unwrap();
        fs::create_dir_all(&bob_sessions).unwrap();
        write_session(
            &alice_sessions,
            "bad.jsonl",
            &["not-json", "still-not-json"],
        );
        write_minimal_openclaw_session(&bob_sessions, "good.jsonl", "/tmp/bob", "valid from bob");

        let connector = OpenClawConnector::new();
        let ctx = ctx_with_root(tmp.path());
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "openclaw/bob");
    }

    #[test]
    fn scan_single_agent_unchanged_slug() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/openclaw/sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_minimal_openclaw_session(&sessions, "single.jsonl", "/tmp/openclaw", "legacy mode");

        let connector = OpenClawConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "openclaw");
        assert_eq!(convs[0].external_id.as_deref(), Some("single"));
        assert_eq!(
            convs[0]
                .metadata
                .get("agent_directory")
                .and_then(|v| v.as_str()),
            Some("openclaw")
        );
    }

    #[test]
    fn scan_with_explicit_agent_root_path() {
        let tmp = TempDir::new().unwrap();
        let agent_root = tmp.path().join(".openclaw/agents/alice");
        let sessions = agent_root.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_minimal_openclaw_session(&sessions, "root.jsonl", "/tmp/alice", "explicit root");

        let connector = OpenClawConnector::new();
        let ctx = ScanContext::with_roots(
            tmp.path().to_path_buf(),
            vec![super::super::ScanRoot::local(agent_root)],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "openclaw/alice");
    }

    #[test]
    fn explicit_jsonl_file_keeps_its_scope_and_identity() {
        for (agent, slug, external_id) in [
            ("openclaw", "openclaw", "selected"),
            ("alice", "openclaw/alice", "alice/selected"),
        ] {
            let tmp = TempDir::new().unwrap();
            let sessions = tmp
                .path()
                .join(".openclaw/agents")
                .join(agent)
                .join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            let selected =
                write_minimal_openclaw_session(&sessions, "selected.jsonl", "/project", "selected");
            let sibling =
                write_minimal_openclaw_session(&sessions, "sibling.jsonl", "/other", "unselected");
            let before: Vec<_> = [&selected, &sibling]
                .into_iter()
                .map(|path| {
                    (
                        path.clone(),
                        fs::read(path).unwrap(),
                        fs::metadata(path).unwrap().modified().unwrap(),
                    )
                })
                .collect();
            let root = ScanRoot::remote(
                selected.clone(),
                crate::types::Origin::remote("laptop"),
                Some(crate::types::Platform::Linux),
            );
            let directory_root = root.with_path(sessions.clone());
            let ctx = ScanContext::with_roots(tmp.path().to_path_buf(), vec![root], None);
            let connector = OpenClawConnector::new();

            let discovered = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(
                discovered,
                vec![
                    DiscoveredSourceFile::new(
                        "openclaw",
                        &directory_root,
                        selected.clone(),
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata()
                ],
                "an explicit file must not discover its sibling"
            );
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1, "agent {agent}");
            assert_eq!(conversations[0].source_path, selected);
            assert_eq!(conversations[0].agent_slug, slug);
            assert_eq!(conversations[0].external_id.as_deref(), Some(external_id));
            assert_eq!(conversations[0].messages[0].content, "selected");

            let directory_ctx =
                ScanContext::with_roots(tmp.path().to_path_buf(), vec![directory_root], None);
            let directory_conversations = connector.scan(&directory_ctx).unwrap();
            assert_eq!(directory_conversations.len(), 2);
            let same_session = directory_conversations
                .iter()
                .find(|conversation| conversation.source_path == selected)
                .unwrap();
            assert_eq!(
                serde_json::to_value(&conversations[0]).unwrap(),
                serde_json::to_value(same_session).unwrap(),
                "file and directory selection must preserve conversation identity"
            );
            let default_conversations = connector
                .scan(&ScanContext::local_default(sessions, None))
                .unwrap();
            assert_eq!(
                serde_json::to_value(default_conversations).unwrap(),
                serde_json::to_value(directory_conversations).unwrap()
            );
            for (path, bytes, modified) in before {
                assert_eq!(fs::read(&path).unwrap(), bytes);
                assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
            }
        }
    }

    #[test]
    fn explicit_jsonl_selections_are_deterministic_and_deduplicated() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let first = write_minimal_openclaw_session(&sessions, "a.jsonl", "/a", "first");
        let second = write_minimal_openclaw_session(&sessions, "b.jsonl", "/b", "second");
        let sibling = write_minimal_openclaw_session(&sessions, "c.jsonl", "/c", "sibling");
        let connector = OpenClawConnector::new();

        for (roots, expected) in [
            (
                vec![second.clone(), first.clone(), second.clone()],
                vec![first.clone(), second.clone()],
            ),
            (vec![first.clone(), sessions], vec![first, second, sibling]),
        ] {
            let ctx = ScanContext::with_roots(
                tmp.path().to_path_buf(),
                roots.into_iter().map(ScanRoot::local).collect(),
                None,
            );
            let discovered: Vec<_> = connector
                .discover_source_files(&ctx)
                .unwrap()
                .into_iter()
                .map(|source| source.source_path)
                .collect();
            assert_eq!(discovered, expected);
            let scanned: Vec<_> = connector
                .scan(&ctx)
                .unwrap()
                .into_iter()
                .map(|conversation| conversation.source_path)
                .collect();
            assert_eq!(scanned, expected);
        }
    }

    #[test]
    fn explicit_non_jsonl_file_does_not_expand_to_sessions() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_minimal_openclaw_session(&sessions, "sibling.jsonl", "/other", "unselected");
        let metadata = sessions.join("sessions.json");
        fs::write(&metadata, "{}").unwrap();

        let connector = OpenClawConnector::new();
        let ctx = ctx_with_root(&metadata);
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }

    #[cfg(not(feature = "openclaw-sqlite"))]
    #[test]
    fn explicit_jsonl_file_preserves_source_lifecycle_and_rewrites() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let selected = write_minimal_openclaw_session(
            &sessions,
            "selected.jsonl",
            "/remote/project",
            "selected",
        );
        write_minimal_openclaw_session(&sessions, "sibling.jsonl", "/other", "unselected");
        let root = ScanRoot::remote(
            selected.clone(),
            crate::types::Origin::remote("laptop"),
            Some(crate::types::Platform::Linux),
        )
        .with_rewrite("/remote", "/local");
        let ctx = ScanContext::with_roots(tmp.path().to_path_buf(), vec![root], None);
        let connector = OpenClawConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 1);
        let mut admitted = Vec::new();
        let mut completed = Vec::new();
        let mut conversations = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        admitted.push(source.clone());
                        true
                    }),
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    conversations.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(admitted, discovered);
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].source, discovered[0]);
        assert_eq!(completed[0].conversations_emitted, 1);
        assert!(completed[0].required_sidecars.is_empty());
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/local/project"))
        );
        assert_eq!(
            conversations[0]
                .metadata
                .pointer("/cass/workspace_original"),
            Some(&serde_json::json!("/remote/project"))
        );
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| {
                        assert_eq!(source, &discovered[0]);
                        false
                    }),
                    on_source_complete: Some(&mut |_| {
                        panic!("a declined source must not complete")
                    }),
                },
                &mut |_| panic!("a declined source must not emit a conversation"),
            )
            .unwrap();
    }

    #[test]
    fn detect_reports_sqlite_only_agents() {
        // Detection is pure filesystem probing: an OpenClaw 2.0 agent with
        // only a per-agent SQLite store (no sessions/ dir) must be visible
        // even without the openclaw-sqlite feature.
        let tmp = TempDir::new().unwrap();
        let agents_root = tmp.path().join("agents");
        let db_dir = agents_root.join("alice").join("agent");
        fs::create_dir_all(&db_dir).unwrap();
        let db = db_dir.join("openclaw-agent.sqlite");
        fs::write(&db, b"stub").unwrap();

        let detection = OpenClawConnector::detect_from_agents_root(&agents_root);
        assert!(detection.detected);
        assert!(detection.root_paths.contains(&db));
        let joined = detection.evidence.join(" | ");
        assert!(joined.contains("discovered 0 agent session dirs"));
        assert!(joined.contains("discovered 1 agent sqlite stores"));
        assert!(joined.contains("alice"));
    }

    struct FailingReader {
        prefix: std::io::Cursor<Vec<u8>>,
        kind: std::io::ErrorKind,
        attempts: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            unreachable!("the transcript reader uses BufRead directly")
        }
    }

    impl std::io::BufRead for FailingReader {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if usize::try_from(self.prefix.position()).unwrap() < self.prefix.get_ref().len() {
                return self.prefix.fill_buf();
            }
            self.attempts.set(self.attempts.get() + 1);
            Err(std::io::Error::new(
                self.kind,
                "injected transcript read failure",
            ))
        }

        fn consume(&mut self, amount: usize) {
            self.prefix.consume(amount);
        }
    }

    #[test]
    fn reader_failure_discards_complete_prefix_without_retrying() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".openclaw/agents/alice/sessions");
        let file = sessions.join("failing.jsonl");
        let prefix = concat!(
            "{\"type\":\"session\",\"cwd\":\"/tmp/alice\"}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":\"complete prefix\"}}\n",
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":\"partial",
        );
        let healthy = OpenClawConnector::parse_session_reader(
            &sessions,
            &file,
            "alice",
            "openclaw/alice",
            std::io::Cursor::new(prefix),
        )
        .expect("clean EOF succeeds")
        .expect("a clean EOF retains the complete record and ignores malformed JSON");
        assert_eq!(healthy.messages[0].content, "complete prefix");

        for kind in [
            std::io::ErrorKind::Other,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::Interrupted,
        ] {
            let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
            let result = OpenClawConnector::parse_session_reader(
                &sessions,
                &file,
                "alice",
                "openclaw/alice",
                FailingReader {
                    prefix: std::io::Cursor::new(prefix.as_bytes().to_vec()),
                    kind,
                    attempts: std::rc::Rc::clone(&attempts),
                },
            );
            assert!(
                result.is_err(),
                "{kind:?} must discard accumulated messages with an I/O error"
            );
            assert_eq!(attempts.get(), 1, "the failed read must not be retried");
        }
    }

    #[cfg(feature = "openclaw-sqlite")]
    mod sqlite_variant {
        use super::*;
        use crate::connectors::sqlite_sync::{Connection, ConnectionExt};
        use frankensqlite::params;

        fn create_agent_db(agent_dir: &Path) -> PathBuf {
            let db_dir = agent_dir.join("agent");
            fs::create_dir_all(&db_dir).unwrap();
            let db_path = db_dir.join("openclaw-agent.sqlite");
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
            conn.execute(
                "CREATE TABLE transcript_events (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    event_json TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    PRIMARY KEY (session_id, seq)
                )",
            )
            .unwrap();
            drop(conn);
            db_path
        }

        fn insert_event(
            db_path: &Path,
            session_id: &str,
            seq: i64,
            event_json: &str,
            created_at: i64,
        ) {
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
            conn.execute_compat(
                "INSERT INTO transcript_events (session_id, seq, event_json, created_at) \
                 VALUES (?, ?, ?, ?)",
                params![session_id, seq, event_json, created_at],
            )
            .unwrap();
        }

        fn seed_session(db_path: &Path, session_id: &str) {
            insert_event(
                db_path,
                session_id,
                1,
                &format!(r#"{{"type":"session","id":"{session_id}","cwd":"/tmp/alice"}}"#),
                1_700_000_000_000,
            );
            insert_event(
                db_path,
                session_id,
                2,
                r#"{"type":"message","id":"m1","message":{"role":"user","content":[{"type":"text","text":"Hello from sqlite"}]}}"#,
                1_700_000_001_000,
            );
            insert_event(
                db_path,
                session_id,
                3,
                r#"{"type":"message","id":"m2","message":{"role":"assistant","content":[{"type":"text","text":"Hi!"},{"type":"toolCall","id":"tc1","name":"exec","arguments":{}}],"model":"claude-opus-4-5"}}"#,
                1_700_000_002_000,
            );
        }

        fn database_bundle_paths(database: &Path) -> Vec<PathBuf> {
            ["", "-wal", "-shm"]
                .into_iter()
                .map(|suffix| {
                    let mut name = database.as_os_str().to_os_string();
                    name.push(suffix);
                    PathBuf::from(name)
                })
                .collect()
        }

        #[test]
        fn mirrored_native_agents_roots_preserve_scope_and_provenance() {
            for (source, relative_agents) in MIRROR_AGENT_LAYOUTS {
                let temp = TempDir::new().unwrap();
                let container = temp.path().join("opaque_selected");
                let agent_dir = container.join(relative_agents).join("alice");
                let db = create_agent_db(&agent_dir);
                seed_session(&db, "shared");
                let decoy = container.join("openclaw-agent.sqlite");
                fs::write(&decoy, b"unselected native sibling").unwrap();
                let mut paths = database_bundle_paths(&db);
                paths.push(decoy);
                let before = source_snapshot(&paths);
                let root = mirrored_test_root(&container, source);
                let ctx = ScanContext::with_roots(
                    temp.path().join("state"),
                    vec![root.clone(), root.clone()],
                    None,
                );
                let roots = OpenClawConnector::sqlite_source_roots(&ctx);
                assert_eq!(roots.len(), 1, "{source} -> {relative_agents}");
                assert_eq!(roots[0].path, db);
                assert_eq!(roots[0].origin, root.origin);
                assert_eq!(roots[0].platform, root.platform);
                assert!(roots[0].mirrored_source_path.is_none());
                assert_eq!(
                    roots[0].rewrite_workspace("/work/project", Some("openclaw/alice")),
                    "/local/work/project"
                );
                let connector = OpenClawConnector::new();
                let discovered = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(
                    discovered.len(),
                    database_bundle_paths(&db)
                        .iter()
                        .filter(|path| path.is_file())
                        .count()
                );
                assert_eq!(discovered[0].source_path, db);
                assert_eq!(discovered[0].role, DiscoveredSourceRole::SqliteDatabase);
                assert_eq!(discovered[0].origin, root.origin);
                assert_eq!(discovered[0].platform, root.platform);
                let conversations = connector.scan(&ctx).unwrap();
                assert_eq!(conversations.len(), 1);
                assert_eq!(conversations[0].source_path, db);
                assert_eq!(conversations[0].agent_slug, "openclaw/alice");
                assert_eq!(
                    conversations[0].external_id.as_deref(),
                    Some("alice/shared")
                );
                assert_eq!(conversations[0].messages.len(), 2);
                assert_eq!(conversations[0].metadata["storage"], "sqlite");
                assert_eq!(
                    serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
                    serde_json::to_value(&conversations).unwrap()
                );
                crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
                assert_eq!(source_snapshot(&paths), before);
            }
        }

        #[test]
        fn native_migration_suppression_stays_with_its_physical_agent_directory() {
            for recognized_schema in [true, false] {
                let temp = TempDir::new().unwrap();
                let first = temp.path().join("opaque_a");
                let second = temp.path().join("opaque_b");
                let first_agent = first.join("agents/alice");
                let first_sessions = first_agent.join("sessions");
                let second_sessions = second.join("agents/alice/sessions");
                fs::create_dir_all(&first_sessions).unwrap();
                fs::create_dir_all(&second_sessions).unwrap();
                let duplicate = write_minimal_openclaw_session(
                    &first_sessions,
                    "shared.jsonl",
                    "/work",
                    "same-directory migration leftover",
                );
                let unique = write_minimal_openclaw_session(
                    &first_sessions,
                    "legacy-only.jsonl",
                    "/work",
                    "unmatched first-mirror history",
                );
                let other = write_minimal_openclaw_session(
                    &second_sessions,
                    "shared.jsonl",
                    "/work",
                    "same ID in another physical mirror",
                );
                let db = create_agent_db(&first_agent);
                seed_session(&db, "shared");
                if !recognized_schema {
                    let writer = Connection::open(db.to_string_lossy().as_ref()).unwrap();
                    writer
                        .execute("ALTER TABLE transcript_events RENAME TO unrelated_events")
                        .unwrap();
                    drop(writer);
                }
                let mut paths = database_bundle_paths(&db);
                paths.extend([duplicate.clone(), unique.clone(), other.clone()]);
                let before = source_snapshot(&paths);
                let root_a = mirrored_test_root(&first, "~/.openclaw/agents");
                let mut root_b = mirrored_test_root(&second, "~/.openclaw/agents");
                root_b.origin = crate::types::Origin::remote_with_host("other", "user@other");
                let ctx = ScanContext::with_roots(
                    temp.path().join("state"),
                    vec![root_b.clone(), root_a.clone(), root_a],
                    None,
                );
                let connector = OpenClawConnector::new();
                let discovered = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(
                    discovered.len(),
                    3 + database_bundle_paths(&db)
                        .iter()
                        .filter(|path| path.is_file())
                        .count(),
                    "declare native and legacy source bytes"
                );
                let second_source = discovered
                    .iter()
                    .find(|source| source.source_path == other)
                    .unwrap();
                assert_eq!(second_source.origin, root_b.origin);
                let conversations = connector.scan(&ctx).unwrap();
                assert_eq!(conversations.len(), 3);
                let mut actual: Vec<_> = conversations
                    .iter()
                    .map(|conversation| conversation.source_path.clone())
                    .collect();
                actual.sort();
                let authoritative = if recognized_schema {
                    db.clone()
                } else {
                    duplicate.clone()
                };
                let mut expected = vec![authoritative, unique, other.clone()];
                expected.sort();
                assert_eq!(actual, expected);
                assert_eq!(
                    conversations
                        .iter()
                        .filter(|conversation| {
                            conversation.external_id.as_deref() == Some("alice/shared")
                        })
                        .count(),
                    2,
                    "equal external IDs in different physical mirrors are separate history"
                );
                let other_conversation = conversations
                    .iter()
                    .find(|conversation| conversation.source_path == other)
                    .unwrap();
                assert_eq!(
                    other_conversation.messages[0].content,
                    "same ID in another physical mirror"
                );
                assert_eq!(
                    serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
                    serde_json::to_value(&conversations).unwrap()
                );
                assert_eq!(source_snapshot(&paths), before);
            }
        }

        #[test]
        fn per_agent_contents_mirrors_preserve_native_agent_identity() {
            for (source, relative_db) in [
                ("~/.openclaw/agents/alice/", "agent/openclaw-agent.sqlite"),
                ("~/.openclaw/agents/alice/agent/", "openclaw-agent.sqlite"),
            ] {
                let temp = TempDir::new().unwrap();
                let container = temp.path().join("opaque_contents");
                let db = container.join(relative_db);
                fs::create_dir_all(db.parent().unwrap()).unwrap();
                let writer = Connection::open(db.to_string_lossy().as_ref()).unwrap();
                writer
                    .execute(
                        "CREATE TABLE transcript_events (
                            session_id TEXT NOT NULL,
                            seq INTEGER NOT NULL,
                            event_json TEXT NOT NULL,
                            created_at INTEGER NOT NULL,
                            PRIMARY KEY (session_id, seq)
                        )",
                    )
                    .unwrap();
                drop(writer);
                seed_session(&db, "structural");
                let root = mirrored_test_root(&container, source);
                let connector = OpenClawConnector::new();
                let paths = database_bundle_paths(&db);
                let before = source_snapshot(&paths);
                let ctx = ScanContext::with_roots(temp.path().join("state"), vec![root], None);
                let discovered = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(
                    discovered.len(),
                    database_bundle_paths(&db)
                        .iter()
                        .filter(|path| path.is_file())
                        .count()
                );
                assert_eq!(discovered[0].source_path, db);
                let conversations = connector.scan(&ctx).unwrap();
                assert_eq!(conversations.len(), 1);
                assert_eq!(conversations[0].agent_slug, "openclaw/alice");
                assert_eq!(
                    conversations[0].external_id.as_deref(),
                    Some("alice/structural")
                );
                assert_eq!(conversations[0].source_path, db);
                assert_eq!(source_snapshot(&paths), before);
            }
        }

        #[test]
        fn scan_discovers_openclaw2_sqlite_transcripts_without_jsonl() {
            let tmp = TempDir::new().unwrap();
            let agent_dir = tmp.path().join(".openclaw/agents/alice");
            let db = create_agent_db(&agent_dir);
            seed_session(&db, "sess-1");

            let connector = OpenClawConnector::new();
            let ctx = ctx_with_root(tmp.path());
            let convs = connector.scan(&ctx).unwrap();

            assert_eq!(convs.len(), 1);
            let conv = &convs[0];
            assert_eq!(conv.agent_slug, "openclaw/alice");
            assert_eq!(conv.external_id.as_deref(), Some("alice/sess-1"));
            assert_eq!(conv.source_path, db);
            assert_eq!(conv.messages.len(), 2);
            assert_eq!(conv.messages[0].role, "user");
            assert_eq!(conv.title, Some("Hello from sqlite".to_string()));
            assert!(conv.messages[1].content.contains("Hi!"));
            assert!(conv.messages[1].content.contains("[tool: exec]"));
            assert_eq!(conv.messages[1].author, Some("claude-opus-4-5".to_string()));
            // The events carry no timestamps of their own, so the SQLite
            // created_at column must back-fill message/session times.
            assert_eq!(conv.messages[0].created_at, Some(1_700_000_001_000));
            assert_eq!(conv.started_at, Some(1_700_000_000_000));
            assert_eq!(conv.ended_at, Some(1_700_000_002_000));
            assert_eq!(conv.workspace.as_deref(), Some(Path::new("/tmp/alice")));
            assert_eq!(
                conv.metadata.get("storage").and_then(|v| v.as_str()),
                Some("sqlite")
            );
            assert_eq!(
                conv.metadata
                    .get("last_event_seq")
                    .and_then(serde_json::Value::as_i64),
                Some(3)
            );
            crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
        }

        #[test]
        fn sqlite_sessions_not_double_indexed_from_leftover_jsonl() {
            let tmp = TempDir::new().unwrap();
            let agent_dir = tmp.path().join(".openclaw/agents/alice");
            let sessions = agent_dir.join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            // sess-1 exists in BOTH stores (partially migrated tree); sess-2
            // only as legacy JSONL.
            write_minimal_openclaw_session(&sessions, "sess-1.jsonl", "/tmp/alice", "legacy copy");
            write_minimal_openclaw_session(&sessions, "sess-2.jsonl", "/tmp/alice", "jsonl only");
            let db = create_agent_db(&agent_dir);
            seed_session(&db, "sess-1");

            let connector = OpenClawConnector::new();
            let ctx = ctx_with_root(tmp.path());
            let mut convs = connector.scan(&ctx).unwrap();
            convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));

            assert_eq!(convs.len(), 2);
            assert_eq!(convs[0].external_id.as_deref(), Some("alice/sess-1"));
            // The overlapping session comes from the SQLite store, not JSONL.
            assert_eq!(
                convs[0].metadata.get("storage").and_then(|v| v.as_str()),
                Some("sqlite")
            );
            assert_eq!(convs[0].title, Some("Hello from sqlite".to_string()));
            assert_eq!(convs[1].external_id.as_deref(), Some("alice/sess-2"));
            assert_eq!(convs[1].title, Some("jsonl only".to_string()));
        }

        #[test]
        fn incremental_scan_reconciles_changed_sqlite_stores_with_historical_activity() {
            let tmp = TempDir::new().unwrap();
            let agent_dir = tmp.path().join(".openclaw/agents/alice");
            let db = create_agent_db(&agent_dir);
            seed_session(&db, "sess-1");
            seed_session(&db, "older-history");

            let cutoff = 1_750_000_000_000_u64;
            let set_modified = |millis| {
                for path in database_bundle_paths(&db)
                    .iter()
                    .filter(|path| path.is_file())
                {
                    fs::File::options()
                        .write(true)
                        .open(path)
                        .unwrap()
                        .set_modified(
                            std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis),
                        )
                        .unwrap();
                }
            };
            let snapshot = || {
                (
                    fs::read(&db).unwrap(),
                    fs::metadata(&db).unwrap().modified().unwrap(),
                )
            };
            set_modified(cutoff - 10_000);
            let connector = OpenClawConnector::new();
            let ctx = ScanContext::with_roots(
                tmp.path().to_path_buf(),
                vec![crate::connectors::ScanRoot::local(tmp.path().to_path_buf())],
                Some(i64::try_from(cutoff).unwrap()),
            );
            let unchanged = snapshot();
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
            assert_eq!(snapshot(), unchanged, "unchanged stores remain untouched");

            insert_event(
                &db,
                "sess-1",
                4,
                r#"{"type":"message","id":"m3","message":{"role":"user","content":[{"type":"text","text":"newly committed historical follow-up"}]}}"#,
                1_700_000_003_000,
            );
            set_modified(cutoff + 10_000);

            let changed = snapshot();
            let sources = connector.discover_source_files(&ctx).unwrap();
            assert_eq!(
                sources.len(),
                database_bundle_paths(&db)
                    .iter()
                    .filter(|path| path.is_file())
                    .count()
            );
            assert_eq!(sources[0].source_path, db);
            let convs = connector.scan(&ctx).unwrap();
            assert_eq!(
                convs.len(),
                2,
                "every session in the changed store survives"
            );
            let appended = convs
                .iter()
                .find(|conv| conv.external_id.as_deref() == Some("alice/sess-1"))
                .unwrap();
            assert_eq!(appended.messages.len(), 3);
            assert_eq!(appended.messages[0].content, "Hello from sqlite");
            assert_eq!(
                appended.messages[2].content,
                "newly committed historical follow-up"
            );
            assert_eq!(appended.ended_at, Some(1_700_000_003_000));
            let older = convs
                .iter()
                .find(|conv| conv.external_id.as_deref() == Some("alice/older-history"))
                .unwrap();
            assert_eq!(older.messages.len(), 2);
            assert!(convs.iter().all(|conv| {
                conv.source_path == db
                    && conv.metadata["last_event_at"].as_i64().unwrap()
                        < i64::try_from(cutoff).unwrap()
            }));
            assert_eq!(
                serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
                serde_json::to_value(&convs).unwrap(),
                "repeated scans preserve deterministic complete history"
            );
            assert_eq!(snapshot(), changed, "reading must not mutate the provider");
        }

        /// Current `OpenClaw` schema: `event_json` is nullable and large
        /// events live in `event_zstd` with their decoded UTF-8 length.
        fn create_compressed_agent_db(agent_dir: &Path) -> PathBuf {
            let db_dir = agent_dir.join("agent");
            fs::create_dir_all(&db_dir).unwrap();
            let db_path = db_dir.join("openclaw-agent.sqlite");
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
            conn.execute(
                "CREATE TABLE transcript_events (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    event_json TEXT,
                    created_at INTEGER NOT NULL,
                    event_zstd BLOB,
                    event_utf8_bytes INTEGER,
                    navigation_json TEXT,
                    PRIMARY KEY (session_id, seq)
                )",
            )
            .unwrap();
            drop(conn);
            db_path
        }

        fn insert_compressed_event(
            db_path: &Path,
            session_id: &str,
            seq: i64,
            frame: &[u8],
            utf8_bytes: i64,
            created_at: i64,
        ) {
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
            conn.execute_compat(
                "INSERT INTO transcript_events \
                 (session_id, seq, event_json, created_at, event_zstd, event_utf8_bytes) \
                 VALUES (?, ?, NULL, ?, ?, ?)",
                params![session_id, seq, created_at, frame.to_vec(), utf8_bytes],
            )
            .unwrap();
        }

        fn compress(json: &str) -> (Vec<u8>, i64) {
            let frame = zstd::bulk::compress(json.as_bytes(), 1).unwrap();
            (frame, i64::try_from(json.len()).unwrap())
        }

        /// The frame from the GH #25 reproduction, produced by an encoder
        /// other than the `zstd` crate: the 106-byte event whose user text is
        /// `compressedfixturemessage`.
        const ISSUE_25_FRAME: &[u8] = &[
            0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x6a, 0x7d, 0x02, 0x00, 0x62, 0x44, 0x0f, 0x16, 0xa0,
            0xb5, 0x39, 0x04, 0x9f, 0x23, 0x89, 0xc0, 0xd2, 0xee, 0x1d, 0xcd, 0x12, 0x65, 0xf3,
            0xff, 0xf2, 0x59, 0xe3, 0xff, 0x1b, 0x02, 0xad, 0x09, 0xcd, 0xa8, 0xbe, 0x8e, 0x82,
            0x70, 0xa6, 0x31, 0x19, 0x54, 0x7a, 0xa4, 0x5f, 0x7e, 0x70, 0xfd, 0xf1, 0x0f, 0x2a,
            0x25, 0x45, 0xa7, 0x02, 0x20, 0x2c, 0x3b, 0x52, 0x1b, 0x43, 0xa6, 0x4d, 0xaf, 0x4e,
            0x81, 0x97, 0x05, 0x05, 0x00, 0x9d, 0x40, 0x82, 0xca, 0x80, 0xb3, 0x2a, 0xf0, 0x33,
            0x40, 0x2d, 0x8a, 0x1d,
        ];

        fn user_event(text: &str) -> String {
            format!(
                r#"{{"type":"message","message":{{"role":"user","content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        }

        #[test]
        fn compressed_event_does_not_hide_the_rest_of_the_store() {
            // GH #25: one `event_json = NULL` row used to abort the query
            // with a type mismatch and drop every session in the database.
            let tmp = TempDir::new().unwrap();
            let agent_dir = tmp.path().join(".openclaw/agents/main");
            let db = create_compressed_agent_db(&agent_dir);
            insert_event(
                &db,
                "fixture",
                1,
                &user_event("plainfixturemessage"),
                1_700_000_000_000,
            );
            insert_compressed_event(&db, "fixture", 2, ISSUE_25_FRAME, 106, 1_700_000_001_000);
            let (frame, len) = compress(&user_event("cratecompressedmessage"));
            insert_compressed_event(&db, "fixture", 3, &frame, len, 1_700_000_002_000);
            // A second session must survive too.
            insert_event(
                &db,
                "other",
                1,
                &user_event("othersession"),
                1_700_000_003_000,
            );

            let before = fs::read(&db).unwrap();
            let connector = OpenClawConnector::new();
            let ctx = ctx_with_root(tmp.path());
            let mut convs = connector.scan(&ctx).unwrap();
            convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));
            assert_eq!(
                fs::read(&db).unwrap(),
                before,
                "the source store must stay untouched"
            );

            assert_eq!(convs.len(), 2);
            let texts: Vec<&str> = convs[0]
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect();
            assert_eq!(convs[0].external_id.as_deref(), Some("main/fixture"));
            assert_eq!(
                texts,
                [
                    "plainfixturemessage",
                    "compressedfixturemessage",
                    "cratecompressedmessage"
                ]
            );
            assert_eq!(convs[0].messages[1].created_at, Some(1_700_000_001_000));
            assert_eq!(
                convs[0]
                    .metadata
                    .get("last_event_seq")
                    .and_then(serde_json::Value::as_i64),
                Some(3)
            );
            assert_eq!(convs[1].messages[0].content, "othersession");
        }

        #[test]
        fn undecodable_compressed_rows_are_skipped_individually() {
            let tmp = TempDir::new().unwrap();
            let agent_dir = tmp.path().join(".openclaw/agents/main");
            let db = create_compressed_agent_db(&agent_dir);
            let (good, good_len) = compress(&user_event("survivor"));
            let (other, other_len) = compress(&user_event("x"));
            insert_event(&db, "s", 1, &user_event("first"), 1_700_000_000_000);
            // Recorded length too short: the capped buffer cannot hold the frame.
            insert_compressed_event(&db, "s", 2, &other, other_len - 1, 1_700_000_000_001);
            // Recorded length too long: decodes to fewer bytes than recorded.
            insert_compressed_event(&db, "s", 3, &other, other_len + 1, 1_700_000_000_002);
            // Not a Zstandard frame at all.
            insert_compressed_event(&db, "s", 4, b"not zstd", 8, 1_700_000_000_003);
            // Recorded length beyond OpenClaw's 4 MiB ceiling.
            insert_compressed_event(&db, "s", 5, &other, 5 * 1024 * 1024, 1_700_000_000_004);
            // Well-formed frame whose payload is not UTF-8.
            let bad_utf8 = zstd::bulk::compress(&[0xff, 0xfe, 0xfd], 1).unwrap();
            insert_compressed_event(&db, "s", 6, &bad_utf8, 3, 1_700_000_000_005);
            {
                let conn = Connection::open(db.to_string_lossy().as_ref()).unwrap();
                // No payload in any column.
                conn.execute(
                    "INSERT INTO transcript_events (session_id, seq, event_json, created_at) \
                     VALUES ('s', 7, NULL, 1700000000006)",
                )
                .unwrap();
                // Frame present but its recorded length missing.
                conn.execute_compat(
                    "INSERT INTO transcript_events \
                     (session_id, seq, event_json, created_at, event_zstd, event_utf8_bytes) \
                     VALUES ('s', 8, NULL, 1700000000007, ?, NULL)",
                    params![good.clone()],
                )
                .unwrap();
            }
            insert_compressed_event(&db, "s", 9, &good, good_len, 1_700_000_000_008);

            let convs = OpenClawConnector::new()
                .scan(&ctx_with_root(tmp.path()))
                .unwrap();
            assert_eq!(convs.len(), 1);
            let texts: Vec<&str> = convs[0]
                .messages
                .iter()
                .map(|m| m.content.as_str())
                .collect();
            assert_eq!(texts, ["first", "survivor"]);
            assert_eq!(
                convs[0]
                    .metadata
                    .get("last_event_seq")
                    .and_then(serde_json::Value::as_i64),
                Some(9)
            );
        }

        #[test]
        fn payload_decoder_enforces_openclaw_bounds() {
            use super::super::sqlite_store::{
                MAX_COMPRESSED_EVENT_BYTES, PayloadError, event_json_text,
            };
            use frankensqlite::SqliteValue;

            #[allow(clippy::needless_pass_by_value)] // keeps the call sites terse
            fn dec(
                json: Option<SqliteValue>,
                zstd: Option<SqliteValue>,
                bytes: Option<SqliteValue>,
            ) -> Result<String, PayloadError> {
                event_json_text(json.as_ref(), zstd.as_ref(), bytes.as_ref())
            }

            let blob = |b: &[u8]| Some(SqliteValue::Blob(b.to_vec().into()));
            let int = |n: i64| Some(SqliteValue::Integer(n));
            let json = user_event("bounded");
            let (frame, len) = compress(&json);

            // Identity text wins even when a frame is also present.
            assert_eq!(
                dec(Some(SqliteValue::Text("{}".into())), blob(&frame), int(len)),
                Ok("{}".to_string())
            );
            assert_eq!(dec(None, blob(&frame), int(len)), Ok(json.clone()));
            assert_eq!(dec(None, None, None), Err(PayloadError::Missing));
            assert_eq!(
                dec(Some(SqliteValue::Integer(1)), None, None),
                Err(PayloadError::IdentityNotText)
            );
            assert_eq!(
                dec(None, blob(&[]), int(len)),
                Err(PayloadError::InvalidBounds)
            );
            assert_eq!(
                dec(None, blob(&frame), int(0)),
                Err(PayloadError::InvalidBounds)
            );
            assert_eq!(
                dec(None, blob(&frame), int(-1)),
                Err(PayloadError::InvalidBounds)
            );
            assert_eq!(
                dec(None, Some(SqliteValue::Text("x".into())), int(len)),
                Err(PayloadError::InvalidBounds)
            );
            let oversized_frame = vec![0_u8; MAX_COMPRESSED_EVENT_BYTES + 1];
            assert_eq!(
                dec(None, blob(&oversized_frame), int(len)),
                Err(PayloadError::InvalidBounds)
            );
            // A frame that expands past the recorded length fails inside the
            // capped buffer instead of allocating its real size.
            let bomb = zstd::bulk::compress(&vec![b'a'; MAX_COMPRESSED_EVENT_BYTES], 1).unwrap();
            assert_eq!(
                dec(None, blob(&bomb), int(16)),
                Err(PayloadError::Decompress)
            );
            assert_eq!(
                dec(None, blob(&frame), int(len + 5)),
                Err(PayloadError::LengthMismatch {
                    recorded: usize::try_from(len + 5).unwrap(),
                    decoded: usize::try_from(len).unwrap(),
                })
            );
        }

        #[test]
        fn unrecognized_sqlite_schema_is_skipped_not_fatal() {
            let tmp = TempDir::new().unwrap();
            let db_dir = tmp.path().join(".openclaw/agents/alice/agent");
            fs::create_dir_all(&db_dir).unwrap();
            let db_path = db_dir.join("openclaw-agent.sqlite");
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
            conn.execute("CREATE TABLE something_else (id TEXT PRIMARY KEY)")
                .unwrap();
            drop(conn);

            let connector = OpenClawConnector::new();
            let ctx = ctx_with_root(tmp.path());
            let convs = connector.scan(&ctx).unwrap();
            assert!(convs.is_empty());
        }
    }
}
