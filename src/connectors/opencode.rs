//! `OpenCode` connector for JSON file-based and `SQLite` storage.
//!
//! **v1.2+ (SQLite):** Data is stored in `~/.local/share/opencode/opencode.db`
//! with tables: session, message, part. The `message.data` and `part.data` columns
//! contain JSON blobs.
//! OpenCode 2.x uses `session_v2` / `session_message`; since 2.4, assistant
//! content items are stored separately in `session_part`, ordered by ordinal.
//!
//! **Pre-v1.2 (JSON):** Data at `~/.local/share/opencode/storage/` using files:
//!   - session/{projectID}/{sessionID}.json  - Session metadata
//!   - message/{sessionID}/{messageID}.json  - Message metadata
//!   - part/{messageID}/{partID}.json        - Actual message content

#![allow(
    clippy::cast_possible_truncation,
    clippy::doc_markdown,
    clippy::if_not_else,
    clippy::manual_let_else,
    clippy::manual_string_new,
    clippy::map_unwrap_or,
    clippy::missing_const_for_fn,
    clippy::must_use_candidate,
    clippy::nonminimal_bool,
    clippy::option_if_let_else,
    clippy::single_option_map,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unnecessary_wraps,
    clippy::unreadable_literal
)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(feature = "opencode")]
use frankensqlite::compat::{OpenFlags, ParamValue, RowExt};
#[cfg(feature = "opencode")]
use frankensqlite::{Row, SqliteValue, params};

use super::sqlite_source::database_for_wal;
#[cfg(feature = "opencode")]
use super::sqlite_source::{SqliteSource, sidecar_path};
#[cfg(feature = "opencode")]
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use super::utils::read_capped;

/// Max ids bound into a single `... IN (?, ?, …)` chunk. Kept well under
/// SQLite's default 999-parameter ceiling. (#372: incremental opencode scans
/// load only the changed sessions' messages/parts instead of the whole DB.)
#[cfg(feature = "opencode")]
const OPENCODE_SQL_IN_CHUNK: usize = 800;

/// Emit a scan liveness tick every N decoded rows during a large sqlite scan so
/// the host stall watchdog sees progress before the first conversation is
/// yielded (cass#373 Variant A). Frequent enough that a multi-minute full scan
/// never leaves a >120s silent gap; cheap enough to be noise otherwise.
#[cfg(feature = "opencode")]
const OPENCODE_SCAN_TICK_EVERY: usize = 2000;

/// Call `tick` (if present) once every `OPENCODE_SCAN_TICK_EVERY` rows.
#[inline]
#[cfg(feature = "opencode")]
fn opencode_scan_tick(tick: Option<&(dyn Fn() + Send + Sync)>, row_index: usize) {
    if row_index % OPENCODE_SCAN_TICK_EVERY == 0
        && let Some(tick) = tick
    {
        tick();
    }
}
use serde::Deserialize;
use walkdir::WalkDir;

use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::utils::{
    dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env, path_is_excluded,
};
use super::{
    Connector, file_modified_since, franken_detection_for_connector, unwrap_skill_invocations,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

mod exports;

pub struct OpenCodeConnector;

#[cfg(feature = "opencode")]
struct SqliteReadOptions<'a> {
    emit: bool,
    // Direct extraction tests retain their activity-time query semantics.
    // Connector scans use database/WAL freshness and always pass None.
    since_ts: Option<i64>,
    progress_tick: Option<&'a (dyn Fn() + Send + Sync)>,
    excluded_paths: &'a [PathBuf],
    previously_owned_ids: Option<&'a HashSet<String>>,
}

impl Default for OpenCodeConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeConnector {
    pub fn new() -> Self {
        Self
    }

    /// Get the OpenCode storage directory.
    /// OpenCode stores sessions in ~/.local/share/opencode/storage/
    fn storage_root() -> Option<PathBuf> {
        // Check for env override first (useful for testing)
        if let Some(p) = env_path_nonempty("OPENCODE_STORAGE_ROOT") {
            if p.is_dir() {
                return Some(p);
            }
        }

        // Primary location: XDG data directory (Linux/macOS)
        if let Some(data) = dirs::data_local_dir() {
            let storage_dir = data.join("opencode/storage");
            if storage_dir.is_dir() {
                return Some(storage_dir);
            }
        }

        // XDG config path — on macOS dirs::data_local_dir() returns
        // ~/Library/Application Support which misses XDG-style installs
        // that place data under ~/.config/opencode/ (#146).
        if let Some(config) = dirs::config_dir() {
            let storage_dir = config.join("opencode/storage");
            if storage_dir.is_dir() {
                return Some(storage_dir);
            }
        }

        // Fallback: ~/.local/share/opencode/storage
        if let Some(home) = dirs::home_dir() {
            let storage_dir = home.join(".local/share/opencode/storage");
            if storage_dir.is_dir() {
                return Some(storage_dir);
            }
            // Also check ~/.config/opencode/storage for XDG-style installs
            let xdg_storage = home.join(".config/opencode/storage");
            if xdg_storage.is_dir() {
                return Some(xdg_storage);
            }
        }

        None
    }

    /// Home/XDG DB discovery is only valid when every supplied scan root
    /// refers to this machine. A remote-mirror root must never pull the
    /// local canonical `opencode.db` into its scan — the caller attributes
    /// everything returned by that invocation to the remote source, so the
    /// local sessions would be double-indexed under the remote `source_id`
    /// (cass#357). Vacuously true when `scan_roots` is empty, preserving
    /// default detection and the issue #174 local-explicit-root behavior.
    fn allow_local_default_dbs(ctx: &ScanContext) -> bool {
        ctx.scan_roots.iter().all(|root| root.origin.is_local())
    }

    /// All known locations where OpenCode may store its SQLite database,
    /// in priority order. Exposed so that scan paths can fall back through
    /// them even when the caller provided an explicit (non-matching)
    /// `data_dir`.
    #[cfg(feature = "opencode")]
    fn sqlite_db_candidates() -> Vec<PathBuf> {
        Self::sqlite_db_candidates_from(
            env_path_nonempty("OPENCODE_SQLITE_DB"),
            dirs::home_dir().as_deref(),
            dirs::data_local_dir().as_deref(),
            dirs::config_dir().as_deref(),
        )
    }

    /// Pure, env-free variant of [`Self::sqlite_db_candidates`] for tests.
    /// Every environment-dependent input is passed in explicitly so the
    /// resulting list is fully deterministic.
    #[cfg(feature = "opencode")]
    fn sqlite_db_candidates_from(
        explicit_override: Option<PathBuf>,
        home: Option<&Path>,
        xdg_data: Option<&Path>,
        xdg_config: Option<&Path>,
    ) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();

        // 1. Explicit override for tests / custom installs.
        if let Some(path) = explicit_override {
            out.push(path);
        }

        // 2. XDG data dir via $HOME. OpenCode uses this on every platform,
        //    including macOS. This MUST be tried before
        //    dirs::data_local_dir() because on macOS the latter resolves
        //    to ~/Library/Application Support which OpenCode does not use.
        if let Some(home) = home {
            out.push(home.join(".local/share/opencode/opencode.db"));
            out.push(home.join(".config/opencode/opencode.db"));
        }

        // 3. Platform-native data/config dirs (for users who have moved
        //    OpenCode into non-XDG locations).
        if let Some(data) = xdg_data {
            out.push(data.join("opencode/opencode.db"));
        }
        if let Some(config) = xdg_config {
            out.push(config.join("opencode/opencode.db"));
        }

        // Deduplicate preserving order — multiple dirs helpers may resolve
        // to the same path on a given platform (e.g. macOS config_dir ==
        // data_local_dir).
        let mut seen = HashSet::new();
        out.retain(|p| seen.insert(p.clone()));
        out
    }

    fn is_local_share_root(path: &Path) -> bool {
        path.file_name().is_some_and(|name| name == "share")
            && path
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|name| name == ".local"))
    }

    fn is_appdata_roaming(path: &Path) -> bool {
        path.file_name().is_some_and(|name| name == "Roaming")
            && path
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|name| name == "AppData"))
    }

    #[cfg(feature = "opencode")]
    fn append_explicit_db_candidates(out: &mut Vec<PathBuf>, base: &Path) {
        let file_name = base.file_name().and_then(|n| n.to_str());
        let is_config = file_name.is_some_and(|n| n == ".config");
        let is_local = file_name.is_some_and(|n| n == ".local");
        let is_share = Self::is_local_share_root(base);
        let is_app_support = file_name.is_some_and(|n| n == "Application Support");
        let is_roaming = Self::is_appdata_roaming(base);
        let is_opencode = file_name.is_some_and(|n| n == "opencode");

        if !base.is_dir() && base.extension().is_some_and(|ext| ext == "db") {
            out.push(base.to_path_buf());
        } else {
            out.push(base.join("opencode.db"));
        }

        if is_opencode {
            out.push(base.join("opencode.db"));
        }

        // Treat base as an XDG-style root for opencode data.
        out.push(base.join("opencode/opencode.db"));

        if is_local {
            out.push(base.join("share/opencode/opencode.db"));
        }

        if !(is_config || is_local || is_share || is_app_support || is_roaming || is_opencode) {
            out.push(base.join(".local/share/opencode/opencode.db"));
            out.push(base.join(".config/opencode/opencode.db"));
            out.push(base.join("Library/Application Support/opencode/opencode.db"));
            out.push(base.join("AppData/Roaming/opencode/opencode.db"));
        }
    }

    fn append_explicit_storage_candidates(out: &mut Vec<PathBuf>, base: &Path) {
        let file_name = base.file_name().and_then(|n| n.to_str());
        let is_config = file_name.is_some_and(|n| n == ".config");
        let is_local = file_name.is_some_and(|n| n == ".local");
        let is_share = Self::is_local_share_root(base);
        let is_app_support = file_name.is_some_and(|n| n == "Application Support");
        let is_roaming = Self::is_appdata_roaming(base);
        let is_opencode = file_name.is_some_and(|n| n == "opencode");

        out.push(base.join("opencode/storage"));

        if is_opencode {
            out.push(base.join("storage"));
        }

        if is_local {
            out.push(base.join("share/opencode/storage"));
        }

        if !(is_config || is_local || is_share || is_app_support || is_roaming || is_opencode) {
            out.push(base.join(".local/share/opencode/storage"));
            out.push(base.join(".config/opencode/storage"));
            out.push(base.join("Library/Application Support/opencode/storage"));
            out.push(base.join("AppData/Roaming/opencode/storage"));
        }
    }

    /// A watcher may report a WAL after a checkpoint has removed it.
    fn only_wal_events(ctx: &ScanContext) -> bool {
        if ctx.use_default_detection() {
            !ctx.data_dir.is_dir() && database_for_wal(&ctx.data_dir).is_some()
        } else {
            ctx.scan_roots
                .iter()
                .all(|root| !root.path.is_dir() && database_for_wal(&root.path).is_some())
        }
    }

    /// An explicit mirror names one native store or database. Transport
    /// siblings and the local data directory are not additional candidates.
    #[cfg(feature = "opencode")]
    fn mirrored_sqlite_roots(root: &ScanRoot) -> Vec<ScanRoot> {
        let mut roots = Vec::new();
        for store in [
            &[".local", "share", "opencode"][..],
            &[".config", "opencode"][..],
            &["Library", "Application Support", "opencode"][..],
            &["AppData", "Roaming", "opencode"][..],
        ] {
            let database = match root.mirrored_source_suffix(store).as_deref() {
                Some(["opencode.db"]) => root.mirrored_file_in_store(store),
                Some(["opencode.db-wal"]) => root
                    .mirrored_source_path
                    .as_deref()
                    .and_then(|source| source.strip_suffix("-wal"))
                    .and_then(|source| {
                        root.clone()
                            .with_mirrored_source_path(source)
                            .mirrored_file_in_store(store)
                    }),
                Some([]) | None => root.mirrored_store(store).and_then(|directory| {
                    let database = directory.join("opencode.db");
                    fs::symlink_metadata(&database)
                        .is_ok_and(|metadata| metadata.is_file())
                        .then(|| root.with_path(database))
                }),
                // A copied legacy JSON subtree cannot select a sibling DB.
                Some(_) => None,
            };
            if let Some(database) = database {
                roots.push(database);
            }
        }
        roots
    }

    /// Explicit selections own provenance before data_dir/default fallbacks;
    /// exact events and narrower roots win when physical sources overlap.
    fn root_priority(root: &ScanRoot, priority: u8) -> (u8, bool, usize) {
        let exact = (!root.path.is_dir()
            && (root
                .path
                .extension()
                .is_some_and(|extension| extension == "db")
                || database_for_wal(&root.path).is_some()))
            || root.mirrored_source_path.as_deref().is_some_and(|source| {
                matches!(
                    source.rsplit(['/', '\\']).next(),
                    Some("opencode.db" | "opencode.db-wal")
                )
            });
        let path = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        (priority, exact, path.components().count())
    }

    #[cfg(feature = "opencode")]
    fn sqlite_sources(ctx: &ScanContext, excluded_paths: &[PathBuf]) -> Vec<SqliteSource> {
        let mut candidates = Vec::<(ScanRoot, PathBuf, u8)>::new();
        let wal_events_only = Self::only_wal_events(ctx);
        let wal_database = |path: &Path| {
            if path.is_dir() {
                return None;
            }
            database_for_wal(path).filter(|db| {
                db.file_name().is_some_and(|name| name == "opencode.db")
                    || db == &ctx.data_dir
                    || env_path_nonempty("OPENCODE_SQLITE_DB").as_ref() == Some(db)
            })
        };

        if (!wal_events_only || ctx.use_default_detection())
            && Self::allow_local_default_dbs(ctx)
            && !ctx.data_dir.as_os_str().is_empty()
            && !path_is_excluded(&ctx.data_dir, excluded_paths)
        {
            let database = if let Some(db) = wal_database(&ctx.data_dir) {
                Some(db)
            } else if !ctx.data_dir.is_dir()
                && ctx
                    .data_dir
                    .extension()
                    .is_some_and(|extension| extension == "db")
            {
                Some(ctx.data_dir.clone())
            } else if !wal_events_only {
                Some(ctx.data_dir.join("opencode.db"))
            } else {
                None
            };
            if let Some(database) = database {
                candidates.push((ScanRoot::local(ctx.data_dir.clone()), database, 1));
            }
        }
        for root in &ctx.scan_roots {
            if path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            let exact_file =
                fs::symlink_metadata(&root.path).is_ok_and(|metadata| metadata.is_file());
            let exact_wal = !root.path.is_dir() && database_for_wal(&root.path).is_some();
            if root.origin.is_remote()
                && root.mirrored_source_path.is_some()
                && !exact_file
                && !exact_wal
            {
                candidates.extend(
                    Self::mirrored_sqlite_roots(root)
                        .into_iter()
                        .map(|resolved| (root.clone(), resolved.path, 2)),
                );
                continue;
            }
            if exact_wal {
                if let Some(database) = wal_database(&root.path) {
                    candidates.push((root.clone(), database, 2));
                }
                continue;
            }
            let mut paths = Vec::new();
            Self::append_explicit_db_candidates(&mut paths, &root.path);
            candidates.extend(paths.into_iter().map(|path| (root.clone(), path, 2)));
        }
        if !wal_events_only && Self::allow_local_default_dbs(ctx) {
            candidates.extend(
                Self::sqlite_db_candidates()
                    .into_iter()
                    .map(|path| (ScanRoot::local(path.clone()), path, 0)),
            );
        }

        let mut sources = Vec::<(SqliteSource, u8, usize)>::new();
        let mut positions = HashMap::<PathBuf, usize>::new();
        for (ordinal, (root, database, priority)) in candidates.into_iter().enumerate() {
            let Some(source) =
                SqliteSource::new("opencode", root, database.clone(), excluded_paths)
            else {
                continue;
            };
            let key = fs::canonicalize(&database).unwrap_or(database);
            if let Some(&index) = positions.get(&key) {
                if Self::root_priority(&source.root, priority)
                    > Self::root_priority(&sources[index].0.root, sources[index].1)
                {
                    let order = if priority == sources[index].1 {
                        sources[index].2
                    } else {
                        ordinal
                    };
                    sources[index] = (source, priority, order);
                }
            } else {
                positions.insert(key, sources.len());
                sources.push((source, priority, ordinal));
            }
        }
        // A configured source owns migrated IDs before unrelated data_dir or
        // automatic defaults. Preserve caller order within each priority.
        sources.sort_by_key(|(_, priority, ordinal)| (std::cmp::Reverse(*priority), *ordinal));
        sources.into_iter().map(|(source, _, _)| source).collect()
    }

    fn storage_source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut candidates = Vec::<(ScanRoot, PathBuf, u8)>::new();
        if ctx.use_default_detection() {
            if ctx.data_dir.exists() && looks_like_opencode_storage(&ctx.data_dir) {
                candidates.push((
                    ScanRoot::local(ctx.data_dir.clone()),
                    ctx.data_dir.clone(),
                    1,
                ));
            } else if let Some(path) = Self::storage_root() {
                candidates.push((ScanRoot::local(path.clone()), path, 0));
            }
        } else {
            if Self::allow_local_default_dbs(ctx)
                && ctx.data_dir.exists()
                && looks_like_opencode_storage(&ctx.data_dir)
            {
                candidates.push((
                    ScanRoot::local(ctx.data_dir.clone()),
                    ctx.data_dir.clone(),
                    1,
                ));
            }
            for root in &ctx.scan_roots {
                let mut paths = Vec::new();
                if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                    for store in [
                        &[".local", "share", "opencode", "storage"][..],
                        &[".config", "opencode", "storage"][..],
                        &["Library", "Application Support", "opencode", "storage"][..],
                        &["AppData", "Roaming", "opencode", "storage"][..],
                    ] {
                        if let Some(mirrored) = root.mirrored_store(store) {
                            paths.push(mirrored);
                        }
                    }
                } else {
                    paths.push(root.path.clone());
                    Self::append_explicit_storage_candidates(&mut paths, &root.path);
                }
                candidates.extend(
                    paths
                        .into_iter()
                        .filter(|path| path.exists() && looks_like_opencode_storage(path))
                        .map(|path| (root.clone(), path, 2)),
                );
            }
        }

        let mut roots = Vec::<(ScanRoot, (u8, bool, usize))>::new();
        let mut positions = HashMap::<PathBuf, usize>::new();
        for (root, path, priority) in candidates {
            let rank = Self::root_priority(&root, priority);
            let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let derived = root.with_path(path);
            if let Some(&index) = positions.get(&key) {
                if rank > roots[index].1 {
                    roots[index] = (derived, rank);
                }
            } else {
                positions.insert(key, roots.len());
                roots.push((derived, rank));
            }
        }
        roots.sort_by(|left, right| {
            right
                .1
                .0
                .cmp(&left.1.0)
                .then_with(|| left.0.path.cmp(&right.0.path))
        });
        roots.into_iter().map(|(root, _)| root).collect()
    }

    #[cfg(feature = "opencode")]
    fn source_modified_since(source: &SqliteSource, ctx: &ScanContext) -> bool {
        if source.modified_since(ctx) {
            return true;
        }
        // A copied WAL event can survive in identity metadata after checkpoint
        // removal. Resolve only that event's owned database in its transport.
        let selected_database = fs::canonicalize(&source.database.source_path)
            .unwrap_or_else(|_| source.database.source_path.clone());
        ctx.scan_roots.iter().any(|root| {
            let copied_wal = [
                &[".local", "share", "opencode"][..],
                &[".config", "opencode"][..],
                &["Library", "Application Support", "opencode"][..],
                &["AppData", "Roaming", "opencode"][..],
            ]
            .into_iter()
            .any(|store| {
                root.mirrored_source_suffix(store)
                    .is_some_and(|suffix| suffix.as_slice() == ["opencode.db-wal"])
            });
            copied_wal
                && Self::mirrored_sqlite_roots(root)
                    .into_iter()
                    .any(|resolved| {
                        !sidecar_path(&resolved.path, "-wal").exists()
                            && fs::canonicalize(&resolved.path).unwrap_or(resolved.path)
                                == selected_database
                    })
        })
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        #[cfg(feature = "opencode")]
        for source in Self::sqlite_sources(ctx, &excluded_paths) {
            if can_discover_database(&source.database.source_path) {
                out.extend(source.files().cloned());
            }
        }
        if !Self::only_wal_events(ctx) {
            Self::discover_legacy_storage_sources(ctx, &excluded_paths, &mut out);
        }
        Ok(out)
    }

    fn discover_legacy_storage_sources(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        out: &mut Vec<DiscoveredSourceFile>,
    ) {
        let mut seen_session_files = HashSet::new();
        for root in Self::storage_source_roots(ctx) {
            if path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            let session_dir = root.path.join("session");
            let message_dir = root.path.join("message");
            let part_dir = root.path.join("part");
            if !session_dir.exists() || path_is_excluded(&session_dir, excluded_paths) {
                continue;
            }

            let session_files: Vec<PathBuf> = WalkDir::new(&session_dir)
                .into_iter()
                .filter_entry(|entry| !path_is_excluded(entry.path(), excluded_paths))
                .flatten()
                .filter(|entry| entry.file_type().is_file())
                .filter(|entry| !path_is_excluded(entry.path(), excluded_paths))
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .map(|entry| entry.path().to_path_buf())
                .collect();

            for session_file in session_files {
                if !seen_session_files.insert(dedupe_path_key(&session_file)) {
                    continue;
                }
                if !session_has_updates(&session_file, &message_dir, &part_dir, ctx.since_ts) {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "opencode",
                        &root,
                        session_file.clone(),
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );

                Self::discover_legacy_session_sidecars(
                    &root,
                    &session_file,
                    &message_dir,
                    &part_dir,
                    excluded_paths,
                    out,
                );
            }
        }
    }

    fn discover_legacy_session_sidecars(
        root: &ScanRoot,
        session_file: &Path,
        message_dir: &Path,
        part_dir: &Path,
        excluded_paths: &[PathBuf],
        out: &mut Vec<DiscoveredSourceFile>,
    ) {
        let Some(session_id) = session_file.file_stem().and_then(|name| name.to_str()) else {
            return;
        };
        let session_msg_dir = message_dir.join(session_id);
        if !session_msg_dir.exists() || path_is_excluded(&session_msg_dir, excluded_paths) {
            return;
        }

        for entry in WalkDir::new(&session_msg_dir)
            .into_iter()
            .filter_entry(|entry| !path_is_excluded(entry.path(), excluded_paths))
            .flatten()
        {
            if !entry.file_type().is_file()
                || path_is_excluded(entry.path(), excluded_paths)
                || !entry.path().extension().is_some_and(|ext| ext == "json")
            {
                continue;
            }

            let message_file = entry.path().to_path_buf();
            out.push(
                DiscoveredSourceFile::new(
                    "opencode",
                    root,
                    message_file.clone(),
                    DiscoveredSourceRole::MetadataSidecar,
                    true,
                )
                .with_fs_metadata(),
            );
            Self::discover_legacy_message_parts(root, &message_file, part_dir, excluded_paths, out);
        }
    }

    fn discover_legacy_message_parts(
        root: &ScanRoot,
        message_file: &Path,
        part_dir: &Path,
        excluded_paths: &[PathBuf],
        out: &mut Vec<DiscoveredSourceFile>,
    ) {
        let Some(message_id) = message_file.file_stem().and_then(|name| name.to_str()) else {
            return;
        };
        let message_part_dir = part_dir.join(message_id);
        if path_is_excluded(&message_part_dir, excluded_paths) {
            return;
        }
        for part_entry in WalkDir::new(&message_part_dir)
            .into_iter()
            .filter_entry(|entry| !path_is_excluded(entry.path(), excluded_paths))
            .flatten()
        {
            if !part_entry.file_type().is_file()
                || path_is_excluded(part_entry.path(), excluded_paths)
                || part_entry
                    .path()
                    .extension()
                    .is_none_or(|ext| ext != "json")
            {
                continue;
            }
            out.push(
                DiscoveredSourceFile::new(
                    "opencode",
                    root,
                    part_entry.path().to_path_buf(),
                    DiscoveredSourceRole::MetadataSidecar,
                    true,
                )
                .with_fs_metadata(),
            );
        }
    }
}

