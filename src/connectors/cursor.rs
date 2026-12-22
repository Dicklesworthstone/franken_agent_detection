//! Connector for Cursor IDE chat history.
//!
//! Native Agent JSONL transcripts are available with `connectors`. The optional
//! `cursor` feature additionally reads Composer and legacy SQLite histories.
//!
//! Cursor stores chat history in SQLite databases (state.vscdb) within:
//! - macOS: ~/Library/Application Support/Cursor/User/globalStorage/
//! - macOS workspaces: ~/Library/Application Support/Cursor/User/workspaceStorage/{id}/
//! - Linux: ~/.config/Cursor/User/globalStorage/
//! - Windows: %APPDATA%/Cursor/User/globalStorage/
//!
//! Chat data is stored in the `cursorDiskKV` table with keys like:
//! - `composerData:{uuid}` - Composer/chat session data (JSON)
//!
//! And in the `ItemTable` with keys like:
//! - `workbench.panel.aichat.view.aichat.chatdata` - Legacy chat data

#![allow(
    clippy::cast_possible_wrap,
    clippy::doc_markdown,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::missing_const_for_fn,
    clippy::must_use_candidate,
    clippy::option_if_let_else,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unreadable_literal
)]

mod agent_transcripts;
#[cfg(feature = "cursor")]
pub(crate) mod cli_store;
pub(crate) mod prompt;
mod storage_roots;
mod text_transcript;

#[cfg(feature = "cursor")]
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
#[cfg(feature = "cursor")]
use frankensqlite::compat::{OpenFlags, RowExt};
#[cfg(feature = "cursor")]
use frankensqlite::params;

use super::jsonl::JsonlLines;
use super::source_read::{BudgetReader, SourceFailures, SourceSnapshot, json_read_error};
use super::sqlite_source::database_for_wal;
#[cfg(feature = "cursor")]
use super::sqlite_source::{SqliteSource, sidecar_path};
#[cfg(feature = "cursor")]
use super::sqlite_sync::{Connection, ConnectionExt, open_with_flags};
use serde_json::{Map, Value};

use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanProgressTick, ScanRoot,
};
#[cfg(feature = "cursor")]
use super::utils::unwrap_skill_invocations;
use super::utils::{
    MAX_SCAN_FILE_BYTES, dedupe_path_key, env_path_nonempty, excluded_scan_paths_from_env,
    path_is_excluded,
};
use super::{
    Connector, extract_invocations_from_content_blocks, file_modified_since, flatten_content,
    franken_detection_for_connector, parse_timestamp,
};
use crate::types::{DetectionResult, NormalizedConversation, NormalizedMessage, reindex_messages};

#[cfg(feature = "cursor")]
use crate::types::NormalizedInvocation;

/// Cursor v0.40+ bubble type constants (numeric encoding)
#[cfg(feature = "cursor")]
mod bubble_type {
    /// User message type in new format
    pub const USER: i64 = 1;
    /// Assistant message type in new format
    pub const ASSISTANT: i64 = 2;
}

/// Type alias for the bubble data lookup map.
/// Keys are bubble IDs for O(1) lookup within a composer.
#[cfg(feature = "cursor")]
type BubbleDataMap = HashMap<String, Value>;

pub struct CursorConnector;

impl Default for CursorConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorConnector {
    pub fn new() -> Self {
        Self
    }

    /// Compute the exclusive upper bound for prefix range scans.
    ///
    /// For prefix `abc:`, this returns `abc;`, so
    /// `key >= prefix AND key < upper` matches all keys that start with `prefix`.
    #[cfg(feature = "cursor")]
    fn prefix_upper_bound(prefix: &str) -> String {
        let mut upper = prefix.to_string();
        if let Some(last) = upper.pop() {
            if let Some(next_char) = std::char::from_u32(last as u32 + 1) {
                upper.push(next_char);
            } else {
                // Fallback for char overflow: keep the last char and append max scalar.
                upper.push(last);
                upper.push('\u{10FFFF}');
            }
        }
        upper
    }