#[cfg(feature = "opencode")]
impl OpenCodeConnector {
    /// Collect the internal activity-time query used by extraction fixtures.
    /// Production scans select complete snapshots using database/WAL freshness.
    #[cfg(test)]
    fn extract_from_sqlite(
        db_path: &Path,
        since_ts: Option<i64>,
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        Self::stream_from_sqlite(
            db_path,
            &SqliteReadOptions {
                emit: true,
                since_ts,
                progress_tick,
                excluded_paths: &[],
                previously_owned_ids: None,
            },
            &mut HashSet::new(),
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )?;
        Ok(conversations)
    }

    /// Inventory native ownership and stream one coherent committed snapshot.
    /// The inventory is filled before decoding messages, so an empty or
    /// subsequently unreadable native transcript cannot resurrect legacy JSON.
    fn stream_from_sqlite(
        db_path: &Path,
        options: &SqliteReadOptions<'_>,
        native_ids: &mut HashSet<String>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open OpenCode db: {}", db_path.display()))?;
        conn.execute("PRAGMA busy_timeout = 5000;")
            .with_context(|| "failed to set busy_timeout")?;
        conn.read_transaction(|conn| {
            Self::stream_sqlite_transcripts(conn, db_path, options, native_ids, on_conversation)
        })
    }

    fn stream_sqlite_transcripts(
        conn: &Connection,
        db_path: &Path,
        options: &SqliteReadOptions<'_>,
        native_ids: &mut HashSet<String>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let Some(schema) = OpenCodeSchema::inspect(conn)? else {
            return Ok(());
        };
        let mut sessions = Vec::new();
        // Migrated sessions can have both rows. Give 2.x metadata priority.
        for table in &schema.session_tables {
            sessions.extend(Self::load_sqlite_sessions(conn, table)?);
        }
        native_ids.extend(sessions.iter().map(|session| session.id.clone()));
        if !options.emit {
            // Unchanged stores still own their sessions, but need no message
            // or part reads merely to reject stale migration leftovers.
            return Ok(());
        }

        let mut seen_ids = HashSet::new();
        for (session_index, session) in sessions.into_iter().enumerate() {
            opencode_scan_tick(options.progress_tick, session_index);
            if !seen_ids.insert(session.id.clone())
                || options
                    .previously_owned_ids
                    .is_some_and(|ids| ids.contains(&session.id))
            {
                continue;
            }
            let source_path = db_path.join(urlencoding::encode(&session.id).as_ref());
            if path_is_excluded(&source_path, options.excluded_paths) {
                continue;
            }
            let session_updated_ms = session
                .time_updated_raw
                .as_ref()
                .and_then(normalize_sqlite_ts_value);
            if let Some(since) = options.since_ts
                && session_updated_ms.is_some_and(|updated| updated < since.saturating_sub(1_000))
            {
                continue;
            }

            // Only this conversation's payload is decoded before its callback.
            // The existing indexed/batched readers avoid retaining the whole
            // database and let cancellation stop before the next session.
            let session_ids = HashSet::from([session.id.clone()]);
            let v2_messages = if schema.v2_messages {
                Self::load_sqlite_v2_messages_by_session(
                    conn,
                    schema.v2_parts,
                    Some(&session_ids),
                    options.progress_tick,
                )?
                .remove(&session.id)
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            let (messages, schema_name) = if !v2_messages.is_empty() {
                (v2_messages, "v2")
            } else if schema.v1_messages {
                (
                    Self::load_sqlite_messages_by_session(
                        conn,
                        schema.v1_part_ids,
                        Some(&session_ids),
                        options.progress_tick,
                    )?
                    .remove(&session.id)
                    .unwrap_or_default(),
                    "v1",
                )
            } else {
                (Vec::new(), "v2")
            };
            if messages.is_empty() {
                continue;
            }

            let msg_started_at = messages
                .iter()
                .filter_map(|message| message.created_at)
                .min();
            let msg_ended_at = messages
                .iter()
                .filter_map(|message| message.created_at)
                .max();
            let session_created_ms = session
                .time_created_raw
                .as_ref()
                .and_then(normalize_sqlite_ts_value);
            let started_at = session_created_ms.or(msg_started_at);
            let ended_at = session_updated_ms.or(msg_ended_at).or(started_at);

            // This cutoff applies only to the collecting extraction fixture
            // API; filesystem-selected production snapshots keep old history.
            if let Some(since) = options.since_ts
                && ended_at
                    .or(started_at)
                    .is_some_and(|latest| latest < since.saturating_sub(1_000))
            {
                continue;
            }

            let workspace = session.directory.map(PathBuf::from);
            let title = session.title.or_else(|| {
                messages
                    .first()
                    .and_then(|message| message.content.lines().next())
                    .map(|line| line.chars().take(100).collect())
            });
            on_conversation(NormalizedConversation {
                agent_slug: "opencode".into(),
                external_id: Some(session.id.clone()),
                title,
                workspace,
                source_path,
                started_at,
                ended_at,
                metadata: serde_json::json!({
                    "session_id": session.id,
                    "project_id": session.project_id,
                    "source": "sqlite",
                    "opencode_schema": schema_name,
                }),
                messages,
            })?;
        }
        Ok(())
    }

    /// Session rows from `table` (`session` or `session_v2`). Timestamps are read
    /// as raw SQLite values: Drizzle ORM may store them as ISO text
    /// (YYYY-MM-DD HH:MM:SS) or epoch integers depending on config, and we
    /// normalize in Rust rather than with strftime(), which breaks on integers.
    fn load_sqlite_sessions(conn: &Connection, table: &str) -> Result<Vec<SqliteSession>> {
        conn.query_map_collect(
            // `id IS NOT NULL`: SQLite PRIMARY KEYs do not imply NOT NULL, and
            // one NULL/BLOB id aborts the whole row collect — dropping every
            // conversation in the store.
            &format!(
                "SELECT id, title, directory, project_id, time_created, time_updated FROM {table} WHERE id IS NOT NULL ORDER BY id"
            ),
            params![],
            |row| {
                Ok(SqliteSession {
                    id: row.get_typed(0)?,
                    title: row.get_typed(1)?,
                    directory: row.get_typed(2)?,
                    project_id: row.get_typed(3)?,
                    time_created_raw: optional_sqlite_value(row, 4),
                    time_updated_raw: optional_sqlite_value(row, 5),
                })
            },
        )
        .with_context(|| format!("failed to query OpenCode sessions from {table}"))
    }

    /// OpenCode 2.x transcripts from `session_message`, grouped by session and
    /// ordered by the per-session `seq` OpenCode itself pages by (cass GH #504).
    fn load_sqlite_v2_messages_by_session(
        conn: &Connection,
        has_session_parts: bool,
        keep_session_ids: Option<&HashSet<String>>,
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<HashMap<String, Vec<NormalizedMessage>>> {
        const SELECT: &str = "SELECT session_id, id, type, seq, data, time_created FROM session_message WHERE data IS NOT NULL AND session_id IS NOT NULL AND id IS NOT NULL AND type IS NOT NULL";
        let map_row = |row: &Row| -> Result<SqliteV2MessageRow, frankensqlite::FrankenError> {
            Ok(SqliteV2MessageRow {
                session_id: row.get_typed(0)?,
                id: row.get_typed(1)?,
                message_type: row.get_typed(2)?,
                seq: row.get_typed(3)?,
                data_json: row.get_typed(4)?,
                time_created_raw: optional_sqlite_value(row, 5),
            })
        };
        let rows: Vec<SqliteV2MessageRow> = match keep_session_ids {
            None => conn.query_map_collect(SELECT, params![], map_row)?,
            Some(ids) => {
                let id_list: Vec<&String> = ids.iter().collect();
                let mut rows = Vec::new();
                for chunk in id_list.chunks(OPENCODE_SQL_IN_CHUNK) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let sql = format!("{SELECT} AND session_id IN ({placeholders})");
                    let bind: Vec<ParamValue> = chunk
                        .iter()
                        .map(|id| ParamValue::from(id.as_str()))
                        .collect();
                    rows.extend(conn.query_map_collect(&sql, &bind, map_row)?);
                }
                rows
            }
        };

        // OpenCode 2.4 moved assistant items into session_part. A downgraded
        // build can append inline items to an already split message. Match
        // OpenCode's history reader: ordered parts, then any inline content.
        // Only selected assistant rows contribute part queries.
        let mut decoded_rows = Vec::with_capacity(rows.len());
        let mut split_message_ids = HashSet::new();
        for (row_index, row) in rows.into_iter().enumerate() {
            opencode_scan_tick(progress_tick, row_index);
            let data: serde_json::Value = match serde_json::from_str(&row.data_json) {
                Ok(data) => data,
                Err(e) => {
                    tracing::debug!(
                        "opencode sqlite: failed to parse session_message data for {}: {e}",
                        row.id
                    );
                    continue;
                }
            };
            if has_session_parts && row.message_type == "assistant" && data.is_object() {
                split_message_ids.insert(row.id.clone());
            }
            decoded_rows.push((row, data));
        }
        let mut parts_by_message =
            Self::load_sqlite_v2_parts_by_message(conn, &split_message_ids, progress_tick)?;

        let mut pending_by_session: HashMap<String, Vec<(Option<i64>, String, NormalizedMessage)>> =
            HashMap::new();
        for (row_index, (row, mut data)) in decoded_rows.into_iter().enumerate() {
            opencode_scan_tick(progress_tick, row_index);
            if let Some(mut parts) = parts_by_message.remove(&row.id) {
                if let Some(inline) = data
                    .get_mut("content")
                    .and_then(serde_json::Value::as_array_mut)
                {
                    parts.append(inline);
                }
                data["content"] = serde_json::Value::Array(parts);
            }
            let col_ts = row
                .time_created_raw
                .as_ref()
                .and_then(normalize_sqlite_ts_value);
            let Some(message) = normalize_v2_message(
                &row.session_id,
                &row.id,
                &row.message_type,
                row.seq,
                &data,
                col_ts,
            ) else {
                continue;
            };
            pending_by_session
                .entry(row.session_id)
                .or_default()
                .push((row.seq, row.id, message));
        }

        let mut messages_by_session = HashMap::new();
        for (session_id, mut pending) in pending_by_session {
            pending.sort_by(|a, b| {
                a.0.unwrap_or(i64::MAX)
                    .cmp(&b.0.unwrap_or(i64::MAX))
                    .then_with(|| a.1.cmp(&b.1))
            });
            let mut messages: Vec<NormalizedMessage> =
                pending.into_iter().map(|(_, _, message)| message).collect();
            crate::types::reindex_messages(&mut messages);
            messages_by_session.insert(session_id, messages);
        }
        Ok(messages_by_session)
    }

    /// Read only split parts needed by the selected assistant messages. Their
    /// primary key begins with `message_id`, so these queries remain bounded to
    /// the current conversation even when the database holds a large archive.
    fn load_sqlite_v2_parts_by_message(
        conn: &Connection,
        message_ids: &HashSet<String>,
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<HashMap<String, Vec<serde_json::Value>>> {
        let mut parts_by_message: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
        let id_list: Vec<&String> = message_ids.iter().collect();
        let mut row_index = 0;
        for chunk in id_list.chunks(OPENCODE_SQL_IN_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT message_id, data FROM session_part WHERE data IS NOT NULL AND message_id IN ({placeholders}) ORDER BY ordinal ASC"
            );
            let bind: Vec<ParamValue> = chunk
                .iter()
                .map(|id| ParamValue::from(id.as_str()))
                .collect();
            let rows: Vec<(String, String)> = conn
                .query_map_collect(&sql, &bind, |row| {
                    Ok((row.get_typed(0)?, row.get_typed(1)?))
                })
                .context("failed to query OpenCode session_part content")?;
            for (message_id, data_json) in rows {
                opencode_scan_tick(progress_tick, row_index);
                row_index += 1;
                match serde_json::from_str(&data_json) {
                    Ok(part) => parts_by_message.entry(message_id).or_default().push(part),
                    Err(error) => tracing::debug!(
                        "opencode sqlite: failed to parse session_part data for {message_id}: {error}"
                    ),
                }
            }
        }
        Ok(parts_by_message)
    }

    fn load_sqlite_messages_by_session(
        conn: &Connection,
        has_part_ids: bool,
        keep_session_ids: Option<&HashSet<String>>,
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<HashMap<String, Vec<NormalizedMessage>>> {
        // Read only the selected sessions' rows, then order each transcript
        // below. Streaming callers pass one ID so later conversations remain
        // unread until the current callback succeeds.
        let rows: Vec<SqliteMessageRow> = match keep_session_ids {
            None => conn.query_map_collect(
                // `data IS NOT NULL`: internal marker rows carry no payload
                // and would abort the whole collect (see the session query).
                "SELECT session_id, id, data, time_created FROM message WHERE data IS NOT NULL AND session_id IS NOT NULL AND id IS NOT NULL",
                params![],
                |row| {
                    Ok(SqliteMessageRow {
                        session_id: row.get_typed(0)?,
                        id: row.get_typed(1)?,
                        data_json: row.get_typed(2)?,
                        time_created_raw: optional_sqlite_value(row, 3),
                    })
                },
            )?,
            Some(ids) => {
                let id_list: Vec<&String> = ids.iter().collect();
                let mut rows: Vec<SqliteMessageRow> = Vec::new();
                for chunk in id_list.chunks(OPENCODE_SQL_IN_CHUNK) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let sql = format!(
                        "SELECT session_id, id, data, time_created FROM message WHERE data IS NOT NULL AND session_id IS NOT NULL AND id IS NOT NULL AND session_id IN ({placeholders})"
                    );
                    let bind: Vec<ParamValue> = chunk
                        .iter()
                        .map(|id| ParamValue::from(id.as_str()))
                        .collect();
                    rows.extend(conn.query_map_collect(&sql, &bind, |row| {
                        Ok(SqliteMessageRow {
                            session_id: row.get_typed(0)?,
                            id: row.get_typed(1)?,
                            data_json: row.get_typed(2)?,
                            time_created_raw: optional_sqlite_value(row, 3),
                        })
                    })?);
                }
                rows
            }
        };

        // Decode only the parts belonging to the messages we actually loaded.
        let kept_message_ids: Option<HashSet<String>> =
            keep_session_ids.map(|_| rows.iter().map(|row| row.id.clone()).collect());
        let mut parts_by_message = Self::load_sqlite_parts_by_message(
            conn,
            has_part_ids,
            kept_message_ids.as_ref(),
            progress_tick,
        )?;

        let mut pending_by_session: HashMap<String, Vec<PendingSqliteMessage>> = HashMap::new();

        for (row_index, row) in rows.into_iter().enumerate() {
            opencode_scan_tick(progress_tick, row_index);
            let msg_data: SqliteMessageData = match serde_json::from_str(&row.data_json) {
                Ok(d) => d,
                Err(e) => {
                    tracing::debug!(
                        "opencode sqlite: failed to parse message data for {}: {e}",
                        row.id
                    );
                    continue;
                }
            };

            let parts = parts_by_message.remove(&row.id).unwrap_or_default();
            let invocations = extract_invocations_from_parts(&parts);
            let mut content_text = if !parts.is_empty() {
                assemble_content_from_parts(&parts)
            } else {
                String::new()
            };

            if content_text.trim().is_empty() {
                if invocations.is_empty() {
                    continue;
                }
                content_text = invocations
                    .iter()
                    .map(|inv| format!("[Tool: {}]", inv.name))
                    .collect::<Vec<_>>()
                    .join("\n");
            }

            let role = msg_data.role.unwrap_or_else(|| "assistant".to_string());
            let col_ts = row
                .time_created_raw
                .as_ref()
                .and_then(normalize_sqlite_ts_value);
            let created_at =
                normalize_opencode_timestamp(msg_data.time.as_ref().and_then(|t| t.created))
                    .or(col_ts);

            let resolved_model_id =
                resolve_v1_model_id(msg_data.model_id.as_deref(), msg_data.model.as_ref());
            let resolved_provider_id =
                resolve_v1_provider_id(msg_data.provider_id.as_deref(), msg_data.model.as_ref());
            let author = if role == "assistant" {
                resolved_model_id.clone()
            } else {
                Some("user".to_string())
            };

            let message_id = row.id;
            let session_id = row.session_id;
            let extra = build_v1_message_extra(
                &message_id,
                Some(&session_id),
                resolved_model_id.as_deref(),
                resolved_provider_id.as_deref(),
                msg_data.tokens.as_ref(),
                invocations.len(),
            );
            pending_by_session
                .entry(session_id.clone())
                .or_default()
                .push(PendingSqliteMessage {
                    created_at,
                    message_id: message_id.clone(),
                    message: NormalizedMessage {
                        idx: 0,
                        role,
                        author,
                        created_at,
                        content: content_text,
                        extra,
                        invocations,
                        snippets: Vec::new(),
                    },
                });
        }

        let mut messages_by_session = HashMap::new();
        for (session_id, mut pending) in pending_by_session {
            pending.sort_by(|a, b| {
                let a_ts = a.created_at.unwrap_or(i64::MAX);
                let b_ts = b.created_at.unwrap_or(i64::MAX);
                a_ts.cmp(&b_ts)
                    .then_with(|| a.message_id.cmp(&b.message_id))
            });
            let mut messages: Vec<NormalizedMessage> =
                pending.into_iter().map(|pending| pending.message).collect();
            crate::types::reindex_messages(&mut messages);
            messages_by_session.insert(session_id, messages);
        }

        Ok(messages_by_session)
    }

    fn load_sqlite_parts_by_message(
        conn: &Connection,
        has_part_ids: bool,
        message_ids: Option<&HashSet<String>>,
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
    ) -> Result<HashMap<String, Vec<PartInfo>>> {
        // Only the current conversation's messages need parts. Chunk their
        // indexed IDs within SQLite's parameter limit, then restore part order.
        // OpenCode splits each part's ID out of the JSON at write time. The
        // column is its playback order and identifies calls that omit callID.
        // Some older compatible stores carry IDs only inside the payload.
        let id_column = if has_part_ids { "id" } else { "NULL" };
        let select = format!(
            "SELECT message_id, data, {id_column} FROM part WHERE data IS NOT NULL AND message_id IS NOT NULL"
        );
        let decode = |row: &Row| Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?));
        let rows: Vec<(String, String, Option<String>)> = match message_ids {
            None => conn.query_map_collect(&select, params![], decode)?,
            Some(ids) => {
                let id_list: Vec<&String> = ids.iter().collect();
                let mut rows = Vec::new();
                for chunk in id_list.chunks(OPENCODE_SQL_IN_CHUNK) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let sql = format!("{select} AND message_id IN ({placeholders})");
                    let bind: Vec<ParamValue> = chunk
                        .iter()
                        .map(|id| ParamValue::from(id.as_str()))
                        .collect();
                    rows.extend(conn.query_map_collect(&sql, &bind, decode)?);
                }
                rows
            }
        };

        let mut parts_by_message: HashMap<String, Vec<PartInfo>> = HashMap::new();
        for (row_index, (message_id, row, part_id)) in rows.into_iter().enumerate() {
            opencode_scan_tick(progress_tick, row_index);
            match serde_json::from_str::<PartInfo>(&row) {
                Ok(mut part) => {
                    part.id = part_id.or(part.id);
                    parts_by_message.entry(message_id).or_default().push(part);
                }
                Err(e) => {
                    tracing::debug!("opencode sqlite: failed to parse part data: {e}");
                }
            }
        }

        for parts in parts_by_message.values_mut() {
            sort_parts_for_message(parts);
        }

        Ok(parts_by_message)
    }
}

#[cfg(feature = "opencode")]
struct SqliteMessageRow {
    session_id: String,
    id: String,
    data_json: String,
    time_created_raw: Option<SqliteValue>,
}

#[cfg(feature = "opencode")]
struct PendingSqliteMessage {
    created_at: Option<i64>,
    message_id: String,
    message: NormalizedMessage,
}

/// One OpenCode 2.x `session_message` row (cass GH #504).
#[cfg(feature = "opencode")]
struct SqliteV2MessageRow {
    session_id: String,
    id: String,
    message_type: String,
    seq: Option<i64>,
    data_json: String,
    time_created_raw: Option<SqliteValue>,
}

/// Session row from SQLite.
/// Timestamps are read as raw SQLite values because Drizzle ORM
/// may store them as TEXT (ISO 8601) or INTEGER (epoch seconds/ms).
#[cfg(feature = "opencode")]
struct SqliteSession {
    id: String,
    title: Option<String>,
    directory: Option<String>,
    project_id: Option<String>,
    time_created_raw: Option<SqliteValue>,
    time_updated_raw: Option<SqliteValue>,
}

/// Deserialized message.data JSON from SQLite.
#[derive(Debug, Deserialize)]
#[cfg(feature = "opencode")]
struct SqliteMessageData {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    time: Option<MessageTime>,
    #[serde(rename = "modelID", default)]
    model_id: Option<String>,
    #[serde(rename = "providerID", default)]
    provider_id: Option<String>,
    #[serde(default)]
    model: Option<serde_json::Value>,
    #[serde(default)]
    tokens: Option<serde_json::Value>,
}

// ============================================================================
// JSON Structures for OpenCode Storage (pre-v1.2 flat files)
// ============================================================================

/// Session info from session/{projectID}/{sessionID}.json
#[derive(Debug, Deserialize)]
struct SessionInfo {
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    directory: Option<String>,
    #[serde(rename = "projectID", default)]
    project_id: Option<String>,
    #[serde(default)]
    time: Option<SessionTime>,
}

#[derive(Debug, Deserialize)]
struct SessionTime {
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    updated: Option<i64>,
}

/// Message info from message/{sessionID}/{messageID}.json
#[derive(Debug, Deserialize)]
struct MessageInfo {
    id: String,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    time: Option<MessageTime>,
    #[serde(rename = "modelID", default)]
    model_id: Option<String>,
    #[serde(rename = "providerID", default)]
    provider_id: Option<String>,
    #[serde(default)]
    model: Option<serde_json::Value>,
    #[serde(default)]
    tokens: Option<serde_json::Value>,
    #[serde(rename = "sessionID", default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MessageTime {
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    #[allow(dead_code)]
    completed: Option<i64>,
}

/// Part info from part/{messageID}/{partID}.json
#[derive(Debug, Default, Clone, Deserialize)]
struct PartInfo {
    #[serde(default)]
    #[allow(dead_code)]
    id: Option<String>,
    #[serde(default, alias = "order", alias = "sequence")]
    index: Option<i64>,
    #[serde(rename = "messageID", default)]
    #[allow(dead_code)]
    message_id: Option<String>,
    #[serde(rename = "type", default)]
    part_type: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, alias = "name", alias = "toolName")]
    tool: Option<String>,
    #[serde(default, rename = "callID", alias = "callId", alias = "call_id")]
    call_id: Option<String>,
    // File and subtask prompts may be the only part of a user message.
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    // Tool state for tool parts
    #[serde(default)]
    state: Option<ToolState>,
}

#[derive(Debug, Default, Clone, Deserialize)]
struct ToolState {
    #[serde(default, alias = "arguments", alias = "args")]
    input: Option<serde_json::Value>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    attachments: Vec<ToolAttachment>,
}

/// OpenCode stores base64 file bytes in `url`. Only labels are searchable.
#[derive(Debug, Clone, Deserialize)]
struct ToolAttachment {
    filename: Option<String>,
    mime: Option<String>,
}

fn file_label(filename: Option<&str>, mime: Option<&str>) -> Option<String> {
    let filename = filename.map(str::trim).filter(|name| !name.is_empty());
    let mime = mime.map(str::trim).filter(|mime| !mime.is_empty());
    filename.or(mime).map(|label| format!("[File: {label}]"))
}

impl Connector for OpenCodeConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("opencode").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            convs.push(conv);
            Ok(())
        })?;
        Ok(convs)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let selection = exports::Selection::new(ctx);
        let mut seen_ids = HashSet::new();
        let mut callback_failed = false;
        let store_result = if selection.include_stores {
            Self::scan_stores(
                ctx,
                !selection.exports.is_empty(),
                &mut seen_ids,
                &mut |conversation| {
                    let result = on_conversation(conversation);
                    callback_failed = result.is_err();
                    result
                },
            )
        } else {
            Ok(())
        };
        if callback_failed {
            return store_result;
        }
        selection.visit(ctx, |file, conversation| {
            if let Some(id) = &conversation.external_id {
                let source = file.origin.source_id;
                if !seen_ids.insert((source, id.clone())) {
                    return Ok(());
                }
            }
            on_conversation(conversation)
        })?;
        store_result
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let selection = exports::Selection::new(ctx);
        let mut files = if selection.include_stores {
            Self::discover_sources(ctx)?
        } else {
            Vec::new()
        };
        selection.visit(ctx, |file, _| {
            files.push(file);
            Ok(())
        })?;
        Ok(files)
    }
}

impl OpenCodeConnector {
    fn scan_stores(
        ctx: &ScanContext,
        track_export_owners: bool,
        seen_ids: &mut HashSet<(String, String)>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        #[cfg(feature = "opencode")]
        let (native_ids, failed_native_directories, sqlite_result) = {
            let mut native_ids = HashMap::<String, HashSet<String>>::new();
            let mut failed_native_directories = HashSet::<(String, PathBuf)>::new();
            let mut sqlite_result = Ok(());

            for source in Self::sqlite_sources(ctx, &excluded_paths) {
                let db = &source.database.source_path;
                let source_id = &source.root.origin.source_id;
                let mut owned_ids = HashSet::new();
                let mut callback_failed = false;
                ctx.tick();
                let result = Self::stream_from_sqlite(
                    db,
                    &SqliteReadOptions {
                        emit: Self::source_modified_since(&source, ctx),
                        since_ts: None,
                        progress_tick: ctx.progress_tick.as_deref(),
                        excluded_paths: &excluded_paths,
                        previously_owned_ids: native_ids.get(source_id),
                    },
                    &mut owned_ids,
                    &mut |mut conversation| {
                        if conversation
                            .external_id
                            .as_ref()
                            .is_some_and(|id| !seen_ids.insert((source_id.clone(), id.clone())))
                        {
                            return Ok(());
                        }
                        conversation.metadata["origin"] =
                            serde_json::to_value(&source.root.origin)?;
                        source.root.apply_workspace_rewrite(&mut conversation);
                        let emitted = on_conversation(conversation);
                        callback_failed = emitted.is_err();
                        emitted
                    },
                );
                native_ids
                    .entry(source_id.clone())
                    .or_default()
                    .extend(owned_ids);
                if callback_failed {
                    return result;
                }
                if let Err(error) = result {
                    if let Some(directory) = db.parent() {
                        failed_native_directories.insert((
                            source_id.clone(),
                            fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf()),
                        ));
                    }
                    tracing::warn!(
                        db = %db.display(),
                        error = %format_args!("{error:#}"),
                        "opencode sqlite: failed to read store; conversations from it may be missing"
                    );
                    if sqlite_result.is_ok() {
                        sqlite_result = Err(error
                            .context(format!("failed to read OpenCode store {}", db.display(),)));
                    }
                }
            }
            (native_ids, failed_native_directories, sqlite_result)
        };
        #[cfg(not(feature = "opencode"))]
        let (native_ids, failed_native_directories, sqlite_result) = (
            HashMap::<String, HashSet<String>>::new(),
            HashSet::<(String, PathBuf)>::new(),
            Ok(()),
        );

        if Self::only_wal_events(ctx) {
            return sqlite_result;
        }

        // --- Phase 2: Fall back to JSON file storage (pre-v1.2) ---
        // Use the same scoped roots as discovery, retaining their provenance.
        let mut seen_session_files: HashSet<PathBuf> = HashSet::new();
        let mut unchanged_legacy_ids = Vec::new();

        for root in Self::storage_source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            let failed_native_store = |directory: &Path| {
                failed_native_directories.contains(&(
                    root.origin.source_id.clone(),
                    fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf()),
                ))
            };
            if failed_native_store(&root.path)
                || (root.path.file_name().is_some_and(|name| name == "storage")
                    && root.path.parent().is_some_and(failed_native_store))
            {
                // An unreadable native store does not make its migration
                // leftovers authoritative. Unrelated stores still stream.
                continue;
            }
            let session_dir = root.path.join("session");
            let message_dir = root.path.join("message");
            let part_dir = root.path.join("part");

            if !session_dir.exists() || path_is_excluded(&session_dir, &excluded_paths) {
                continue;
            }

            // Collect all session files
            let session_files: Vec<PathBuf> = WalkDir::new(&session_dir)
                .into_iter()
                .filter_entry(|e| !path_is_excluded(e.path(), &excluded_paths))
                .flatten()
                .filter(|e| e.file_type().is_file())
                .filter(|e| !path_is_excluded(e.path(), &excluded_paths))
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "json")
                        .unwrap_or(false)
                })
                .map(|e| e.path().to_path_buf())
                .collect();

            for session_file in session_files {
                if !seen_session_files.insert(dedupe_path_key(&session_file)) {
                    continue;
                }
                if !session_has_updates(&session_file, &message_dir, &part_dir, ctx.since_ts) {
                    if track_export_owners && let Ok(session) = parse_session_file(&session_file) {
                        unchanged_legacy_ids.push((root.origin.source_id.clone(), session.id));
                    }
                    continue;
                }
                ctx.tick();

                // Parse session
                let session = match parse_session_file(&session_file) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::debug!(
                            "opencode: failed to parse session {}: {e}",
                            session_file.display()
                        );
                        continue;
                    }
                };

                let session_key = (root.origin.source_id.clone(), session.id.clone());
                if native_ids
                    .get(&root.origin.source_id)
                    .is_some_and(|ids| ids.contains(&session.id))
                    || seen_ids.contains(&session_key)
                {
                    continue;
                }

                // Load messages for this session
                let session_msg_dir = message_dir.join(&session.id);
                let messages = if session_msg_dir.exists()
                    && !path_is_excluded(&session_msg_dir, &excluded_paths)
                {
                    load_messages_with_exclusions(
                        &session.id,
                        &session_msg_dir,
                        &part_dir,
                        &excluded_paths,
                    )?
                } else {
                    Vec::new()
                };

                if messages.is_empty() {
                    continue;
                }
                seen_ids.insert(session_key);

                // Build normalized conversation
                let msg_started_at = messages.iter().filter_map(|m| m.created_at).min();
                let msg_ended_at = messages.iter().filter_map(|m| m.created_at).max();

                let started_at = session
                    .time
                    .as_ref()
                    .and_then(|t| normalize_opencode_timestamp(t.created))
                    .or(msg_started_at);
                let ended_at = session
                    .time
                    .as_ref()
                    .and_then(|t| normalize_opencode_timestamp(t.updated))
                    .or(msg_ended_at)
                    .or(started_at);

                let workspace = session.directory.map(PathBuf::from);
                let title = session.title.or_else(|| {
                    messages
                        .first()
                        .and_then(|m| m.content.lines().next())
                        .map(|s| s.chars().take(100).collect())
                });

                let mut conv = NormalizedConversation {
                    agent_slug: "opencode".into(),
                    external_id: Some(session.id.clone()),
                    title,
                    workspace,
                    source_path: session_file.clone(),
                    started_at,
                    ended_at,
                    metadata: serde_json::json!({
                        "session_id": session.id,
                        "project_id": session.project_id,
                    }),
                    messages,
                };
                conv.metadata["origin"] = serde_json::to_value(&root.origin)?;
                root.apply_workspace_rewrite(&mut conv);
                on_conversation(conv)?;
            }
        }

        if track_export_owners {
            seen_ids.extend(unchanged_legacy_ids);
            for (origin, ids) in native_ids {
                seen_ids.extend(ids.into_iter().map(|id| (origin.clone(), id)));
            }
        }
        sqlite_result
    }
}

/// Check if a directory looks like OpenCode storage
fn looks_like_opencode_storage(path: &std::path::Path) -> bool {
    // Check for characteristic subdirectories.
    // We require 'session' and 'message' to be present to confirm this is an OpenCode storage root.
    // relying on the path name containing "opencode" is too loose and causes shadowing
    // if the CASS data directory has "opencode" in its name.
    path.join("session").exists() && path.join("message").exists()
}

fn normalize_opencode_timestamp(ts: Option<i64>) -> Option<i64> {
    ts.map(|raw| {
        // OpenCode appears to store epoch timestamps in milliseconds (see fixtures),
        // but some sources may emit epoch seconds. We treat "plausible epoch seconds"
        // as seconds and otherwise assume milliseconds (including small synthetic test values).
        if (1_000_000_000..10_000_000_000).contains(&raw) {
            raw.saturating_mul(1000)
        } else {
            raw
        }
    })
}

#[cfg(feature = "opencode")]
struct OpenCodeSchema {
    session_tables: Vec<&'static str>,
    v1_messages: bool,
    v1_part_ids: bool,
    v2_messages: bool,
    v2_parts: bool,
}

#[cfg(feature = "opencode")]
impl OpenCodeSchema {
    /// A readable foreign or unsupported schema is skipped. Failure to inspect
    /// the schema or read admitted rows means the scan is incomplete.
    fn inspect(conn: &Connection) -> Result<Option<Self>> {
        const SESSION: &[&str] = &[
            "id",
            "project_id",
            "title",
            "directory",
            "time_created",
            "time_updated",
        ];

        fn columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
            conn.query_map_collect(
                &format!(r#"PRAGMA table_info("{table}")"#),
                params![],
                |row| row.get_typed(1),
            )
            .with_context(|| format!("failed to inspect OpenCode table {table}"))
        }

        fn contains(columns: &[String], required: &[&str]) -> bool {
            required
                .iter()
                .all(|name| columns.iter().any(|col| col.eq_ignore_ascii_case(name)))
        }

        // ZCode shares 1.x table names but has a separate raw-mirroring policy.
        if !columns(conn, "zcode_database_identity")?.is_empty() {
            return Ok(None);
        }
        let mut session_tables = Vec::new();
        for table in ["session_v2", "session"] {
            if contains(&columns(conn, table)?, SESSION) {
                session_tables.push(table);
            }
        }
        if session_tables.is_empty() {
            return Ok(None);
        }
        let part_columns = columns(conn, "part")?;
        let v1_messages = contains(
            &columns(conn, "message")?,
            &["id", "session_id", "data", "time_created"],
        ) && contains(&part_columns, &["message_id", "data"]);
        let v2_messages = contains(
            &columns(conn, "session_message")?,
            &["id", "session_id", "type", "seq", "data", "time_created"],
        );
        let v2_parts = v2_messages
            && contains(
                &columns(conn, "session_part")?,
                &["message_id", "ordinal", "data"],
            );
        Ok((v1_messages || v2_messages).then_some(Self {
            session_tables,
            v1_messages,
            v1_part_ids: contains(&part_columns, &["id"]),
            v2_messages,
            v2_parts,
        }))
    }
}

#[cfg(feature = "opencode")]
fn can_discover_database(path: &Path) -> bool {
    let Ok(conn) = open_with_flags(
        path.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return false;
    };
    matches!(conn.read_transaction(OpenCodeSchema::inspect), Ok(Some(_)))
}

/// Role, author and indexable text of one OpenCode 2.x `session_message` row,
/// rendered like the 1.x parts. `data` is the message without its `type` and
/// `id` (OpenCode's `SessionMessageData`). `None` for rows that carry no
/// transcript text: `idle`, the `agent-`/`model-`/`location-switched` selection
/// events, and compactions that did not complete.
fn v2_message_content(
    message_type: &str,
    data: &serde_json::Value,
) -> Option<(&'static str, Option<String>, String)> {
    let field = |key: &str| {
        data.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
    };
    let model = || {
        data.pointer("/model/id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    match message_type {
        // `synthetic` is model-facing text added on the user's side of the turn;
        // 1.x kept the same text as synthetic text parts of the user message.
        "user" | "synthetic" => Some(("user", Some("user".to_string()), field("text").to_string())),
        "system" => Some(("system", None, field("text").to_string())),
        "skill" => {
            let text = field("text");
            let content = if text.trim().is_empty() {
                String::new()
            } else {
                format!("[Skill: {}]\n{text}", field("name"))
            };
            Some(("tool", None, content))
        }
        "shell" => {
            let command = field("command");
            let output = data
                .pointer("/output/output")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let content = match (command.trim().is_empty(), output.trim().is_empty()) {
                (true, true) => String::new(),
                (_, true) => format!("$ {command}"),
                _ => format!("$ {command}\n{output}"),
            };
            Some(("tool", None, content))
        }
        "assistant" => Some(("assistant", model(), assemble_v2_assistant_content(data))),
        "compaction"
            if data.get("status").and_then(serde_json::Value::as_str) == Some("completed") =>
        {
            let summary = field("summary");
            let content = if summary.trim().is_empty() {
                String::new()
            } else {
                format!("[Compaction Summary]\n{summary}")
            };
            Some(("assistant", model(), content))
        }
        _ => None,
    }
}

/// An OpenCode 2.x assistant message's `content` items rendered like the 1.x
/// parts: text as-is, reasoning as `[Reasoning]`, and a tool call's text
/// results as `[Tool Output]` and failures as `[Tool Error]`. A failed tool
/// may have both output and an error; file results carry no text.
fn assemble_v2_assistant_content(data: &serde_json::Value) -> String {
    let mut pieces: Vec<String> = Vec::new();
    let items = data
        .get("content")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for item in items {
        let text = item
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match item.get("type").and_then(serde_json::Value::as_str) {
            Some("text") if !text.trim().is_empty() => pieces.push(text.to_string()),
            Some("reasoning") if !text.trim().is_empty() => {
                pieces.push(format!("[Reasoning]\n{text}"));
            }
            Some("tool") => {
                let output: Vec<&str> = item
                    .pointer("/state/content")
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .filter(|result| {
                        result.get("type").and_then(serde_json::Value::as_str) == Some("text")
                    })
                    .filter_map(|result| result.get("text").and_then(serde_json::Value::as_str))
                    .collect();
                let output = output.join("\n");
                if !output.trim().is_empty() {
                    pieces.push(format!("[Tool Output]\n{output}"));
                }
                if let Some(error) = item
                    .pointer("/state/error/message")
                    .and_then(serde_json::Value::as_str)
                    .filter(|error| !error.trim().is_empty())
                {
                    pieces.push(format!("[Tool Error]\n{error}"));
                }
            }
            _ => {}
        }
    }
    pieces.join("\n\n")
}

fn v2_message_invocations(
    message_type: &str,
    data: &serde_json::Value,
) -> Vec<NormalizedInvocation> {
    let mut invocations = Vec::new();
    match message_type {
        "assistant" => {
            if let Some(items) = data.get("content").and_then(serde_json::Value::as_array) {
                for item in items {
                    if item.get("type").and_then(serde_json::Value::as_str) != Some("tool") {
                        continue;
                    }
                    let Some(name) = item
                        .get("name")
                        .or_else(|| item.get("tool"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let call_id = item
                        .get("id")
                        .or_else(|| item.get("callID"))
                        .or_else(|| item.get("callId"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let arguments = item
                        .pointer("/state/input")
                        .or_else(|| item.get("input"))
                        .or_else(|| item.get("arguments"))
                        .filter(|v| !v.is_null())
                        .cloned();
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: name.to_string(),
                        raw_name: None,
                        call_id,
                        arguments,
                    });
                }
            }
        }
        "skill" => {
            if let Some(name) = data
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let call_id = data
                    .get("skill")
                    .or_else(|| data.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                invocations.push(NormalizedInvocation {
                    kind: "skill".to_string(),
                    name: name.to_string(),
                    raw_name: None,
                    call_id,
                    arguments: None,
                });
            }
        }
        "shell" => {
            if let Some(command) = data
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: "shell".to_string(),
                    raw_name: None,
                    call_id: None,
                    arguments: Some(serde_json::json!({ "command": command })),
                });
            }
        }
        _ => {}
    }
    unwrap_skill_invocations(&mut invocations);
    invocations
}