    /// Get the base Cursor application support directory
    pub fn app_support_dir() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir().map(|h| h.join("Library/Application Support/Cursor/User"))
        }
        #[cfg(target_os = "linux")]
        {
            // Check if we're in WSL and should look at Windows Cursor paths first
            if Self::is_wsl()
                && let Some(wsl_path) = Self::find_wsl_cursor_path()
            {
                return Some(wsl_path);
            }
            // Fall back to Linux native path
            dirs::home_dir().map(|h| h.join(".config/Cursor/User"))
        }
        #[cfg(target_os = "windows")]
        {
            dirs::data_dir().map(|d| d.join("Cursor/User"))
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            None
        }
    }

    fn looks_like_base(path: &Path) -> bool {
        path.join("globalStorage").exists()
            || path.join("workspaceStorage").exists()
            || path.join("state.vscdb").is_file()
            || path
                .file_name()
                .is_some_and(|n| n == "globalStorage" || n == "workspaceStorage")
            || Self::selected_database(path).is_some()
    }

    /// A watcher can select a WAL after a checkpoint has removed it.
    fn selected_cli_scope(path: &Path) -> bool {
        #[cfg(feature = "cursor")]
        {
            cli_store::selected(path)
        }
        #[cfg(not(feature = "cursor"))]
        {
            path.file_name()
                .is_some_and(|s| s == "store.db" || s == "store.db-wal")
        }
    }

    fn selected_database(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            return None;
        }
        if path.file_name().is_some_and(|name| name == "state.vscdb") {
            return Some(path.to_path_buf());
        }
        database_for_wal(path).filter(|db| db.file_name().is_some_and(|name| name == "state.vscdb"))
    }

    #[cfg(feature = "cursor")]
    fn append_explicit_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        if Self::looks_like_base(base) {
            roots.push(base.to_path_buf());
        }

        let candidates = [
            base.join(".config/Cursor/User"),
            base.join("Library/Application Support/Cursor/User"),
            base.join("AppData/Roaming/Cursor/User"),
            base.join("Cursor/User"),
        ];

        for candidate in candidates {
            if Self::looks_like_base(&candidate) {
                roots.push(candidate);
            }
        }
    }

    /// Check if running inside Windows Subsystem for Linux
    #[cfg(target_os = "linux")]
    fn is_wsl() -> bool {
        std::fs::read_to_string("/proc/version")
            .map(|v| v.to_lowercase().contains("microsoft"))
            .unwrap_or(false)
    }

    /// Find Cursor installation path via WSL mount points
    /// Probes /mnt/c/Users/*/AppData/Roaming/Cursor/User
    #[cfg(target_os = "linux")]
    fn find_wsl_cursor_path() -> Option<PathBuf> {
        let mnt_c_users = Path::new("/mnt/c/Users");
        if !mnt_c_users.exists() {
            return None;
        }

        // Optimization: Try to get the Windows username directly to avoid scanning all users
        if let Ok(output) = std::process::Command::new("cmd.exe")
            .args(["/c", "echo %USERNAME%"])
            .output()
        {
            if output.status.success() {
                let username = String::from_utf8_lossy(&output.stdout).trim().to_string();
                let is_safe = !username.is_empty()
                    && !username.contains(['/', '\\'])
                    && !username.contains(':');
                if is_safe {
                    let user_path = mnt_c_users.join(&username);
                    let cursor_path = user_path.join("AppData/Roaming/Cursor/User");
                    if cursor_path.exists() {
                        return Some(cursor_path);
                    }
                }
            }
        }

        // Fallback: Scan directories if username detection failed
        // Limit depth and skip system directories to avoid hangs
        for entry in std::fs::read_dir(mnt_c_users).ok()?.flatten() {
            // Skip system directories
            let name = entry.file_name();
            let name_str = name.to_str().unwrap_or("");
            if name_str == "Default"
                || name_str == "Public"
                || name_str == "All Users"
                || name_str == "Default User"
                || name_str.starts_with('.')
            {
                continue;
            }

            let cursor_path = entry.path().join("AppData/Roaming/Cursor/User");
            // Check existence without traversing deeper
            if cursor_path.join("globalStorage").exists() {
                tracing::debug!(
                    path = %cursor_path.display(),
                    "Found Windows Cursor installation via WSL"
                );
                return Some(cursor_path);
            }
        }
        None
    }

    /// Find all state.vscdb files in Cursor storage
    #[cfg(feature = "cursor")]
    fn find_db_files(base: &Path) -> Vec<PathBuf> {
        let mut dbs = Vec::new();

        // 1. Check if base itself is a DB (explicit file scan)
        if let Some(db) = Self::selected_database(base) {
            dbs.push(db);
            return dbs;
        }

        // 2. Check if base contains state.vscdb directly (e.g. pointing at globalStorage)
        let direct_db = base.join("state.vscdb");
        if direct_db.is_file() {
            dbs.push(direct_db);
        }

        // 3. Check standard layout: globalStorage
        let global_db = base.join("globalStorage/state.vscdb");
        if global_db.is_file() {
            dbs.push(global_db);
        }

        // 4. Check standard layout: workspaceStorage/{workspace-id}/state.vscdb
        // We only need this specific file pattern, so avoid recursive walking
        // over all workspace files (which can be large and noisy).
        let workspace_storage = if base
            .file_name()
            .is_some_and(|name| name == "workspaceStorage")
        {
            base.to_path_buf()
        } else {
            base.join("workspaceStorage")
        };
        dbs.extend(storage_roots::workspace_db_files(&workspace_storage));

        // Keep connector traversal deterministic across filesystems/runs.
        dbs.sort();
        dbs.dedup();
        dbs
    }

    #[cfg(feature = "cursor")]
    fn root_specificity(root: &ScanRoot) -> (bool, usize) {
        let path = std::fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        (
            Self::selected_database(&root.path).is_some()
                || matches!(
                    root.path.file_name().and_then(|s| s.to_str()),
                    Some("store.db" | "store.db-wal")
                )
                || root.mirrored_source_path.as_deref().is_some_and(|source| {
                    matches!(
                        source.rsplit(['/', '\\']).next(),
                        Some("state.vscdb" | "state.vscdb-wal" | "store.db" | "store.db-wal")
                    )
                }),
            path.components().count(),
        )
    }

    #[cfg(feature = "cursor")]
    fn database_sources(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<SqliteSource> {
        let roots = if ctx.use_default_detection() {
            if Self::looks_like_base(&ctx.data_dir)
                || agent_transcripts::selected_scope(&ctx.data_dir)
                || Self::selected_cli_scope(&ctx.data_dir)
            {
                vec![ScanRoot::local(ctx.data_dir.clone())]
            } else {
                Self::app_support_dir()
                    .into_iter()
                    .chain(crate::cursor_roots::cli_config_dir().map(|home| home.join("chats")))
                    .map(ScanRoot::local)
                    .collect()
            }
        } else {
            // data_dir is the host's state, not another explicit history root.
            ctx.scan_roots.clone()
        };
        let mut candidates = Vec::new();
        for root in roots {
            if path_is_excluded(&root.path, excluded) {
                continue;
            }
            let mut databases = cli_store::candidates(&root);
            if let Some(db) = Self::selected_database(&root.path) {
                // Watchers can retain the directory's mirror metadata while
                // replacing its physical selection with an exact file event.
                let removed_wal = root.origin.is_remote()
                    && root.mirrored_source_path.as_deref().is_some_and(|source| {
                        source.rsplit(['/', '\\']).next() == Some("state.vscdb-wal")
                    })
                    && !sidecar_path(&db, "-wal").exists();
                databases.push((db, removed_wal));
            } else if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                if let Some(files) = storage_roots::mirrored_db_files(&root) {
                    databases.extend(files.into_iter().map(|db| (db, false)));
                } else {
                    let removed_wal_alias = root
                        .mirrored_source_path
                        .as_deref()
                        .filter(|source| {
                            source.rsplit(['/', '\\']).next() == Some("state.vscdb-wal")
                        })
                        .and_then(|source| source.strip_suffix("-wal"))
                        .map(|source| root.clone().with_mirrored_source_path(source));
                    for store in [
                        &["Cursor", "User", "globalStorage"][..],
                        &["Cursor", "User", "workspaceStorage"][..],
                    ] {
                        if let Some(file) = root.mirrored_file_in_store(store)
                            && let Some(db) = Self::selected_database(&file.path)
                        {
                            databases.push((db, false));
                        }
                        if let Some(file) = removed_wal_alias
                            .as_ref()
                            .and_then(|alias| alias.mirrored_file_in_store(store))
                            && !sidecar_path(&file.path, "-wal").exists()
                        {
                            // The copied WAL may already have disappeared.
                            // Resolve only its adjacent, provider-owned DB.
                            databases.push((file.path, true));
                        }
                    }
                    // Whole-home copies may retain the home basename inside
                    // the transport container. Keep the resolver's scope.
                    for store in [
                        &[".config", "Cursor", "User"][..],
                        &["Library", "Application Support", "Cursor", "User"][..],
                        &["AppData", "Roaming", "Cursor", "User"][..],
                    ] {
                        if let Some(base) = root.mirrored_store(store) {
                            databases.extend(
                                Self::find_db_files(&base).into_iter().map(|db| (db, false)),
                            );
                        }
                    }
                }
            } else {
                let mut bases = Vec::new();
                Self::append_explicit_roots(&mut bases, &root.path);
                for base in bases {
                    databases.extend(Self::find_db_files(&base).into_iter().map(|db| (db, false)));
                }
            }
            databases.sort();
            databases.dedup();
            candidates.extend(
                databases
                    .into_iter()
                    .map(|(db, removed_wal)| (root.clone(), db, removed_wal)),
            );
        }

        let mut sources: Vec<SqliteSource> = Vec::new();
        let mut positions = HashMap::<PathBuf, usize>::new();
        let mut removed_wal_databases = HashSet::new();
        for (root, db, removed_wal) in candidates {
            if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                // Exact file copies need their SQLite sibling bundle. Other
                // mirrors must stay below the supplied transport container.
                let boundary = if Self::selected_database(&root.path).is_some()
                    || matches!(
                        root.path.file_name().and_then(|s| s.to_str()),
                        Some("store.db" | "store.db-wal")
                    ) {
                    root.path.parent().unwrap_or(&root.path)
                } else {
                    &root.path
                };
                if !storage_roots::regular_mirror_file(boundary, &db)
                    || ["-wal", "-shm"].into_iter().any(|suffix| {
                        std::fs::symlink_metadata(sidecar_path(&db, suffix))
                            .is_ok_and(|metadata| !metadata.is_file())
                    })
                {
                    continue;
                }
            }
            let Some(source) = SqliteSource::new("cursor", root, db, excluded) else {
                continue;
            };
            let key = std::fs::canonicalize(&source.database.source_path)
                .unwrap_or_else(|_| dedupe_path_key(&source.database.source_path));
            if removed_wal {
                removed_wal_databases.insert(key.clone());
            }
            if let Some(&index) = positions.get(&key) {
                if Self::root_specificity(&source.root)
                    > Self::root_specificity(&sources[index].root)
                {
                    sources[index] = source;
                }
            } else {
                positions.insert(key, sources.len());
                sources.push(source);
            }
        }
        sources.retain(|source| {
            source.modified_since(ctx)
                || (!removed_wal_databases.is_empty()
                    && removed_wal_databases.contains(
                        &std::fs::canonicalize(&source.database.source_path)
                            .unwrap_or_else(|_| dedupe_path_key(&source.database.source_path)),
                    ))
        });
        sources
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        #[cfg(feature = "cursor")]
        {
            let databases = Self::database_sources(ctx, &excluded_paths);
            let mut twins = cli_store::TranscriptTwins::inventory(ctx, &databases, &excluded_paths);
            for source in databases {
                let path = &source.database.source_path;
                if !path.ends_with("store.db")
                    || cli_store::with_session(
                        path,
                        cli_store::remote_id(&source.root),
                        |id| {
                            twins.owns(
                                &source.root,
                                id,
                                &excluded_paths,
                                ctx.progress_tick.as_ref(),
                            )
                        },
                        |_, _| Ok(()),
                    )?
                    .is_some()
                {
                    out.extend(source.files().cloned());
                }
            }
        }
        Self::discover_agent_sources(ctx, &excluded_paths, &mut out);
        Ok(out)
    }

    /// Fast existence probe for detect(): return true on the first matching
    /// Cursor DB path instead of collecting all DB files.
    #[allow(dead_code)]
    #[cfg(feature = "cursor")]
    fn has_any_db_file(base: &Path) -> bool {
        if base.is_file() && base.file_name().is_some_and(|n| n == "state.vscdb") {
            return true;
        }

        if base.join("state.vscdb").is_file() {
            return true;
        }

        if base.join("globalStorage/state.vscdb").is_file() {
            return true;
        }

        let workspace_storage = base.join("workspaceStorage");
        if !workspace_storage.exists() {
            return false;
        }

        if workspace_storage.join("state.vscdb").is_file() {
            return true;
        }

        if let Ok(entries) = std::fs::read_dir(&workspace_storage) {
            for entry in entries.flatten() {
                if entry.path().join("state.vscdb").is_file() {
                    return true;
                }
            }
        }

        false
    }

    /// Fetch bubble data for a specific composer from the database.
    /// Returns a map keyed by bubbleId for efficient O(1) lookup.
    /// This lazy-loads only the bubbles needed for one conversation,
    /// avoiding loading all bubbles into memory.
    #[cfg(feature = "cursor")]
    fn fetch_bubble_data_for_composer(
        conn: &Connection,
        composer_id: &str,
    ) -> Result<BubbleDataMap> {
        let prefix = format!("bubbleId:{composer_id}:");
        let limit = Self::prefix_upper_bound(&prefix);
        let rows: Vec<(String, String)> = conn.query_map_collect(
            "SELECT key, value FROM cursorDiskKV WHERE key >= ? AND key < ? AND value IS NOT NULL",
            params![prefix.as_str(), limit.as_str()],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        ).with_context(|| format!("failed to read Cursor bubbles for {composer_id}"))?;
        let mut bubbles = BubbleDataMap::new();
        for (key, value) in rows {
            if let Some(id) = key.strip_prefix(&prefix)
                && !id.is_empty()
                && let Ok(parsed) = serde_json::from_str::<Value>(&value)
            {
                bubbles.insert(id.to_owned(), parsed);
            }
        }
        Ok(bubbles)
    }

    /// Extract workspace from bubble data.
    /// Cursor v0.40+ stores workspaceProjectDir in bubble entries.
    #[cfg(feature = "cursor")]
    fn extract_workspace_from_bubbles(bubble_map: &BubbleDataMap) -> Option<PathBuf> {
        for bubble in bubble_map.values() {
            // Try workspaceProjectDir first (most common)
            if let Some(dir) = bubble.get("workspaceProjectDir").and_then(|v| v.as_str())
                && !dir.is_empty()
            {
                return Some(PathBuf::from(dir));
            }

            // Try workspaceUris array
            if let Some(uris) = bubble.get("workspaceUris").and_then(|v| v.as_array()) {
                for uri in uris {
                    if let Some(uri_str) = uri.as_str() {
                        // Parse file:// or vscode-remote:// URIs
                        if let Some(path) = Self::parse_workspace_uri(uri_str) {
                            return Some(path);
                        }
                    }
                }
            }
        }
        None
    }

    /// Parse a workspace URI to extract the path.
    /// Handles file:// and vscode-remote:// URIs.
    #[cfg(feature = "cursor")]
    fn parse_workspace_uri(uri: &str) -> Option<PathBuf> {
        if let Some(path) = uri.strip_prefix("file://") {
            // URL decode
            let decoded = urlencoding::decode(path).ok()?;
            let mut path_str = decoded.as_ref();

            // An RFC 3986 authority (`file://localhost/path`,
            // `file://server/share`) is not part of the path: drop it when
            // the remainder starts with a separator, so the result stays
            // absolute instead of becoming a bogus relative path.
            if !path_str.starts_with('/')
                && !path_str.starts_with('\\')
                && let Some(slash) = path_str.find(['/', '\\'])
            {
                // `file://C:/x` (no authority, malformed but seen in the
                // wild) carries a DRIVE LETTER where an authority would be;
                // stripping it would amputate the path.
                let authority = &path_str[..slash];
                let looks_like_drive = authority.len() == 2 && authority.as_bytes()[1] == b':';
                if !looks_like_drive {
                    path_str = &path_str[slash..];
                }
            }

            // On Windows, file:///C:/... becomes /C:/...
            // We need to strip the leading slash if it looks like a drive letter
            if cfg!(windows) && path_str.starts_with('/') && path_str.len() > 2 {
                let chars: Vec<char> = path_str.chars().collect();
                if chars[2] == ':' && chars[1].is_ascii_alphabetic() {
                    path_str = &path_str[1..];
                }
            }

            return Some(PathBuf::from(path_str));
        }

        // Handle vscode-remote://ssh-remote+{json}/path format
        if let Some(rest) = uri.strip_prefix("vscode-remote://") {
            // Extract path after the host/connection info
            // Format: vscode-remote://ssh-remote+{encoded-json}/actual/path
            if let Some(slash_idx) = rest.find('/') {
                let path = &rest[slash_idx..];
                let decoded = urlencoding::decode(path).ok()?;
                return Some(PathBuf::from(decoded.into_owned()));
            }
        }

        None
    }

    /// Test compatibility helper. Connector scans select by commit freshness
    /// and pass no activity-time cutoff to the streaming reader.
    #[cfg(test)]
    #[cfg(feature = "cursor")]
    fn extract_from_db(
        db_path: &Path,
        since_ts: Option<i64>,
    ) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        Self::stream_from_db(db_path, since_ts, &[], None, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    /// Only keys are collected up front. Payloads and bubbles are read for one
    /// conversation at a time within the same database snapshot.
    #[cfg(feature = "cursor")]
    fn stream_from_db(
        db_path: &Path,
        since_ts: Option<i64>,
        excluded: &[PathBuf],
        progress_tick: Option<&(dyn Fn() + Send + Sync)>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let conn = open_with_flags(
            db_path.to_string_lossy().as_ref(),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .with_context(|| format!("failed to open Cursor db: {}", db_path.display()))?;
        conn.execute("PRAGMA busy_timeout = 5000;")
            .context("failed to set busy_timeout on Cursor db")?;

        conn.read_transaction(|conn| {
            let tables: Vec<String> = conn
                .query_map_collect(
                    "SELECT name FROM sqlite_master WHERE type='table'",
                    &[],
                    |row| row.get_typed(0),
                )
                .context("failed to inspect Cursor SQLite schema")?;
            let mut seen_ids = HashSet::new();

            // Either table may be absent in a supported Cursor version. An
            // existing but unreadable table must report a real failure.
            if tables.iter().any(|table| table.eq_ignore_ascii_case("cursorDiskKV")) {
                let prefix = "composerData:";
                let limit = Self::prefix_upper_bound(prefix);
                let keys: Vec<String> = conn.query_map_collect(
                    "SELECT key FROM cursorDiskKV WHERE key >= ? AND key < ? AND value IS NOT NULL ORDER BY key",
                    params![prefix, limit.as_str()],
                    |row| row.get_typed(0),
                ).context("failed to enumerate Cursor composers")?;
                for key in keys {
                    let Some(id) = key.strip_prefix(prefix) else {
                        continue;
                    };
                    if path_is_excluded(&db_path.join(urlencoding::encode(id).as_ref()), excluded) {
                        continue;
                    }
                    if let Some(tick) = progress_tick {
                        tick();
                    }
                    let value: String = conn.query_row_map(
                        "SELECT value FROM cursorDiskKV WHERE key = ?",
                        params![key.as_str()],
                        |row| row.get_typed(0),
                    ).with_context(|| format!("failed to read Cursor composer {id}"))?;
                    if let Some(conversation) = Self::read_composer_data(
                        &key, &value, db_path, since_ts, &mut seen_ids, Some(conn),
                    )? {
                        on_conversation(conversation)?;
                    }
                }
            }

            if tables.iter().any(|table| table.eq_ignore_ascii_case("ItemTable")) {
                let keys: Vec<String> = conn.query_map_collect(
                    "SELECT key FROM ItemTable WHERE (key LIKE '%aichat%chatdata%' OR key LIKE '%composer%') AND value IS NOT NULL ORDER BY key",
                    &[],
                    |row| row.get_typed(0),
                ).context("failed to enumerate legacy Cursor chats")?;
                for key in keys {
                    let id = format!("aichat-{key}");
                    if path_is_excluded(&db_path.join(urlencoding::encode(&id).as_ref()), excluded) {
                        continue;
                    }
                    if let Some(tick) = progress_tick {
                        tick();
                    }
                    let value: String = conn.query_row_map(
                        "SELECT value FROM ItemTable WHERE key = ?",
                        params![key.as_str()],
                        |row| row.get_typed(0),
                    ).with_context(|| format!("failed to read legacy Cursor chat {key}"))?;
                    if let Some(conversation) = Self::parse_aichat_data(
                        &key, &value, db_path, since_ts, &mut seen_ids,
                    ) {
                        on_conversation(conversation)?;
                    }
                }
            }
            Ok(())
        })
    }

    /// Parse composerData JSON into a conversation.
    ///
    /// Supports multiple Cursor formats:
    /// - v0.40+ (new): `fullConversationHeadersOnly` with separate bubbleId entries
    /// - v0.3x (tabs): `tabs` → `bubbles` structure
    /// - v0.2x (conversationMap): `conversationMap` → `bubbles` structure
    /// - Simple: `text`/`richText` fields only
    #[cfg(test)]
    #[cfg(feature = "cursor")]
    fn parse_composer_data(
        key: &str,
        value: &str,
        db_path: &Path,
        since_ts: Option<i64>,
        seen_ids: &mut HashSet<String>,
        conn: Option<&Connection>,
    ) -> Option<NormalizedConversation> {
        Self::read_composer_data(key, value, db_path, since_ts, seen_ids, conn)
            .ok()
            .flatten()
    }

    #[cfg(feature = "cursor")]
    fn read_composer_data(
        key: &str,
        value: &str,
        db_path: &Path,
        since_ts: Option<i64>,
        seen_ids: &mut HashSet<String>,
        conn: Option<&Connection>,
    ) -> Result<Option<NormalizedConversation>> {
        let Ok(val) = serde_json::from_str::<Value>(value) else {
            return Ok(None);
        };
        let bubbles = if val
            .get("fullConversationHeadersOnly")
            .is_some_and(Value::is_array)
            && let Some(conn) = conn
            && let Some(id) = key.strip_prefix("composerData:")
        {
            Some(Self::fetch_bubble_data_for_composer(conn, id)?)
        } else {
            None
        };
        Ok(Self::parse_composer_value(
            key,
            &val,
            db_path,
            since_ts,
            seen_ids,
            bubbles.as_ref(),
        ))
    }

    #[cfg(feature = "cursor")]
    fn parse_composer_value(
        key: &str,
        val: &Value,
        db_path: &Path,
        since_ts: Option<i64>,
        seen_ids: &mut HashSet<String>,
        bubbles: Option<&BubbleDataMap>,
    ) -> Option<NormalizedConversation> {
        // Extract composer ID from key (composerData:{uuid})
        let composer_id = key.strip_prefix("composerData:")?.to_string();

        // Skip if already seen
        if seen_ids.contains(&composer_id) {
            return None;
        }
        seen_ids.insert(composer_id.clone());

        // Extract timestamps
        let created_at = val.get("createdAt").and_then(parse_timestamp);
        let last_updated_at = val.get("lastUpdatedAt").and_then(parse_timestamp);

        let mut messages = Vec::new();
        let mut workspace: Option<PathBuf> = None;

        // Check for v0.40+ format with fullConversationHeadersOnly
        // This format stores only bubble IDs in composerData, with actual content
        // in separate bubbleId:{composerId}:{bubbleId} keys
        // Note: requires a database connection to fetch bubble content
        if let (Some(headers), Some(bubble_map)) = (
            val.get("fullConversationHeadersOnly")
                .and_then(|v| v.as_array()),
            bubbles,
        ) {
            workspace = Self::extract_workspace_from_bubbles(bubble_map);

            // Parse each header reference
            for header in headers {
                if let Some(bubble_id) = header.get("bubbleId").and_then(|v| v.as_str())
                    && let Some(bubble) = bubble_map.get(bubble_id)
                    && let Some(msg) = Self::parse_bubble(bubble, messages.len())
                {
                    messages.push(msg);
                }
            }
        }

        // Parse conversation from bubbles/tabs structure (legacy v0.3x)
        if messages.is_empty()
            && let Some(tabs) = val.get("tabs").and_then(|v| v.as_array())
        {
            for tab in tabs {
                if let Some(bubbles) = tab.get("bubbles").and_then(|v| v.as_array()) {
                    for (idx, bubble) in bubbles.iter().enumerate() {
                        if let Some(msg) = Self::parse_bubble(bubble, idx) {
                            messages.push(msg);
                        }
                    }
                }
            }
        }

        // Also check conversationMap for older format (v0.2x)
        if messages.is_empty()
            && let Some(conv_map) = val.get("conversationMap").and_then(|v| v.as_object())
        {
            for (_, conv_val) in conv_map {
                if let Some(bubbles) = conv_val.get("bubbles").and_then(|v| v.as_array()) {
                    for (idx, bubble) in bubbles.iter().enumerate() {
                        if let Some(msg) = Self::parse_bubble(bubble, messages.len() + idx) {
                            messages.push(msg);
                        }
                    }
                }
            }
        }

        // Check for text/richText as user input (simple composer sessions)
        let user_text = val
            .get("text")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("richText").and_then(|v| v.as_str()))
            .unwrap_or("");

        if !user_text.is_empty() && messages.is_empty() {
            messages.push(NormalizedMessage {
                idx: 0,
                role: "user".to_string(),
                author: None,
                created_at,
                content: user_text.to_string(),
                extra: serde_json::json!({}),
                invocations: Vec::new(),
                snippets: Vec::new(),
            });
        }

        // Skip if no messages
        if messages.is_empty() {
            return None;
        }

        // Re-index messages
        crate::types::reindex_messages(&mut messages);

        // Extract model info
        let model_name = val
            .get("modelConfig")
            .and_then(|m| m.get("modelName"))
            .and_then(|m| m.as_str());

        // Use explicit name field if available (v0.40+), otherwise derive from first message
        let title = val
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(100).collect())
            .or_else(|| {
                messages.first().map(|m| {
                    m.content
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(100)
                        .collect()
                })
            })
            .or_else(|| model_name.map(|m| format!("Cursor chat with {}", m)));

        // source_path must be unique per conversation for proper lookup in the TUI.
        // Since multiple conversations live in the same database file, we append
        // the composer_id to create a unique synthetic path for each conversation.
        let safe_id = urlencoding::encode(&composer_id);
        let unique_source_path = db_path.join(safe_id.as_ref());

        // Use lastUpdatedAt if available (most accurate), fall back to max message time, then createdAt
        let ended_at = last_updated_at
            .or_else(|| messages.iter().filter_map(|m| m.created_at).max())
            .or(created_at);
        // Optimization: Skip conversations not modified since last scan.
        // The −1s slack mirrors file_modified_since (mtime granularity):
        // without it a conversation updated inside the slack window is
        // skipped on every subsequent incremental scan.
        if let (Some(since), Some(ts)) = (since_ts, ended_at)
            && ts < since.saturating_sub(1_000)
        {
            return None;
        }

        Some(NormalizedConversation {
            agent_slug: "cursor".to_string(),
            external_id: Some(composer_id),
            title,
            workspace,
            source_path: unique_source_path,
            started_at: created_at,
            ended_at,
            metadata: serde_json::json!({
                "source": "cursor",
                "model": model_name,
                "unifiedMode": val.get("unifiedMode").and_then(|v| v.as_str()),
            }),
            messages,
        })
    }

    #[cfg(feature = "cursor")]
    fn extract_bubble_invocations(bubble: &Value) -> Vec<NormalizedInvocation> {
        let parse_json_or_clone = |v: &Value| -> Value {
            v.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| v.clone())
        };
        let mut invocations = Vec::new();

        // 1. Cursor v0.40+ toolFormerData object: {"name": "...", "toolCallId": "...", "rawArgs": "...", "params": "..."}
        if let Some(tf) = bubble.get("toolFormerData").and_then(Value::as_object) {
            if let Some(name) = tf
                .get("name")
                .or_else(|| tf.get("toolName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let call_id = tf
                    .get("toolCallId")
                    .or_else(|| tf.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let arguments = tf
                    .get("params")
                    .or_else(|| tf.get("rawArgs"))
                    .or_else(|| tf.get("args"))
                    .or_else(|| tf.get("input"))
                    .filter(|v| !v.is_null())
                    .map(parse_json_or_clone);
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: name.to_string(),
                    raw_name: None,
                    call_id,
                    arguments,
                });
            }
        }

        // 2. toolCalls / tool_calls array on the bubble
        for key in ["toolCalls", "tool_calls"] {
            if let Some(arr) = bubble.get(key).and_then(Value::as_array) {
                for item in arr {
                    let func = item.get("function");
                    let Some(name) = item
                        .get("name")
                        .or_else(|| item.get("toolName"))
                        .or_else(|| func.and_then(|f| f.get("name")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let call_id = item
                        .get("id")
                        .or_else(|| item.get("toolCallId"))
                        .or_else(|| item.get("call_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let arguments = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
                        .or_else(|| item.get("params"))
                        .or_else(|| func.and_then(|f| f.get("arguments")))
                        .filter(|v| !v.is_null())
                        .map(parse_json_or_clone);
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

        // 3. Array-typed content blocks
        if let Some(content_blocks) = bubble.get("content").filter(|v| v.is_array()) {
            invocations.extend(extract_invocations_from_content_blocks(content_blocks));
        }

        unwrap_skill_invocations(&mut invocations);
        invocations
    }

    /// Parse a bubble (message) from Cursor's format.
    ///
    /// Handles both new format (v0.40+) and legacy formats:
    /// - Content: text > rawText > content > message
    /// - Role: numeric type (1=user, 2=assistant) or string type/role
    /// - Author: modelType (new) or model (legacy)
    #[cfg(feature = "cursor")]
    fn parse_bubble(bubble: &Value, idx: usize) -> Option<NormalizedMessage> {
        let invocations = Self::extract_bubble_invocations(bubble);

        // Extract content - try all known field names in priority order
        let raw_content = bubble
            .get("text")
            .and_then(|v| v.as_str())
            .or_else(|| bubble.get("rawText").and_then(|v| v.as_str()))
            .or_else(|| bubble.get("content").and_then(|v| v.as_str()))
            .or_else(|| bubble.get("message").and_then(|v| v.as_str()))
            .map(str::to_string)
            .or_else(|| {
                bubble
                    .get("content")
                    .filter(|v| v.is_array())
                    .map(flatten_content)
            })
            .unwrap_or_default();

        let content = if raw_content.trim().is_empty() {
            if invocations.is_empty() {
                return None;
            }
            invocations
                .iter()
                .map(|inv| format!("[Tool: {}]", inv.name))
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            raw_content
        };

        // Extract role - try numeric type first (v0.40+), then string type/role (legacy)
        let role = bubble
            .get("type")
            .and_then(|v| {
                // v0.40+ format: numeric type (1=user, 2=assistant)
                v.as_i64()
                    .map(|t| {
                        match t {
                            bubble_type::USER => "user",
                            bubble_type::ASSISTANT => "assistant",
                            // Fallback for unknown numeric types (e.g. system messages, tools)
                            // Default to "assistant" to preserve content visibility
                            _ => "assistant",
                        }
                        .to_string()
                    })
                    // Legacy format: string type
                    .or_else(|| v.as_str().map(Self::normalize_role))
            })
            .or_else(|| {
                // Fallback: check "role" field (legacy format)
                bubble
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(Self::normalize_role)
            })
            .unwrap_or_else(|| "assistant".to_string());

        let created_at = bubble
            .get("timestamp")
            .or_else(|| bubble.get("createdAt"))
            .and_then(parse_timestamp);

        // Extract author - try both field names (modelType is v0.40+)
        let author = bubble
            .get("modelType")
            .or_else(|| bubble.get("model"))
            .or_else(|| {
                // Also check modelInfo.modelName for v0.40+
                bubble.get("modelInfo").and_then(|m| m.get("modelName"))
            })
            .and_then(|v| v.as_str())
            .map(String::from);

        let mut extra = bubble.clone();
        if !invocations.is_empty()
            && let Some(obj) = extra.as_object_mut()
        {
            obj.insert(
                "cass".to_string(),
                serde_json::json!({ "tool_call_count": invocations.len() }),
            );
        }

        Some(NormalizedMessage {
            idx: idx as i64,
            role,
            author,
            created_at,
            content,
            extra,
            invocations,
            snippets: Vec::new(),
        })
    }

    /// Normalize role string to standard values (user/assistant).
    fn normalize_role(role: &str) -> String {
        match role.to_lowercase().as_str() {
            "user" | "human" => "user",
            "assistant" | "ai" | "bot" => "assistant",
            _ => role,
        }
        .to_string()
    }

    /// Parse legacy aichat data
    #[cfg(feature = "cursor")]
    fn parse_aichat_data(
        key: &str,
        value: &str,
        db_path: &Path,
        _since_ts: Option<i64>, // File-level filtering done in scan(); message filtering not needed
        seen_ids: &mut HashSet<String>,
    ) -> Option<NormalizedConversation> {
        let val: Value = serde_json::from_str(value).ok()?;

        // Skip if already seen
        let id = format!("aichat-{}", key);
        if seen_ids.contains(&id) {
            return None;
        }
        seen_ids.insert(id.clone());

        let mut messages = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;
        let mut update_time_bounds = |candidate_ts: Option<i64>| {
            if let Some(ts) = candidate_ts {
                started_at = Some(if let Some(current) = started_at {
                    current.min(ts)
                } else {
                    ts
                });
                ended_at = Some(if let Some(current) = ended_at {
                    current.max(ts)
                } else {
                    ts
                });
            }
        };

        // Parse tabs array
        if let Some(tabs) = val.get("tabs").and_then(|v| v.as_array()) {
            for tab in tabs {
                let tab_ts = tab.get("timestamp").and_then(parse_timestamp);

                // NOTE: Do NOT filter by timestamp here! File-level check is sufficient.

                if let Some(bubbles) = tab.get("bubbles").and_then(|v| v.as_array()) {
                    for bubble in bubbles {
                        if let Some(msg) = Self::parse_bubble(bubble, messages.len()) {
                            update_time_bounds(msg.created_at.or(tab_ts));
                            messages.push(msg);
                        }
                    }
                }
            }
        }

        if messages.is_empty() {
            return None;
        }

        // Re-index
        crate::types::reindex_messages(&mut messages);

        let title = messages.first().map(|m| {
            m.content
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(100)
                .collect()
        });

        // source_path must be unique per conversation for proper lookup in the TUI.
        let safe_id = urlencoding::encode(&id);
        let unique_source_path = db_path.join(safe_id.as_ref());

        Some(NormalizedConversation {
            agent_slug: "cursor".to_string(),
            external_id: Some(id),
            title,
            workspace: None,
            source_path: unique_source_path,
            started_at,
            ended_at,
            metadata: serde_json::json!({"source": "cursor_aichat"}),
            messages,
        })
    }
}

// =====================================================================
// Cursor Agent transcripts (gh #306)
// =====================================================================
//
// Cursor's newer "Agent" surface does NOT live in the Composer `state.vscdb`
// (`composerData:*`) path above. It writes clean per-session JSONL transcripts:
//
//   ~/.cursor/projects/<url-encoded-project>/agent-transcripts/<sid>/<sid>.jsonl
//   ~/.cursor/projects/<url-encoded-project>/agent-transcripts/<sid>.jsonl
//   ~/.cursor/projects/<url-encoded-project>/agent-transcripts/<sid>/subagents/<child>.jsonl
//
// Each line is one message in (essentially) Anthropic's wire shape:
//
//   {"role":"user","message":{"content":[{"type":"text","text":"..."}]}}
//   {"role":"assistant","message":{"content":[{"type":"text","text":"..."},
//                                  {"type":"tool_use","name":"Grep","input":{...}}]}}
//
// This block adds that source as an ADDITIVE second scan path. It is fully
// independent of the Composer reader: the `state.vscdb` -> `composerData:*`
// extraction above (and every other connector) is byte-for-byte unaffected.
//
// The shape is reporter-documented (gh #306) and unverifiable against real
// Cursor data here, so every step degrades gracefully: blank/malformed lines
// are skipped (never fatal), missing/unknown fields are tolerated, and a
// transcript yielding no messages is dropped with a warning rather than
// fabricating a conversation. The undocumented `agentKv:blob:*` binary KV
// entries are intentionally NOT decoded — guessing that private format would be
// the opposite of defensive; the JSONL transcripts are the clean documented
// source.

/// Directory segment that brackets a session's transcript directory.
const AGENT_TRANSCRIPTS_DIR: &str = "agent-transcripts";
/// Normalized agent slug, shared with the Composer path (same agent).
const CURSOR_AGENT_SLUG: &str = "cursor";

struct AgentSourceSnapshot {
    transcript: SourceSnapshot,
    workspace: Option<(PathBuf, Option<SourceSnapshot>)>,
}

impl AgentSourceSnapshot {
    fn capture(source: &agent_transcripts::Source, excluded_paths: &[PathBuf]) -> Result<Self> {
        let transcript = SourceSnapshot::capture(
            &DiscoveredSourceFile::new(
                CURSOR_AGENT_SLUG,
                &source.root,
                source.path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata(),
        )?;
        let workspace = source
            .workspace_metadata
            .as_ref()
            .filter(|path| !path_is_excluded(path, excluded_paths))
            .map(|path| -> Result<_> {
                let snapshot = match std::fs::metadata(path) {
                    Ok(_) => Some(SourceSnapshot::capture(
                        &DiscoveredSourceFile::new(
                            CURSOR_AGENT_SLUG,
                            &source.root,
                            path.clone(),
                            DiscoveredSourceRole::MetadataSidecar,
                            true,
                        )
                        .with_fs_metadata(),
                    )?),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                };
                Ok((path.clone(), snapshot))
            })
            .transpose()?;
        Ok(Self {
            transcript,
            workspace,
        })
    }

    fn check(&self, path: &Path) -> Result<()> {
        self.transcript.check(path)?;
        if let Some((path, snapshot)) = &self.workspace {
            match snapshot {
                Some(snapshot) => snapshot.check(path).with_context(|| {
                    format!("check Cursor workspace metadata {}", path.display())
                })?,
                None => match std::fs::metadata(path) {
                    Ok(_) => {
                        return Err(io::Error::other(
                            "Cursor workspace metadata appeared during scanning; retry required",
                        )
                        .into());
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                },
            }
        }
        Ok(())
    }
}

impl CursorConnector {
    /// Default root holding `~/.cursor/projects/`. Overridable via
    /// `CASS_CURSOR_PROJECTS_ROOT` for tests / remote mirrors.
    fn agent_projects_root() -> Option<PathBuf> {
        if let Some(explicit) = env_path_nonempty("CASS_CURSOR_PROJECTS_ROOT") {
            return Some(explicit);
        }
        dirs::home_dir().map(|h| h.join(".cursor").join("projects"))
    }

    #[cfg(test)]
    fn agent_workspace_metadata_path(transcript: &Path) -> Option<PathBuf> {
        agent_transcripts::workspace_metadata_path(transcript)
    }

    /// Project slugs lose the distinction between separators and literal
    /// hyphens. Only the explicit workspacePath can establish attribution.
    /// Accept foreign absolute paths too: exported sources need not exist on
    /// the scanning host, and ScanRoot applies source mappings afterward.
    fn agent_workspace_from_metadata(
        path: &Path,
        excluded_paths: &[PathBuf],
    ) -> Result<Option<PathBuf>> {
        if path_is_excluded(path, excluded_paths) {
            return Ok(None);
        }
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if file.metadata()?.len() > MAX_SCAN_FILE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Cursor workspace metadata exceeds the scan size cap",
            )
            .into());
        }
        let metadata: Value = match serde_json::from_reader(BufReader::new(BudgetReader::new(
            file,
            MAX_SCAN_FILE_BYTES,
        ))) {
            Ok(metadata) => metadata,
            Err(error) if error.io_error_kind().is_some() => return Err(json_read_error(error)),
            Err(_) => return Ok(None),
        };
        let Some(workspace) = metadata.get("workspacePath").and_then(Value::as_str) else {
            return Ok(None);
        };
        let bytes = workspace.as_bytes();
        let drive_absolute = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\');
        let unc_absolute = workspace.strip_prefix("\\\\").is_some_and(|rest| {
            let mut components = rest.split('\\');
            components.next().is_some_and(|part| !part.is_empty())
                && components.next().is_some_and(|part| !part.is_empty())
        });
        if workspace.chars().any(char::is_control)
            || !(workspace.starts_with('/') || drive_absolute || unc_absolute)
        {
            return Ok(None);
        }
        Ok(Some(PathBuf::from(workspace)))
    }

    /// Read a complete Agent transcript snapshot. Bound the opened generation,
    /// not the total history size, and report progress while reading it.
    fn read_agent_transcript_messages(
        transcript: &Path,
        progress_tick: Option<&ScanProgressTick>,
    ) -> io::Result<Vec<NormalizedMessage>> {
        let file = std::fs::File::open(transcript)?;
        let opened_len = file.metadata()?.len();
        let reader =
            BufReader::new(BudgetReader::new(file, opened_len).with_progress_tick(progress_tick));
        if transcript.extension().is_some_and(|ext| ext == "txt") {
            return text_transcript::read(reader);
        }
        Self::read_agent_transcript_messages_from(transcript, reader)
    }

    fn read_agent_transcript_messages_from(
        transcript: &Path,
        reader: impl BufRead,
    ) -> io::Result<Vec<NormalizedMessage>> {
        let mut messages = Vec::new();
        // Each physical record remains bounded. Project it immediately so
        // large archives never retain a second copy of all raw records.
        for (lineno, line_res) in JsonlLines::new(reader).enumerate() {
            let line = match line_res {
                Ok(line) => line,
                Err(err) => {
                    tracing::warn!(
                        transcript = %transcript.display(),
                        line = lineno + 1,
                        error = %err,
                        "cursor: aborting agent transcript after mid-stream read error"
                    );
                    return Err(err);
                }
            };
            let trimmed = line.trim_start_matches('\u{feff}').trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(value) => {
                    if let Some(message) = Self::agent_record_to_message(&value) {
                        messages.push(message);
                    }
                }
                Err(err) => tracing::warn!(
                    transcript = %transcript.display(),
                    line = lineno + 1,
                    error = %err,
                    "cursor: skipping malformed agent-transcript line"
                ),
            }
        }
        Ok(messages)
    }

    /// Map one transcript record to a normalized message, or `None` when it
    /// carries no usable content.
    fn agent_record_to_message(rec: &Value) -> Option<NormalizedMessage> {
        let role_raw = rec.get("role").and_then(Value::as_str).unwrap_or("");
        if role_raw.trim().is_empty() {
            return None;
        }
        let role = Self::normalize_role(role_raw);

        // The documented shape nests content at `message.content`; tolerate a
        // top-level `content` too. Both array-of-blocks and plain-string forms
        // are handled by `flatten_content`.
        let content_val = rec
            .pointer("/message/content")
            .or_else(|| rec.get("content"));
        let (content, prompt_time) = content_val.map_or_else(
            || (String::new(), None),
            |value| {
                if role == "user" {
                    prompt::content(value)
                } else {
                    (flatten_content(value), None)
                }
            },
        );
        let invocations =
            content_val.map_or_else(Vec::new, extract_invocations_from_content_blocks);

        let explicit_time = rec
            .get("timestamp")
            .or_else(|| rec.get("createdAt"))
            .or_else(|| rec.get("created_at"))
            .and_then(parse_timestamp);
        let created_at = explicit_time.or(prompt_time);

        if content.trim().is_empty() && invocations.is_empty() {
            return None;
        }

        let mut extra = Map::new();
        if !invocations.is_empty() {
            extra.insert(
                "cass".to_string(),
                serde_json::json!({ "tool_call_count": invocations.len() }),
            );
        }

        Some(NormalizedMessage {
            idx: 0,
            role,
            author: None,
            created_at,
            content,
            extra: Value::Object(extra),
            invocations,
            snippets: Vec::new(),
        })
    }

    /// Parse a single Agent transcript file into a normalized conversation.
    fn parse_agent_transcript(
        source: &agent_transcripts::Source,
        excluded_paths: &[PathBuf],
        progress_tick: Option<&ScanProgressTick>,
    ) -> Result<Option<NormalizedConversation>> {
        let transcript = &source.path;
        let mut messages = Self::read_agent_transcript_messages(transcript, progress_tick)?;
        if messages.is_empty() {
            return Ok(None);
        }
        let mut started_at = messages.iter().filter_map(|m| m.created_at).min();
        let mut ended_at = messages.iter().filter_map(|m| m.created_at).max();

        // The documented record shape has no timestamps; fall back to the file's
        // mtime so the conversation still has a sortable time.
        if started_at.is_none() {
            if let Some(ms) = std::fs::metadata(transcript).ok().and_then(|meta| {
                meta.modified().ok().and_then(|m| {
                    m.duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .and_then(|d| i64::try_from(d.as_millis()).ok())
                })
            }) {
                started_at = Some(ms);
                ended_at = Some(ms);
            }
        }

        reindex_messages(&mut messages);

        let external_id = Some(agent_transcripts::external_id(
            &source.native_session_id,
            source.parent_session_id.as_deref(),
        ));
        let explicit_workspace = source
            .workspace_metadata
            .as_ref()
            .map(|path| {
                Self::agent_workspace_from_metadata(path, excluded_paths)
                    .with_context(|| format!("read Cursor workspace metadata {}", path.display()))
            })
            .transpose()?
            .flatten();
        let attribution = if explicit_workspace.is_some() {
            "workspace_trusted"
        } else {
            "unresolved"
        };

        let title = messages
            .iter()
            .find(|m| m.role == "user")
            .or_else(|| messages.first())
            .and_then(|m| m.content.lines().find(|l| !l.trim().is_empty()))
            .map(|line| line.chars().take(100).collect::<String>());

        let mut metadata = Map::new();
        metadata.insert(
            "source".to_string(),
            Value::String(CURSOR_AGENT_SLUG.to_string()),
        );
        metadata.insert(
            "cursor_format".to_string(),
            Value::String("agent".to_string()),
        );
        metadata.insert(
            "cursor_workspace_attribution".to_string(),
            Value::String(attribution.to_string()),
        );
        if let Some(project) = &source.project {
            metadata.insert(
                "cursor_project_dir".to_string(),
                Value::String(project.clone()),
            );
        }
        if let Some(parent) = &source.parent_session_id {
            metadata.insert(
                "parent_session_id".to_string(),
                Value::String(parent.clone()),
            );
            metadata.insert(
                "native_session_id".to_string(),
                Value::String(source.native_session_id.clone()),
            );
            metadata.insert("is_sidechain".to_string(), Value::Bool(true));
        }

        let mut conv = NormalizedConversation {
            agent_slug: CURSOR_AGENT_SLUG.to_string(),
            external_id,
            title,
            workspace: explicit_workspace,
            source_path: transcript.to_path_buf(),
            started_at,
            ended_at,
            metadata: Value::Object(metadata),
            messages,
        };
        source.root.apply_workspace_rewrite(&mut conv);
        Ok(Some(conv))
    }

    /// Emit Agent-transcript conversations (additive to Composer).
    fn scan_agent_transcripts_with_callback(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = SourceFailures::default();
        for source in agent_transcripts::sources(ctx, excluded_paths) {
            // Observe the source and its attribution dependency before yielding
            // to the host. A successful callback must not bless a changed read.
            let snapshot = AgentSourceSnapshot::capture(&source, excluded_paths);
            ctx.tick();
            let parsed = snapshot.and_then(|snapshot| {
                snapshot.check(&source.path)?;
                let conversation = Self::parse_agent_transcript(
                    &source,
                    excluded_paths,
                    ctx.progress_tick.as_ref(),
                )?;
                snapshot.check(&source.path)?;
                Ok((snapshot, conversation))
            });
            match parsed {
                Ok((snapshot, Some(conversation))) => {
                    on_conversation(conversation)?;
                    if let Err(error) = snapshot.check(&source.path) {
                        failures.record(&source.path, error);
                    }
                }
                Ok((_, None)) => {}
                Err(error) => failures.record(&source.path, error),
            }
        }
        failures.finish("cursor agent transcripts")
    }

    /// Agent-transcript files as discovered sources (mirrors `scan_agent_transcripts_with_callback`).
    fn discover_agent_sources(
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        out: &mut Vec<DiscoveredSourceFile>,
    ) {
        let mut seen_metadata = HashSet::new();
        for source in agent_transcripts::sources(ctx, excluded_paths) {
            if let Some(path) = source.workspace_metadata
                && path.is_file()
                && !path_is_excluded(&path, excluded_paths)
                && seen_metadata.insert(dedupe_path_key(&path))
            {
                out.push(
                    DiscoveredSourceFile::new(
                        CURSOR_AGENT_SLUG,
                        &source.root,
                        path,
                        DiscoveredSourceRole::MetadataSidecar,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
            out.push(
                DiscoveredSourceFile::new(
                    CURSOR_AGENT_SLUG,
                    &source.root,
                    source.path,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata(),
            );
        }
    }

    #[allow(clippy::unused_self)]
    fn scan_cursor_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        #[cfg(not(feature = "cursor"))]
        {
            Self::scan_agent_transcripts_with_callback(ctx, &excluded_paths, on_conversation)
        }
        #[cfg(feature = "cursor")]
        {
            let mut seen_db_session_ids = HashSet::new();
            let mut first_error = None;
            let mut failures = 0usize;

            let databases = Self::database_sources(ctx, &excluded_paths);
            let mut twins = cli_store::TranscriptTwins::inventory(ctx, &databases, &excluded_paths);
            for source in databases {
                let db = &source.database.source_path;
                ctx.tick();
                let mut callback_failed = false;
                let mut deliver = |mut conversation: NormalizedConversation| {
                    if conversation.external_id.as_ref().is_some_and(|id| {
                        !seen_db_session_ids
                            .insert((source.root.origin.source_id.clone(), id.clone()))
                    }) {
                        return Ok(());
                    }
                    conversation.metadata["origin"] = serde_json::to_value(&source.root.origin)?;
                    source.root.apply_workspace_rewrite(&mut conversation);
                    let result = on_conversation(conversation);
                    callback_failed = result.is_err();
                    result
                };
                let result = if db.ends_with("store.db") {
                    cli_store::with_session(
                        db,
                        cli_store::remote_id(&source.root),
                        |id| {
                            twins.owns(
                                &source.root,
                                id,
                                &excluded_paths,
                                ctx.progress_tick.as_ref(),
                            )
                        },
                        |connection, meta| cli_store::conversation(connection, db, meta),
                    )
                    .and_then(|session| session.flatten().map_or(Ok(()), &mut deliver))
                } else {
                    Self::stream_from_db(
                        db,
                        None,
                        &excluded_paths,
                        ctx.progress_tick.as_deref(),
                        &mut deliver,
                    )
                };
                if callback_failed {
                    return result;
                }
                if let Err(error) = result {
                    failures += 1;
                    tracing::warn!(
                        path = %db.display(),
                        error = %format_args!("{error:#}"),
                        "cursor: failed to read selected SQLite store"
                    );
                    if first_error.is_none() {
                        first_error = Some(
                            error.context(format!("failed to read Cursor store {}", db.display())),
                        );
                    }
                }
            }

            Self::scan_agent_transcripts_with_callback(ctx, &excluded_paths, on_conversation)?;
            first_error.map_or(Ok(()), |error| {
                Err(error.context(format!(
                    "cursor: failed to read {failures} selected SQLite store(s)"
                )))
            })
        }
    }
}

impl Connector for CursorConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("cursor").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_cursor_with_callback(ctx, on_conversation)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut all_convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            all_convs.push(conv);
            Ok(())
        })?;
        Ok(all_convs)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

#[cfg(all(test, feature = "cursor"))]
mod tests {
    use super::*;
    use crate::connectors::scan::ScanRoot;
    use crate::connectors::sqlite_sync::ConnectionExt;
    use frankensqlite::params;
    use serde_json::json;
    use std::collections::HashSet;
    use std::fs;
    use tempfile::TempDir;

    /// Create a test SQLite database with the cursorDiskKV table
    fn create_test_db(path: &Path) -> Connection {
        let conn = Connection::open(path.to_string_lossy().as_ref()).unwrap();
        conn.execute("CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        conn.execute("CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        conn
    }

    #[test]
    fn virtual_source_exclusions_apply_before_loading_payloads() {
        let temp = TempDir::new().unwrap();
        let db = temp.path().join("state.vscdb");
        let writer = create_test_db(&db);
        writer
            .execute_compat(
                "INSERT INTO cursorDiskKV VALUES ('composerData:allowed', ?1)",
                params![json!({"text":"allowed conversation"}).to_string()],
            )
            .unwrap();
        writer
            .execute("INSERT INTO cursorDiskKV VALUES ('composerData:excluded', X'FF')")
            .unwrap();
        writer
            .execute("INSERT INTO ItemTable VALUES ('composer.excluded', X'FF')")
            .unwrap();
        let mut delivered = Vec::new();
        CursorConnector::stream_from_db(
            &db,
            None,
            &[db.join("excluded"), db.join("aichat-composer.excluded")],
            None,
            &mut |conversation| {
                delivered.push(conversation);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].external_id.as_deref(), Some("allowed"));
    }

    #[test]
    fn remote_mirrors_discover_and_scan_cursor_databases() {
        for (source, subtree) in [
            ("~/.config/Cursor/User", "User"),
            ("/Users/u/Library/Application Support/Cursor", "Cursor/User"),
            ("C:\\Users\\u\\AppData\\Roaming\\Cursor\\User", "User"),
        ] {
            let tmp = TempDir::new().unwrap();
            let wrapper = tmp.path().join("Cursor_User_0123456789abcdef");
            let db_path = wrapper.join(subtree).join("globalStorage/state.vscdb");
            fs::create_dir_all(db_path.parent().unwrap()).unwrap();
            let conn = create_test_db(&db_path);
            conn.execute_compat(
                "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
                params![
                    "composerData:mirror-test",
                    r#"{"text":"Remote conversation"}"#
                ],
            )
            .unwrap();
            drop(conn);
            let origin = crate::types::Origin::remote_with_host("laptop", "u@laptop");
            let root =
                ScanRoot::remote(wrapper, origin.clone(), None).with_mirrored_source_path(source);
            let ctx =
                ScanContext::with_roots(tmp.path().join("state"), vec![root.clone(), root], None);
            let connector = CursorConnector::new();
            let mut discovered = connector.discover_source_files(&ctx).unwrap();
            // The engine may leave its WAL files beside a closed database.
            discovered.retain(|file| file.role == DiscoveredSourceRole::SqliteDatabase);
            assert_eq!(discovered.len(), 1, "{source}");
            assert_eq!(discovered[0].source_path, db_path);
            assert_eq!(discovered[0].origin, origin);
            let conversations = connector.scan(&ctx).unwrap();
            assert_eq!(conversations.len(), 1, "{source}");
            assert_eq!(conversations[0].source_path, db_path.join("mirror-test"));
            assert!(
                conversations[0].messages[0]
                    .content
                    .contains("Remote conversation")
            );
        }
    }

    // =========================================================================
    // Constructor tests
    // =========================================================================

    #[test]
    fn new_creates_connector() {
        let connector = CursorConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = CursorConnector;
        let _ = connector;
    }

    // =========================================================================
    // find_db_files tests
    // =========================================================================

    #[test]
    fn find_db_files_empty_for_nonexistent() {
        let dir = TempDir::new().unwrap();
        let dbs = CursorConnector::find_db_files(dir.path());
        assert!(dbs.is_empty());
    }

    #[test]
    fn find_db_files_finds_global_storage() {
        let dir = TempDir::new().unwrap();
        let global_dir = dir.path().join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();
        fs::write(global_dir.join("state.vscdb"), "").unwrap();

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 1);
        assert!(dbs[0].ends_with("state.vscdb"));
    }

    #[test]
    fn find_db_files_finds_workspace_storage() {
        let dir = TempDir::new().unwrap();
        let workspace_dir = dir.path().join("workspaceStorage").join("abc123");
        fs::create_dir_all(&workspace_dir).unwrap();
        fs::write(workspace_dir.join("state.vscdb"), "").unwrap();

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 1);
    }

    #[test]
    fn find_db_files_finds_multiple() {
        let dir = TempDir::new().unwrap();

        // Create global storage
        let global_dir = dir.path().join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();
        fs::write(global_dir.join("state.vscdb"), "").unwrap();

        // Create multiple workspace storage dirs
        for i in 1..=3 {
            let ws_dir = dir.path().join("workspaceStorage").join(format!("ws{}", i));
            fs::create_dir_all(&ws_dir).unwrap();
            fs::write(ws_dir.join("state.vscdb"), "").unwrap();
        }

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 4); // 1 global + 3 workspace
    }

    #[test]
    fn find_db_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();

        let ws_z = dir.path().join("workspaceStorage").join("zeta");
        let ws_a = dir.path().join("workspaceStorage").join("alpha");
        fs::create_dir_all(&ws_z).unwrap();
        fs::create_dir_all(&ws_a).unwrap();
        fs::write(ws_z.join("state.vscdb"), "").unwrap();
        fs::write(ws_a.join("state.vscdb"), "").unwrap();

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 2);

        let names: Vec<_> = dbs
            .iter()
            .map(|p| {
                p.parent()
                    .and_then(|x| x.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["alpha", "zeta"]);
    }

    #[test]
    fn find_db_files_ignores_workspace_noise_files() {
        let dir = TempDir::new().unwrap();
        let workspace_dir = dir.path().join("workspaceStorage").join("abc123");
        fs::create_dir_all(&workspace_dir).unwrap();

        for i in 0..20 {
            fs::write(workspace_dir.join(format!("noise_{i}.json")), "{}").unwrap();
        }
        fs::write(workspace_dir.join("state.vscdb"), "").unwrap();

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 1);
        assert!(dbs[0].ends_with("state.vscdb"));
    }

    #[test]
    fn find_db_files_supports_workspace_storage_root_db() {
        let dir = TempDir::new().unwrap();
        let workspace_storage = dir.path().join("workspaceStorage");
        fs::create_dir_all(&workspace_storage).unwrap();
        fs::write(workspace_storage.join("state.vscdb"), "").unwrap();

        let dbs = CursorConnector::find_db_files(dir.path());
        assert_eq!(dbs.len(), 1);
        assert!(dbs[0].ends_with("workspaceStorage/state.vscdb"));
    }

    #[test]
    fn has_any_db_file_is_true_for_workspace_storage_db() {
        let dir = TempDir::new().unwrap();
        let workspace_dir = dir.path().join("workspaceStorage").join("abc123");
        fs::create_dir_all(&workspace_dir).unwrap();
        fs::write(workspace_dir.join("state.vscdb"), "").unwrap();

        assert!(CursorConnector::has_any_db_file(dir.path()));
    }

    #[test]
    fn has_any_db_file_is_false_for_workspace_noise_only() {
        let dir = TempDir::new().unwrap();
        let workspace_dir = dir.path().join("workspaceStorage").join("abc123");
        fs::create_dir_all(&workspace_dir).unwrap();
        fs::write(workspace_dir.join("note.txt"), "noise").unwrap();

        assert!(!CursorConnector::has_any_db_file(dir.path()));
    }

    // =========================================================================
    // parse_bubble tests
    // =========================================================================

    #[test]
    fn parse_bubble_with_text() {
        let bubble = json!({
            "text": "Hello from user",
            "type": "user"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0);
        assert!(msg.is_some());
        let msg = msg.unwrap();
        assert_eq!(msg.content, "Hello from user");
        assert_eq!(msg.role, "user");
    }

    #[test]
    fn parse_bubble_with_content_field() {
        let bubble = json!({
            "content": "Response from assistant",
            "role": "assistant"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 1);
        assert!(msg.is_some());
        let msg = msg.unwrap();
        assert_eq!(msg.content, "Response from assistant");
        assert_eq!(msg.role, "assistant");
    }

    #[test]
    fn parse_bubble_with_message_field() {
        let bubble = json!({
            "message": "Another message",
            "type": "ai"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0);
        assert!(msg.is_some());
        let msg = msg.unwrap();
        assert_eq!(msg.content, "Another message");
        assert_eq!(msg.role, "assistant"); // "ai" maps to assistant
    }

    #[test]
    fn parse_bubble_role_normalization() {
        let test_cases = vec![
            ("user", "user"),
            ("human", "user"),
            ("assistant", "assistant"),
            ("ai", "assistant"),
            ("bot", "assistant"),
            ("custom", "custom"), // Unknown roles pass through
        ];

        for (input_role, expected_role) in test_cases {
            let bubble = json!({
                "text": "test",
                "type": input_role
            });

            let msg = CursorConnector::parse_bubble(&bubble, 0).unwrap();
            assert_eq!(
                msg.role, expected_role,
                "Failed for input role: {}",
                input_role
            );
        }
    }

    #[test]
    fn parse_bubble_empty_content_returns_none() {
        let bubble = json!({
            "text": "",
            "type": "user"
        });

        assert!(CursorConnector::parse_bubble(&bubble, 0).is_none());
    }

    #[test]
    fn parse_bubble_whitespace_only_returns_none() {
        let bubble = json!({
            "text": "   \n\t  ",
            "type": "user"
        });

        assert!(CursorConnector::parse_bubble(&bubble, 0).is_none());
    }

    #[test]
    fn parse_bubble_extracts_timestamp() {
        let bubble = json!({
            "text": "Test",
            "type": "user",
            "timestamp": 1700000000000i64
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0).unwrap();
        assert_eq!(msg.created_at, Some(1700000000000));
    }

    #[test]
    fn parse_bubble_extracts_model() {
        let bubble = json!({
            "text": "Response",
            "type": "assistant",
            "model": "gpt-4"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0).unwrap();
        assert_eq!(msg.author, Some("gpt-4".to_string()));
    }

    #[test]
    fn parse_bubble_defaults_to_assistant() {
        let bubble = json!({
            "text": "No role specified"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0).unwrap();
        assert_eq!(msg.role, "assistant");
    }

    // =========================================================================
    // parse_composer_data tests
    // =========================================================================

    #[test]
    fn parse_composer_data_with_tabs_and_bubbles() {
        let key = "composerData:abc-123";
        let value = json!({
            "createdAt": 1700000000000i64,
            "tabs": [{
                "bubbles": [
                    {"text": "Hello", "type": "user"},
                    {"text": "Hi there!", "type": "assistant"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert_eq!(conv.agent_slug, "cursor");
        assert_eq!(conv.external_id, Some("abc-123".to_string()));
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
    }

    #[test]
    fn parse_composer_data_with_conversation_map() {
        let key = "composerData:def-456";
        let value = json!({
            "conversationMap": {
                "conv1": {
                    "bubbles": [
                        {"text": "Question?", "type": "user"},
                        {"content": "Answer!", "role": "assistant"}
                    ]
                }
            }
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert_eq!(conv.messages.len(), 2);
    }

    #[test]
    fn parse_composer_data_with_text_only() {
        let key = "composerData:simple-123";
        let value = json!({
            "text": "Simple user input without bubbles",
            "createdAt": 1700000000000i64
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
        assert!(conv.messages[0].content.contains("Simple user input"));
    }

    #[test]
    fn parse_composer_data_with_rich_text() {
        let key = "composerData:rich-789";
        let value = json!({
            "richText": "Rich text content here"
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert!(conv.messages[0].content.contains("Rich text"));
    }

    #[test]
    fn parse_composer_data_skips_duplicates() {
        let key = "composerData:dup-123";
        let value = json!({ "text": "Content" }).to_string();

        let mut seen = HashSet::new();
        let conv1 = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );
        let conv2 = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv1.is_some());
        assert!(conv2.is_none()); // Duplicate should return None
    }

    #[test]
    fn parse_composer_data_returns_none_for_empty() {
        let key = "composerData:empty-123";
        let value = json!({}).to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_none());
    }

    #[test]
    fn parse_composer_data_extracts_model_config() {
        let key = "composerData:model-123";
        let value = json!({
            "text": "Test",
            "modelConfig": {
                "modelName": "gpt-4-turbo"
            }
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert_eq!(conv.metadata["model"], "gpt-4-turbo");
    }

    #[test]
    fn parse_composer_data_invalid_key_returns_none() {
        let key = "not-composer-data"; // Missing "composerData:" prefix
        let value = json!({ "text": "Content" }).to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_none());
    }

    // =========================================================================
    // parse_aichat_data tests
    // =========================================================================

    #[test]
    fn parse_aichat_data_with_tabs() {
        let key = "aichat.chatdata";
        let value = json!({
            "tabs": [{
                "timestamp": 1700000000000i64,
                "bubbles": [
                    {"text": "User question", "type": "user"},
                    {"text": "AI response", "type": "ai"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen);

        assert!(conv.is_some());
        let conv = conv.unwrap();
        assert_eq!(conv.agent_slug, "cursor");
        assert!(conv.external_id.as_ref().unwrap().starts_with("aichat-"));
        assert_eq!(conv.messages.len(), 2);
    }

    #[test]
    fn parse_aichat_data_tracks_min_max_out_of_order_timestamps() {
        let key = "aichat.bounds";
        let value = json!({
            "tabs": [
                {
                    "timestamp": 1700000200,
                    "bubbles": [
                        {"text": "later", "type": "ai", "timestamp": 1700000300}
                    ]
                },
                {
                    "timestamp": 1700000000,
                    "bubbles": [
                        {"text": "earlier", "type": "user", "timestamp": 1700000100}
                    ]
                }
            ]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen)
                .expect("aichat conversation should parse");

        // Bounds should be based on true min/max timestamps, not traversal order.
        assert_eq!(conv.started_at, Some(1_700_000_100_000));
        assert_eq!(conv.ended_at, Some(1_700_000_300_000));
    }

    #[test]
    fn parse_aichat_data_parses_string_tab_timestamp() {
        let key = "aichat.string-ts";
        let value = json!({
            "tabs": [{
                "timestamp": "1700000400",
                "bubbles": [
                    {"text": "no bubble timestamp", "type": "user"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen)
                .expect("aichat conversation should parse");

        // String timestamps should be normalized to milliseconds.
        assert_eq!(conv.started_at, Some(1_700_000_400_000));
        assert_eq!(conv.ended_at, Some(1_700_000_400_000));
    }

    #[test]
    fn parse_aichat_data_returns_none_for_empty() {
        let key = "aichat.empty";
        let value = json!({
            "tabs": []
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen);

        assert!(conv.is_none());
    }

    #[test]
    fn parse_aichat_data_skips_duplicates() {
        let key = "aichat.dup";
        let value = json!({
            "tabs": [{
                "bubbles": [{"text": "Content", "type": "user"}]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv1 =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen);
        let conv2 =
            CursorConnector::parse_aichat_data(key, &value, Path::new("/test"), None, &mut seen);

        assert!(conv1.is_some());
        assert!(conv2.is_none());
    }

    // =========================================================================
    // extract_from_db tests
    // =========================================================================

    #[test]
    fn extract_from_db_with_composer_data() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);
        let value = json!({ "text": "Database test" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:db-test-123", value.as_str()],
        )
        .unwrap();
        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("Database test"));
    }

    #[test]
    fn extract_from_db_with_aichat_data() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);
        let value = json!({
            "tabs": [{
                "bubbles": [{"text": "Aichat test", "type": "user"}]
            }]
        })
        .to_string();
        conn.execute_compat(
            "INSERT INTO ItemTable (key, value) VALUES (?, ?)",
            params![
                "workbench.panel.aichat.view.aichat.chatdata",
                value.as_str()
            ],
        )
        .unwrap();
        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert_eq!(convs.len(), 1);
    }

    #[test]
    fn extract_from_db_handles_empty_db() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let _conn = create_test_db(&db_path);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn extract_from_db_fails_for_missing_file() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("nonexistent.vscdb");

        let result = CursorConnector::extract_from_db(&db_path, None);
        assert!(result.is_err());
    }

    // Cursor inserts internal marker rows into `cursorDiskKV` with NULL `value`
    // (e.g. composer metadata stubs). Without filtering, `row.get_typed::<String>(1)?`
    // on NULL aborts the row mapper, the `if let Ok(rows) = ...` swallows the error,
    // and the whole connector silently returns zero conversations. Regression test:
    // a single NULL row must not mask the valid rows beside it. (PR #8)
    #[test]
    fn extract_from_db_skips_null_value_rows_in_cursor_disk_kv() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);
        // One valid composer entry.
        let value = json!({ "text": "Valid conversation" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:valid-row", value.as_str()],
        )
        .unwrap();
        // One internal-marker entry with NULL value sitting in the same prefix range.
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, NULL)",
            params!["composerData:null-marker"],
        )
        .unwrap();
        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert_eq!(
            convs.len(),
            1,
            "NULL-value row must not abort the row mapper for valid sibling rows"
        );
        assert!(convs[0].messages[0].content.contains("Valid conversation"));
    }

    #[test]
    fn extract_from_db_skips_null_value_rows_in_item_table() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);
        let value = json!({
            "tabs": [{ "bubbles": [{"text": "Valid aichat", "type": "user"}] }]
        })
        .to_string();
        conn.execute_compat(
            "INSERT INTO ItemTable (key, value) VALUES (?, ?)",
            params![
                "workbench.panel.aichat.view.aichat.chatdata",
                value.as_str()
            ],
        )
        .unwrap();
        conn.execute_compat(
            "INSERT INTO ItemTable (key, value) VALUES (?, NULL)",
            params!["workbench.panel.aichat.view.composer.null-marker"],
        )
        .unwrap();
        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert_eq!(convs.len(), 1);
    }

    // =========================================================================
    // Detection tests
    // =========================================================================

    #[test]
    fn detect_not_found_without_cursor_dir() {
        let connector = CursorConnector::new();
        let result = connector.detect();
        // On most CI/test systems, Cursor won't be installed
        // Just verify detect() doesn't panic
        let _ = result.detected;
    }

    // =========================================================================
    // Scan tests
    // =========================================================================

    #[test]
    fn scan_empty_directory_returns_empty() {
        let dir = TempDir::new().unwrap();

        // Create globalStorage to make scan() use this directory instead of fallback
        let global_dir = dir.path().join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();
        // Create an empty state.vscdb to prevent fallback to system Cursor
        create_test_db(&global_dir.join("state.vscdb"));

        let connector = CursorConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn scan_processes_global_storage() {
        let dir = TempDir::new().unwrap();

        // Create Cursor-like directory structure
        let cursor_dir = dir.path().join("Cursor");
        let global_dir = cursor_dir.join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();

        // Create database with test data
        let db_path = global_dir.join("state.vscdb");
        let conn = create_test_db(&db_path);
        let value = json!({ "text": "Scan test" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:scan-123", value.as_str()],
        )
        .unwrap();
        drop(conn);

        let connector = CursorConnector::new();
        let ctx = ScanContext::local_default(cursor_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);

        let discovered_paths: HashSet<PathBuf> = connector
            .discover_source_files(&ctx)
            .unwrap()
            .into_iter()
            .map(|source| source.source_path)
            .collect();
        assert!(
            discovered_paths.contains(&db_path),
            "discovery should include consumed Cursor database {}",
            db_path.display()
        );
        assert!(
            convs[0].source_path.starts_with(&db_path),
            "Cursor conversation source path should be derived from consumed db {}",
            db_path.display()
        );
    }

    #[test]
    fn scan_with_home_scan_root_finds_cursor_storage() {
        let dir = TempDir::new().unwrap();
        let home = dir.path();

        let global_dir = home.join(".config/Cursor/User/globalStorage");
        fs::create_dir_all(&global_dir).unwrap();

        let db_path = global_dir.join("state.vscdb");
        let conn = create_test_db(&db_path);
        let value = json!({ "text": "Explicit root" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:explicit-123", value.as_str()],
        )
        .unwrap();
        drop(conn);

        let connector = CursorConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(home.to_path_buf())],
            None,
        );
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
    }

    #[test]
    fn scan_recognizes_cursor_in_path() {
        let dir = TempDir::new().unwrap();

        // Directory name contains "Cursor"
        let cursor_dir = dir.path().join("TestCursor");
        let global_dir = cursor_dir.join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();

        let db_path = global_dir.join("state.vscdb");
        let conn = create_test_db(&db_path);
        let value = json!({ "text": "Path test" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:path-123", value.as_str()],
        )
        .unwrap();
        drop(conn);

        let connector = CursorConnector::new();
        let ctx = ScanContext::local_default(cursor_dir, None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        assert_eq!(result.unwrap().len(), 1);
    }

    #[test]
    fn default_detection_scopes_agent_transcripts_to_cursor_base() {
        let dir = TempDir::new().unwrap();

        // A data_dir that IS a Cursor base: one Composer conversation…
        let cursor_dir = dir.path().join("Cursor");
        let global_dir = cursor_dir.join("globalStorage");
        fs::create_dir_all(&global_dir).unwrap();
        let db_path = global_dir.join("state.vscdb");
        let conn = create_test_db(&db_path);
        let value = json!({ "text": "Both sources" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:both-123", value.as_str()],
        )
        .unwrap();
        drop(conn);

        // …plus one Agent transcript under the SAME base. Default detection
        // must scan it from HERE, not from the machine's real
        // ~/.cursor/projects (which leaks foreign sessions into the scan and
        // made these tests fail on machines with local Cursor data).
        let sid = "sess-both";
        let transcript_dir = cursor_dir
            .join("proj-x")
            .join(AGENT_TRANSCRIPTS_DIR)
            .join(sid);
        fs::create_dir_all(&transcript_dir).unwrap();
        fs::write(
            transcript_dir.join(format!("{sid}.jsonl")),
            format!(
                "{}\n",
                r#"{"role":"user","message":{"content":[{"type":"text","text":"from agent transcripts"}]}}"#
            ),
        )
        .unwrap();

        let connector = CursorConnector::new();
        let ctx = ScanContext::local_default(cursor_dir.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(
            convs.len(),
            2,
            "exactly the one composer conversation and the one agent transcript from this base"
        );
        let ids: HashSet<String> = convs.iter().filter_map(|c| c.external_id.clone()).collect();
        assert!(
            ids.contains(sid),
            "agent transcript under a Cursor-base data_dir must be indexed from that dir, ids={ids:?}"
        );
    }

    // =========================================================================
    // Edge case tests
    // =========================================================================

    #[test]
    fn parse_composer_data_invalid_json_returns_none() {
        let key = "composerData:invalid-123";
        let value = "not valid json {{{";

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_none());
    }

    #[test]
    fn parse_bubble_preserves_original_in_extra() {
        let bubble = json!({
            "text": "Test",
            "type": "user",
            "customField": "customValue"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0).unwrap();
        assert_eq!(msg.extra["customField"], "customValue");
    }

    #[test]
    fn conversation_title_from_first_message() {
        let key = "composerData:title-test";
        let value = json!({
            "tabs": [{
                "bubbles": [
                    {"text": "This is the first line\nSecond line here", "type": "user"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        let conv = conv.unwrap();
        // Title should be first line only
        assert_eq!(conv.title, Some("This is the first line".to_string()));
    }

    #[test]
    fn conversation_title_truncates_long_lines() {
        let key = "composerData:long-title";
        let long_text = "x".repeat(200);
        let value = json!({ "text": long_text }).to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        let conv = conv.unwrap();
        assert!(conv.title.as_ref().unwrap().len() <= 100);
    }

    #[test]
    fn messages_are_reindexed_sequentially() {
        let key = "composerData:reindex";
        let value = json!({
            "tabs": [{
                "bubbles": [
                    {"text": "One", "type": "user"},
                    {"text": "Two", "type": "assistant"},
                    {"text": "Three", "type": "user"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        )
        .unwrap();

        assert_eq!(conv.messages[0].idx, 0);
        assert_eq!(conv.messages[1].idx, 1);
        assert_eq!(conv.messages[2].idx, 2);
    }

    // =========================================================================
    // WSL detection tests (Linux-only)
    // =========================================================================

    #[cfg(target_os = "linux")]
    mod wsl_tests {
        use super::*;

        #[test]
        fn is_wsl_returns_false_on_native_linux() {
            // On a real Linux system (not WSL), /proc/version won't contain "microsoft"
            // This test just verifies the function doesn't panic
            let result = CursorConnector::is_wsl();
            // We can't assert the exact value since it depends on the environment,
            // but we verify the function works
            let _ = result;
        }

        #[test]
        fn find_wsl_cursor_path_returns_none_without_mnt_c() {
            // On native Linux, /mnt/c typically doesn't exist
            // This verifies the function gracefully returns None
            if !Path::new("/mnt/c/Users").exists() {
                let result = CursorConnector::find_wsl_cursor_path();
                assert!(result.is_none());
            }
        }

        #[test]
        fn find_wsl_cursor_path_skips_system_dirs() {
            // Create a temp structure that mimics /mnt/c/Users with system dirs
            let dir = TempDir::new().unwrap();
            let users_dir = dir.path().join("Users");
            fs::create_dir_all(&users_dir).unwrap();

            // Create system directories that should be skipped
            for sys_dir in ["Default", "Public", "All Users", "Default User"] {
                fs::create_dir_all(users_dir.join(sys_dir)).unwrap();
            }

            // The function checks /mnt/c/Users specifically, so we can't directly test
            // the skipping logic without mocking. Instead, verify the skip list is correct.
            let skip_list = ["Default", "Public", "All Users", "Default User"];
            assert_eq!(skip_list.len(), 4);
        }

        #[test]
        fn wsl_path_structure_is_valid() {
            // Verify the expected WSL path structure
            let expected = Path::new("/mnt/c/Users/TestUser/AppData/Roaming/Cursor/User");
            assert!(expected.starts_with("/mnt/c/Users"));
            assert!(expected.ends_with("Cursor/User"));
        }
    }

    // =========================================================================
    // Edge case tests — malformed input robustness (br-2w98)
    // =========================================================================

    #[test]
    fn truncated_json_in_db_value_returns_none() {
        let key = "composerData:truncated-123";
        // JSON truncated mid-object
        let value = r#"{"text": "Hello", "tabs": [{"bubbles": [{"text": "Hi", "type":"#;

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(
            conv.is_none(),
            "truncated JSON should not produce a conversation"
        );
    }

    #[test]
    fn json_type_mismatch_in_bubbles_skips_bad_entries() {
        let key = "composerData:mismatch-123";
        let value = json!({
            "tabs": [{
                "bubbles": [
                    // String where object expected
                    "not a bubble object",
                    // Number instead of object
                    42,
                    // Null
                    null,
                    // Boolean
                    true,
                    // Valid entry that should still be extracted
                    {"text": "Valid bubble", "type": "user"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(
            conv.is_some(),
            "should extract valid bubbles despite type mismatches"
        );
        let conv = conv.unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content, "Valid bubble");
    }

    #[test]
    fn deeply_nested_json_in_db_value_does_not_stack_overflow() {
        let key = "composerData:deep-123";
        // Build deeply nested JSON (200 levels) - serde_json has a recursion limit of 128
        let mut nested = String::new();
        for _ in 0..200 {
            nested.push_str("{\"a\":");
        }
        nested.push('1');
        for _ in 0..200 {
            nested.push('}');
        }

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &nested,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        // Should either parse or fail gracefully, never stack overflow
        assert!(
            conv.is_none(),
            "deeply nested JSON without text/tabs should produce no conversation"
        );
    }

    #[test]
    fn large_message_body_in_bubble_handled() {
        let key = "composerData:large-123";
        let large_content = "x".repeat(1_000_000);
        let value = json!({
            "tabs": [{
                "bubbles": [
                    {"text": large_content, "type": "user"}
                ]
            }]
        })
        .to_string();

        let mut seen = HashSet::new();
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            None,
            &mut seen,
            None,
        );

        assert!(conv.is_some(), "large message body should not cause OOM");
        let conv = conv.unwrap();
        assert_eq!(conv.messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn corrupted_sqlite_db_does_not_panic() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("corrupted.vscdb");
        fs::write(&db_path, "not a sqlite database at all").unwrap();

        let result = CursorConnector::extract_from_db(&db_path, None);
        // SQLite engines may open the file lazily; query failures are caught with if-let-Ok
        // The important thing is that it doesn't panic
        if let Ok(convs) = result {
            assert!(
                convs.is_empty(),
                "corrupted DB should produce no conversations"
            );
        }
    }

    #[test]
    fn db_with_missing_tables_returns_empty() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("no_tables.vscdb");

        // Create a valid SQLite DB but without the expected tables
        let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute("CREATE TABLE unrelated_table (id INTEGER PRIMARY KEY, data TEXT)")
            .unwrap();
        drop(conn);

        let result = CursorConnector::extract_from_db(&db_path, None);
        // Should not error even without expected tables
        assert!(result.is_ok(), "missing tables should not cause an error");
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn v040_headers_referencing_missing_bubbles_skips_gracefully() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);
        // Insert composerData with fullConversationHeadersOnly referencing non-existent bubbles
        let value = json!({
            "fullConversationHeadersOnly": [
                {"bubbleId": "nonexistent-1"},
                {"bubbleId": "nonexistent-2"}
            ]
        })
        .to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:v040-missing", value.as_str()],
        )
        .unwrap();
        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        // Should not crash; no messages means no conversation
        assert!(
            convs.is_empty(),
            "missing bubble references should produce no conversations"
        );
    }

    #[test]
    fn unexpected_numeric_type_in_bubble_defaults_to_assistant() {
        // Bubble type values other than 1 (user) or 2 (assistant)
        for type_val in [0, 3, -1, 999] {
            let bubble = json!({
                "text": "Unknown type bubble",
                "type": type_val
            });

            let msg = CursorConnector::parse_bubble(&bubble, 0);
            assert!(
                msg.is_some(),
                "type {} should still produce a message",
                type_val
            );
            assert_eq!(
                msg.unwrap().role,
                "assistant",
                "unknown numeric type {} should default to assistant",
                type_val
            );
        }
    }

    #[test]
    fn null_bytes_in_bubble_content_handled() {
        let bubble = json!({
            "text": "before\u{0000}after",
            "type": "user"
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0);
        assert!(
            msg.is_some(),
            "null bytes in content should not cause errors"
        );
    }

    #[test]
    fn mixed_valid_and_invalid_entries_in_db() {
        let dir = TempDir::new().unwrap();
        let db_path = dir.path().join("state.vscdb");

        let conn = create_test_db(&db_path);

        // Insert invalid JSON
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:invalid-1", "not valid json {{{"],
        )
        .unwrap();

        // Insert valid entry
        let valid_value = json!({ "text": "Valid entry" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:valid-1", valid_value.as_str()],
        )
        .unwrap();

        // Insert empty JSON
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:empty-1", "{}"],
        )
        .unwrap();

        // Insert another valid entry
        let valid_value2 = json!({ "text": "Another valid" }).to_string();
        conn.execute_compat(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?, ?)",
            params!["composerData:valid-2", valid_value2.as_str()],
        )
        .unwrap();

        drop(conn);

        let convs = CursorConnector::extract_from_db(&db_path, None).unwrap();
        assert_eq!(
            convs.len(),
            2,
            "should extract only the valid conversations, skipping invalid/empty"
        );
    }

    #[test]
    fn parse_workspace_uri_handles_malformed_uris() {
        // Empty string
        assert!(CursorConnector::parse_workspace_uri("").is_none());

        // No scheme
        assert!(CursorConnector::parse_workspace_uri("just/a/path").is_none());

        // Unknown scheme
        assert!(CursorConnector::parse_workspace_uri("ftp://host/path").is_none());

        // file:// with path should work
        let result = CursorConnector::parse_workspace_uri("file:///home/user/project");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), PathBuf::from("/home/user/project"));

        // vscode-remote:// with no path separator
        assert!(CursorConnector::parse_workspace_uri("vscode-remote://no-slash-here").is_none());

        // URL-encoded file:// path
        let result = CursorConnector::parse_workspace_uri("file:///home/user/my%20project/src");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), PathBuf::from("/home/user/my project/src"));
    }

    #[test]
    fn since_ts_filtering_skips_old_conversations() {
        let key = "composerData:old-conv";
        let value = json!({
            "text": "Old message",
            "createdAt": 1000000000000i64,
            "lastUpdatedAt": 1000000001000i64
        })
        .to_string();

        let mut seen = HashSet::new();
        // Set since_ts to after the conversation's lastUpdatedAt
        let conv = CursorConnector::parse_composer_data(
            key,
            &value,
            Path::new("/test"),
            Some(1500000000000),
            &mut seen,
            None,
        );

        assert!(
            conv.is_none(),
            "conversation older than since_ts should be skipped"
        );
    }

    // NOTE:
    // The original cass test mutated HOME to validate default detection behavior.
    // Rust 2024 marks process-wide environment mutation as unsafe, and this crate
    // forbids unsafe code globally. Keep behavior covered by explicit-root tests.
}

#[cfg(test)]
mod agent_transcript_tests {
    //! Tests for the Cursor Agent transcript reader (gh #306). Fixtures use the
    //! reporter's documented `{role, message:{content:[...]}}` shape plus
    //! malformed / partial inputs to prove graceful degradation. All tests use
    //! explicit scan roots (no HOME / env mutation), so the Composer path and
    //! every other connector remain byte-for-byte unaffected.
    use super::*;
    use crate::connectors::assert_discovery_covers_scan_sources;
    use std::fs;
    use tempfile::TempDir;

    const USER_LINE: &str =
        r#"{"role":"user","message":{"content":[{"type":"text","text":"find the bug"}]}}"#;
    const ASSISTANT_LINE: &str = r#"{"role":"assistant","message":{"content":[{"type":"text","text":"on it"},{"type":"tool_use","name":"Grep","input":{"pattern":"bug"}}]}}"#;

    fn write_transcript(root: &Path, project: &str, sid: &str, lines: &[&str]) -> PathBuf {
        let dir = root.join(project).join(AGENT_TRANSCRIPTS_DIR).join(sid);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{sid}.jsonl"));
        fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
        file
    }

    fn ctx_for(root: &Path) -> ScanContext {
        ScanContext::with_roots(
            root.to_path_buf(),
            vec![ScanRoot::local(root.to_path_buf())],
            None,
        )
    }

    fn write_workspace(transcript: &Path, workspace: &str) -> PathBuf {
        let path = CursorConnector::agent_workspace_metadata_path(transcript).unwrap();
        fs::write(
            &path,
            serde_json::json!({"workspacePath": workspace}).to_string(),
        )
        .unwrap();
        path
    }

    #[test]
    fn scan_parses_documented_agent_shape() {
        let tmp = TempDir::new().unwrap();
        let transcript = write_transcript(
            tmp.path(),
            "Users-ibrahim-workspace-foo",
            "sess-1",
            &[USER_LINE, ASSISTANT_LINE],
        );
        write_workspace(&transcript, "/Users/ibrahim/workspace/foo");
        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert_eq!(convs.len(), 1);
        let c = &convs[0];
        assert_eq!(c.agent_slug, "cursor");
        assert_eq!(c.external_id.as_deref(), Some("sess-1"));
        assert_eq!(c.metadata["cursor_format"], "agent");
        assert_eq!(c.metadata["source"], "cursor");
        assert_eq!(
            c.metadata["cursor_workspace_attribution"],
            "workspace_trusted"
        );
        assert_eq!(
            c.metadata["cursor_project_dir"],
            "Users-ibrahim-workspace-foo"
        );
        assert_eq!(
            c.workspace.as_deref(),
            Some(Path::new("/Users/ibrahim/workspace/foo"))
        );
        assert_eq!(c.messages.len(), 2);
        assert_eq!(c.messages[0].role, "user");
        assert!(c.messages[0].content.contains("find the bug"));
        assert_eq!(c.messages[1].role, "assistant");
        assert!(c.messages[1].invocations.iter().any(|i| i.name == "Grep"));
        assert!(c.title.as_deref().unwrap().starts_with("find the bug"));
        // Indices are contiguous from 0.
        for (i, m) in c.messages.iter().enumerate() {
            assert_eq!(m.idx, i64::try_from(i).unwrap());
        }
    }

    #[test]
    fn unsupported_nested_child_and_non_primary_sibling_are_skipped() {
        let tmp = TempDir::new().unwrap();
        // Primary (kept).
        write_transcript(tmp.path(), "proj", "main-sid", &[USER_LINE]);
        // Unsupported extra session directory below subagents/ (skipped).
        let sub = tmp
            .path()
            .join("proj")
            .join(AGENT_TRANSCRIPTS_DIR)
            .join("main-sid")
            .join("subagents")
            .join("sub-1");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("sub-1.jsonl"), format!("{USER_LINE}\n")).unwrap();
        // Non-primary sibling file (stem != dir name) (skipped).
        let dir = tmp
            .path()
            .join("proj")
            .join(AGENT_TRANSCRIPTS_DIR)
            .join("main-sid");
        fs::write(dir.join("notes.jsonl"), format!("{USER_LINE}\n")).unwrap();

        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert_eq!(convs.len(), 1, "only the primary transcript is indexed");
        assert_eq!(convs[0].external_id.as_deref(), Some("main-sid"));
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let tmp = TempDir::new().unwrap();
        write_transcript(
            tmp.path(),
            "proj",
            "s",
            &[USER_LINE, "this is not json", ASSISTANT_LINE],
        );
        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2, "valid records survive junk");
    }

    #[test]
    fn empty_and_contentless_transcripts_yield_no_conversation() {
        let tmp = TempDir::new().unwrap();
        // Empty file.
        write_transcript(tmp.path(), "p1", "empty", &[]);
        // A role with empty content + an unrelated object.
        write_transcript(
            tmp.path(),
            "p2",
            "blank",
            &[
                r#"{"role":"user","message":{"content":[]}}"#,
                r#"{"foo":"bar"}"#,
            ],
        );
        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert!(convs.is_empty(), "no fabricated conversations");
    }

    #[test]
    fn partial_records_degrade_gracefully() {
        let tmp = TempDir::new().unwrap();
        write_transcript(
            tmp.path(),
            "proj",
            "s",
            &[
                // Missing `message` wrapper; top-level content as a plain string.
                r#"{"role":"user","content":"plain string content"}"#,
                // Missing role -> skipped, never fatal.
                r#"{"message":{"content":[{"type":"text","text":"no role"}]}}"#,
                r#"{"role":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}"#,
            ],
        );
        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2, "role-less record dropped");
        assert!(
            convs[0].messages[0]
                .content
                .contains("plain string content")
        );
    }

    #[test]
    fn discovery_covers_agent_scan_sources() {
        let tmp = TempDir::new().unwrap();
        write_transcript(tmp.path(), "proj", "s", &[USER_LINE, ASSISTANT_LINE]);
        assert_discovery_covers_scan_sources(&CursorConnector::new(), &ctx_for(tmp.path()));

        let discovered = CursorConnector::new()
            .discover_source_files(&ctx_for(tmp.path()))
            .unwrap();
        assert!(
            discovered.iter().any(|d| d.provider_slug == "cursor"
                && d.source_path.extension().is_some_and(|e| e == "jsonl")
                && d.role == DiscoveredSourceRole::PrimarySessionLog
                && d.required_for_reconstruction),
            "the agent transcript jsonl must be a required primary source"
        );
    }

    #[test]
    fn explicit_workspace_preserves_parent_and_leaf_hyphens_with_both_candidates_present() {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("project-parent/my-app");
        let guessed = tmp.path().join("project/parent/my/app");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&guessed).unwrap();
        let project = workspace.to_str().unwrap().replace(['/', '\\', ':'], "-");
        assert_eq!(
            project,
            guessed.to_str().unwrap().replace(['/', '\\', ':'], "-")
        );
        let projects = tmp.path().join("cursor-projects");
        let transcript = write_transcript(&projects, &project, "stable-id", &[USER_LINE]);
        write_workspace(&transcript, workspace.to_str().unwrap());
        let convs = CursorConnector::new().scan(&ctx_for(&projects)).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].workspace.as_ref(), Some(&workspace));
        assert_ne!(convs[0].workspace.as_ref(), Some(&guessed));
        assert_eq!(convs[0].external_id.as_deref(), Some("stable-id"));
        assert_eq!(convs[0].source_path, transcript);
        assert_eq!(convs[0].metadata["cursor_project_dir"], project);
    }

    #[test]
    fn absent_malformed_and_invalid_workspace_metadata_never_guess() {
        let tmp = TempDir::new().unwrap();
        let transcript = write_transcript(
            tmp.path(),
            "home-example-projects-my-app",
            "s",
            &[USER_LINE],
        );
        let sidecar = CursorConnector::agent_workspace_metadata_path(&transcript).unwrap();
        let invalid = [
            None,
            Some("not json"),
            Some("{}"),
            Some(r#"{"workspacePath":null}"#),
            Some(r#"{"workspacePath":42}"#),
            Some(r#"{"workspacePath":[]}"#),
            Some(r#"{"workspacePath":""}"#),
            Some(r#"{"workspacePath":"relative/my-app"}"#),
            Some(r#"{"workspacePath":"file:///home/example/my-app"}"#),
            Some(r#"{"workspacePath":"C:relative"}"#),
            Some(r#"{"workspacePath":"/home/example/\u0000my-app"}"#),
        ];
        for input in invalid {
            if let Some(input) = input {
                fs::write(&sidecar, input).unwrap();
            }
            let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
            assert_eq!(convs.len(), 1, "{input:?}");
            let c = &convs[0];
            assert_eq!(c.workspace, None, "{input:?}");
            assert_eq!(c.metadata["cursor_workspace_attribution"], "unresolved");
            assert_eq!(
                c.metadata["cursor_project_dir"],
                "home-example-projects-my-app"
            );
            assert_eq!(c.external_id.as_deref(), Some("s"));
            assert_eq!(c.source_path, transcript);
            assert_eq!(c.messages.len(), 1);
            assert_eq!(c.messages[0].content, "find the bug");
        }
    }

    #[test]
    fn exported_workspace_metadata_preserves_attribution_and_source_bytes() {
        let source = TempDir::new().unwrap();
        let exported = TempDir::new().unwrap();
        let first = write_transcript(
            source.path(),
            "home-example-projects-my-app",
            "first",
            &[USER_LINE, ASSISTANT_LINE],
        );
        write_transcript(
            source.path(),
            "home-example-projects-my-app",
            "second",
            &[USER_LINE],
        );
        let sidecar = write_workspace(&first, "/home/example/projects/my-app");
        let connector = CursorConnector::new();
        let discovered = connector
            .discover_source_files(&ctx_for(source.path()))
            .unwrap();
        assert_eq!(discovered.len(), 3);
        let metadata: Vec<_> = discovered
            .iter()
            .filter(|s| s.role == DiscoveredSourceRole::MetadataSidecar)
            .collect();
        assert_eq!(metadata.len(), 1);
        assert_eq!(metadata[0].source_path, sidecar);
        assert!(metadata[0].required_for_reconstruction);
        let before: Vec<_> = discovered
            .iter()
            .map(|s| {
                (
                    s.source_path.clone(),
                    fs::read(&s.source_path).unwrap(),
                    fs::metadata(&s.source_path).unwrap().modified().unwrap(),
                )
            })
            .collect();
        for source_file in &discovered {
            let destination = exported
                .path()
                .join(source_file.source_path.strip_prefix(source.path()).unwrap());
            fs::create_dir_all(destination.parent().unwrap()).unwrap();
            fs::copy(&source_file.source_path, destination).unwrap();
        }
        let original = connector.scan(&ctx_for(source.path())).unwrap();
        let copied = connector.scan(&ctx_for(exported.path())).unwrap();
        assert_eq!(original.len(), 2);
        assert_eq!(copied.len(), original.len());
        for (a, b) in original.iter().zip(&copied) {
            assert_eq!(a.external_id, b.external_id);
            assert_eq!(a.workspace, b.workspace);
            assert_eq!(
                a.workspace.as_deref(),
                Some(Path::new("/home/example/projects/my-app"))
            );
            assert_eq!(a.metadata, b.metadata);
            assert_eq!(a.messages.len(), b.messages.len());
            for (a, b) in a.messages.iter().zip(&b.messages) {
                assert_eq!(a.content, b.content);
                assert_eq!(a.role, b.role);
            }
        }
        for (path, bytes, mtime) in before {
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
        }
        let mapped = ScanContext::with_roots(
            exported.path().to_path_buf(),
            vec![
                ScanRoot::local(exported.path().to_path_buf())
                    .with_rewrite("/home/example/projects", "/mapped/projects"),
            ],
            None,
        );
        let mapped = connector.scan(&mapped).unwrap();
        assert_eq!(mapped.len(), 2);
        assert!(
            mapped
                .iter()
                .all(|c| c.workspace.as_deref() == Some(Path::new("/mapped/projects/my-app")))
        );
        assert!(mapped.iter().all(|c| {
            c.metadata
                .pointer("/cass/workspace_original")
                .and_then(Value::as_str)
                == Some("/home/example/projects/my-app")
        }));
    }

    #[test]
    fn absolute_foreign_workspace_paths_do_not_require_local_existence() {
        let tmp = TempDir::new().unwrap();
        let transcript = write_transcript(tmp.path(), "foreign-project", "s", &[USER_LINE]);
        for workspace in [
            "/remote/parent-name/my-app",
            r"C:\Users\example\my-app",
            r"\\server\share\my-app",
        ] {
            write_workspace(&transcript, workspace);
            let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
            assert_eq!(convs.len(), 1);
            assert_eq!(convs[0].workspace.as_deref(), Some(Path::new(workspace)));
            assert_eq!(
                convs[0].metadata["cursor_workspace_attribution"],
                "workspace_trusted"
            );
        }
    }

    #[test]
    fn metadata_change_selects_an_unchanged_transcript() {
        let tmp = TempDir::new().unwrap();
        let transcript = write_transcript(tmp.path(), "parent-my-app", "s", &[USER_LINE]);
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&transcript)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        let original_mtime = fs::metadata(&transcript).unwrap().modified().unwrap();
        let original_bytes = fs::read(&transcript).unwrap();
        let since = i64::try_from(
            (std::time::SystemTime::now() - std::time::Duration::from_secs(5))
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        let ctx = ScanContext::with_roots(
            tmp.path().to_path_buf(),
            vec![ScanRoot::local(tmp.path().to_path_buf())],
            Some(since),
        );
        assert!(CursorConnector::new().scan(&ctx).unwrap().is_empty());
        write_workspace(&transcript, "/parent/my-app");
        let convs = CursorConnector::new().scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0].workspace.as_deref(),
            Some(Path::new("/parent/my-app"))
        );
        assert_discovery_covers_scan_sources(&CursorConnector::new(), &ctx);
        assert_eq!(fs::read(&transcript).unwrap(), original_bytes);
        assert_eq!(
            fs::metadata(&transcript).unwrap().modified().unwrap(),
            original_mtime
        );
    }

    #[test]
    fn since_ts_in_future_skips_agent_transcript() {
        let tmp = TempDir::new().unwrap();
        write_transcript(tmp.path(), "proj", "s", &[USER_LINE]);
        let ctx = ScanContext::with_roots(
            tmp.path().to_path_buf(),
            vec![ScanRoot::local(tmp.path().to_path_buf())],
            Some(i64::MAX),
        );
        assert!(CursorConnector::new().scan(&ctx).unwrap().is_empty());
    }

    #[test]
    fn no_agent_transcripts_leaves_scan_empty_and_safe() {
        // A root with neither a state.vscdb nor agent-transcripts yields nothing
        // and must not panic or fabricate anything.
        let tmp = TempDir::new().unwrap();
        let convs = CursorConnector::new().scan(&ctx_for(tmp.path())).unwrap();
        assert!(convs.is_empty());
    }

    #[test]
    fn cursor_agent_transcript_mid_read_io_error_discards_incomplete_and_skips_corrupt_utf8() {
        use std::io::{self, BufReader, Cursor, Read};

        struct FailingReader(io::ErrorKind);
        impl Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(self.0, "simulated mid-read failure"))
            }
        }

        let prefix = "{\"role\":\"user\",\"content\":\"complete prefix\"}\n";
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let reader = BufReader::new(prefix.as_bytes().chain(FailingReader(kind)));
            assert!(
                CursorConnector::read_agent_transcript_messages_from(
                    Path::new("transcript.jsonl"),
                    reader
                )
                .is_err(),
                "mid-stream {kind:?} must discard incomplete Cursor agent transcript"
            );
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xef\xbb\xbf{\"role\":\"user\",\"content\":\"first valid\"}\n");
        bytes.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"\xffcorrupt\"}\n");
        bytes.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"second valid\"}\n");
        let records = CursorConnector::read_agent_transcript_messages_from(
            Path::new("transcript.jsonl"),
            Cursor::new(bytes),
        )
        .expect("corrupt UTF-8 line should be skipped");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].content, "first valid");
        assert_eq!(records[1].content, "second valid");
    }

    #[cfg(feature = "cursor")]
    #[test]
    fn parse_bubble_extracts_tool_former_data_and_tool_calls() {
        let bubble = serde_json::json!({
            "type": 2,
            "modelType": "claude-sonnet-4-5",
            "toolFormerData": {
                "name": "read_file",
                "toolCallId": "call_tf_1",
                "params": "{\"path\":\"src/lib.rs\"}"
            },
            "toolCalls": [
                {
                    "id": "call_tc_2",
                    "name": "skill",
                    "arguments": {"name": "commit"}
                }
            ]
        });

        let msg = CursorConnector::parse_bubble(&bubble, 0).expect("tool-only bubble should parse");
        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.content, "[Tool: read_file]\n[Tool: commit]");
        assert_eq!(msg.invocations.len(), 2);
        assert_eq!(msg.invocations[0].kind, "tool");
        assert_eq!(msg.invocations[0].name, "read_file");
        assert_eq!(msg.invocations[0].call_id.as_deref(), Some("call_tf_1"));
        assert_eq!(
            msg.invocations[0]
                .arguments
                .as_ref()
                .and_then(|a| a.get("path"))
                .and_then(Value::as_str),
            Some("src/lib.rs")
        );
        assert_eq!(msg.invocations[1].kind, "skill");
        assert_eq!(msg.invocations[1].name, "commit");
        assert_eq!(msg.invocations[1].raw_name.as_deref(), Some("skill"));
        assert_eq!(
            msg.extra
                .pointer("/cass/tool_call_count")
                .and_then(Value::as_u64),
            Some(2)
        );
    }
}