fn resolve_v1_model_id(
    model_id: Option<&str>,
    model: Option<&serde_json::Value>,
) -> Option<String> {
    model_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            model
                .and_then(|m| {
                    m.as_str()
                        .or_else(|| m.get("modelID").and_then(serde_json::Value::as_str))
                        .or_else(|| m.get("id").and_then(serde_json::Value::as_str))
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

fn resolve_v1_provider_id(
    provider_id: Option<&str>,
    model: Option<&serde_json::Value>,
) -> Option<String> {
    provider_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            model
                .and_then(|m| {
                    m.get("providerID")
                        .or_else(|| m.get("provider"))
                        .and_then(serde_json::Value::as_str)
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

fn build_v1_message_extra(
    message_id: &str,
    session_id: Option<&str>,
    model_id: Option<&str>,
    provider_id: Option<&str>,
    tokens: Option<&serde_json::Value>,
    tool_call_count: usize,
) -> serde_json::Value {
    let mut extra = serde_json::Map::new();
    extra.insert(
        "message_id".to_string(),
        serde_json::Value::String(message_id.to_string()),
    );
    extra.insert(
        "session_id".to_string(),
        session_id.map_or(serde_json::Value::Null, |s| {
            serde_json::Value::String(s.to_string())
        }),
    );
    if let Some(model) = model_id.map(str::trim).filter(|s| !s.is_empty()) {
        extra.insert(
            "modelID".to_string(),
            serde_json::Value::String(model.to_string()),
        );
    }
    if let Some(provider) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        extra.insert(
            "providerID".to_string(),
            serde_json::Value::String(provider.to_string()),
        );
    }
    if let Some(tokens) = tokens.filter(|v| v.is_object()) {
        extra.insert("tokens".to_string(), tokens.clone());
    }
    if tool_call_count > 0 {
        extra.insert(
            "cass".to_string(),
            serde_json::json!({ "tool_call_count": tool_call_count }),
        );
    }
    serde_json::Value::Object(extra)
}

fn normalize_v2_message(
    session_id: &str,
    id: &str,
    message_type: &str,
    seq: Option<i64>,
    data: &serde_json::Value,
    fallback_ts: Option<i64>,
) -> Option<NormalizedMessage> {
    let (role, author, mut content) = v2_message_content(message_type, data)?;
    let invocations = v2_message_invocations(message_type, data);
    if content.trim().is_empty() {
        if invocations.is_empty() {
            return None;
        }
        content = invocations
            .iter()
            .map(|inv| format!("[Tool: {}]", inv.name))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let created_at = normalize_opencode_timestamp(
        data.pointer("/time/created")
            .and_then(serde_json::Value::as_i64),
    )
    .or(fallback_ts);
    let extra = build_v2_message_extra(id, session_id, message_type, seq, data, invocations.len());
    Some(NormalizedMessage {
        idx: 0,
        role: role.to_owned(),
        author,
        created_at,
        content,
        extra,
        invocations,
        snippets: Vec::new(),
    })
}

fn build_v2_message_extra(
    id: &str,
    session_id: &str,
    message_type: &str,
    seq: Option<i64>,
    data: &serde_json::Value,
    tool_call_count: usize,
) -> serde_json::Value {
    let mut extra = serde_json::Map::new();
    extra.insert(
        "message_id".to_string(),
        serde_json::Value::String(id.to_string()),
    );
    extra.insert(
        "session_id".to_string(),
        serde_json::Value::String(session_id.to_string()),
    );
    extra.insert(
        "type".to_string(),
        serde_json::Value::String(message_type.to_string()),
    );
    extra.insert(
        "seq".to_string(),
        seq.map_or(serde_json::Value::Null, serde_json::Value::from),
    );
    if let Some(model_id) = data
        .pointer("/model/id")
        .or_else(|| data.pointer("/model/modelID"))
        .or_else(|| data.get("modelID"))
        .or_else(|| data.get("model"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra.insert(
            "modelID".to_string(),
            serde_json::Value::String(model_id.to_string()),
        );
    }
    if let Some(provider_id) = data
        .pointer("/model/providerID")
        .or_else(|| data.pointer("/model/provider"))
        .or_else(|| data.get("providerID"))
        .or_else(|| data.get("provider"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        extra.insert(
            "providerID".to_string(),
            serde_json::Value::String(provider_id.to_string()),
        );
    }
    if let Some(tokens) = data
        .get("tokens")
        .or_else(|| data.get("usage"))
        .filter(|v| v.is_object())
    {
        extra.insert("tokens".to_string(), tokens.clone());
    }
    if tool_call_count > 0 {
        extra.insert(
            "cass".to_string(),
            serde_json::json!({ "tool_call_count": tool_call_count }),
        );
    }
    serde_json::Value::Object(extra)
}

#[cfg(feature = "opencode")]
fn optional_sqlite_value(row: &Row, index: usize) -> Option<SqliteValue> {
    row.get(index).and_then(|value| {
        if matches!(value, SqliteValue::Null) {
            None
        } else {
            Some(value.clone())
        }
    })
}

/// Normalize a raw SQLite value to epoch milliseconds.
///
/// Drizzle ORM can store timestamps as:
///  - TEXT: ISO 8601 strings like `"2024-01-15 14:30:00"` or `"2024-01-15T14:30:00"`
///  - INTEGER: epoch seconds (e.g. `1700000000`) or epoch milliseconds (e.g. `1700000000000`)
///
/// Returns `None` for NULL or unparseable values.
#[cfg(feature = "opencode")]
fn normalize_sqlite_ts_value(val: &SqliteValue) -> Option<i64> {
    match val {
        SqliteValue::Integer(i) => normalize_opencode_timestamp(Some(*i)),
        SqliteValue::Float(f) => normalize_opencode_timestamp(Some(*f as i64)),
        SqliteValue::Text(s) => {
            // Try common SQLite/Drizzle datetime formats (space separator)
            if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
            {
                Some(dt.and_utc().timestamp_millis())
            // ISO 8601 with T separator
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
                Some(dt.and_utc().timestamp_millis())
            } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
            {
                Some(dt.and_utc().timestamp_millis())
            // RFC 3339 with timezone (e.g. "2024-01-15T14:30:00Z")
            } else if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                Some(dt.timestamp_millis())
            } else {
                // Last resort: try parsing as integer string
                s.trim()
                    .parse::<i64>()
                    .ok()
                    .and_then(|i| normalize_opencode_timestamp(Some(i)))
            }
        }
        SqliteValue::Null | SqliteValue::Blob(_) => None,
    }
}

fn session_has_updates(
    session_file: &Path,
    message_root: &Path,
    part_root: &Path,
    since_ts: Option<i64>,
) -> bool {
    if since_ts.is_none() {
        return true;
    }

    if file_modified_since(session_file, since_ts) {
        return true;
    }

    let session_id = session_file
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let Some(session_id) = session_id else {
        return true;
    };

    let session_msg_dir = message_root.join(&session_id);
    if !session_msg_dir.exists() {
        return false;
    }

    let mut message_ids = Vec::new();
    if let Ok(entries) = fs::read_dir(&session_msg_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().map(|ext| ext == "json").unwrap_or(false) {
                if file_modified_since(&path, since_ts) {
                    return true;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    message_ids.push(stem.to_string());
                }
            }
        }
    }

    for message_id in message_ids {
        let part_dir = part_root.join(&message_id);
        if !part_dir.exists() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&part_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if file_modified_since(&path, since_ts) {
                    return true;
                }
            }
        }
    }

    false
}

/// Parse a session JSON file
fn parse_session_file(path: &Path) -> Result<SessionInfo> {
    let content = match read_capped(path) {
        Ok(Some(content)) => content,
        Ok(None) => {
            return Err(anyhow::Error::msg(format!(
                "session file {} exceeds the scan size cap",
                path.display()
            )));
        }
        Err(e) => {
            return Err(
                anyhow::Error::new(e).context(format!("read session file {}", path.display()))
            );
        }
    };
    // Editors/tools sometimes leave a UTF-8 BOM on flat-file sessions;
    // serde_json rejects a leading U+FEFF and the whole session would be
    // silently skipped (gemini's replay strips it for the same reason).
    let content = content.trim_start_matches('\u{feff}');
    let session: SessionInfo = serde_json::from_str(content)
        .with_context(|| format!("parse session JSON {}", path.display()))?;
    anyhow::ensure!(
        valid_storage_id(&session.id),
        "invalid OpenCode storage session ID"
    );
    Ok(session)
}

// Native identifiers are directory names in the legacy layout. Both path
// separators must be rejected when reading copies from another platform.
fn valid_storage_id(id: &str) -> bool {
    !matches!(id, "" | "." | "..") && !id.contains(['/', '\\', ':', '\0'])
}

/// Load all messages for a session
fn load_messages_with_exclusions(
    session_id: &str,
    session_msg_dir: &Path,
    part_dir: &Path,
    excluded_paths: &[PathBuf],
) -> Result<Vec<NormalizedMessage>> {
    let mut pending: Vec<(Option<i64>, String, NormalizedMessage)> = Vec::new();

    // Find all message files for this session
    let msg_files: Vec<PathBuf> = WalkDir::new(session_msg_dir)
        .max_depth(1)
        .into_iter()
        .filter_entry(|e| !path_is_excluded(e.path(), excluded_paths))
        .flatten()
        .filter(|e| e.file_type().is_file())
        .filter(|e| !path_is_excluded(e.path(), excluded_paths))
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "json")
                .unwrap_or(false)
        })
        .map(|e| e.path().to_path_buf())
        .collect();

    for msg_file in msg_files {
        // Cap the read (message JSONs embed full tool outputs) and strip a
        // leading UTF-8 BOM, which serde_json rejects (same as session files).
        let content = match read_capped(&msg_file) {
            Ok(Some(c)) => c.trim_start_matches('\u{feff}').to_string(),
            Ok(None) => {
                tracing::debug!(
                    file = %msg_file.display(),
                    "opencode: message file exceeds the scan size cap; skipping"
                );
                continue;
            }
            Err(_) => continue,
        };

        let msg_info: MessageInfo = match serde_json::from_str(&content) {
            Ok(m) => m,
            Err(_) => continue,
        };

        if !valid_storage_id(&msg_info.id)
            || msg_info
                .session_id
                .as_deref()
                .is_some_and(|owner| owner != session_id)
        {
            continue;
        }

        // Load parts for this specific message
        let mut parts = Vec::new();
        let msg_part_dir = part_dir.join(&msg_info.id);

        if msg_part_dir.exists() && !path_is_excluded(&msg_part_dir, excluded_paths) {
            for entry in WalkDir::new(&msg_part_dir)
                .max_depth(1)
                .into_iter()
                .filter_entry(|e| !path_is_excluded(e.path(), excluded_paths))
                .flatten()
            {
                if !entry.file_type().is_file() || path_is_excluded(entry.path(), excluded_paths) {
                    continue;
                }
                let path = entry.path();
                if path.extension().map(|e| e == "json").unwrap_or(false)
                    && let Some(content) = read_capped(path)
                        .ok()
                        .flatten()
                        .map(|c| c.trim_start_matches('\u{feff}').to_string())
                    && let Ok(part) = serde_json::from_str::<PartInfo>(&content)
                    && part
                        .message_id
                        .as_deref()
                        .is_none_or(|owner| owner == msg_info.id)
                {
                    parts.push(part);
                }
            }
        }
        sort_parts_for_message(&mut parts);

        if let Some(message) = normalize_v1_message(&msg_info, &parts) {
            pending.push((message.created_at, msg_info.id, message));
        }
    }

    // Sort by timestamp, then by message id to ensure deterministic ordering.
    pending.sort_by(|a, b| {
        let a_ts = a.0.unwrap_or(i64::MAX);
        let b_ts = b.0.unwrap_or(i64::MAX);
        a_ts.cmp(&b_ts).then_with(|| a.1.cmp(&b.1))
    });
    let mut messages: Vec<NormalizedMessage> = pending.into_iter().map(|(_, _, msg)| msg).collect();
    crate::types::reindex_messages(&mut messages);

    Ok(messages)
}

fn normalize_v1_message(msg_info: &MessageInfo, parts: &[PartInfo]) -> Option<NormalizedMessage> {
    let invocations = extract_invocations_from_parts(parts);
    let mut content_text = assemble_content_from_parts(parts);
    if content_text.trim().is_empty() {
        if invocations.is_empty() {
            return None;
        }
        content_text = invocations
            .iter()
            .map(|inv| format!("[Tool: {}]", inv.name))
            .collect::<Vec<_>>()
            .join("\n");
    }

    // Determine role
    let role = msg_info
        .role
        .clone()
        .unwrap_or_else(|| "assistant".to_string());

    // Determine timestamp
    let created_at = normalize_opencode_timestamp(msg_info.time.as_ref().and_then(|t| t.created));

    // Author from model_id for assistant messages
    let resolved_model_id =
        resolve_v1_model_id(msg_info.model_id.as_deref(), msg_info.model.as_ref());
    let resolved_provider_id =
        resolve_v1_provider_id(msg_info.provider_id.as_deref(), msg_info.model.as_ref());
    let author = if role == "assistant" {
        resolved_model_id.clone()
    } else {
        Some("user".to_string())
    };

    let message_id = &msg_info.id;
    let extra = build_v1_message_extra(
        message_id,
        msg_info.session_id.as_deref(),
        resolved_model_id.as_deref(),
        resolved_provider_id.as_deref(),
        msg_info.tokens.as_ref(),
        invocations.len(),
    );
    Some(NormalizedMessage {
        idx: 0,
        role,
        author,
        created_at,
        content: content_text,
        extra,
        invocations,
        snippets: Vec::new(),
    })
}

fn sort_parts_for_message(parts: &mut [PartInfo]) {
    parts.sort_by(|a, b| {
        let a_idx = a.index.unwrap_or(i64::MAX);
        let b_idx = b.index.unwrap_or(i64::MAX);
        a_idx
            .cmp(&b_idx)
            .then_with(|| {
                a.id.as_deref()
                    .unwrap_or("")
                    .cmp(b.id.as_deref().unwrap_or(""))
            })
            .then_with(|| {
                a.part_type
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.part_type.as_deref().unwrap_or(""))
            })
            .then_with(|| {
                a.text
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.text.as_deref().unwrap_or(""))
            })
    });
}

/// Assemble message content from parts
fn assemble_content_from_parts(parts: &[PartInfo]) -> String {
    let mut content_pieces: Vec<String> = Vec::new();

    for part in parts {
        match part.part_type.as_deref() {
            Some("text") => {
                if let Some(text) = &part.text
                    && !text.trim().is_empty()
                {
                    content_pieces.push(text.clone());
                }
            }
            Some("file") => {
                content_pieces.extend(file_label(part.filename.as_deref(), part.mime.as_deref()));
            }
            Some("subtask") => {
                let prompt = part.prompt.as_deref().unwrap_or("").trim();
                let description = part.description.as_deref().unwrap_or("").trim();
                if !prompt.is_empty() || !description.is_empty() {
                    let mut lines = vec![
                        part.agent
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map_or_else(
                                || "[Subtask]".to_owned(),
                                |agent| format!("[Subtask: {agent}]"),
                            ),
                    ];
                    if !description.is_empty() && description != prompt {
                        lines.push(description.to_owned());
                    }
                    if !prompt.is_empty() {
                        lines.push(prompt.to_owned());
                    }
                    content_pieces.push(lines.join("\n"));
                }
            }
            Some("tool") => {
                if let Some(state) = &part.state {
                    if let Some(output) = state.output.as_deref().filter(|s| !s.trim().is_empty()) {
                        content_pieces.push(format!("[Tool Output]\n{output}"));
                    }
                    if let Some(error) = state.error.as_deref().filter(|s| !s.trim().is_empty()) {
                        content_pieces.push(format!("[Tool Error]\n{error}"));
                    }
                    for file in &state.attachments {
                        content_pieces
                            .extend(file_label(file.filename.as_deref(), file.mime.as_deref()));
                    }
                }
            }
            Some("reasoning") => {
                if let Some(text) = &part.text
                    && !text.trim().is_empty()
                {
                    content_pieces.push(format!("[Reasoning]\n{}", text));
                }
            }
            Some("patch") => {
                let manifest = part
                    .files
                    .iter()
                    .map(String::as_str)
                    .filter(|path| !path.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = part
                    .text
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&manifest);
                if !text.is_empty() {
                    content_pieces.push(format!("[Patch]\n{text}"));
                }
            }
            // Ignore step-start, step-finish, and other control parts
            _ => {}
        }
    }

    content_pieces.join("\n\n")
}

fn extract_invocations_from_parts(parts: &[PartInfo]) -> Vec<NormalizedInvocation> {
    let mut invocations = Vec::new();
    for part in parts {
        if part.part_type.as_deref() != Some("tool") {
            continue;
        }
        let Some(name) = part
            .tool
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let call_id = part
            .call_id
            .as_deref()
            .or(part.id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let arguments = part
            .state
            .as_ref()
            .and_then(|state| state.input.clone())
            .filter(|v| !v.is_null());
        invocations.push(NormalizedInvocation {
            kind: "tool".to_string(),
            name: name.to_string(),
            raw_name: None,
            call_id,
            arguments,
        });
    }
    unwrap_skill_invocations(&mut invocations);
    invocations
}

#[cfg(all(test, feature = "opencode"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn open_test_connection(path: &Path) -> Connection {
        Connection::open(path.to_string_lossy().as_ref()).unwrap()
    }

    // =====================================================
    // Constructor Tests
    // =====================================================

    #[test]
    fn new_creates_connector() {
        let connector = OpenCodeConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = OpenCodeConnector;
        let _ = connector;
    }

    // =====================================================
    // looks_like_opencode_storage() Tests
    // =====================================================

    #[test]
    fn looks_like_opencode_storage_requires_subdirs() {
        let dir = TempDir::new().unwrap();
        let opencode_path = dir.path().join("opencode").join("test");
        fs::create_dir_all(&opencode_path).unwrap();

        // Name alone should NOT be enough (prevents shadowing)
        assert!(!looks_like_opencode_storage(&opencode_path));

        // Adding subdirs makes it valid
        fs::create_dir_all(opencode_path.join("session")).unwrap();
        fs::create_dir_all(opencode_path.join("message")).unwrap();
        assert!(looks_like_opencode_storage(&opencode_path));
    }

    #[test]
    fn looks_like_opencode_storage_with_session_dir() {
        let dir = TempDir::new().unwrap();
        // Requires both session AND message subdirs
        fs::create_dir_all(dir.path().join("session")).unwrap();
        assert!(!looks_like_opencode_storage(dir.path()));
        fs::create_dir_all(dir.path().join("message")).unwrap();
        assert!(looks_like_opencode_storage(dir.path()));
    }

    #[test]
    fn looks_like_opencode_storage_with_message_dir() {
        let dir = TempDir::new().unwrap();
        // Requires both session AND message subdirs
        fs::create_dir_all(dir.path().join("message")).unwrap();
        assert!(!looks_like_opencode_storage(dir.path()));
        fs::create_dir_all(dir.path().join("session")).unwrap();
        assert!(looks_like_opencode_storage(dir.path()));
    }

    #[test]
    fn looks_like_opencode_storage_with_part_dir() {
        let dir = TempDir::new().unwrap();
        // part alone is not enough; need session + message
        fs::create_dir_all(dir.path().join("part")).unwrap();
        assert!(!looks_like_opencode_storage(dir.path()));
        fs::create_dir_all(dir.path().join("session")).unwrap();
        fs::create_dir_all(dir.path().join("message")).unwrap();
        assert!(looks_like_opencode_storage(dir.path()));
    }

    #[test]
    fn looks_like_opencode_storage_returns_false_for_random_dir() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("random")).unwrap();
        assert!(!looks_like_opencode_storage(dir.path()));
    }

    // =====================================================
    // session_has_updates() Tests
    // =====================================================

    #[test]
    fn session_has_updates_detects_message_file_change() {
        let dir = TempDir::new().unwrap();
        let storage = dir.path();
        let session_dir = storage.join("session/proj");
        let message_dir = storage.join("message/session-1");
        let part_dir = storage.join("part");
        fs::create_dir_all(&session_dir).unwrap();
        fs::create_dir_all(&message_dir).unwrap();
        fs::create_dir_all(&part_dir).unwrap();

        let session_file = session_dir.join("session-1.json");
        fs::write(&session_file, r#"{"id":"session-1"}"#).unwrap();

        let message_file = message_dir.join("msg-1.json");
        fs::write(&message_file, r#"{"id":"msg-1","role":"user"}"#).unwrap();

        let since_ts = file_mtime_ms(&message_file);

        let updated_message_file = message_dir.join("msg-2.json");
        fs::write(&updated_message_file, r#"{"id":"msg-2","role":"user"}"#).unwrap();

        assert!(session_has_updates(
            &session_file,
            &storage.join("message"),
            &storage.join("part"),
            Some(since_ts)
        ));
    }

    #[test]
    fn session_has_updates_detects_part_file_change() {
        let dir = TempDir::new().unwrap();
        let storage = dir.path();
        let session_dir = storage.join("session/proj");
        let message_dir = storage.join("message/session-1");
        let part_dir = storage.join("part");
        fs::create_dir_all(&session_dir).unwrap();
        fs::create_dir_all(&message_dir).unwrap();
        fs::create_dir_all(&part_dir).unwrap();

        let session_file = session_dir.join("session-1.json");
        fs::write(&session_file, r#"{"id":"session-1"}"#).unwrap();

        let message_file = message_dir.join("msg-1.json");
        fs::write(&message_file, r#"{"id":"msg-1","role":"assistant"}"#).unwrap();

        let since_ts = file_mtime_ms(&message_file);

        let part_dir_for_message = part_dir.join("msg-1");
        fs::create_dir_all(&part_dir_for_message).unwrap();
        fs::write(part_dir_for_message.join("part-1.json"), r#"{"text":"hi"}"#).unwrap();

        assert!(session_has_updates(
            &session_file,
            &storage.join("message"),
            &storage.join("part"),
            Some(since_ts)
        ));
    }

    fn file_mtime_ms(path: &Path) -> i64 {
        std::fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    // =====================================================
    // assemble_content_from_parts() Tests
    // =====================================================

    #[test]
    fn assemble_content_from_text_parts() {
        let parts = vec![
            PartInfo {
                id: Some("p1".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("Hello, world!".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p2".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("Second part".into()),
                ..PartInfo::default()
            },
        ];
        let content = assemble_content_from_parts(&parts);
        assert!(content.contains("Hello, world!"));
        assert!(content.contains("Second part"));
    }

    #[test]
    fn assemble_content_from_tool_parts() {
        let parts = vec![PartInfo {
            id: Some("p1".into()),
            index: None,
            message_id: Some("m1".into()),
            part_type: Some("tool".into()),
            text: None,
            state: Some(ToolState {
                input: None,
                output: Some("Tool executed successfully".into()),
                ..ToolState::default()
            }),
            ..PartInfo::default()
        }];
        let content = assemble_content_from_parts(&parts);
        assert!(content.contains("[Tool Output]"));
        assert!(content.contains("Tool executed successfully"));
    }

    #[test]
    fn assemble_content_from_reasoning_parts() {
        let parts = vec![PartInfo {
            id: Some("p1".into()),
            index: None,
            message_id: Some("m1".into()),
            part_type: Some("reasoning".into()),
            text: Some("Let me think about this...".into()),
            ..PartInfo::default()
        }];
        let content = assemble_content_from_parts(&parts);
        assert!(content.contains("[Reasoning]"));
        assert!(content.contains("Let me think about this..."));
    }

    #[test]
    fn assemble_content_from_patch_parts() {
        let parts = vec![PartInfo {
            id: Some("p1".into()),
            index: None,
            message_id: Some("m1".into()),
            part_type: Some("patch".into()),
            text: Some("@@ -1,3 +1,4 @@".into()),
            ..PartInfo::default()
        }];
        let content = assemble_content_from_parts(&parts);
        assert!(content.contains("[Patch]"));
        assert!(content.contains("@@ -1,3 +1,4 @@"));
    }

    #[test]
    fn assemble_content_skips_empty_text() {
        let parts = vec![
            PartInfo {
                id: Some("p1".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p2".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("   ".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p3".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("Actual content".into()),
                ..PartInfo::default()
            },
        ];
        let content = assemble_content_from_parts(&parts);
        assert_eq!(content, "Actual content");
    }

    #[test]
    fn assemble_content_skips_unknown_part_types() {
        let parts = vec![
            PartInfo {
                id: Some("p1".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("step-start".into()),
                text: Some("Starting...".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p2".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("step-finish".into()),
                text: Some("Done".into()),
                ..PartInfo::default()
            },
        ];
        let content = assemble_content_from_parts(&parts);
        assert!(content.is_empty());
    }

    #[test]
    fn assemble_content_mixed_parts() {
        let parts = vec![
            PartInfo {
                id: Some("p1".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("Here's my analysis:".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p2".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("reasoning".into()),
                text: Some("Thinking...".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("p3".into()),
                index: None,
                message_id: Some("m1".into()),
                part_type: Some("tool".into()),
                text: None,
                state: Some(ToolState {
                    input: None,
                    output: Some("Result: 42".into()),
                    ..ToolState::default()
                }),
                ..PartInfo::default()
            },
        ];
        let content = assemble_content_from_parts(&parts);
        assert!(content.contains("Here's my analysis:"));
        assert!(content.contains("[Reasoning]"));
        assert!(content.contains("[Tool Output]"));
    }

    #[test]
    fn sort_parts_for_message_orders_by_index_then_id() {
        let mut parts = vec![
            PartInfo {
                id: Some("b".into()),
                index: Some(2),
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("second".into()),
                ..PartInfo::default()
            },
            PartInfo {
                id: Some("a".into()),
                index: Some(1),
                message_id: Some("m1".into()),
                part_type: Some("text".into()),
                text: Some("first".into()),
                ..PartInfo::default()
            },
        ];

        sort_parts_for_message(&mut parts);
        assert_eq!(parts[0].text.as_deref(), Some("first"));
        assert_eq!(parts[1].text.as_deref(), Some("second"));
    }

    // =====================================================
    // Helper: Create OpenCode storage structure
    // =====================================================

    fn create_opencode_storage(dir: &TempDir) -> PathBuf {
        let storage = dir.path().join("opencode").join("storage");
        fs::create_dir_all(storage.join("session")).unwrap();
        fs::create_dir_all(storage.join("message")).unwrap();
        fs::create_dir_all(storage.join("part")).unwrap();
        storage
    }

    fn write_session(storage: &Path, project_id: &str, session: &serde_json::Value) {
        let session_id = session["id"].as_str().unwrap();
        let session_dir = storage.join("session").join(project_id);
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join(format!("{session_id}.json")),
            session.to_string(),
        )
        .unwrap();
    }

    fn write_message(storage: &Path, session_id: &str, message: &serde_json::Value) {
        let message_id = message["id"].as_str().unwrap();
        let message_dir = storage.join("message").join(session_id);
        fs::create_dir_all(&message_dir).unwrap();
        fs::write(
            message_dir.join(format!("{message_id}.json")),
            message.to_string(),
        )
        .unwrap();
    }

    fn write_part(storage: &Path, message_id: &str, part: &serde_json::Value) {
        let part_id = part["id"].as_str().unwrap();
        let part_dir = storage.join("part").join(message_id);
        fs::create_dir_all(&part_dir).unwrap();
        fs::write(part_dir.join(format!("{part_id}.json")), part.to_string()).unwrap();
    }

    // =====================================================
    // scan() Tests
    // =====================================================

    #[test]
    fn scan_parses_simple_conversation() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Create session
        let session = json!({
            "id": "sess-001",
            "title": "Test Session",
            "directory": "/home/user/project",
            "projectID": "proj-001",
            "time": {
                "created": 1733000000,
                "updated": 1733000100
            }
        });
        write_session(&storage, "proj-001", &session);

        // Create message
        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-001",
            "time": {
                "created": 1733000000,
                "completed": 1733000001
            }
        });
        write_message(&storage, "sess-001", &message);

        // Create part
        let part = json!({
            "id": "part-001",
            "messageID": "msg-001",
            "type": "text",
            "text": "Hello, OpenCode!"
        });
        write_part(&storage, "msg-001", &part);

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, Some("Test Session".to_string()));
        assert_eq!(
            convs[0].workspace,
            Some(PathBuf::from("/home/user/project"))
        );
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].role, "user");
        assert!(convs[0].messages[0].content.contains("Hello, OpenCode!"));
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_with_opencode_root_scan_root() {
        use crate::connectors::scan::ScanRoot;

        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-001",
            "title": "Explicit Root",
            "directory": "/home/user/project",
            "projectID": "proj-001",
            "time": {
                "created": 1733000000,
                "updated": 1733000100
            }
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-001",
            "time": {
                "created": 1733000000,
                "completed": 1733000001
            }
        });
        write_message(&storage, "sess-001", &message);

        let part = json!({
            "id": "part-001",
            "messageID": "msg-001",
            "type": "text",
            "text": "Hello explicit root!"
        });
        write_part(&storage, "msg-001", &part);

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(dir.path().join("opencode"))],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-001"));
    }

    #[test]
    fn scan_parses_multiple_messages() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-002",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        // User message
        let user_msg = json!({
            "id": "msg-u1",
            "role": "user",
            "sessionID": "sess-002",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-002", &user_msg);
        write_part(
            &storage,
            "msg-u1",
            &json!({
                "id": "p1",
                "messageID": "msg-u1",
                "type": "text",
                "text": "What is 2+2?"
            }),
        );

        // Assistant message
        let assistant_msg = json!({
            "id": "msg-a1",
            "role": "assistant",
            "sessionID": "sess-002",
            "modelID": "gpt-4",
            "time": {"created": 1733000001}
        });
        write_message(&storage, "sess-002", &assistant_msg);
        write_part(
            &storage,
            "msg-a1",
            &json!({
                "id": "p2",
                "messageID": "msg-a1",
                "type": "text",
                "text": "2 + 2 = 4"
            }),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].messages[1].author, Some("gpt-4".to_string()));
    }

    #[test]
    fn scan_handles_empty_storage() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_skips_sessions_without_messages() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-empty",
            "title": "Empty Session",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);
        // Don't create any messages

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_extracts_title_from_first_message_if_no_session_title() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-no-title",
            "projectID": "proj-001"
            // No title field
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-no-title",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-no-title", &message);
        write_part(
            &storage,
            "msg-001",
            &json!({
                "id": "p1",
                "messageID": "msg-001",
                "type": "text",
                "text": "This is the first line\nSecond line\nThird line"
            }),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].title, Some("This is the first line".to_string()));
    }

    #[test]
    fn scan_sets_agent_slug_to_opencode() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-slug",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-slug",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-slug", &message);
        write_part(
            &storage,
            "msg-001",
            &json!({"id": "p1", "messageID": "msg-001", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].agent_slug, "opencode");
    }

    #[test]
    fn scan_sets_metadata_with_session_and_project_id() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-meta",
            "projectID": "proj-meta-001"
        });
        write_session(&storage, "proj-meta-001", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-meta",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-meta", &message);
        write_part(
            &storage,
            "msg-001",
            &json!({"id": "p1", "messageID": "msg-001", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].metadata["session_id"], "sess-meta");
        assert_eq!(convs[0].metadata["project_id"], "proj-meta-001");
    }

    #[test]
    fn scan_sorts_messages_by_timestamp() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-sort",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        // Create messages out of order
        let msg_later = json!({
            "id": "msg-later",
            "role": "assistant",
            "sessionID": "sess-sort",
            "time": {"created": 1733000100}
        });
        let msg_earlier = json!({
            "id": "msg-earlier",
            "role": "user",
            "sessionID": "sess-sort",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-sort", &msg_later);
        write_message(&storage, "sess-sort", &msg_earlier);

        write_part(
            &storage,
            "msg-later",
            &json!({"id": "p1", "messageID": "msg-later", "type": "text", "text": "Later"}),
        );
        write_part(
            &storage,
            "msg-earlier",
            &json!({"id": "p2", "messageID": "msg-earlier", "type": "text", "text": "Earlier"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages.len(), 2);
        // Earlier message should be first due to sorting
        assert!(convs[0].messages[0].content.contains("Earlier"));
        assert!(convs[0].messages[1].content.contains("Later"));
    }

    #[test]
    fn scan_assigns_sequential_indices() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-idx",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        for i in 0..3 {
            let msg = json!({
                "id": format!("msg-{i}"),
                "role": "user",
                "sessionID": "sess-idx",
                "time": {"created": 1733000000 + i}
            });
            write_message(&storage, "sess-idx", &msg);
            write_part(
                &storage,
                &format!("msg-{i}"),
                &json!({
                    "id": format!("p{i}"),
                    "messageID": format!("msg-{i}"),
                    "type": "text",
                    "text": format!("Message {i}")
                }),
            );
        }

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].messages[0].idx, 0);
        assert_eq!(convs[0].messages[1].idx, 1);
        assert_eq!(convs[0].messages[2].idx, 2);
    }

    #[test]
    fn scan_handles_messages_without_parts() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-no-parts",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-no-parts",
            "role": "user",
            "sessionID": "sess-no-parts",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-no-parts", &message);
        // Don't create any parts

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Session should be skipped because message has no content
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_deduplicates_sessions_by_id() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Create same session in two project directories
        let session = json!({
            "id": "sess-dupe",
            "title": "Duplicate Session",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);
        write_session(&storage, "proj-002", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "sess-dupe",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-dupe", &message);
        write_part(
            &storage,
            "msg-001",
            &json!({"id": "p1", "messageID": "msg-001", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should only have one conversation (deduplicated)
        assert_eq!(convs.len(), 1);
    }

    #[test]
    fn scan_uses_default_role_when_missing() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-no-role",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        // Message without role field
        let message = json!({
            "id": "msg-no-role",
            "sessionID": "sess-no-role",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-no-role", &message);
        write_part(
            &storage,
            "msg-no-role",
            &json!({"id": "p1", "messageID": "msg-no-role", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Default role should be "assistant"
        assert_eq!(convs[0].messages[0].role, "assistant");
    }

    #[test]
    fn scan_handles_multiple_parts_per_message() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-multi-part",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-multi",
            "role": "assistant",
            "sessionID": "sess-multi-part",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-multi-part", &message);

        // Multiple parts for one message
        write_part(
            &storage,
            "msg-multi",
            &json!({"id": "p1", "messageID": "msg-multi", "type": "text", "text": "First part"}),
        );
        write_part(
            &storage,
            "msg-multi",
            &json!({"id": "p2", "messageID": "msg-multi", "type": "reasoning", "text": "Reasoning part"}),
        );
        write_part(
            &storage,
            "msg-multi",
            &json!({"id": "p3", "messageID": "msg-multi", "type": "text", "text": "Third part"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        let content = &convs[0].messages[0].content;
        assert!(content.contains("First part"));
        assert!(content.contains("[Reasoning]"));
        assert!(content.contains("Third part"));
    }

    #[test]
    fn scan_extracts_timestamps() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-ts",
            "projectID": "proj-001",
            "time": {
                "created": 1733000000,
                "updated": 1733000200
            }
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-ts",
            "role": "user",
            "sessionID": "sess-ts",
            "time": {"created": 1733000050}
        });
        write_message(&storage, "sess-ts", &message);
        write_part(
            &storage,
            "msg-ts",
            &json!({"id": "p1", "messageID": "msg-ts", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].started_at, Some(1_733_000_000_000));
        assert_eq!(convs[0].ended_at, Some(1_733_000_200_000));
        assert_eq!(convs[0].messages[0].created_at, Some(1_733_000_050_000));
    }

    #[test]
    fn scan_uses_external_id_from_session_id() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "unique-session-id-123",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-001",
            "role": "user",
            "sessionID": "unique-session-id-123",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "unique-session-id-123", &message);
        write_part(
            &storage,
            "msg-001",
            &json!({"id": "p1", "messageID": "msg-001", "type": "text", "text": "Test"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs[0].external_id,
            Some("unique-session-id-123".to_string())
        );
    }

    #[test]
    fn scan_skips_invalid_session_json() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Create invalid session file
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(session_dir.join("invalid.json"), "not valid json").unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_skips_invalid_message_json() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({
            "id": "sess-invalid-msg",
            "projectID": "proj-001"
        });
        write_session(&storage, "proj-001", &session);

        // Create invalid message file
        let msg_dir = storage.join("message").join("sess-invalid-msg");
        fs::create_dir_all(&msg_dir).unwrap();
        fs::write(msg_dir.join("bad.json"), "not valid json").unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        // Should skip the session because no valid messages
        assert_eq!(convs.len(), 0);
    }

    // =====================================================
    // parse_session_file() Tests
    // =====================================================

    #[test]
    fn parse_session_file_parses_complete_session() {
        let dir = TempDir::new().unwrap();
        let session = json!({
            "id": "sess-parse",
            "title": "Parse Test",
            "directory": "/test/dir",
            "projectID": "proj-parse",
            "time": {
                "created": 1733000000,
                "updated": 1733000100
            }
        });
        let path = dir.path().join("session.json");
        fs::write(&path, session.to_string()).unwrap();

        let result = parse_session_file(&path).unwrap();
        assert_eq!(result.id, "sess-parse");
        assert_eq!(result.title, Some("Parse Test".to_string()));
        assert_eq!(result.directory, Some("/test/dir".to_string()));
        assert_eq!(result.project_id, Some("proj-parse".to_string()));
        assert!(result.time.is_some());
    }

    #[test]
    fn parse_session_file_handles_minimal_session() {
        let dir = TempDir::new().unwrap();
        let session = json!({"id": "minimal"});
        let path = dir.path().join("minimal.json");
        fs::write(&path, session.to_string()).unwrap();

        let result = parse_session_file(&path).unwrap();
        assert_eq!(result.id, "minimal");
        assert!(result.title.is_none());
        assert!(result.directory.is_none());
    }

    // =========================================================================
    // Edge case tests — malformed input robustness (br-2w98)
    // =========================================================================

    #[test]
    fn edge_empty_session_file_returns_no_conversations() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(session_dir.join("sess-empty.json"), "").unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_whitespace_only_session_file_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(session_dir.join("sess-ws.json"), "   \n\t  ").unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_truncated_session_json_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        fs::write(
            session_dir.join("sess-trunc.json"),
            r#"{"id": "sess-trunc", "title": "Trun"#,
        )
        .unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_invalid_utf8_session_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(
            session_dir.join("sess-bad-utf8.json"),
            b"\xff\xfe{\"id\":\"bad\"}",
        )
        .unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_bom_marker_at_session_file_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();

        let mut data = vec![0xEF, 0xBB, 0xBF];
        data.extend_from_slice(br#"{"id":"sess-bom","projectID":"proj-001"}"#);
        std::fs::write(session_dir.join("sess-bom.json"), &data).unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        // BOM may cause parse failure; connector should skip gracefully
        let convs = connector.scan(&ctx).unwrap();
        assert!(convs.len() <= 1);
    }

    #[test]
    fn edge_json_type_mismatch_in_session_file() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);
        let session_dir = storage.join("session").join("proj-001");
        fs::create_dir_all(&session_dir).unwrap();
        // id should be a string, give it a number
        fs::write(session_dir.join("sess-bad.json"), r#"{"id": 12345}"#).unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        // Should skip since id is not a string (serde will fail)
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_deeply_nested_part_json() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-deep", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-deep",
            "role": "user",
            "sessionID": "sess-deep",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-deep", &message);

        // Create a part with deeply nested extra data
        let mut nested = String::from(
            r#"{"id":"p-deep","messageID":"msg-deep","type":"text","text":"deep test","extra":"#,
        );
        for _ in 0..200 {
            nested.push_str(r#"{"a":"#);
        }
        nested.push_str(r#""leaf""#);
        for _ in 0..200 {
            nested.push('}');
        }
        nested.push('}');
        let part_dir = storage.join("part").join("msg-deep");
        fs::create_dir_all(&part_dir).unwrap();
        fs::write(part_dir.join("p-deep.json"), &nested).unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        // Should not stack overflow
        let result = connector.scan(&ctx);
        assert!(result.is_ok());
    }

    #[test]
    fn edge_large_part_text_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-large", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-large",
            "role": "user",
            "sessionID": "sess-large",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-large", &message);

        let large_text = "x".repeat(1_000_000);
        write_part(
            &storage,
            "msg-large",
            &json!({"id": "p-large", "messageID": "msg-large", "type": "text", "text": large_text}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.len() >= 1_000_000);
    }

    #[test]
    fn edge_null_bytes_in_part_content() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-null", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-null",
            "role": "user",
            "sessionID": "sess-null",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-null", &message);

        write_part(
            &storage,
            "msg-null",
            &json!({"id": "p-null", "messageID": "msg-null", "type": "text", "text": "hello\u{0000}world"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("hello"));
    }

    #[test]
    fn edge_whitespace_only_part_text_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-ws-part", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-ws",
            "role": "assistant",
            "sessionID": "sess-ws-part",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-ws-part", &message);

        // Part with only whitespace text
        write_part(
            &storage,
            "msg-ws",
            &json!({"id": "p-ws", "messageID": "msg-ws", "type": "text", "text": "   \n\t  "}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        // Message with only whitespace content should be skipped
        assert_eq!(convs.len(), 0);
    }

    // ---- OpenCode-specific edge cases ----

    #[test]
    fn edge_corrupted_message_file_skipped() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-corrupt", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        // Write a valid message and a corrupted one
        let valid_msg = json!({
            "id": "msg-valid",
            "role": "user",
            "sessionID": "sess-corrupt",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-corrupt", &valid_msg);
        write_part(
            &storage,
            "msg-valid",
            &json!({"id": "p1", "messageID": "msg-valid", "type": "text", "text": "Valid message"}),
        );

        // Corrupted message file
        let msg_dir = storage.join("message").join("sess-corrupt");
        fs::write(msg_dir.join("msg-corrupt.json"), "{{{{not json").unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        // Valid message should still be parsed; corrupted one skipped
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert!(convs[0].messages[0].content.contains("Valid message"));
    }

    #[test]
    fn edge_missing_part_directory_handled() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-nopart", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-nopartdir",
            "role": "user",
            "sessionID": "sess-nopart",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-nopart", &message);
        // Don't create part directory at all (not even the part/msg-nopartdir/ dir)

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        // Message without parts should be skipped (empty content)
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_part_with_no_type_field_ignored() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-notype", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-notype",
            "role": "assistant",
            "sessionID": "sess-notype",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-notype", &message);

        // Part without "type" field (falls through to _ => {} in match)
        write_part(
            &storage,
            "msg-notype",
            &json!({"id": "p-notype", "messageID": "msg-notype", "text": "No type field"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        // Part without type is ignored, message has no content, so session skipped
        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn edge_part_ordering_preserves_index_order() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        let session = json!({"id": "sess-order", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-order",
            "role": "assistant",
            "sessionID": "sess-order",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-order", &message);

        // Parts with explicit indices out of order
        write_part(
            &storage,
            "msg-order",
            &json!({"id": "p-c", "messageID": "msg-order", "type": "text", "text": "Third", "index": 3}),
        );
        write_part(
            &storage,
            "msg-order",
            &json!({"id": "p-a", "messageID": "msg-order", "type": "text", "text": "First", "index": 1}),
        );
        write_part(
            &storage,
            "msg-order",
            &json!({"id": "p-b", "messageID": "msg-order", "type": "text", "text": "Second", "index": 2}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        let content = &convs[0].messages[0].content;
        // Verify order: First before Second before Third
        let first_pos = content.find("First").unwrap();
        let second_pos = content.find("Second").unwrap();
        let third_pos = content.find("Third").unwrap();
        assert!(first_pos < second_pos);
        assert!(second_pos < third_pos);
    }

    #[test]
    fn edge_session_ended_at_uses_latest_available_message_timestamp() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Session with no explicit time metadata
        let session = json!({"id": "sess-mixed-ts", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        // Message with timestamp
        let timed_message = json!({
            "id": "msg-timed",
            "role": "user",
            "sessionID": "sess-mixed-ts",
            "time": {"created": 1733000000}
        });
        write_message(&storage, "sess-mixed-ts", &timed_message);
        write_part(
            &storage,
            "msg-timed",
            &json!({"id": "p-timed", "messageID": "msg-timed", "type": "text", "text": "Timestamped"}),
        );

        // Later message without timestamp (sorts after timestamped messages)
        let untimed_message = json!({
            "id": "msg-untimed",
            "role": "assistant",
            "sessionID": "sess-mixed-ts"
        });
        write_message(&storage, "sess-mixed-ts", &untimed_message);
        write_part(
            &storage,
            "msg-untimed",
            &json!({"id": "p-untimed", "messageID": "msg-untimed", "type": "text", "text": "No timestamp"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].started_at, Some(1_733_000_000_000));
        assert_eq!(convs[0].ended_at, Some(1_733_000_000_000));
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn edge_session_ended_at_falls_back_to_started_at_when_updated_missing() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Session has created time but no updated time
        let session = json!({
            "id": "sess-created-only",
            "projectID": "proj-001",
            "time": {"created": 1733000500}
        });
        write_session(&storage, "proj-001", &session);

        // Message has no timestamp
        let message = json!({
            "id": "msg-no-time",
            "role": "user",
            "sessionID": "sess-created-only"
        });
        write_message(&storage, "sess-created-only", &message);
        write_part(
            &storage,
            "msg-no-time",
            &json!({"id": "p-no-time", "messageID": "msg-no-time", "type": "text", "text": "Only session created time"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].started_at, Some(1_733_000_500_000));
        assert_eq!(convs[0].ended_at, Some(1_733_000_500_000));
    }

    #[test]
    fn edge_session_without_time_field() {
        let dir = TempDir::new().unwrap();
        let storage = create_opencode_storage(&dir);

        // Session with no time field at all
        let session = json!({"id": "sess-notime", "projectID": "proj-001"});
        write_session(&storage, "proj-001", &session);

        let message = json!({
            "id": "msg-notime",
            "role": "user",
            "sessionID": "sess-notime"
            // No time field
        });
        write_message(&storage, "sess-notime", &message);
        write_part(
            &storage,
            "msg-notime",
            &json!({"id": "p1", "messageID": "msg-notime", "type": "text", "text": "No timestamps"}),
        );

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(storage.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        // Timestamps should be None
        assert!(convs[0].started_at.is_none());
        assert!(convs[0].ended_at.is_none());
    }

    // =====================================================
    // SQLite Extraction Tests (v1.2+)
    // =====================================================

    /// Create a test SQLite database with the OpenCode v1.2+ schema.
    fn create_test_sqlite_db(dir: &Path) -> PathBuf {
        let db_path = dir.join("opencode.db");
        let conn = open_test_connection(&db_path);

        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                project_id TEXT,
                title TEXT,
                directory TEXT,
                time_created TEXT DEFAULT CURRENT_TIMESTAMP,
                time_updated TEXT DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL,
                time_created TEXT DEFAULT CURRENT_TIMESTAMP,
                time_updated TEXT DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL,
                time_created TEXT DEFAULT CURRENT_TIMESTAMP,
                time_updated TEXT DEFAULT CURRENT_TIMESTAMP
            );",
        )
        .unwrap();

        db_path
    }

    #[test]
    fn sqlite_wal_events_select_only_the_owner_and_honor_sidecar_exclusions() {
        use crate::connectors::sqlite_source::sidecar_path;

        let dir = TempDir::new().unwrap();
        let db = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db);
        conn.execute("INSERT INTO session (id) VALUES ('wal-session')")
            .unwrap();
        insert_v1_text_message(&conn, "wal-session", "message", "user", "WAL event");
        drop(conn);

        let wal = sidecar_path(&db, "-wal");
        let shm = sidecar_path(&db, "-shm");
        let unrelated = TempDir::new().unwrap();
        let unrelated_db = create_test_sqlite_db(unrelated.path());
        for ctx in [
            ScanContext::local_default(wal.clone(), None),
            ScanContext::with_roots(unrelated_db, vec![ScanRoot::local(wal.clone())], None),
        ] {
            let discovered = OpenCodeConnector.discover_source_files(&ctx).unwrap();
            assert_eq!(discovered[0].source_path, db);
            let conversations = OpenCodeConnector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1);
            assert_eq!(conversations[0].external_id.as_deref(), Some("wal-session"));
            for excluded in [&wal, &shm] {
                assert!(
                    OpenCodeConnector::sqlite_sources(&ctx, std::slice::from_ref(excluded))
                        .is_empty()
                );
            }
        }

        // Check the bundle without opening synthetic sidecars as SQLite.
        fs::write(&wal, []).unwrap();
        fs::write(&shm, []).unwrap();
        let ctx = ScanContext::local_default(wal.clone(), None);
        let sources = OpenCodeConnector::sqlite_sources(&ctx, &[]);
        let files: Vec<_> = sources[0]
            .files()
            .map(|file| (&file.source_path, file.required_for_reconstruction))
            .collect();
        assert_eq!(files, vec![(&db, true), (&wal, true), (&shm, false)]);
        let foreign = ScanContext::local_default(dir.path().join("other.db-wal"), None);
        assert!(OpenCodeConnector::sqlite_sources(&foreign, &[]).is_empty());
    }

    #[test]
    fn sqlite_read_failures_deliver_healthy_histories_and_skip_foreign_stores() {
        let dir = TempDir::new().unwrap();
        let db = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db);
        conn.execute("INSERT INTO session (id) VALUES ('healthy')")
            .unwrap();
        insert_v1_text_message(&conn, "healthy", "msg", "user", "still indexed");
        drop(conn);

        let foreign = dir.path().join("foreign.db");
        open_test_connection(&foreign)
            .execute("CREATE TABLE session (id TEXT)")
            .unwrap();
        let broken = dir.path().join("broken.db");
        fs::write(&broken, [0xff; 8192]).unwrap();

        let context = |paths: &[&Path]| {
            let roots = paths
                .iter()
                .map(|path| {
                    ScanRoot::remote(
                        path.to_path_buf(),
                        crate::types::Origin::remote("fixture"),
                        None,
                    )
                })
                .collect();
            ScanContext::with_roots(PathBuf::new(), roots, None)
        };
        let valid = context(&[&foreign, &db]);
        assert_eq!(OpenCodeConnector.scan(&valid).unwrap().len(), 1);
        assert!(
            OpenCodeConnector
                .discover_source_files(&valid)
                .unwrap()
                .iter()
                .all(|file| file.source_path != foreign)
        );

        let mixed = context(&[&broken, &foreign, &db]);
        let mut ids = Vec::new();
        let error = OpenCodeConnector
            .scan_with_callback(&mixed, &mut |conv| {
                ids.push(conv.external_id.unwrap());
                Ok(())
            })
            .unwrap_err();
        assert_eq!(ids, ["healthy"]);
        assert!(format!("{error:#}").contains("broken.db"));
        let error = OpenCodeConnector
            .scan_with_callback(&mixed, &mut |_| anyhow::bail!("consumer stopped"))
            .unwrap_err();
        assert_eq!(error.to_string(), "consumer stopped");
    }

    #[test]
    fn sqlite_extract_simple_session() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params!["sess-1", "proj-1", "Test Session", "/home/user/project"],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-1",
                "sess-1",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-1",
                "msg-1",
                "sess-1",
                r#"{"type":"text","text":"Hello world"}"#,
            ],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-2",
                "sess-1",
                r#"{"role":"assistant","time":{"created":1700000001000},"modelID":"claude-3"}"#,
            ],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-2",
                "msg-2",
                "sess-1",
                r#"{"type":"text","text":"Hi there!"}"#,
            ],
        )
        .unwrap();

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-1"));
        assert_eq!(convs[0].title.as_deref(), Some("Test Session"));
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].role, "user");
        assert_eq!(convs[0].messages[0].content, "Hello world");
        assert_eq!(convs[0].messages[1].role, "assistant");
        assert_eq!(convs[0].messages[1].content, "Hi there!");
        assert_eq!(convs[0].messages[1].author.as_deref(), Some("claude-3"));
    }

    #[test]
    fn sqlite_extract_incremental_skips_old_sessions_without_dropping_new() {
        use std::collections::HashSet;
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        let insert = |sid: &str, updated_ms: Option<i64>, msg_created_ms: i64, text: &str| {
            match updated_ms {
                Some(u) => conn
                    .execute_compat(
                        "INSERT INTO session (id, title, time_updated) VALUES (?1, ?2, ?3)",
                        params![sid, sid, u],
                    )
                    .unwrap(),
                None => conn
                    .execute_compat(
                        "INSERT INTO session (id, title, time_updated) VALUES (?1, ?2, NULL)",
                        params![sid, sid],
                    )
                    .unwrap(),
            };
            conn.execute_compat(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                params![
                    format!("{sid}-m"),
                    sid,
                    format!(r#"{{"role":"user","time":{{"created":{msg_created_ms}}}}}"#)
                ],
            )
            .unwrap();
            conn.execute_compat(
                "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    format!("{sid}-p"),
                    format!("{sid}-m"),
                    sid,
                    format!(r#"{{"type":"text","text":"{text}"}}"#)
                ],
            )
            .unwrap();
        };

        let old_ms = 1_700_000_000_000_i64;
        let new_ms = 1_700_000_900_000_i64;
        let cutoff = 1_700_000_500_000_i64;

        insert("old", Some(old_ms), old_ms, "old content");
        insert("new", Some(new_ms), new_ms, "new content");
        // No session time -> the keep filter must fall through to the per-message
        // time filter (kept when recent, dropped when old).
        insert("null-recent", None, new_ms, "null recent content");
        insert("null-old", None, old_ms, "null old content");
        drop(conn);

        // Full scan sees every session.
        let full = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        let full_ids: HashSet<String> = full.iter().filter_map(|c| c.external_id.clone()).collect();
        assert_eq!(
            full_ids,
            ["old", "new", "null-recent", "null-old"]
                .iter()
                .copied()
                .map(str::to_string)
                .collect()
        );

        // Incremental at the cutoff: known-old sessions are skipped without
        // decoding their parts; the recent + unknown-time-recent survive.
        let inc = OpenCodeConnector::extract_from_sqlite(&db_path, Some(cutoff), None).unwrap();
        let inc_ids: HashSet<String> = inc.iter().filter_map(|c| c.external_id.clone()).collect();
        assert_eq!(
            inc_ids,
            ["new", "null-recent"]
                .iter()
                .copied()
                .map(str::to_string)
                .collect(),
            "incremental keeps updated>=cutoff and unknown-time+recent-msg, drops the rest"
        );

        // The kept session's content is byte-identical to the full-scan version:
        // the decode-skip must not corrupt or lose a kept session's messages.
        let new_full = full
            .iter()
            .find(|c| c.external_id.as_deref() == Some("new"))
            .unwrap();
        let new_inc = inc
            .iter()
            .find(|c| c.external_id.as_deref() == Some("new"))
            .unwrap();
        assert_eq!(new_inc.messages.len(), new_full.messages.len());
        assert_eq!(new_inc.messages[0].content, new_full.messages[0].content);
        assert_eq!(new_inc.messages[0].content, "new content");
    }

    #[test]
    fn sqlite_extract_calls_progress_tick_during_scan() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, title) VALUES (?1, ?2)",
            params!["s", "s"],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params!["m", "s", r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params!["p", "m", "s", r#"{"type":"text","text":"hi"}"#],
        )
        .unwrap();
        drop(conn);

        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&ticks);
        let tick = move || {
            counter.fetch_add(1, Ordering::Relaxed);
        };
        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, Some(&tick)).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(
            ticks.load(Ordering::Relaxed) >= 1,
            "the scan progress tick must fire while decoding (cass#373 Variant A)"
        );
    }

    #[test]
    fn sqlite_extract_empty_db() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn sqlite_extract_skips_empty_messages() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        conn.execute_compat(
            "INSERT INTO session (id, title) VALUES (?1, ?2)",
            params!["sess-empty", "Empty Session"],
        )
        .unwrap();

        // Session with no messages should be skipped
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn sqlite_extract_with_tool_parts() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        conn.execute_compat(
            "INSERT INTO session (id, title) VALUES (?1, ?2)",
            params!["sess-tools", "Tool Session"],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params!["msg-t1", "sess-tools", r#"{"role":"assistant"}"#],
        )
        .unwrap();

        // Text part
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "p1",
                "msg-t1",
                "sess-tools",
                r#"{"type":"text","text":"Let me check that."}"#,
            ],
        )
        .unwrap();

        // Tool part with output
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "p2",
                "msg-t1",
                "sess-tools",
                r#"{"type":"tool","state":{"output":"file.rs: 42 lines"}}"#,
            ],
        )
        .unwrap();

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("Let me check that."));
        assert!(convs[0].messages[0].content.contains("[Tool Output]"));
        assert!(convs[0].messages[0].content.contains("file.rs: 42 lines"));
    }

    #[test]
    fn sqlite_extract_deduplicates_sessions() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        // Two sessions with different IDs
        for (sid, title) in &[("sess-a", "Session A"), ("sess-b", "Session B")] {
            conn.execute_compat(
                "INSERT INTO session (id, title) VALUES (?1, ?2)",
                params![*sid, *title],
            )
            .unwrap();
            conn.execute_compat(
                "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
                params![format!("msg-{sid}"), *sid, r#"{"role":"user"}"#],
            )
            .unwrap();
            conn.execute_compat(
                "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
                params![
                    format!("p-{sid}"),
                    format!("msg-{sid}"),
                    *sid,
                    r#"{"type":"text","text":"Hello"}"#,
                ],
            )
            .unwrap();
        }

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 2);
    }

    #[test]
    fn sqlite_extract_groups_bulk_scanned_messages_by_session() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        for session_id in ["sess-a", "sess-b"] {
            conn.execute_compat(
                "INSERT INTO session (id, title) VALUES (?1, ?2)",
                params![session_id, format!("Session {session_id}")],
            )
            .unwrap();
        }

        for (message_id, session_id, role, created_at) in [
            ("msg-a-late", "sess-a", "assistant", 30_i64),
            ("msg-b-only", "sess-b", "user", 20_i64),
            ("msg-a-early", "sess-a", "user", 10_i64),
        ] {
            conn.execute_compat(
                "INSERT INTO message (id, session_id, data, time_created)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    message_id,
                    session_id,
                    format!(r#"{{"role":"{role}"}}"#),
                    created_at
                ],
            )
            .unwrap();
            conn.execute_compat(
                "INSERT INTO part (id, message_id, session_id, data, time_created)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    format!("part-{message_id}"),
                    message_id,
                    session_id,
                    format!(r#"{{"type":"text","text":"content for {message_id}"}}"#),
                    created_at
                ],
            )
            .unwrap();
        }

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 2);

        let sess_a = convs
            .iter()
            .find(|conv| conv.external_id.as_deref() == Some("sess-a"))
            .expect("sess-a conversation");
        assert_eq!(sess_a.messages.len(), 2);
        assert_eq!(sess_a.messages[0].idx, 0);
        assert_eq!(sess_a.messages[0].content, "content for msg-a-early");
        assert_eq!(sess_a.messages[1].idx, 1);
        assert_eq!(sess_a.messages[1].content, "content for msg-a-late");

        let sess_b = convs
            .iter()
            .find(|conv| conv.external_id.as_deref() == Some("sess-b"))
            .expect("sess-b conversation");
        assert_eq!(sess_b.messages.len(), 1);
        assert_eq!(sess_b.messages[0].idx, 0);
        assert_eq!(sess_b.messages[0].content, "content for msg-b-only");
    }

    /// Test that SQLite extraction handles integer timestamps (epoch seconds)
    /// which Drizzle ORM may use instead of TEXT ISO 8601 strings.
    #[test]
    fn sqlite_extract_handles_integer_timestamps() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = open_test_connection(&db_path);

        // Create schema with INTEGER timestamp columns (Drizzle ORM integer mode)
        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                project_id TEXT,
                title TEXT,
                directory TEXT,
                time_created INTEGER,
                time_updated INTEGER
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL,
                time_created INTEGER,
                time_updated INTEGER
            );
            CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                data TEXT NOT NULL,
                time_created INTEGER,
                time_updated INTEGER
            );",
        )
        .unwrap();

        // Insert session with epoch second timestamps
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, time_created, time_updated) VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["sess-int", "proj-1", "Integer TS Session", 1700000000_i64, 1700000100_i64],
        ).unwrap();

        conn.execute_compat(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            params!["msg-int", "sess-int", r#"{"role":"user"}"#, 1700000050_i64],
        )
        .unwrap();

        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-int",
                "msg-int",
                "sess-int",
                r#"{"type":"text","text":"Integer timestamps!"}"#,
            ],
        )
        .unwrap();

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        // Epoch seconds should be normalized to milliseconds
        assert_eq!(convs[0].started_at, Some(1_700_000_000_000));
        assert_eq!(convs[0].ended_at, Some(1_700_000_100_000));
        assert!(convs[0].messages[0].content.contains("Integer timestamps!"));
    }

    #[test]
    fn sqlite_extract_metadata_includes_source() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);

        conn.execute_compat(
            "INSERT INTO session (id, project_id, title) VALUES (?1, ?2, ?3)",
            params!["sess-meta", "proj-meta", "Meta Session"],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params!["msg-meta", "sess-meta", r#"{"role":"user"}"#],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "p-meta",
                "msg-meta",
                "sess-meta",
                r#"{"type":"text","text":"Test"}"#,
            ],
        )
        .unwrap();

        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].metadata["source"], "sqlite");
        assert_eq!(convs[0].metadata["project_id"], "proj-meta");
    }

    // =====================================================
    // normalize_sqlite_ts_value() Tests
    // =====================================================

    #[test]
    fn normalize_sqlite_ts_value_integer_epoch_seconds() {
        let val = SqliteValue::Integer(1_700_000_000);
        assert_eq!(normalize_sqlite_ts_value(&val), Some(1_700_000_000_000));
    }

    #[test]
    fn normalize_sqlite_ts_value_integer_epoch_millis() {
        let val = SqliteValue::Integer(1_700_000_000_000);
        // Already in ms range, should pass through
        assert_eq!(normalize_sqlite_ts_value(&val), Some(1_700_000_000_000));
    }

    #[test]
    fn normalize_sqlite_ts_value_text_sqlite_format() {
        let val = SqliteValue::Text("2024-01-15 14:30:00".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        // Should parse to 2024-01-15T14:30:00 UTC epoch millis
        assert_eq!(result, 1_705_329_000_000);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_iso8601_t_separator() {
        let val = SqliteValue::Text("2024-01-15T14:30:00".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_705_329_000_000);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_fractional_seconds() {
        let val = SqliteValue::Text("2024-01-15 14:30:00.123".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_705_329_000_123);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_t_fractional() {
        let val = SqliteValue::Text("2024-01-15T14:30:00.456".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_705_329_000_456);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_rfc3339_z() {
        let val = SqliteValue::Text("2024-01-15T14:30:00Z".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_705_329_000_000);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_rfc3339_offset() {
        let val = SqliteValue::Text("2024-01-15T14:30:00+00:00".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_705_329_000_000);
    }

    #[test]
    fn normalize_sqlite_ts_value_text_integer_string() {
        let val = SqliteValue::Text("1700000000".into());
        let result = normalize_sqlite_ts_value(&val).unwrap();
        assert_eq!(result, 1_700_000_000_000);
    }

    #[test]
    fn normalize_sqlite_ts_value_null() {
        let val = SqliteValue::Null;
        assert_eq!(normalize_sqlite_ts_value(&val), None);
    }

    #[test]
    fn normalize_sqlite_ts_value_unparseable_text() {
        let val = SqliteValue::Text("not a date".into());
        assert_eq!(normalize_sqlite_ts_value(&val), None);
    }

    #[test]
    fn normalize_sqlite_ts_value_empty_text() {
        let val = SqliteValue::Text("".into());
        assert_eq!(normalize_sqlite_ts_value(&val), None);
    }

    #[test]
    fn normalize_sqlite_ts_value_real() {
        let val = SqliteValue::Float(1_700_000_000.5);
        assert_eq!(normalize_sqlite_ts_value(&val), Some(1_700_000_000_000));
    }

    // =====================================================
    // Regression: issue #174 — SQLite DB discovery
    // =====================================================

    /// Regression for issue #174: the candidate list must put XDG paths
    /// reachable from `$HOME` ahead of `dirs::data_local_dir()` so macOS
    /// users (where `data_local_dir()` resolves to `~/Library/Application
    /// Support`) still have their canonical `~/.local/share/opencode/
    /// opencode.db` found. The explicit override must always win.
    #[test]
    fn sqlite_db_candidates_from_orders_home_xdg_before_platform_dirs() {
        let home = PathBuf::from("/home/testuser");
        let xdg_data = PathBuf::from("/var/lib/xdg");
        let xdg_config = PathBuf::from("/etc/xdg");

        // No override → home-XDG paths must come first.
        let list = OpenCodeConnector::sqlite_db_candidates_from(
            None,
            Some(&home),
            Some(&xdg_data),
            Some(&xdg_config),
        );
        assert_eq!(list.len(), 4);
        assert_eq!(list[0], home.join(".local/share/opencode/opencode.db"));
        assert_eq!(list[1], home.join(".config/opencode/opencode.db"));
        assert_eq!(list[2], xdg_data.join("opencode/opencode.db"));
        assert_eq!(list[3], xdg_config.join("opencode/opencode.db"));

        // Explicit override always wins.
        let override_path = PathBuf::from("/custom/opencode.db");
        let list = OpenCodeConnector::sqlite_db_candidates_from(
            Some(override_path.clone()),
            Some(&home),
            Some(&xdg_data),
            Some(&xdg_config),
        );
        assert_eq!(list[0], override_path);
        assert_eq!(list.len(), 5);
    }

    /// Regression for issue #174: when two dirs helpers resolve to the
    /// same path (common on macOS where config_dir == data_local_dir),
    /// the candidate list must deduplicate while preserving priority.
    #[test]
    fn sqlite_db_candidates_from_deduplicates_overlapping_roots() {
        let home = PathBuf::from("/Users/testuser");
        // On macOS, both of these map to ~/Library/Application Support.
        let overlap = PathBuf::from("/Users/testuser/Library/Application Support");
        let list = OpenCodeConnector::sqlite_db_candidates_from(
            None,
            Some(&home),
            Some(&overlap),
            Some(&overlap),
        );
        // 2 home-XDG paths + 1 overlap path (deduplicated) = 3.
        assert_eq!(list.len(), 3, "list = {list:?}");
        assert_eq!(list[0], home.join(".local/share/opencode/opencode.db"));
        assert_eq!(list[1], home.join(".config/opencode/opencode.db"));
        assert_eq!(list[2], overlap.join("opencode/opencode.db"));
    }

    /// Regression for issue #174: when the caller passes an explicit
    /// directory that contains `opencode.db`, the scanner must discover
    /// it. This is the ctx.data_dir-as-parent path.
    #[test]
    fn scan_finds_sqlite_db_when_data_dir_is_db_parent() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params![
                "sess-parent",
                "proj-p",
                "Parent Session",
                "/home/user/parent",
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-parent",
                "sess-parent",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-parent",
                "msg-parent",
                "sess-parent",
                r#"{"type":"text","text":"Parent content"}"#,
            ],
        )
        .unwrap();

        // Pass the parent directory (not the .db file itself).
        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-parent"));
    }

    /// Regression for issue #174: when the caller passes an explicit
    /// scan root (use_default_detection() == false) that does NOT
    /// contain opencode.db, the scanner must still find a DB via the
    /// ctx.data_dir-as-parent candidate if one is present.
    #[test]
    fn scan_finds_sqlite_db_via_data_dir_even_with_explicit_scan_roots() {
        use crate::connectors::scan::ScanRoot;

        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params![
                "sess-roots",
                "proj-roots",
                "Roots Session",
                "/home/user/roots",
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-roots",
                "sess-roots",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-roots",
                "msg-roots",
                "sess-roots",
                r#"{"type":"text","text":"Roots content"}"#,
            ],
        )
        .unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::with_roots(
            dir.path().to_path_buf(),
            vec![ScanRoot::local(dir.path().to_path_buf())],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(
            convs.len(),
            1,
            "explicit scan_roots must still check ctx.data_dir for opencode.db"
        );
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-roots"));
    }

    #[test]
    fn scan_finds_sqlite_db_with_explicit_config_root() {
        use crate::connectors::scan::ScanRoot;

        let dir = TempDir::new().unwrap();
        let config_root = dir.path().join(".config");
        let opencode_dir = config_root.join("opencode");
        std::fs::create_dir_all(&opencode_dir).unwrap();

        let db_path = create_test_sqlite_db(&opencode_dir);
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params![
                "sess-config",
                "proj-config",
                "Config Session",
                "/home/user/config",
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-config",
                "sess-config",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-config",
                "msg-config",
                "sess-config",
                r#"{"type":"text","text":"Config content"}"#,
            ],
        )
        .unwrap();

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::with_roots(
            dir.path().to_path_buf(),
            vec![ScanRoot::local(config_root)],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-config"));
    }

    /// Regression: when `ctx.data_dir` points directly at an
    /// `opencode.db` FILE (not the parent directory), the scanner must
    /// use it as-is — without trying to join `opencode.db` onto it
    /// again (which would produce a nonsense candidate like
    /// `/path/to/opencode.db/opencode.db`).
    #[test]
    fn scan_accepts_data_dir_as_direct_db_file() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params![
                "sess-direct",
                "proj-direct",
                "Direct Session",
                "/home/user/direct",
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-direct",
                "sess-direct",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-direct",
                "msg-direct",
                "sess-direct",
                r#"{"type":"text","text":"Direct content"}"#,
            ],
        )
        .unwrap();

        let connector = OpenCodeConnector::new();
        // Pass the db file itself as data_dir.
        let ctx = ScanContext::local_default(db_path.clone(), None);
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("sess-direct"));
    }

    /// Regression: a nonexistent `.db` path passed as `ctx.data_dir`
    /// must not be silently treated as a directory (which would have
    /// produced a bogus `/path/to/missing.db/opencode.db` candidate in
    /// an earlier draft). The scanner simply finds nothing.
    #[test]
    fn scan_handles_nonexistent_db_path_in_data_dir() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("missing.db");
        // No file on disk at `missing`.

        let connector = OpenCodeConnector::new();
        let ctx = ScanContext::with_roots(
            missing,
            vec![crate::connectors::scan::ScanRoot::local(
                dir.path().to_path_buf(),
            )],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();
        assert!(
            convs.is_empty(),
            "nonexistent .db path should not produce sessions"
        );
    }

    /// Regression for cass#357: a remote-mirror scan root must never pull the
    /// local machine's canonical home/XDG `opencode.db` into its scan. The
    /// caller attributes everything returned by that invocation to the remote
    /// source, so a home fallback double-indexes local sessions under the
    /// remote `source_id`.
    #[test]
    fn remote_scan_root_does_not_include_local_default_dbs() {
        let dir = TempDir::new().unwrap();
        let mirror = dir.path().join("remotes/studio/mirror/opencode");
        fs::create_dir_all(&mirror).unwrap();
        let db_path = create_test_sqlite_db(&mirror);
        let conn = open_test_connection(&db_path);
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params![
                "sess-remote",
                "proj-r",
                "Remote Session",
                "/home/remote/project"
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                "msg-remote",
                "sess-remote",
                r#"{"role":"user","time":{"created":1700000000000}}"#,
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                "part-remote",
                "msg-remote",
                "sess-remote",
                r#"{"type":"text","text":"Remote content"}"#,
            ],
        )
        .unwrap();

        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::remote(
                mirror.clone(),
                crate::types::Origin::remote("studio"),
                None,
            )],
            None,
        );
        assert!(
            !OpenCodeConnector::allow_local_default_dbs(&ctx),
            "a remote scan root must disable the home/XDG DB fallback (cass#357)"
        );

        let connector = OpenCodeConnector::new();
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(
            convs
                .iter()
                .filter(|c| c.external_id.as_deref() == Some("sess-remote"))
                .count(),
            1,
            "the remote mirror's own DB must still be scanned"
        );
        for conv in &convs {
            assert!(
                conv.source_path.starts_with(&mirror),
                "remote-context scan leaked a session outside the mirror root (cass#357): {}",
                conv.source_path.display()
            );
        }
        // Discovery must stay in lockstep with scan (trait contract).
        let discovered = connector.discover_source_files(&ctx).unwrap();
        for file in &discovered {
            assert!(
                file.source_path.starts_with(&mirror),
                "remote-context discovery leaked a source outside the mirror root (cass#357): {}",
                file.source_path.display()
            );
        }
    }

    /// Companion to the cass#357 guard: local explicit roots (and empty
    /// roots, i.e. default detection) must keep the issue #174 home/XDG DB
    /// fallback, and any remote root in the mix disables it.
    #[test]
    fn local_scan_roots_keep_default_db_fallback() {
        let dir = TempDir::new().unwrap();
        let local_ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(dir.path().to_path_buf())],
            None,
        );
        assert!(OpenCodeConnector::allow_local_default_dbs(&local_ctx));

        let default_ctx = ScanContext::local_default(PathBuf::new(), None);
        assert!(OpenCodeConnector::allow_local_default_dbs(&default_ctx));

        let mixed_ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::local(dir.path().to_path_buf()),
                ScanRoot::remote(
                    dir.path().join("mirror"),
                    crate::types::Origin::remote("laptop"),
                    None,
                ),
            ],
            None,
        );
        assert!(
            !OpenCodeConnector::allow_local_default_dbs(&mixed_ctx),
            "any remote root disables the local-default fallback"
        );
    }

    // =====================================================
    // OpenCode 2.x session_v2 / session_message (cass GH #504)
    // =====================================================

    /// Adds OpenCode 2.x tables (columns as in OpenCode v2.0.16's
    /// packages/core/src/session/sql.ts) to a test db.
    fn add_opencode_v2_tables(db_path: &Path, with_session_v2: bool) {
        let conn = open_test_connection(db_path);
        if with_session_v2 {
            conn.execute_batch(
                "CREATE TABLE session_v2 (
                    id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    parent_id TEXT,
                    slug TEXT NOT NULL,
                    directory TEXT NOT NULL,
                    title TEXT,
                    version TEXT NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    time_archived INTEGER
                );",
            )
            .unwrap();
        }
        conn.execute_batch(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );",
        )
        .unwrap();
    }

    fn insert_v2_session(conn: &Connection, id: &str, title: &str, updated_ms: i64) {
        conn.execute_compat(
            "INSERT INTO session_v2 (id, project_id, slug, directory, title, version, time_created, time_updated)
             VALUES (?1, 'proj-2', ?2, '/work/v2', ?3, '2.0.16', ?4, ?5)",
            params![id, format!("slug-{id}"), title, updated_ms, updated_ms],
        )
        .unwrap();
    }

    fn insert_v2_message(conn: &Connection, session_id: &str, seq: i64, kind: &str, data: &str) {
        conn.execute_compat(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                format!("msg_{session_id}_{seq}"),
                session_id,
                kind,
                seq,
                1_700_000_000_000_i64 + seq * 1_000,
                1_700_000_000_000_i64 + seq * 1_000,
                data
            ],
        )
        .unwrap();
    }

    fn add_opencode_v2_parts(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE session_part (
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                call_id TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (message_id, ordinal),
                FOREIGN KEY (message_id) REFERENCES session_message(id) ON DELETE CASCADE,
                FOREIGN KEY (session_id) REFERENCES session_v2(id) ON DELETE CASCADE
            );",
        )
        .unwrap();
    }

    fn insert_v2_part(
        conn: &Connection,
        session_id: &str,
        seq: i64,
        ordinal: i64,
        data: serde_json::Value,
    ) {
        conn.execute_compat(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, time_created, time_updated, data)
             VALUES (?1, ?2, ?3, ?4, 1700000000000, 1700000000000, ?5)",
            params![
                format!("msg_{session_id}_{seq}"),
                session_id,
                ordinal,
                data["type"].as_str().unwrap(),
                data.to_string()
            ],
        )
        .unwrap();
    }

    fn insert_v1_text_message(
        conn: &Connection,
        session_id: &str,
        id: &str,
        role: &str,
        text: &str,
    ) {
        conn.execute_compat(
            "INSERT INTO message (id, session_id, data) VALUES (?1, ?2, ?3)",
            params![
                id,
                session_id,
                format!(r#"{{"role":"{role}","time":{{"created":1600000000000}}}}"#),
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO part (id, message_id, session_id, data) VALUES (?1, ?2, ?3, ?4)",
            params![
                format!("part-{id}"),
                id,
                session_id,
                serde_json::json!({"type": "text", "text": text}).to_string(),
            ],
        )
        .unwrap();
    }

    #[test]
    fn sqlite_v2_session_only_in_session_v2_is_indexed_in_seq_order() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        insert_v2_session(&conn, "ses_v2only", "Created on 2.x", 1_700_000_100_000);
        // seq, not insertion order or timestamps, is the transcript order.
        insert_v2_message(
            &conn,
            "ses_v2only",
            2,
            "assistant",
            r#"{"agent":"build","model":{"id":"gpt-5","providerID":"openai"},"time":{"created":1700000002000},
                "content":[
                  {"type":"reasoning","text":"think first"},
                  {"type":"text","text":"the answer"},
                  {"type":"tool","id":"call_1","name":"read","state":{"status":"completed","input":{"path":"a.rs"},
                   "content":[{"type":"text","text":"tool result line"},{"type":"file","uri":"file:///a.png","mime":"image/png"}]},
                   "time":{"created":1700000002000}}]}"#,
        );
        insert_v2_message(
            &conn,
            "ses_v2only",
            1,
            "user",
            r#"{"text":"find the v2only phrase","time":{"created":1700000001000}}"#,
        );
        insert_v2_message(
            &conn,
            "ses_v2only",
            0,
            "agent-switched",
            r#"{"agent":"build","time":{"created":1700000000000}}"#,
        );
        insert_v2_message(
            &conn,
            "ses_v2only",
            3,
            "idle",
            r#"{"outcome":"succeeded","time":{"created":1700000003000}}"#,
        );
        drop(conn);

        let extracted = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(extracted.len(), 1);
        let session = &extracted[0];
        assert_eq!(session.external_id.as_deref(), Some("ses_v2only"));
        assert_eq!(session.title.as_deref(), Some("Created on 2.x"));
        assert_eq!(session.workspace, Some(PathBuf::from("/work/v2")));
        assert_eq!(session.metadata["opencode_schema"], "v2");
        assert_eq!(
            session.messages.len(),
            2,
            "idle and agent-switched rows carry no text"
        );
        assert_eq!(session.messages[0].role, "user");
        assert_eq!(session.messages[0].content, "find the v2only phrase");
        assert_eq!(session.messages[0].created_at, Some(1_700_000_001_000));
        assert_eq!(session.messages[1].role, "assistant");
        assert_eq!(session.messages[1].author.as_deref(), Some("gpt-5"));
        assert_eq!(
            session.messages[1].content,
            "[Reasoning]\nthink first\n\nthe answer\n\n[Tool Output]\ntool result line"
        );
        assert_eq!(session.messages[1].extra["seq"], 2);
        assert_eq!(session.messages[1].extra["type"], "assistant");
        assert_eq!(session.messages[1].invocations.len(), 1);
        assert_eq!(session.messages[1].invocations[0].kind, "tool");
        assert_eq!(session.messages[1].invocations[0].name, "read");
        assert_eq!(
            session.messages[1].invocations[0].call_id.as_deref(),
            Some("call_1")
        );
        assert_eq!(
            session.messages[1].invocations[0].arguments,
            Some(json!({"path": "a.rs"}))
        );
        assert_eq!(
            (session.messages[0].idx, session.messages[1].idx),
            (0, 1),
            "messages are reindexed in seq order"
        );
    }

    #[test]
    fn sqlite_v2_session_parts_restore_assistant_content_invocations_and_usage() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "ses_parts", "OpenCode 2.4.4", 1_700_000_100_000);
        let tokens =
            json!({"input":15539,"output":62,"reasoning":7,"cache":{"read":2048,"write":13}});
        insert_v2_message(
            &conn,
            "ses_parts",
            3,
            "assistant",
            &json!({
                "content": [], "agent": "build", "finish": "tool-calls", "cost": 0.0015,
                "time": {"created": 1700000002409_i64, "completed": 1700000003917_i64},
                "model": {"id": "provider/model-id", "providerID": "openrouter", "variant": "high"},
                "tokens": tokens
            })
            .to_string(),
        );
        insert_v2_message(
            &conn,
            "ses_parts",
            1,
            "user",
            r#"{"text":"check the build"}"#,
        );
        insert_v2_message(
            &conn,
            "ses_parts",
            2,
            "synthetic",
            r#"{"text":"attached context"}"#,
        );
        // Neither insertion order, lexicographic ordinal order nor timestamps
        // describe the assistant's part order after the session_part migration.
        insert_v2_part(
            &conn,
            "ses_parts",
            3,
            12,
            json!({"type":"text","text":"build verified"}),
        );
        insert_v2_part(
            &conn,
            "ses_parts",
            3,
            2,
            json!({"type":"reasoning","text":"inspect first"}),
        );
        insert_v2_part(
            &conn,
            "ses_parts",
            3,
            7,
            json!({"type":"tool","id":"call_build","name":"execute","executed":false,
                "state":{"status":"completed","input":{"command":"cargo test"},
                "content":[{"type":"text","text":"tests passed"},{"type":"file","uri":"file:///report.png"}]}}),
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        let messages = &convs[0].messages;
        assert_eq!(messages.len(), 3, "assistant parts must not disappear");
        assert_eq!(messages[0].content, "check the build");
        assert_eq!(messages[1].content, "attached context");
        assert_eq!(messages[1].role, "user");
        let assistant = &messages[2];
        assert_eq!(assistant.idx, 2);
        assert_eq!(assistant.role, "assistant");
        assert_eq!(assistant.author.as_deref(), Some("provider/model-id"));
        assert_eq!(assistant.created_at, Some(1_700_000_002_409));
        assert_eq!(
            assistant.content,
            "[Reasoning]\ninspect first\n\n[Tool Output]\ntests passed\n\nbuild verified"
        );
        assert_eq!(assistant.extra["message_id"], "msg_ses_parts_3");
        assert_eq!(assistant.extra["seq"], 3);
        assert_eq!(assistant.extra["modelID"], "provider/model-id");
        assert_eq!(assistant.extra["providerID"], "openrouter");
        assert_eq!(assistant.extra["tokens"], tokens);
        assert_eq!(assistant.extra["cass"]["tool_call_count"], 1);
        assert_eq!(assistant.invocations.len(), 1);
        assert_eq!(assistant.invocations[0].name, "execute");
        assert_eq!(
            assistant.invocations[0].call_id.as_deref(),
            Some("call_build")
        );
        assert_eq!(
            assistant.invocations[0].arguments,
            Some(json!({"command":"cargo test"}))
        );
    }

    #[test]
    fn sqlite_v2_session_parts_preserve_inline_only_and_tool_only_turns() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "ses_mixed", "Mixed layouts", 1_700_000_100_000);
        insert_v2_message(
            &conn,
            "ses_mixed",
            1,
            "assistant",
            r#"{"content":[{"type":"text","text":"inline only"}]}"#,
        );
        for (seq, data) in [
            (2, "{}"),
            (3, r#"{"content":null}"#),
            (4, r#"{"content":[]}"#),
        ] {
            insert_v2_message(&conn, "ses_mixed", seq, "assistant", data);
            insert_v2_part(
                &conn,
                "ses_mixed",
                seq,
                0,
                json!({"type":"tool","id":format!("call_{seq}"),
                "name":"read","state":{"status":"pending","input":{"path":"src/lib.rs"},"content":[]}}),
            );
        }
        insert_v2_message(&conn, "ses_mixed", 5, "assistant", r#"{"content":[]}"#);
        insert_v2_message(&conn, "ses_mixed", 6, "user", r#"{"text":""}"#);
        insert_v2_part(
            &conn,
            "ses_mixed",
            6,
            0,
            json!({"type":"text","text":"not assistant content"}),
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        let messages = &convs[0].messages;
        assert_eq!(messages.len(), 4, "genuinely empty messages stay omitted");
        assert_eq!(messages[0].content, "inline only");
        assert!(messages[0].invocations.is_empty());
        for (index, message) in messages.iter().enumerate().skip(1) {
            assert_eq!(message.content, "[Tool: read]");
            assert_eq!(message.invocations.len(), 1);
            assert_eq!(
                message.invocations[0].call_id,
                Some(format!("call_{}", index + 1))
            );
            assert_eq!(message.extra["cass"]["tool_call_count"], 1);
        }
    }

    #[test]
    fn sqlite_v2_session_parts_append_inline_after_ordered_parts() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        insert_v2_session(
            &conn,
            "ses_hybrid",
            "Downgraded then upgraded",
            1_700_000_100_000,
        );
        insert_v2_message(
            &conn,
            "ses_hybrid",
            1,
            "assistant",
            &json!({
                "content": [
                    {"type":"text", "text":"inline continuation"},
                    {"type":"tool", "id":"call_inline", "name":"write",
                     "state":{"status":"completed", "input":{"path":"inline.txt"},
                              "content":[{"type":"text", "text":"inline output"}]}}
                ],
                "tokens":{"input":21, "output":9}
            })
            .to_string(),
        );
        // OpenCode keeps existing parts when a downgraded build appends inline
        // content. Ordinals, rather than insertion order, place them first.
        insert_v2_part(
            &conn,
            "ses_hybrid",
            1,
            12,
            json!({"type":"text", "text":"stored end"}),
        );
        insert_v2_part(
            &conn,
            "ses_hybrid",
            1,
            2,
            json!({"type":"reasoning", "text":"stored start"}),
        );
        insert_v2_part(
            &conn,
            "ses_hybrid",
            1,
            7,
            json!({"type":"tool", "id":"call_split", "name":"read",
                   "state":{"status":"completed", "input":{"path":"split.txt"},
                            "content":[{"type":"text", "text":"stored output"}]}}),
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        let message = &convs[0].messages[0];
        assert_eq!(
            message.content,
            "[Reasoning]\nstored start\n\n[Tool Output]\nstored output\n\nstored end\n\ninline continuation\n\n[Tool Output]\ninline output"
        );
        assert_eq!(message.extra["tokens"], json!({"input":21, "output":9}));
        assert_eq!(message.extra["cass"]["tool_call_count"], 2);
        assert_eq!(message.invocations.len(), 2);
        assert_eq!(
            message.invocations[0].call_id.as_deref(),
            Some("call_split")
        );
        assert_eq!(
            message.invocations[0].arguments,
            Some(json!({"path":"split.txt"}))
        );
        assert_eq!(
            message.invocations[1].call_id.as_deref(),
            Some("call_inline")
        );
        assert_eq!(
            message.invocations[1].arguments,
            Some(json!({"path":"inline.txt"}))
        );
    }

    #[test]
    fn sqlite_v2_session_parts_preserve_tool_errors_with_optional_output() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "ses_errors", "Failed tools", 1_700_000_100_000);
        for seq in [1, 2] {
            insert_v2_message(&conn, "ses_errors", seq, "assistant", r#"{"content":[]}"#);
            let mut state = json!({
                "status":"error", "input":{"path":"missing.txt"},
                "error":{"type":"UnknownError", "message":format!("tool failure {seq}")}
            });
            if seq == 2 {
                state["content"] = json!([
                    {"type":"text", "text":"partial output"},
                    {"type":"file", "uri":"file:///partial.png"}
                ]);
            }
            insert_v2_part(
                &conn,
                "ses_errors",
                seq,
                0,
                json!({"type":"tool", "id":format!("call_{seq}"), "name":"read", "state":state}),
            );
        }
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        let messages = &convs[0].messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "[Tool Error]\ntool failure 1");
        assert_eq!(
            messages[1].content,
            "[Tool Output]\npartial output\n\n[Tool Error]\ntool failure 2"
        );
        for (index, message) in messages.iter().enumerate() {
            assert_eq!(message.role, "assistant");
            assert_eq!(message.invocations.len(), 1);
            assert_eq!(
                message.invocations[0].call_id,
                Some(format!("call_{}", index + 1))
            );
            assert_eq!(
                message.invocations[0].arguments,
                Some(json!({"path":"missing.txt"}))
            );
        }
    }

    #[test]
    fn sqlite_v2_session_parts_require_only_message_ordinal_and_data_columns() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE session_part (message_id TEXT, ordinal INTEGER, data TEXT);",
        )
        .unwrap();
        insert_v2_session(&conn, "ses_minimal", "Minimal parts", 1_700_000_100_000);
        insert_v2_message(&conn, "ses_minimal", 1, "assistant", r#"{"content":[]}"#);
        conn.execute("INSERT INTO session_part VALUES ('msg_ses_minimal_1', 0, '{\"type\":\"text\",\"text\":\"minimal schema answer\"}')").unwrap();
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages[0].content, "minimal schema answer");
    }

    #[test]
    fn sqlite_v2_session_parts_skip_malformed_json_but_propagate_read_errors() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "ses_bad_part", "One bad part", 1_700_000_100_000);
        insert_v2_message(
            &conn,
            "ses_bad_part",
            1,
            "assistant",
            r#"{"content":[{"type":"text","text":"inline tail"}]}"#,
        );
        insert_v2_part(
            &conn,
            "ses_bad_part",
            1,
            0,
            json!({"type":"text","text":"bad"}),
        );
        insert_v2_part(
            &conn,
            "ses_bad_part",
            1,
            1,
            json!({"type":"text","text":"kept after bad part"}),
        );
        conn.execute("UPDATE session_part SET data='{broken' WHERE ordinal=0")
            .unwrap();
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].messages[0].content,
            "kept after bad part\n\ninline tail"
        );

        let conn = open_test_connection(&db_path);
        conn.execute("UPDATE session_part SET data=x'80' WHERE ordinal=0")
            .unwrap();
        drop(conn);
        let error = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap_err();
        assert!(format!("{error:#}").contains("session_part"));
    }

    #[test]
    fn sqlite_v2_session_parts_do_not_read_unselected_sessions() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        for (id, updated) in [
            ("ses_old", 1_600_000_000_000),
            ("ses_new", 1_700_000_100_000),
        ] {
            insert_v2_session(&conn, id, id, updated);
            insert_v2_message(&conn, id, 1, "assistant", r#"{"content":[]}"#);
            insert_v2_part(&conn, id, 1, 0, json!({"type":"text","text":id}));
        }
        conn.execute("UPDATE session_part SET data=x'80' WHERE session_id='ses_old'")
            .unwrap();
        let selected = HashSet::from(["ses_new".to_string()]);
        let messages = OpenCodeConnector::load_sqlite_v2_messages_by_session(
            &conn,
            true,
            Some(&selected),
            None,
        )
        .unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages["ses_new"][0].content, "ses_new");
        assert!(
            OpenCodeConnector::load_sqlite_v2_messages_by_session(
                &conn,
                true,
                Some(&HashSet::new()),
                None
            )
            .unwrap()
            .is_empty()
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, Some(1_700_000_000_000), None)
            .unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("ses_new"));
        assert_eq!(convs[0].messages[0].content, "ses_new");
        assert!(OpenCodeConnector::extract_from_sqlite(&db_path, None, None).is_err());
    }

    #[test]
    fn sqlite_v2_session_parts_migration_reads_one_committed_snapshot() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        let mode: String = conn
            .query_row_map("PRAGMA journal_mode=WAL", &[], |row| row.get_typed(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        add_opencode_v2_parts(&conn);
        insert_v2_session(
            &conn,
            "ses_migration",
            "Concurrent migration",
            1_700_000_100_000,
        );
        let inline = vec![
            json!({"type":"text", "text":"before migration"}),
            json!({"type":"tool", "id":"call_migrated", "name":"read",
                   "state":{"status":"pending", "input":{"path":"file.txt"}}}),
        ];
        insert_v2_message(
            &conn,
            "ses_migration",
            1,
            "assistant",
            &json!({"content":inline, "model":{"id":"old-model"},
                    "tokens":{"input":11, "output":3}})
            .to_string(),
        );
        drop(conn);

        let ticks = AtomicUsize::new(0);
        let tick = || {
            // The first tick precedes the session's envelope query; the next
            // runs after that query and before its session_part lookup.
            if ticks.fetch_add(1, Ordering::SeqCst) != 1 {
                return;
            }
            let writer = open_test_connection(&db_path);
            writer.execute("BEGIN IMMEDIATE").unwrap();
            for (ordinal, item) in inline.iter().enumerate() {
                insert_v2_part(
                    &writer,
                    "ses_migration",
                    1,
                    i64::try_from(ordinal).unwrap(),
                    item.clone(),
                );
            }
            insert_v2_part(
                &writer,
                "ses_migration",
                1,
                2,
                json!({"type":"text", "text":"after migration"}),
            );
            writer
                .execute_compat(
                    "UPDATE session_message SET data=?1 WHERE id='msg_ses_migration_1'",
                    params![
                        json!({"content":[], "model":{"id":"new-model"},
                               "tokens":{"input":31, "output":7}})
                        .to_string()
                    ],
                )
                .unwrap();
            writer.execute("COMMIT").unwrap();
        };

        let snapshot = OpenCodeConnector::extract_from_sqlite(&db_path, None, Some(&tick)).unwrap();
        assert!(ticks.load(Ordering::SeqCst) >= 2);
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].messages.len(), 1);
        let before = &snapshot[0].messages[0];
        assert_eq!(before.content, "before migration");
        assert_eq!(before.author.as_deref(), Some("old-model"));
        assert_eq!(before.extra["tokens"], json!({"input":11, "output":3}));
        assert_eq!(
            before.invocations.len(),
            1,
            "a concurrent migration must not duplicate calls"
        );
        assert_eq!(
            before.invocations[0].call_id.as_deref(),
            Some("call_migrated")
        );

        let refreshed = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        let after = &refreshed[0].messages[0];
        assert_eq!(after.content, "before migration\n\nafter migration");
        assert_eq!(after.author.as_deref(), Some("new-model"));
        assert_eq!(after.extra["tokens"], json!({"input":31, "output":7}));
        assert_eq!(after.invocations.len(), 1);
        assert_eq!(
            after.invocations[0].call_id.as_deref(),
            Some("call_migrated")
        );
    }

    #[test]
    fn sqlite_v2_session_parts_chunk_large_conversations() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        add_opencode_v2_parts(&conn);
        conn.execute("BEGIN").unwrap();
        insert_v2_session(&conn, "ses_large", "Chunked parts", 1_700_000_100_000);
        for seq in 0..=OPENCODE_SQL_IN_CHUNK {
            let seq = i64::try_from(seq).unwrap();
            insert_v2_message(&conn, "ses_large", seq, "assistant", r#"{"content":[]}"#);
            insert_v2_part(
                &conn,
                "ses_large",
                seq,
                0,
                json!({"type":"text","text":format!("answer {seq}")}),
            );
        }
        conn.execute("COMMIT").unwrap();
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        let messages = &convs[0].messages;
        assert_eq!(messages.len(), OPENCODE_SQL_IN_CHUNK + 1);
        for (index, message) in messages.iter().enumerate() {
            assert_eq!(message.content, format!("answer {index}"));
            assert_eq!(message.idx, i64::try_from(index).unwrap());
        }
    }

    #[test]
    fn extract_invocations_from_v1_parts_and_v2_messages_unwraps_skills() {
        let parts: Vec<PartInfo> = vec![
            serde_json::from_value(json!({
                "id": "part-1",
                "type": "tool",
                "tool": "read",
                "callID": "call-read-1",
                "state": {
                    "input": {"path": "src/lib.rs"},
                    "output": "pub mod connectors;"
                }
            }))
            .unwrap(),
            serde_json::from_value(json!({
                "id": "part-2",
                "type": "tool",
                "tool": "skill",
                "callID": "call-skill-1",
                "state": {
                    "input": {"name": "commit"}
                }
            }))
            .unwrap(),
        ];
        let v1_invs = extract_invocations_from_parts(&parts);
        assert_eq!(v1_invs.len(), 2);
        assert_eq!(v1_invs[0].kind, "tool");
        assert_eq!(v1_invs[0].name, "read");
        assert_eq!(v1_invs[0].call_id.as_deref(), Some("call-read-1"));
        assert_eq!(v1_invs[0].arguments, Some(json!({"path": "src/lib.rs"})));
        assert_eq!(v1_invs[1].kind, "skill");
        assert_eq!(v1_invs[1].name, "commit");
        assert_eq!(v1_invs[1].raw_name.as_deref(), Some("skill"));

        let v2_skill = v2_message_invocations(
            "skill",
            &json!({"skill": "sk_1", "name": "review", "text": "Check each hunk."}),
        );
        assert_eq!(v2_skill.len(), 1);
        assert_eq!(v2_skill[0].kind, "skill");
        assert_eq!(v2_skill[0].name, "review");
        assert_eq!(v2_skill[0].call_id.as_deref(), Some("sk_1"));

        let v2_shell = v2_message_invocations(
            "shell",
            &json!({"command": "cargo test", "status": "exited"}),
        );
        assert_eq!(v2_shell.len(), 1);
        assert_eq!(v2_shell[0].kind, "tool");
        assert_eq!(v2_shell[0].name, "shell");
        assert_eq!(
            v2_shell[0].arguments,
            Some(json!({"command": "cargo test"}))
        );
    }

    #[test]
    fn sqlite_callbacks_deliver_healthy_stores_before_returning_part_read_error() {
        let broken_dir = TempDir::new().unwrap();
        let broken_db = broken_dir.path().join("opencode.db");
        add_opencode_v2_tables(&broken_db, true);
        let conn = open_test_connection(&broken_db);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "broken", "Broken", 1_700_000_100_000);
        insert_v2_message(&conn, "broken", 1, "assistant", r#"{"content":[]}"#);
        insert_v2_part(
            &conn,
            "broken",
            1,
            0,
            json!({"type":"text", "text":"unreadable"}),
        );
        conn.execute("UPDATE session_part SET data=x'80'").unwrap();
        drop(conn);

        let healthy_dir = TempDir::new().unwrap();
        let healthy_db = healthy_dir.path().join("opencode.db");
        add_opencode_v2_tables(&healthy_db, true);
        let conn = open_test_connection(&healthy_db);
        add_opencode_v2_parts(&conn);
        insert_v2_session(&conn, "healthy", "Healthy", 1_700_000_100_000);
        insert_v2_message(&conn, "healthy", 1, "assistant", r#"{"content":[]}"#);
        insert_v2_part(
            &conn,
            "healthy",
            1,
            0,
            json!({"type":"text", "text":"healthy split answer"}),
        );
        drop(conn);

        let legacy_dir = TempDir::new().unwrap();
        let mut storage_roots = Vec::new();
        for (directory, id) in [(&broken_dir, "stale-migration"), (&legacy_dir, "legacy")] {
            let storage = create_opencode_storage(directory);
            write_session(&storage, "project", &json!({"id":id}));
            write_message(&storage, id, &json!({"id":"message", "role":"user"}));
            write_part(
                &storage,
                "message",
                &json!({"id":"part", "type":"text", "text":id}),
            );
            storage_roots.push(storage);
        }

        for broken_first in [false, true] {
            let mut paths = if broken_first {
                vec![broken_db.clone(), healthy_db.clone()]
            } else {
                vec![healthy_db.clone(), broken_db.clone()]
            };
            paths.extend(storage_roots.iter().cloned());
            let roots = paths
                .into_iter()
                .map(|path| ScanRoot::remote(path, crate::types::Origin::remote("fixture"), None))
                .collect();
            let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
            let connector = OpenCodeConnector::new();
            assert!(connector.supports_streaming_scan());
            let mut delivered = Vec::new();
            let error = connector
                .scan_with_callback(&ctx, &mut |conversation| {
                    delivered.push(conversation);
                    Ok(())
                })
                .unwrap_err();
            delivered.sort_by(|a, b| a.external_id.cmp(&b.external_id));
            let ids: Vec<_> = delivered
                .iter()
                .map(|conversation| conversation.external_id.as_deref())
                .collect();
            assert_eq!(ids, [Some("healthy"), Some("legacy")]);
            assert_eq!(delivered[0].messages[0].content, "healthy split answer");
            assert_eq!(delivered[1].messages[0].content, "legacy");
            let chain = format!("{error:#}");
            assert!(chain.contains("session_part content"), "{chain}");
            assert!(chain.contains(broken_db.to_str().unwrap()), "{chain}");

            let mut callbacks = 0;
            let error = connector
                .scan_with_callback(&ctx, &mut |_| {
                    callbacks += 1;
                    anyhow::bail!("consumer stopped")
                })
                .unwrap_err();
            assert_eq!(callbacks, 1);
            assert_eq!(error.to_string(), "consumer stopped");
        }
    }

    #[test]
    fn sqlite_v2_migrated_session_is_indexed_once_from_its_v2_transcript() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        // A 1.x session migrated to 2.x keeps the same id in both schemas.
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params!["ses_migrated", "proj-1", "Old 1.x title", "/work/v1"],
        )
        .unwrap();
        insert_v1_text_message(&conn, "ses_migrated", "msg-old", "user", "the v1 copy");
        insert_v2_session(&conn, "ses_migrated", "2.x title", 1_700_000_100_000);
        insert_v2_message(
            &conn,
            "ses_migrated",
            1,
            "user",
            r#"{"text":"the v2 copy"}"#,
        );
        // A session that only exists in 1.x is still read from 1.x.
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params!["ses_v1only", "proj-1", "Only 1.x", "/work/v1"],
        )
        .unwrap();
        insert_v1_text_message(&conn, "ses_v1only", "msg-v1", "user", "a 1.x prompt");
        drop(conn);

        let mut convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        convs.sort_by(|a, b| a.external_id.cmp(&b.external_id));
        assert_eq!(convs.len(), 2, "the migrated session is indexed once");
        let migrated = &convs[0];
        assert_eq!(migrated.external_id.as_deref(), Some("ses_migrated"));
        assert_eq!(migrated.title.as_deref(), Some("2.x title"));
        assert_eq!(migrated.metadata["opencode_schema"], "v2");
        let contents: Vec<&str> = migrated
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(contents, vec!["the v2 copy"]);
        let v1_only = &convs[1];
        assert_eq!(v1_only.external_id.as_deref(), Some("ses_v1only"));
        assert_eq!(v1_only.metadata["opencode_schema"], "v1");
        assert_eq!(v1_only.messages[0].content, "a 1.x prompt");
    }

    #[test]
    fn sqlite_v2_rows_without_text_neither_create_messages_nor_hide_the_v1_transcript() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        // 2.x-only session whose rows are all non-transcript events.
        insert_v2_session(&conn, "ses_events", "Events only", 1_700_000_100_000);
        insert_v2_message(
            &conn,
            "ses_events",
            1,
            "model-switched",
            r#"{"model":{"id":"m","providerID":"p"}}"#,
        );
        insert_v2_message(
            &conn,
            "ses_events",
            2,
            "compaction",
            r#"{"status":"running","reason":"auto","summary":"partial","recent":""}"#,
        );
        insert_v2_message(
            &conn,
            "ses_events",
            3,
            "idle",
            r#"{"outcome":"interrupted"}"#,
        );
        insert_v2_message(
            &conn,
            "ses_events",
            4,
            "assistant",
            r#"{"content":[{"type":"text","text":"   "}]}"#,
        );
        // Migrated session whose 2.x rows carry no text: its 1.x transcript is kept.
        conn.execute_compat(
            "INSERT INTO session (id, project_id, title, directory) VALUES (?1, ?2, ?3, ?4)",
            params!["ses_fallback", "proj-1", "Fallback", "/work/v1"],
        )
        .unwrap();
        insert_v1_text_message(&conn, "ses_fallback", "msg-fb", "user", "kept from 1.x");
        insert_v2_session(&conn, "ses_fallback", "Fallback", 1_700_000_100_000);
        insert_v2_message(
            &conn,
            "ses_fallback",
            1,
            "idle",
            r#"{"outcome":"succeeded"}"#,
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1, "a session with no text rows is not indexed");
        assert_eq!(convs[0].external_id.as_deref(), Some("ses_fallback"));
        assert_eq!(convs[0].metadata["opencode_schema"], "v1");
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "kept from 1.x");
    }

    #[test]
    fn sqlite_v2_malformed_row_is_skipped_without_dropping_the_session() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        insert_v2_session(&conn, "ses_bad_row", "One bad row", 1_700_000_100_000);
        insert_v2_message(&conn, "ses_bad_row", 1, "user", "{not json");
        insert_v2_message(
            &conn,
            "ses_bad_row",
            2,
            "user",
            r#"{"text":"still indexed"}"#,
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "still indexed");
    }

    #[test]
    fn sqlite_v2_transcripts_are_read_for_session_rows_without_session_v2_or_1x_tables() {
        // Later 2.x builds keep 2.x sessions in `session` itself; a fresh store
        // need not have the 1.x `message`/`part` tables at all.
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = open_test_connection(&db_path);
        conn.execute_batch(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                project_id TEXT NOT NULL,
                slug TEXT NOT NULL,
                directory TEXT NOT NULL,
                title TEXT NOT NULL,
                version TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO session (id, project_id, slug, directory, title, version, time_created, time_updated)
             VALUES ('ses_dev', 'proj-3', 'dev', '/work/dev', 'Dev layout', '2.1.0', 1700000000000, 1700000000000)",
            params![],
        )
        .unwrap();
        drop(conn);
        add_opencode_v2_tables(&db_path, false);
        let conn = open_test_connection(&db_path);
        insert_v2_message(
            &conn,
            "ses_dev",
            1,
            "user",
            r#"{"text":"dev layout prompt"}"#,
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some("ses_dev"));
        assert_eq!(convs[0].messages[0].content, "dev layout prompt");
    }

    #[test]
    fn sqlite_v2_incremental_scan_skips_old_v2_sessions() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);
        insert_v2_session(&conn, "ses_old", "Old", 1_600_000_000_000);
        insert_v2_message(&conn, "ses_old", 1, "user", r#"{"text":"old prompt"}"#);
        insert_v2_session(&conn, "ses_new", "New", 1_700_000_100_000);
        insert_v2_message(&conn, "ses_new", 1, "user", r#"{"text":"new prompt"}"#);
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, Some(1_700_000_000_000), None)
            .unwrap();
        let ids: Vec<Option<&str>> = convs.iter().map(|c| c.external_id.as_deref()).collect();
        assert_eq!(ids, vec![Some("ses_new")]);
    }

    #[test]
    fn v2_message_content_renders_every_text_bearing_type() {
        let render = |kind: &str, data: serde_json::Value| v2_message_content(kind, &data);
        assert_eq!(
            render(
                "shell",
                json!({"command": "cargo test", "status": "exited",
                "output": {"output": "ok. 3 passed", "cursor": 12, "size": 12, "truncated": false}})
            ),
            Some(("tool", None, "$ cargo test\nok. 3 passed".to_string()))
        );
        assert_eq!(
            render(
                "skill",
                json!({"skill": "sk_1", "name": "review", "text": "Check each hunk."})
            ),
            Some((
                "tool",
                None,
                "[Skill: review]\nCheck each hunk.".to_string()
            ))
        );
        assert_eq!(
            render("system", json!({"text": "Working directory changed."})),
            Some(("system", None, "Working directory changed.".to_string()))
        );
        assert_eq!(
            render("synthetic", json!({"text": "Attached file contents"})),
            Some((
                "user",
                Some("user".to_string()),
                "Attached file contents".to_string()
            ))
        );
        assert_eq!(
            render(
                "compaction",
                json!({"status": "completed", "reason": "auto",
                "model": {"id": "gpt-5", "providerID": "openai"}, "summary": "Earlier work", "recent": ""})
            ),
            Some((
                "assistant",
                Some("gpt-5".to_string()),
                "[Compaction Summary]\nEarlier work".to_string()
            ))
        );
        assert_eq!(
            render("compaction", json!({"status": "failed", "reason": "auto"})),
            None
        );
        assert_eq!(render("location-switched", json!({"location": {}})), None);
        assert_eq!(render("idle", json!({"outcome": "succeeded"})), None);
    }

    #[test]
    fn sqlite_v1_and_v2_preserve_model_provider_tokens_and_tool_call_counts() {
        let dir = TempDir::new().unwrap();
        let db_path = create_test_sqlite_db(dir.path());
        add_opencode_v2_tables(&db_path, true);
        let conn = open_test_connection(&db_path);

        // v1 session with assistant message carrying modelID, providerID, tokens, and a tool part
        conn.execute(
            "INSERT INTO session (id, title, directory, project_id, time_created, time_updated) VALUES ('ses_v1', 'V1 Session', '/workspace', 'proj', 1700000000000, 1700000010000)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created, time_updated) VALUES ('msg_v1', 'ses_v1', '{\"role\":\"assistant\",\"modelID\":\"claude-sonnet-4-5\",\"providerID\":\"anthropic\",\"tokens\":{\"input\":400,\"output\":120,\"reasoning\":30,\"cache\":{\"read\":80,\"write\":20}}}', 1700000005000, 1700000005000)",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, data, time_created, time_updated) VALUES ('prt_v1', 'msg_v1', 'ses_v1', '{\"type\":\"tool\",\"tool\":\"bash\",\"callID\":\"call_v1\",\"state\":{\"input\":{\"command\":\"cargo test\"},\"output\":\"ok\"}}', 1700000005000, 1700000005000)",
        )
        .unwrap();

        // v2 session with assistant message carrying model, tokens, and a tool item
        insert_v2_session(&conn, "ses_v2", "V2 Session", 1_700_000_020_000);
        insert_v2_message(
            &conn,
            "ses_v2",
            1,
            "assistant",
            r#"{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":250,"output":90,"reasoning":15,"cache":{"read":40,"write":10}},"content":[{"type":"text","text":"Running check"},{"type":"tool","id":"call_v2","name":"read","state":{"input":{"path":"src/lib.rs"},"content":[]}}]}"#,
        );
        drop(conn);

        let convs = OpenCodeConnector::extract_from_sqlite(&db_path, None, None).unwrap();
        let v1 = convs
            .iter()
            .find(|c| c.external_id.as_deref() == Some("ses_v1"))
            .expect("v1 session");
        let v1_msg = &v1.messages[0];
        assert_eq!(
            v1_msg
                .extra
                .get("modelID")
                .and_then(serde_json::Value::as_str),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(
            v1_msg
                .extra
                .get("providerID")
                .and_then(serde_json::Value::as_str),
            Some("anthropic")
        );
        assert_eq!(
            v1_msg
                .extra
                .pointer("/tokens/input")
                .and_then(serde_json::Value::as_i64),
            Some(400)
        );
        assert_eq!(
            v1_msg
                .extra
                .pointer("/cass/tool_call_count")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );

        let v2 = convs
            .iter()
            .find(|c| c.external_id.as_deref() == Some("ses_v2"))
            .expect("v2 session");
        let v2_msg = &v2.messages[0];
        assert_eq!(
            v2_msg
                .extra
                .get("modelID")
                .and_then(serde_json::Value::as_str),
            Some("gpt-5")
        );
        assert_eq!(
            v2_msg
                .extra
                .get("providerID")
                .and_then(serde_json::Value::as_str),
            Some("openai")
        );
        assert_eq!(
            v2_msg
                .extra
                .pointer("/tokens/output")
                .and_then(serde_json::Value::as_i64),
            Some(90)
        );
        assert_eq!(
            v2_msg
                .extra
                .pointer("/cass/tool_call_count")
                .and_then(serde_json::Value::as_u64),
            Some(1)
        );
    }

    fn mirror_scope_context(container: &Path, source: &str, data_dir: PathBuf) -> ScanContext {
        ScanContext::with_roots(
            data_dir,
            vec![
                ScanRoot::remote(
                    container.to_path_buf(),
                    crate::types::Origin::remote("selected-host"),
                    Some(crate::types::Platform::Linux),
                )
                .with_mirrored_source_path(source)
                .with_rewrite("/remote", "/local"),
            ],
            None,
        )
    }

    fn seed_scope_database(directory: &Path, id: &str) -> PathBuf {
        fs::create_dir_all(directory).unwrap();
        let database = create_test_sqlite_db(directory);
        let writer = open_test_connection(&database);
        writer
            .execute_compat(
                "INSERT INTO session (id, title, directory) VALUES (?1, ?2, ?3)",
                params![id, id, "/remote/project"],
            )
            .unwrap();
        insert_v1_text_message(&writer, id, "message", "user", id);
        drop(writer);
        database
    }

    fn seed_scope_legacy(storage: &Path, id: &str) -> PathBuf {
        write_session(
            storage,
            "project",
            &json!({
                "id": id, "title": id, "directory": "/remote/project",
            }),
        );
        write_message(
            storage,
            id,
            &json!({
                "id": format!("message-{id}"), "sessionID": id, "role": "user",
            }),
        );
        write_part(
            storage,
            &format!("message-{id}"),
            &json!({
                "id": format!("part-{id}"), "type": "text", "text": id,
            }),
        );
        storage.join("session/project").join(format!("{id}.json"))
    }

    #[test]
    fn mirror_scope_preserves_owned_databases_without_local_or_transport_fallbacks() {
        for (source, relative) in [
            ("~/.local/share/opencode", "opencode/opencode.db"),
            ("~/.local/share/opencode/", "opencode.db"),
            ("~/.config/opencode", "opencode/opencode.db"),
            (
                "~/Library/Application Support/opencode",
                "opencode/opencode.db",
            ),
            (
                r"C:\Users\alice\AppData\Roaming\opencode",
                "opencode/opencode.db",
            ),
            ("~/.local/share/opencode/opencode.db", "opencode.db"),
            ("~/.local/share/opencode/opencode.db-wal", "opencode.db"),
            ("/home/alice", "alice/.local/share/opencode/opencode.db"),
            ("/home/alice/", ".local/share/opencode/opencode.db"),
        ] {
            let temp = TempDir::new().unwrap();
            let container = temp.path().join("opaque");
            let selected = container.join(relative);
            seed_scope_database(selected.parent().unwrap(), "selected");
            let local = temp.path().join("local");
            seed_scope_database(&local, "unrelated-local");
            if selected != container.join("opencode.db") {
                seed_scope_database(&container, "unrelated-transport");
            }
            let ctx = mirror_scope_context(&container, source, local);
            let sources = OpenCodeConnector::sqlite_sources(&ctx, &[]);
            assert_eq!(sources.len(), 1, "{source}");
            assert_eq!(sources[0].database.source_path, selected);
            assert_eq!(
                sources[0].database.origin,
                crate::types::Origin::remote("selected-host")
            );
            let discovered = OpenCodeConnector.discover_source_files(&ctx).unwrap();
            assert!(
                discovered
                    .iter()
                    .all(|file| file.source_path.parent() == selected.parent())
            );
            let conversations = OpenCodeConnector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1, "{source}");
            assert_eq!(conversations[0].source_path, selected.join("selected"));
            assert_eq!(conversations[0].external_id.as_deref(), Some("selected"));
            assert_eq!(
                conversations[0].workspace,
                Some(PathBuf::from("/local/project"))
            );
        }
    }

    #[test]
    fn mirror_scope_rejects_missing_malformed_and_foreign_sources() {
        let temp = TempDir::new().unwrap();
        let container = temp.path().join("opaque");
        seed_scope_database(&container, "transport");
        seed_scope_database(&container.join(".local/share/opencode"), "native-decoy");
        let local = temp.path().join("local");
        seed_scope_database(&local, "unrelated-local");
        seed_scope_legacy(&container.join("storage"), "legacy-decoy");
        for source in [
            "~/.local/share/opencode/missing",
            "~/.local/share/opencode/missing/opencode.db",
            "~/.local/share/opencode/../opencode",
            "~/.local/share/opencode/./storage",
            "~/.local/share/opencode/bad\nselection",
            "~/.local/share/opencode-backup/",
            "~/.other/opencode/",
        ] {
            let ctx = mirror_scope_context(&container, source, local.clone());
            assert!(
                OpenCodeConnector::sqlite_sources(&ctx, &[]).is_empty(),
                "{source}"
            );
            assert!(
                OpenCodeConnector
                    .discover_source_files(&ctx)
                    .unwrap()
                    .is_empty(),
                "{source}"
            );
            assert!(OpenCodeConnector.scan(&ctx).unwrap().is_empty(), "{source}");
        }
    }

    #[test]
    fn mirror_scope_legacy_discovery_and_streaming_share_one_root() {
        let temp = TempDir::new().unwrap();
        let container = temp.path().join("opaque");
        let selected = seed_scope_legacy(&container.join("storage"), "selected");
        seed_scope_legacy(&container, "unrelated-transport");
        seed_scope_database(&container, "unrelated-database");
        let local = temp.path().join("local");
        seed_scope_legacy(&local, "unrelated-local");
        let ctx = mirror_scope_context(&container, "~/.local/share/opencode/storage", local);
        let sources = OpenCodeConnector.discover_source_files(&ctx).unwrap();
        assert!(
            sources
                .iter()
                .all(|file| file.source_path.starts_with(container.join("storage")))
        );
        assert!(sources.iter().any(|file| file.source_path == selected));
        assert!(
            sources
                .iter()
                .all(|file| file.origin == crate::types::Origin::remote("selected-host"))
        );
        let conversations = OpenCodeConnector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].source_path, selected);
        assert_eq!(
            conversations[0].workspace,
            Some(PathBuf::from("/local/project"))
        );
        let mut streamed = Vec::new();
        OpenCodeConnector
            .scan_with_callback(&ctx, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            serde_json::to_value(&conversations).unwrap(),
            serde_json::to_value(streamed).unwrap()
        );
    }

    #[test]
    fn mirror_scope_incomplete_legacy_subtree_never_selects_a_sibling_database_or_store() {
        let temp = TempDir::new().unwrap();
        let container = temp.path().join("opaque");
        fs::create_dir_all(container.join("project")).unwrap();
        seed_scope_legacy(&container, "unrelated-transport");
        seed_scope_database(&container, "unrelated-database");
        let ctx = mirror_scope_context(
            &container,
            "~/.local/share/opencode/storage/session/project",
            PathBuf::new(),
        );
        assert!(
            OpenCodeConnector
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
        assert!(OpenCodeConnector.scan(&ctx).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn mirror_scope_rejects_symlinked_database_and_store_leaves() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let actual = seed_scope_database(&temp.path().join("actual"), "outside");
        let container = temp.path().join("opaque");
        fs::create_dir_all(&container).unwrap();
        symlink(&actual, container.join("opencode.db")).unwrap();
        seed_scope_legacy(&container.join("storage"), "unrelated-legacy");
        let ctx = mirror_scope_context(
            &container,
            "~/.local/share/opencode/opencode.db",
            PathBuf::new(),
        );
        assert!(
            OpenCodeConnector
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
        assert!(OpenCodeConnector.scan(&ctx).unwrap().is_empty());
        fs::remove_file(container.join("opencode.db")).unwrap();
        symlink(actual.parent().unwrap(), container.join("opencode")).unwrap();
        let ctx = mirror_scope_context(&container, "~/.local/share/opencode", PathBuf::new());
        assert!(
            OpenCodeConnector
                .discover_source_files(&ctx)
                .unwrap()
                .is_empty()
        );
        assert!(OpenCodeConnector.scan(&ctx).unwrap().is_empty());
    }

    #[test]
    fn explicit_native_order_survives_upgrading_an_earlier_data_dir_fallback() {
        let temp = TempDir::new().unwrap();
        let first = temp.path().join("first/opencode.db");
        let second = temp.path().join("second/opencode.db");
        for path in [&first, &second] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"selection-only fixture").unwrap();
        }
        let named_root = |path: &Path| {
            let mut root = ScanRoot::local(path.to_path_buf());
            root.origin.source_id = "named-local-source".to_string();
            root.with_rewrite("/remote", "/selected")
        };
        let ctx = ScanContext::with_roots(
            second.parent().unwrap().to_path_buf(),
            vec![named_root(&first), named_root(&second)],
            None,
        );
        let sources = OpenCodeConnector::sqlite_sources(&ctx, &[]);
        assert!(sources.len() >= 2);
        assert_eq!(sources[0].database.source_path, first);
        assert_eq!(sources[1].database.source_path, second);
        for source in &sources[..2] {
            assert_eq!(source.database.origin.source_id, "named-local-source");
            assert_eq!(
                source
                    .root
                    .rewrite_workspace("/remote/work", Some("opencode")),
                "/selected/work",
            );
        }
    }

    #[test]
    fn database_and_wal_suffix_directories_remain_directory_scopes() {
        for name in ["snapshot.db", "snapshot-wal"] {
            let temp = TempDir::new().unwrap();
            let directory = temp.path().join(name);
            fs::create_dir_all(&directory).unwrap();
            let database = directory.join("opencode.db");
            fs::write(&database, b"selection-only fixture").unwrap();
            seed_scope_legacy(&directory, "legacy");
            let ctx = ScanContext::with_roots(
                PathBuf::new(),
                vec![ScanRoot::remote(
                    directory.clone(),
                    crate::types::Origin::remote("fixture"),
                    None,
                )],
                None,
            );
            assert!(!OpenCodeConnector::only_wal_events(&ctx), "{name}");
            let sources = OpenCodeConnector::sqlite_sources(&ctx, &[]);
            assert_eq!(sources.len(), 1, "{name}");
            assert_eq!(sources[0].database.source_path, database);
            let legacy = OpenCodeConnector::storage_source_roots(&ctx);
            assert_eq!(legacy.len(), 1, "{name}");
            assert_eq!(legacy[0].path, directory);
        }
    }
}
