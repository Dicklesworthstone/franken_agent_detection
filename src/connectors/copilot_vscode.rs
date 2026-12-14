//! Native VS Code chat-session storage for the Copilot connector.
//!
//! GitHub Copilot Chat's conversation history in VS Code proper is primarily
//! **workspace-scoped** and lives in VS Code's own chat-session store, not in
//! the extension's `globalStorage/github.copilot-chat` directory (issue #16;
//! verified against the VS Code sources referenced below). Under a VS Code
//! `User` root (`~/.config/Code/User`, `~/Library/Application Support/Code/User`,
//! `%APPDATA%/Code/User`, plus `Code - Insiders` / `VSCodium` variants):
//!
//! ```text
//! User/
//!   workspaceStorage/<workspace-id>/
//!     workspace.json                     ← {"folder": "file:///…"} (workspace resolution)
//!     chatSessions/<session-id>.json     ← flat serialized session (Mar 2025 – 1.108)
//!     chatSessions/<session-id>.jsonl    ← append-log session (1.109+)
//!     state.vscdb                        ← legacy SQLite (pre Mar 2025)
//!   globalStorage/
//!     emptyWindowChatSessions/<id>.json|.jsonl   ← sessions from empty windows
//!     transferredChatSessions/<id>.json|.jsonl   ← sessions mid-transfer between windows
//!     state.vscdb                        ← legacy SQLite, application scope
//! ```
//!
//! ## The three storage generations
//!
//! 1. **Legacy SQLite** (before March 2025): `state.vscdb`, table `ItemTable`,
//!    key `interactive.sessions`, value = JSON array of serialized sessions
//!    (`chatServiceImpl.ts`, `serializedChatKey`). Application-scoped sessions
//!    (empty windows) live in the *global* `state.vscdb`. Only available with
//!    the `copilot-vscdb` cargo feature (SQLite engine dependency).
//! 2. **Flat session JSON** (microsoft/vscode@a4ee2666, March 2025 – 1.108):
//!    `chatSessions/<session-id>.json` holds one serialized session.
//! 3. **Append-log JSONL** (microsoft/vscode@5438d07d, 1.109+):
//!    `chatSessions/<session-id>.jsonl` where each line is an object-mutation
//!    entry (`objectMutationLog.ts`):
//!    - `{"kind":0,"v":…}` — full snapshot (initial state / compaction)
//!    - `{"kind":1,"k":[…],"v":…}` — set value at key path
//!    - `{"kind":2,"k":[…],"v":[…]?,"i":n?}` — array push; `i` truncates first
//!    - `{"kind":3,"k":[…]}` — delete at key path
//!      A truncated final line is a normal artifact of an interrupted append
//!      and is tolerated; malformed interior lines are skipped-and-logged.
//!
//! ## Provider filtering
//!
//! The native store is shared by every chat provider, so a session is admitted
//! only when its serialized metadata identifies GitHub Copilot (a request
//! `agent.extensionId.value` starting with `github.copilot`, or the session
//! `responderUsername`/agent name `"GitHub Copilot"`). Sessions without
//! Copilot evidence are skipped rather than misattributed.
//!
//! `chat.ChatSessionStore.index` (a storage key, occasionally materialized as
//! a file) carries only session *metadata* and is never treated as a
//! transcript source.
//!
//! ## Deduplication
//!
//! The same session id can exist in multiple generations (migration) or in
//! multiple product trees (restored backup). Sources are parsed in generation
//! order — append-log, then flat JSON, then SQLite — and the first successful
//! parse of a session id wins.

// The full native-store parsing pipeline (`scan_native` and its helpers:
// append-log replay, state.vscdb decode, session projection) is staged for
// the copilot.rs scan-path wiring tracked by issue #16. Until that lands,
// rustc sees the not-yet-referenced half as dead code; keep it compiled and
// lint-clean so wiring is a one-call change.
#![allow(dead_code)]

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use super::jsonl::JsonlLines;
use super::scan::{DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot};
use super::source_read::{BudgetReader, SourceFailures};
use super::utils::{path_is_excluded, read_capped};
use super::{file_modified_since, parse_timestamp};
use crate::types::{
    NormalizedConversation, NormalizedInvocation, NormalizedMessage, reindex_messages,
};

use crate::copilot_roots::PRODUCT_DIRS;

mod request_attachments;
mod workspace;

/// Store labels carried into conversation metadata.
const STORE_WORKSPACE: &str = "vscode-workspace";
const STORE_EMPTY_WINDOW: &str = "vscode-empty-window";
const STORE_TRANSFERRED: &str = "vscode-transferred";
const STORE_STATE_DB: &str = "vscode-state-db";

/// Native storage generation, ordered by parse priority (newest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NativeFormat {
    /// `<session-id>.jsonl` append log (VS Code 1.109+).
    AppendLog,
    /// `<session-id>.json` flat serialized session (March 2025 – 1.108).
    FlatJson,
    /// `state.vscdb` `ItemTable` key `interactive.sessions` (pre March 2025).
    StateDb,
}

/// One native chat-session source file, plus enough context to resolve the
/// owning workspace.
#[derive(Debug, Clone)]
pub struct NativeSource {
    pub format: NativeFormat,
    pub path: PathBuf,
    /// Which store family the file came from (metadata label).
    pub store: &'static str,
    /// `workspaceStorage/<id>` directory, when workspace-scoped; used to read
    /// the sibling `workspace.json` for workspace resolution.
    pub workspace_dir: Option<PathBuf>,
    /// File mtime in milliseconds since Unix epoch, for generation-priority
    /// tiebreaking. Populated by `collect_sources`, not at construction.
    pub modified_at_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// Root discovery
// ---------------------------------------------------------------------------

/// Whether a path clearly points into VS Code's native chat storage (used to
/// honor a `data_dir` that targets the native store directly).
pub fn looks_like_native_store(path: &Path) -> bool {
    let named = |name: &str| {
        path.components().any(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
        })
    };
    named("workspaceStorage")
        || named("globalStorage")
        || named("chatSessions")
        || named("emptyWindowChatSessions")
        || named("transferredChatSessions")
        || matches!(
            dir_name(path),
            Some(
                "User"
                    | "Code"
                    | "Code - Insiders"
                    | "VSCodium"
                    | ".config"
                    | "Application Support"
            )
        )
        || (dir_name(path) == Some("Roaming")
            && path.parent().and_then(dir_name) == Some("AppData"))
        || path.join("workspaceStorage").is_dir()
        || path.join("globalStorage").is_dir()
}

fn dir_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|name| name.to_str())
}

/// Deduplicate overlapping roots and ancestor symlink aliases while keeping
/// the caller's original source paths and provenance in emitted records.
pub(super) fn source_path_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_session_file(path: &Path) -> Option<NativeFormat> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("json") => Some(NativeFormat::FlatJson),
        Some("jsonl") => Some(NativeFormat::AppendLog),
        _ => None,
    }
}

/// Session-container directory names mapped to their store label.
fn store_for_container(name: &str) -> Option<&'static str> {
    match name {
        "chatSessions" => Some(STORE_WORKSPACE),
        "emptyWindowChatSessions" => Some(STORE_EMPTY_WINDOW),
        "transferredChatSessions" => Some(STORE_TRANSFERRED),
        _ => None,
    }
}

/// The `workspaceStorage/<id>` directory owning a `chatSessions` container,
/// when the layout matches.
fn workspace_dir_of_container(container: &Path) -> Option<PathBuf> {
    let storage_dir = container.parent()?;
    let storage_root = storage_dir.parent()?;
    if dir_name(storage_root)? == "workspaceStorage" {
        Some(storage_dir.to_path_buf())
    } else {
        None
    }
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect();
    out.sort();
    out
}

fn collect_session_container(
    out: &mut Vec<NativeSource>,
    container: &Path,
    store: &'static str,
    workspace_dir: Option<&Path>,
) {
    for path in sorted_entries(container) {
        if !path.is_file() {
            continue;
        }
        let Some(format) = is_session_file(&path) else {
            // .DS_Store, lock files, materialized index blobs, …
            continue;
        };
        out.push(NativeSource {
            format,
            path,
            store,
            workspace_dir: workspace_dir.map(Path::to_path_buf),
            modified_at_ms: None,
        });
    }
}

fn push_state_db(out: &mut Vec<NativeSource>, db: PathBuf, workspace_dir: Option<&Path>) {
    if cfg!(feature = "copilot-vscdb") && db.is_file() {
        out.push(NativeSource {
            format: NativeFormat::StateDb,
            path: db,
            store: STORE_STATE_DB,
            workspace_dir: workspace_dir.map(Path::to_path_buf),
            modified_at_ms: None,
        });
    }
}

fn collect_workspace_storage(out: &mut Vec<NativeSource>, storage_root: &Path) {
    for storage_dir in sorted_entries(storage_root) {
        if !storage_dir.is_dir() {
            continue;
        }
        let container = storage_dir.join("chatSessions");
        if container.is_dir() {
            collect_session_container(out, &container, STORE_WORKSPACE, Some(&storage_dir));
        }
        push_state_db(out, storage_dir.join("state.vscdb"), Some(&storage_dir));
    }
}

fn collect_global_storage(out: &mut Vec<NativeSource>, global_root: &Path) {
    let empty = global_root.join("emptyWindowChatSessions");
    if empty.is_dir() {
        collect_session_container(out, &empty, STORE_EMPTY_WINDOW, None);
    }
    let transferred = global_root.join("transferredChatSessions");
    if transferred.is_dir() {
        collect_session_container(out, &transferred, STORE_TRANSFERRED, None);
    }
    // Application-scoped legacy sessions (empty windows) live in the global
    // state database.
    push_state_db(out, global_root.join("state.vscdb"), None);
}

fn collect_user_root(out: &mut Vec<NativeSource>, user_root: &Path) {
    let workspace_storage = user_root.join("workspaceStorage");
    if workspace_storage.is_dir() {
        collect_workspace_storage(out, &workspace_storage);
    }
    let global_storage = user_root.join("globalStorage");
    if global_storage.is_dir() {
        collect_global_storage(out, &global_storage);
    }
}

fn push_source_for_file(out: &mut Vec<NativeSource>, file: &Path) {
    if dir_name(file) == Some("state.vscdb") {
        let workspace_dir = file.parent().and_then(|storage_dir| {
            storage_dir.parent().and_then(|root| {
                (dir_name(root) == Some("workspaceStorage")).then(|| storage_dir.to_path_buf())
            })
        });
        push_state_db(out, file.to_path_buf(), workspace_dir.as_deref());
        return;
    }
    let Some(format) = is_session_file(file) else {
        return;
    };
    let container = file.parent();
    let store = container
        .and_then(dir_name)
        .and_then(store_for_container)
        .unwrap_or(STORE_WORKSPACE);
    let workspace_dir = container.and_then(workspace_dir_of_container);
    out.push(NativeSource {
        format,
        path: file.to_path_buf(),
        store,
        workspace_dir,
        modified_at_ms: None,
    });
}

/// Expand one scan base into concrete native session sources.
///
/// Accepts a session file, a session container, a `workspaceStorage` /
/// `globalStorage` / `User` / product directory, a platform config directory
/// (`.config`, `Application Support`, `AppData/Roaming`), or a home-like root.
pub fn native_sources_under(base: &Path) -> Vec<NativeSource> {
    let mut out = Vec::new();
    if let Some(owner) = workspace::storage_dir_for_event(base) {
        collect_session_container(
            &mut out,
            &owner.join("chatSessions"),
            STORE_WORKSPACE,
            Some(&owner),
        );
        push_state_db(&mut out, owner.join("state.vscdb"), Some(&owner));
        return out;
    }
    if base.is_file() {
        push_source_for_file(&mut out, base);
        return out;
    }
    if !base.is_dir() {
        return out;
    }

    match dir_name(base) {
        Some(name) if store_for_container(name).is_some() => {
            let store = store_for_container(name).unwrap_or(STORE_WORKSPACE);
            let workspace_dir = workspace_dir_of_container(base);
            collect_session_container(&mut out, base, store, workspace_dir.as_deref());
        }
        Some("workspaceStorage") => collect_workspace_storage(&mut out, base),
        Some(_) if base.parent().and_then(dir_name) == Some("workspaceStorage") => {
            let container = base.join("chatSessions");
            if container.is_dir() {
                collect_session_container(&mut out, &container, STORE_WORKSPACE, Some(base));
            }
            push_state_db(&mut out, base.join("state.vscdb"), Some(base));
        }
        Some("globalStorage") => collect_global_storage(&mut out, base),
        Some("User") => collect_user_root(&mut out, base),
        Some(name) if PRODUCT_DIRS.contains(&name) => {
            collect_user_root(&mut out, &base.join("User"));
        }
        Some(".config" | "Application Support" | "Roaming") => {
            for product in PRODUCT_DIRS {
                collect_user_root(&mut out, &base.join(product).join("User"));
            }
        }
        _ => {
            // Home-like base: probe every platform layout plus direct
            // product children (covers %APPDATA%-shaped bases).
            for product in PRODUCT_DIRS {
                collect_user_root(&mut out, &base.join(".config").join(product).join("User"));
                collect_user_root(
                    &mut out,
                    &base
                        .join("Library/Application Support")
                        .join(product)
                        .join("User"),
                );
                collect_user_root(
                    &mut out,
                    &base.join("AppData/Roaming").join(product).join("User"),
                );
                collect_user_root(&mut out, &base.join(product).join("User"));
            }
            if base.join("workspaceStorage").is_dir() || base.join("globalStorage").is_dir() {
                collect_user_root(&mut out, base);
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Append-log replay (objectMutationLog.ts)
// ---------------------------------------------------------------------------

/// Walk `state` to the parent of the final path element, returning the parent
/// and the final key. Fails (None) on any structural mismatch.
fn walk_to_parent<'a, 'p>(
    state: &'a mut Value,
    path: &'p [Value],
) -> Option<(&'a mut Value, &'p Value)> {
    let (last, rest) = path.split_last()?;
    let mut current = state;
    for key in rest {
        current = step_into(current, key)?;
    }
    Some((current, last))
}

fn step_into<'a>(current: &'a mut Value, key: &Value) -> Option<&'a mut Value> {
    if let Some(name) = key.as_str() {
        return current.as_object_mut()?.get_mut(name);
    }
    let idx = usize::try_from(key.as_i64()?).ok()?;
    current.as_array_mut()?.get_mut(idx)
}

/// `{"kind":1,…}`: set `value` at `path` (creating a missing object key).
fn apply_set(state: &mut Value, path: &[Value], value: Value) -> bool {
    let Some((parent, last)) = walk_to_parent(state, path) else {
        return false;
    };
    if let Some(name) = last.as_str() {
        let Some(map) = parent.as_object_mut() else {
            return false;
        };
        map.insert(name.to_string(), value);
        return true;
    }
    let Some(idx) = last.as_i64().and_then(|i| usize::try_from(i).ok()) else {
        return false;
    };
    let Some(arr) = parent.as_array_mut() else {
        return false;
    };
    match idx.cmp(&arr.len()) {
        std::cmp::Ordering::Less => {
            arr[idx] = value;
            true
        }
        std::cmp::Ordering::Equal => {
            arr.push(value);
            true
        }
        std::cmp::Ordering::Greater => false,
    }
}

/// `{"kind":3,…}`: delete the value at `path` (object key removal; array
/// slots become null, mirroring VS Code's `current[k] = undefined`).
fn apply_delete(state: &mut Value, path: &[Value]) -> bool {
    let Some((parent, last)) = walk_to_parent(state, path) else {
        return false;
    };
    if let Some(name) = last.as_str() {
        let Some(map) = parent.as_object_mut() else {
            return false;
        };
        map.remove(name);
        return true;
    }
    let Some(idx) = last.as_i64().and_then(|i| usize::try_from(i).ok()) else {
        return false;
    };
    let Some(arr) = parent.as_array_mut() else {
        return false;
    };
    if idx < arr.len() {
        arr[idx] = Value::Null;
        true
    } else {
        false
    }
}

/// `{"kind":2,…}`: truncate the array at `path` to `truncate_to` (when given)
/// and append `values`. A missing target array is created, matching VS Code's
/// `current[arrayKey] || []`.
fn apply_push(
    state: &mut Value,
    path: &[Value],
    values: Option<Vec<Value>>,
    truncate_to: Option<usize>,
) -> bool {
    let Some((parent, last)) = walk_to_parent(state, path) else {
        return false;
    };
    let slot = if let Some(name) = last.as_str() {
        let Some(map) = parent.as_object_mut() else {
            return false;
        };
        map.entry(name.to_string())
            .or_insert_with(|| Value::Array(Vec::new()))
    } else {
        let Some(idx) = last.as_i64().and_then(|i| usize::try_from(i).ok()) else {
            return false;
        };
        let Some(arr) = parent.as_array_mut() else {
            return false;
        };
        match arr.get_mut(idx) {
            Some(existing) => existing,
            None => return false,
        }
    };
    if slot.is_null() {
        *slot = Value::Array(Vec::new());
    }
    let Some(arr) = slot.as_array_mut() else {
        return false;
    };
    if let Some(len) = truncate_to {
        arr.truncate(len);
    }
    if let Some(values) = values {
        arr.extend(values);
    }
    true
}

/// Replay an append-log transcript into the final session object.
///
/// Returns `None` when no snapshot entry ever establishes a state. A
/// malformed *final* line is tolerated silently as a truncated append (the
/// normal crash/power-loss artifact for this format); malformed or
/// inapplicable interior entries are skipped-and-logged.
pub fn replay_append_log(content: &str, path: &Path) -> Option<Value> {
    replay_append_log_reader(std::io::Cursor::new(content.as_bytes()), path)
        .ok()
        .flatten()
}

pub fn replay_append_log_reader(reader: impl BufRead, path: &Path) -> Result<Option<Value>> {
    replay_append_log_lines(JsonlLines::new(reader), path)
}

fn replay_append_log_lines(
    lines: impl Iterator<Item = std::io::Result<String>>,
    path: &Path,
) -> Result<Option<Value>> {
    let mut state: Option<Value> = None;
    let mut position = 0usize;
    // Only the warning for malformed JSON needs to wait for the next
    // nonblank record. Replaying valid mutations never requires retaining
    // superseded raw snapshots or response bodies.
    let mut malformed = None;
    for line_res in lines {
        let line = line_res
            .with_context(|| format!("read copilot append-log transcript {}", path.display()))?;
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(line) = malformed.take() {
            tracing::warn!(
                transcript = %path.display(),
                line,
                "copilot: skipping malformed append-log line"
            );
        }
        position = position.saturating_add(1);
        let Ok(mut entry) = serde_json::from_str::<Value>(trimmed) else {
            malformed = Some(position);
            continue;
        };
        let Some(kind) = entry.get("kind").and_then(Value::as_u64) else {
            tracing::warn!(
                transcript = %path.display(),
                line = position,
                "copilot: skipping append-log entry without a kind"
            );
            continue;
        };
        // Move the payload into the live state instead of copying a large
        // response or replacement snapshot while the old state is retained.
        let value = entry.as_object_mut().and_then(|entry| entry.remove("v"));
        if kind == 0 {
            match value {
                Some(value) => state = Some(value),
                None => {
                    tracing::warn!(
                        transcript = %path.display(),
                        line = position,
                        "copilot: skipping snapshot entry without a value"
                    );
                }
            }
            continue;
        }
        let Some(current) = state.as_mut() else {
            tracing::warn!(
                transcript = %path.display(),
                line = position,
                "copilot: skipping mutation entry before any snapshot"
            );
            continue;
        };
        let path_ok = entry.get("k").and_then(Value::as_array);
        let applied = match (kind, path_ok) {
            (1, Some(k)) => apply_set(current, k, value.unwrap_or(Value::Null)),
            (2, Some(k)) => {
                let values = value.and_then(|value| match value {
                    Value::Array(values) => Some(values),
                    _ => None,
                });
                let truncate_to = entry
                    .get("i")
                    .and_then(Value::as_u64)
                    .and_then(|i| usize::try_from(i).ok());
                apply_push(current, k, values, truncate_to)
            }
            (3, Some(k)) => apply_delete(current, k),
            _ => false,
        };
        if !applied {
            tracing::warn!(
                transcript = %path.display(),
                line = position,
                kind,
                "copilot: skipping inapplicable append-log mutation"
            );
        }
    }

    if malformed.is_some() {
        tracing::debug!(
            transcript = %path.display(),
            "copilot: tolerating truncated final append-log line"
        );
    }
    Ok(state)
}

// ---------------------------------------------------------------------------
// Provider filtering
// ---------------------------------------------------------------------------

fn agent_is_copilot(agent: &Value) -> bool {
    if let Some(ext) = agent.pointer("/extensionId/value").and_then(Value::as_str) {
        if ext.to_ascii_lowercase().starts_with("github.copilot") {
            return true;
        }
    }
    agent
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("github copilot"))
}

/// Admit only sessions whose serialized metadata identifies GitHub Copilot.
/// The native store is shared by all chat providers (issue #16).
pub fn session_is_copilot(session: &Value) -> bool {
    if session
        .get("responderUsername")
        .and_then(Value::as_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("github copilot"))
    {
        return true;
    }
    session
        .get("requests")
        .and_then(Value::as_array)
        .is_some_and(|requests| {
            requests
                .iter()
                .any(|request| request.get("agent").is_some_and(agent_is_copilot))
        })
}

// ---------------------------------------------------------------------------
// Workspace resolution
// ---------------------------------------------------------------------------

/// Minimal percent-decoding for `file://` URIs (no external dependency).
fn percent_decode(input: &str) -> String {
    const fn hex_val(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'%' && pos + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[pos + 1]), hex_val(bytes[pos + 2])) {
                out.push((hi << 4) | lo);
                pos += 3;
                continue;
            }
        }
        out.push(bytes[pos]);
        pos += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a `file://` workspace URI into a local path.
fn parse_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let decoded = percent_decode(rest);
    let mut path = decoded.as_str();
    // An RFC 3986 authority (`file://localhost/path`) is not path text:
    // drop it when the remainder stays separator-led, so the result is a
    // real absolute path instead of a bogus relative one.
    if !path.starts_with('/')
        && !path.starts_with('\\')
        && let Some(slash) = path.find(['/', '\\'])
    {
        // `file://C:/x` (no authority) carries a DRIVE LETTER where an
        // authority would be; stripping it would amputate the path.
        let authority = &path[..slash];
        let looks_like_drive = authority.len() == 2 && authority.as_bytes()[1] == b':';
        if !looks_like_drive {
            path = &path[slash..];
        }
    }
    // Windows: `file:///C:/…` decodes to `/C:/…`.
    if cfg!(windows) && path.len() > 2 {
        let chars: Vec<char> = path.chars().take(3).collect();
        if chars[0] == '/' && chars[1].is_ascii_alphabetic() && chars[2] == ':' {
            path = &path[1..];
        }
    }
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Resolve the workspace folder for a `workspaceStorage/<id>` directory from
/// its `workspace.json` sidecar.
pub fn workspace_for_storage_dir(storage_dir: &Path) -> Option<PathBuf> {
    workspace::read(&storage_dir.join("workspace.json"))
}

// ---------------------------------------------------------------------------
// Session -> NormalizedConversation
// ---------------------------------------------------------------------------

/// Extract the user-visible text of a serialized request `message`
/// (`string` in old data, `IParsedChatRequest` with `text`/`parts` since).
fn request_text(message: &Value) -> String {
    if let Some(text) = message.as_str() {
        return text.to_string();
    }
    if let Some(text) = message.get("text").and_then(Value::as_str) {
        return text.to_string();
    }
    let Some(parts) = message.get("parts").and_then(Value::as_array) else {
        return String::new();
    };
    parts
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

/// All parts of a native response share its request ID and timestamp.
fn response_row(
    request: &Value,
    timestamp: Option<i64>,
    role: &str,
    author: &str,
) -> NormalizedMessage {
    let mut extra = Map::new();
    if let Some(id) = request.get("requestId").and_then(Value::as_str) {
        extra.insert("request_id".to_string(), Value::from(id));
    }
    if role == "assistant"
        && let Some(model) = request.get("modelId").and_then(Value::as_str)
    {
        extra.insert("model_id".to_string(), Value::from(model));
    }
    NormalizedMessage {
        idx: 0,
        role: role.to_string(),
        author: Some(author.to_string()),
        created_at: timestamp,
        content: String::new(),
        extra: Value::Object(extra),
        invocations: Vec::new(),
        snippets: Vec::new(),
    }
}

/// ChatToolInvocation.toJSON persists both display output and an optional MCP
/// result. Only explicitly textual, user-visible embeds are rendered as text.
/// ToolConfirmKind.Denied = 0 and Skipped = 5 (including pending postapproval).
fn tool_result_text(part: &Value) -> Option<String> {
    if matches!(
        part.get("presentation").and_then(Value::as_str),
        Some("hidden" | "hiddenAfterComplete")
    ) || part.get("isComplete") == Some(&Value::Bool(false))
        || part.get("isConfirmed") == Some(&Value::Bool(false))
        || matches!(
            part.pointer("/isConfirmed/type").and_then(Value::as_i64),
            Some(0 | 5)
        )
        || part.pointer("/summary/kind").and_then(Value::as_str) == Some("incomplete")
    {
        return None;
    }
    let specific = &part["toolSpecificData"];
    let display = match specific["kind"].as_str() {
        Some("terminal") => specific.pointer("/terminalCommandOutput/text"),
        Some("simpleToolInvocation") => specific.get("output"),
        Some("subagent") => specific.get("result"),
        _ => None,
    }
    .and_then(Value::as_str)
    .filter(|s| !s.trim().is_empty());
    let details = &part["resultDetails"];
    let mut texts = Vec::new();
    if let Some(text) = display {
        // The two representations often duplicate each other. Keep the output
        // the UI saved, respecting terminal truncation.
        texts.push(text);
    } else if details["input"].is_string() {
        match &details["output"] {
            Value::String(text) if !text.trim().is_empty() => texts.push(text.as_str()),
            Value::Array(blocks) => {
                for block in blocks {
                    let visible = block.get("audience").is_none_or(|audience| {
                        audience
                            .as_array()
                            .is_some_and(|members| members.iter().any(|v| v.as_i64() == Some(1)))
                    });
                    if visible
                        && block["type"] == "embed"
                        && block["isText"] == true
                        && let Some(text) = block["value"].as_str().filter(|s| !s.trim().is_empty())
                    {
                        texts.push(text);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(error) = part["resultError"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        && !texts.contains(&error)
    {
        texts.push(error);
    }
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// The legacy error key takes precedence on reload. VS Code clears redacted
/// parts in `ChatResponseModel.complete` and hides filtered response parts in
/// `chatListRenderer.renderChatResponseBasic`.
fn response_error(request: &Value) -> Option<&Value> {
    request
        .get("responseErrorDetails")
        .or_else(|| request.pointer("/result/errorDetails"))
}

fn undo_stop(request: &Value) -> Option<&str> {
    request
        .pointer("/shouldBeRemovedOnSend/afterUndoStop")
        .and_then(Value::as_str)
        .filter(|stop| !stop.is_empty())
}

/// VS Code exports `entireResponse`. Its `ResponseView` displays the parts
/// before the selected undo stop, omitting an opening code fence immediately
/// before the stop when a `codeblockUri` immediately follows it.
fn retained_response_parts<'a>(parts: &'a [Value], stop: Option<&str>) -> &'a [Value] {
    let Some(stop) = stop else { return parts };
    let Some(mut end) = parts
        .iter()
        .position(|part| part["kind"] == "undoStop" && part["id"].as_str() == Some(stop))
    else {
        return parts;
    };
    if end > 0
        && parts
            .get(end + 1)
            .is_some_and(|part| part["kind"] == "codeblockUri")
    {
        let preceding = &parts[end - 1];
        // toExport unwraps markdownContent to a bare IMarkdownString.
        if preceding["kind"] == "markdownContent"
            || (preceding.get("kind").is_none() && preceding["value"].is_string())
        {
            end -= 1;
        }
    }
    &parts[..end]
}

fn visible_error_message<'a>(request: &Value, error: &'a Value) -> Option<&'a str> {
    // Pending and NeedsInput states restore as Cancelled. In older stores
    // the isCanceled flag applies when the serialized model state is absent.
    let canceled = request
        .pointer("/modelState/value")
        .and_then(Value::as_i64)
        .map_or_else(
            || request["isCanceled"] == true,
            |state| matches!(state, 0 | 2 | 4),
        );
    if canceled || undo_stop(request).is_some() {
        return None;
    }
    error["message"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && *s != "Canceled")
}

fn response_messages(request: &Value, timestamp: Option<i64>) -> Vec<NormalizedMessage> {
    let assistant_row = || response_row(request, timestamp, "assistant", "copilot");
    let mut assistant = assistant_row();
    let mut messages = Vec::new();
    let error = response_error(request);
    let hidden = error.is_some_and(|details| {
        details["responseIsFiltered"] == true || details["responseIsRedacted"] == true
    });
    let parts = request["response"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let retained = retained_response_parts(parts, undo_stop(request));
    for part in if hidden { &[] } else { retained } {
        let text = match part.get("kind").and_then(Value::as_str) {
            None | Some("markdownContent") => part["value"].as_str(),
            Some("markdownVuln") => part.pointer("/content/value").and_then(Value::as_str),
            Some("toolInvocationSerialized") => {
                let Some(name) = part["toolId"].as_str().filter(|s| !s.trim().is_empty()) else {
                    continue;
                };
                let call_id = part["toolCallId"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty());
                assistant.invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: name.to_string(),
                    raw_name: None,
                    call_id: call_id.map(String::from),
                    arguments: part
                        .pointer("/toolSpecificData/rawInput")
                        .filter(|args| !args.is_null())
                        .cloned(),
                });
                if let Some(content) = tool_result_text(part) {
                    messages.push(std::mem::replace(&mut assistant, assistant_row()));
                    let mut tool = response_row(request, timestamp, "tool", name);
                    tool.content = content;
                    tool.extra["cass"]["tool_result"] = Value::Bool(true);
                    if let Some(id) = call_id {
                        tool.extra["cass"]["referenced_tool_call_ids"] = serde_json::json!([id]);
                    }
                    messages.push(tool);
                }
                None
            }
            _ => None,
        };
        if let Some(text) = text.filter(|s| !s.trim().is_empty()) {
            if !assistant.content.is_empty() {
                assistant.content.push('\n');
            }
            assistant.content.push_str(text);
        }
    }
    // Native counters also cover the discarded suffix. A partial response
    // cannot report those counters as its own exact usage.
    let usage = if retained.len() == parts.len() {
        compact_response_usage(request)
    } else {
        None
    };
    let has_usage = usage
        .as_ref()
        .is_some_and(|fields| fields.contains_key("token_usage"));
    if !assistant.content.is_empty()
        || !assistant.invocations.is_empty()
        || (messages.is_empty() && has_usage)
    {
        messages.push(assistant);
    }
    // Attach whole-turn counters once. Earlier assistant segments still own
    // their own calls, even when their token estimate must be suppressed.
    let mut assistants = messages.iter_mut().rev().filter(|m| m.role == "assistant");
    if let Some(last) = assistants.next() {
        if let Some(usage) = usage {
            last.extra["cass"] = Value::Object(usage);
        }
        if has_usage {
            for earlier in assistants {
                earlier.extra["cass"]["usage_covered_by_turn"] = Value::Bool(true);
            }
        }
    }
    for row in &mut messages {
        if !row.invocations.is_empty() {
            row.extra["cass"]["tool_call_count"] = Value::from(row.invocations.len());
        }
    }
    if let Some(error) = error
        && let Some(content) = visible_error_message(request, error)
    {
        let mut diagnostic = response_row(request, timestamp, "system", "copilot");
        diagnostic.content = content.to_owned();
        diagnostic.extra["cass"]["response_error"] = Value::Bool(true);
        if let Some(code) = error["code"].as_str().filter(|s| !s.is_empty()) {
            diagnostic.extra["cass"]["error_code"] = Value::from(code);
        }
        messages.push(diagnostic);
    }
    messages
}

/// Preserve response accounting after append-log replay, without retaining the
/// request, response parts, context diagnostics, or per-call usage a second time.
///
/// VS Code's `IChatUsageModelTotal` describes the whole turn, including subagents.
/// Its saved `promptTokens` describes only the latest call, whereas the saved
/// `completionTokens` is accumulated across the turn. Never combine those two
/// scopes. See microsoft/vscode@cc3fec8846d0e678357e476fa611774da26d7e24,
/// `chatModel.ts` (`_setUsage`, `toJSON`) and `chatService.ts`.
///
/// The input/cache convention is not uniform across agent-host providers:
/// `claudeMapSessionEvents.ts` copies Anthropic's separate input/cache counts;
/// `codexMapAppServerEvents.ts` copies Codex's cache-inclusive input. The saved
/// model label may be a display name and does not identify that convention.
/// Preserve those reported scalars as metadata, but normalize only output usage.
fn compact_response_usage(request: &Value) -> Option<Map<String, Value>> {
    let count = |value: &Value| value.as_i64().filter(|count| *count >= 0);
    let mut cass = Map::new();
    let output_tokens = if let Some(raw_totals) = request.get("modelTotals") {
        let totals = raw_totals.as_array().map(|entries| {
            entries
                .iter()
                .map(|entry| {
                    let mut compact = Map::new();
                    if let Some(model) = entry
                        .get("model")
                        .and_then(Value::as_str)
                        .filter(|model| !model.trim().is_empty())
                    {
                        compact.insert("model".to_string(), Value::String(model.to_string()));
                    }
                    for (raw, normalized) in [
                        ("inputTokens", "input_tokens"),
                        ("cachedTokens", "cached_tokens"),
                        ("outputTokens", "output_tokens"),
                    ] {
                        if let Some(value) = entry.get(raw).and_then(count) {
                            compact.insert(normalized.to_string(), Value::from(value));
                        }
                    }
                    // Keep even an empty entry: dropping an invalid output row
                    // would turn an incomplete sum into an apparent turn total.
                    Value::Object(compact)
                })
                .collect::<Vec<_>>()
        });
        let output = totals.as_ref().and_then(|totals| {
            totals.iter().try_fold(0_i64, |sum, entry| {
                sum.checked_add(entry.get("output_tokens")?.as_i64()?)
            })
        });
        // Presence is authoritative even when the array is empty or malformed:
        // do not resurrect an older saved completion total after a log update.
        // An explicit empty array sums to zero, as it does in VS Code; a
        // non-array retains a null sentinel and is never a zero-token report.
        cass.insert(
            "model_totals".to_string(),
            totals.map_or(Value::Null, Value::Array),
        );
        output
    } else {
        Some(count(request.get("completionTokens")?)?)
    };

    cass.insert(
        "token_usage_scope".to_string(),
        Value::String("turn".to_string()),
    );
    if let Some(output) = output_tokens {
        cass.insert(
            "token_usage".to_string(),
            serde_json::json!({"output_tokens": output, "data_source": "api"}),
        );
    }
    Some(cass)
}

/// Convert one serialized native session into a normalized conversation.
///
/// Returns `None` for sessions that are not Copilot's (shared store) or that
/// carry no conversation content.
// Staged for issue #16 wiring; refactoring an unwired parser into smaller
// functions now would churn call sites that may still move.
#[allow(clippy::too_many_lines)]
pub fn session_to_conversation(
    session: &Value,
    source_path: &Path,
    store: &'static str,
    workspace: Option<PathBuf>,
) -> Option<NormalizedConversation> {
    if !session.is_object() {
        tracing::debug!(
            source = %source_path.display(),
            "copilot: skipping non-object native chat session"
        );
        return None;
    }
    if !session_is_copilot(session) {
        tracing::debug!(
            source = %source_path.display(),
            "copilot: skipping native chat session from another provider"
        );
        return None;
    }

    // Identity precedence: the session's own `sessionId` field; otherwise
    // the file stem qualified by its container directory. A bare stem is
    // shared by every session across `chatSessions/`,
    // `emptyWindowChatSessions/`, and `transferredChatSessions/` — two
    // id-less sessions in different containers would silently collapse.
    let external_id = session
        .get("sessionId")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            let stem = source_path.file_stem()?.to_str()?;
            let container = source_path
                .parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())?;
            Some(format!("{container}/{stem}"))
        });

    let explicit_title = session
        .get("customTitle")
        .or_else(|| session.get("computedTitle"))
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .map(String::from);

    let creation = session.get("creationDate").and_then(parse_timestamp);
    let mut started_at = creation;
    let mut ended_at = session.get("lastMessageDate").and_then(parse_timestamp);

    let requester = session
        .get("requesterUsername")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty());

    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut first_prompt_title = None;
    for request in session
        .get("requests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        // VS Code saves full-turn and prompt-only visibility separately in
        // ISerializableChatRequestData. Keep the legacy isHidden behavior.
        if request.get("hiddenFromTranscript") == Some(&Value::Bool(true))
            || request.get("isHidden") == Some(&Value::Bool(true))
            || (request["shouldBeRemovedOnSend"].is_object() && undo_stop(request).is_none())
        {
            continue;
        }
        let ts = request.get("timestamp").and_then(parse_timestamp);
        if let Some(t) = ts {
            started_at = Some(started_at.map_or(t, |s| s.min(t)));
            ended_at = Some(ended_at.map_or(t, |e| e.max(t)));
        }

        if request.get("requestHiddenFromTranscript") != Some(&Value::Bool(true)) {
            let mut user_text = request.get("message").map(request_text).unwrap_or_default();
            if first_prompt_title.is_none() && !user_text.trim().is_empty() {
                first_prompt_title = Some(
                    user_text
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect::<String>(),
                );
            }
            let attachments = request_attachments::append(request, &mut user_text);
            if !user_text.trim().is_empty() {
                let mut extra = Map::new();
                if let Some(id) = request.get("requestId").and_then(Value::as_str) {
                    extra.insert("request_id".to_string(), Value::String(id.to_string()));
                }
                if !attachments.is_empty() {
                    extra.insert(
                        "cass".to_string(),
                        serde_json::json!({"attachments": attachments}),
                    );
                }
                messages.push(NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: requester
                        .map(String::from)
                        .or_else(|| Some("user".to_string())),
                    created_at: ts,
                    content: user_text,
                    extra: Value::Object(extra),
                    invocations: Vec::new(),
                    snippets: Vec::new(),
                });
            }
        }

        messages.extend(response_messages(request, ts));
    }

    if messages.is_empty() {
        return None;
    }
    reindex_messages(&mut messages);

    if started_at.is_none() {
        started_at = ended_at;
    }
    if ended_at.is_none() {
        ended_at = started_at;
    }

    // An earlier attachment-only request must not displace the first authored
    // prompt as the fallback title. Attachment labels remain a useful fallback
    // when the entire session consists of attachments.
    let title = explicit_title.or(first_prompt_title).or_else(|| {
        messages.iter().find(|m| m.role == "user").map(|m| {
            m.content
                .lines()
                .next()
                .unwrap_or(&m.content)
                .chars()
                .take(120)
                .collect::<String>()
        })
    });

    let mut metadata = Map::new();
    metadata.insert("source".to_string(), Value::String("copilot".to_string()));
    metadata.insert("store".to_string(), Value::String(store.to_string()));
    if let Some(name) = requester {
        metadata.insert(
            "requester_username".to_string(),
            Value::String(name.to_string()),
        );
    }
    if let Some(name) = session.get("responderUsername").and_then(Value::as_str) {
        metadata.insert(
            "responder_username".to_string(),
            Value::String(name.to_string()),
        );
    }
    if let Some(location) = session.get("initialLocation").and_then(Value::as_str) {
        metadata.insert(
            "initial_location".to_string(),
            Value::String(location.to_string()),
        );
    }

    Some(NormalizedConversation {
        agent_slug: "copilot".to_string(),
        external_id,
        title,
        workspace,
        source_path: source_path.to_path_buf(),
        started_at,
        ended_at,
        metadata: Value::Object(metadata),
        messages,
    })
}

// ---------------------------------------------------------------------------
// Legacy SQLite generation (feature "copilot-vscdb")
// ---------------------------------------------------------------------------

/// Read the serialized sessions stored under the legacy `interactive.sessions`
/// key of a `state.vscdb`. Accepts both the persisted array shape and the
/// in-memory map shape defensively.
#[cfg(feature = "copilot-vscdb")]
fn sessions_from_state_db(db_path: &Path) -> Vec<Value> {
    use frankensqlite::compat::{OpenFlags, RowExt};
    use frankensqlite::params;

    use super::sqlite_sync::{ConnectionExt, open_with_flags};

    let conn = match open_with_flags(
        db_path.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::debug!(
                db = %db_path.display(),
                error = %err,
                "copilot: skipping unreadable state.vscdb"
            );
            return Vec::new();
        }
    };
    // Avoid lock errors when VS Code is running.
    let _ = conn.execute("PRAGMA busy_timeout = 5000;");

    // CAST(value AS TEXT): a BLOB-typed value would fail get_typed::<String>
    // and abort the whole collect; the legacy generation would then vanish
    // indistinguishably from "no legacy sessions".
    let rows = conn.query_map_collect(
        "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = 'interactive.sessions' AND value IS NOT NULL",
        params![],
        |row| {
            let value: String = row.get_typed(0)?;
            Ok(value)
        },
    );
    let Ok(rows) = rows else {
        tracing::warn!(
            "copilot: legacy state-db sessions query failed; legacy sessions may be missing"
        );
        return Vec::new();
    };

    let mut sessions = Vec::new();
    for raw in rows {
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            tracing::warn!(
                db = %db_path.display(),
                "copilot: skipping malformed interactive.sessions payload"
            );
            continue;
        };
        match val {
            Value::Array(items) => sessions.extend(items),
            Value::Object(map) => sessions.extend(map.into_values()),
            _ => {
                tracing::warn!(
                    db = %db_path.display(),
                    "copilot: skipping interactive.sessions payload with unexpected shape"
                );
            }
        }
    }
    sessions
}

#[cfg(not(feature = "copilot-vscdb"))]
const fn sessions_from_state_db(_db_path: &Path) -> Vec<Value> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Scan / discovery entry points
// ---------------------------------------------------------------------------

/// Collect `(root, source)` pairs from all bases, ordered for deterministic
/// generation-priority deduplication.
fn collect_sources(bases: &[ScanRoot]) -> Vec<(ScanRoot, NativeSource)> {
    let mut out: Vec<(ScanRoot, NativeSource)> = Vec::new();
    for base in bases {
        for mut source in native_sources_under(&base.path) {
            // Capture mtime for the generation tiebreak below.
            source.modified_at_ms = std::fs::metadata(&source.path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|duration| i64::try_from(duration.as_millis()).ok());
            out.push((base.clone(), source));
        }
    }
    // Newest generation first so migration copies dedupe toward it. The
    // mtime tiebreak (newer wins) prevents ASCII path order from handing
    // ties to the wrong tree — e.g. `Code - Insiders/…` sorting before
    // `Code/…` because space < slash, shadowing the stable install's
    // copy of the same session with a stale Insiders one.
    out.sort_by(|(a_root, a), (b_root, b)| {
        a.format
            .cmp(&b.format)
            .then_with(|| b.modified_at_ms.cmp(&a.modified_at_ms))
            // Preserve an exact sidecar event's provenance when the same
            // transcript is also covered by a broad root.
            .then_with(|| {
                workspace::storage_dir_for_event(&b_root.path)
                    .is_some()
                    .cmp(&workspace::storage_dir_for_event(&a_root.path).is_some())
            })
            .then_with(|| a.path.cmp(&b.path))
    });
    out
}

struct NativeSelection {
    root: ScanRoot,
    source: NativeSource,
    workspace: workspace::Dependency,
}

/// Scanning and discovery share dependency admission, freshness, and exact
/// event scope. Select the complete set before a host callback can mutate it.
fn selected_sources(
    bases: &[ScanRoot],
    since_ts: Option<i64>,
    excluded_paths: &[PathBuf],
) -> Vec<NativeSelection> {
    let metadata_events: HashSet<_> = bases
        .iter()
        .filter(|root| !path_is_excluded(&root.path, excluded_paths))
        .filter_map(|root| workspace::storage_dir_for_event(&root.path))
        .filter(|owner| !path_is_excluded(owner, excluded_paths))
        .map(|owner| source_path_key(&owner))
        .collect();
    let mut seen_files = HashSet::new();
    collect_sources(bases)
        .into_iter()
        .filter_map(|(root, source)| {
            if path_is_excluded(&root.path, excluded_paths)
                || path_is_excluded(&source.path, excluded_paths)
                || source
                    .workspace_dir
                    .as_deref()
                    .is_some_and(|dir| path_is_excluded(dir, excluded_paths))
            {
                return None;
            }
            let workspace = workspace::Dependency::select(&source, excluded_paths);
            let metadata_event = source
                .workspace_dir
                .as_deref()
                .is_some_and(|dir| metadata_events.contains(&source_path_key(dir)));
            if !metadata_event
                && !file_modified_since(&source.path, since_ts)
                && !workspace.modified_since(since_ts)
            {
                return None;
            }
            if !seen_files.insert(source_path_key(&source.path)) {
                return None;
            }
            Some(NativeSelection {
                root,
                source,
                workspace,
            })
        })
        .collect()
}

struct NativeConversation {
    conversation: NormalizedConversation,
    dedupe_key: Option<String>,
}

fn parse_source(
    source: &NativeSource,
    workspace_path: Option<&Path>,
    ctx: &ScanContext,
) -> Result<Vec<NativeConversation>> {
    let workspace = workspace_path.and_then(workspace::read);

    let sessions: Vec<Value> = match source.format {
        NativeFormat::FlatJson => {
            let Some(raw) = read_capped(&source.path)
                .with_context(|| format!("read copilot session {}", source.path.display()))?
            else {
                tracing::warn!(
                    source = %source.path.display(),
                    "copilot: native chat session exceeds the scan size cap; skipping"
                );
                return Ok(Vec::new());
            };
            match serde_json::from_str::<Value>(&raw) {
                Ok(session) => vec![session],
                Err(err) => {
                    tracing::warn!(
                        source = %source.path.display(),
                        error = %err,
                        "copilot: skipping malformed native chat session file"
                    );
                    return Ok(Vec::new());
                }
            }
        }
        NativeFormat::AppendLog => {
            let file = fs::File::open(&source.path)
                .with_context(|| format!("open copilot append log {}", source.path.display()))?;
            let length = file.metadata()?.len();
            // Bound physical reads to the opened source, including one EOF
            // probe. Each JSONL record retains its own 100 MiB limit.
            let reader = BufReader::new(
                BudgetReader::new(file, length).with_progress_tick(ctx.progress_tick.as_ref()),
            );
            match replay_append_log_reader(reader, &source.path)? {
                Some(session) => vec![session],
                None => return Ok(Vec::new()),
            }
        }
        NativeFormat::StateDb => sessions_from_state_db(&source.path),
    };

    let mut out = Vec::new();
    for session in &sessions {
        let Some(conversation) =
            session_to_conversation(session, &source.path, source.store, workspace.clone())
        else {
            continue;
        };
        // A state-db row without a sessionId has no stable identity; its
        // file-stem fallback is shared by every row in that database.
        let dedupe_key = match source.format {
            NativeFormat::StateDb => session
                .get("sessionId")
                .and_then(Value::as_str)
                .map(String::from),
            NativeFormat::FlatJson | NativeFormat::AppendLog => conversation.external_id.clone(),
        };
        out.push(NativeConversation {
            conversation,
            dedupe_key,
        });
    }
    Ok(out)
}

/// Parse and deliver one native source at a time. Selected-source failures are
/// reported after healthy siblings; consumer failures stop reading at once.
pub fn scan_native_with_callback(
    bases: &[ScanRoot],
    ctx: &ScanContext,
    excluded_paths: &[PathBuf],
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let sources = selected_sources(bases, ctx.since_ts, excluded_paths);
    let mut seen_sessions = HashSet::new();
    let mut failures = SourceFailures::default();

    for NativeSelection {
        root,
        source,
        workspace,
    } in sources
    {
        let snapshot = match workspace.snapshot(&root, &source) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                failures.record(&source.path, error);
                continue;
            }
        };
        // Capture before the liveness callback, which can run host code.
        ctx.tick();
        let parsed = (|| {
            snapshot.check()?;
            let conversations = parse_source(&source, workspace.path(), ctx)?;
            snapshot.check()?;
            Ok::<_, anyhow::Error>(conversations)
        })();
        let conversations = match parsed {
            Ok(conversations) => conversations,
            Err(error) => {
                failures.record(&source.path, error);
                continue;
            }
        };
        for NativeConversation {
            mut conversation,
            dedupe_key,
        } in conversations
        {
            // Reserve only a successfully reconstructed source's identities.
            // An unreadable generation must not suppress a healthy fallback.
            if dedupe_key.is_some_and(|key| !seen_sessions.insert(key)) {
                continue;
            }
            root.apply_workspace_rewrite(&mut conversation);
            on_conversation(conversation)?;
            if let Err(error) = snapshot.check() {
                failures.record(&source.path, error);
                break;
            }
        }
    }
    failures.finish("copilot")
}

#[cfg(test)]
fn scan_native(bases: &[ScanRoot], since_ts: Option<i64>) -> Vec<NormalizedConversation> {
    let ctx = ScanContext::local_default(PathBuf::new(), since_ts);
    let mut out = Vec::new();
    scan_native_with_callback(bases, &ctx, &[], &mut |conversation| {
        out.push(conversation);
        Ok(())
    })
    .expect("native fixture scan should succeed");
    out
}

/// Discover the native source files `scan_native` would consume, plus the
/// `workspace.json` sidecars consulted for workspace resolution.
pub fn discover_native(bases: &[ScanRoot], since_ts: Option<i64>) -> Vec<DiscoveredSourceFile> {
    discover_native_with_exclusions(bases, since_ts, &[])
}

pub fn discover_native_with_exclusions(
    bases: &[ScanRoot],
    since_ts: Option<i64>,
    excluded_paths: &[PathBuf],
) -> Vec<DiscoveredSourceFile> {
    let mut seen_sidecars: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for NativeSelection {
        root,
        source,
        workspace,
    } in selected_sources(bases, since_ts, excluded_paths)
    {
        let role = match source.format {
            NativeFormat::StateDb => DiscoveredSourceRole::SqliteDatabase,
            NativeFormat::FlatJson | NativeFormat::AppendLog => {
                DiscoveredSourceRole::PrimarySessionLog
            }
        };
        out.push(
            DiscoveredSourceFile::new("copilot", &root, source.path.clone(), role, true)
                .with_fs_metadata(),
        );
        if let Some(sidecar) = workspace.path()
            && seen_sidecars.insert(source_path_key(sidecar))
        {
            out.push(
                DiscoveredSourceFile::new(
                    "copilot",
                    &root,
                    sidecar.to_path_buf(),
                    DiscoveredSourceRole::MetadataSidecar,
                    false,
                )
                .with_fs_metadata(),
            );
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
//
// Fixtures below are constructed from the serialized shapes in VS Code's own
// sources (chatModel.ts `toJSON`/`toExport`, objectMutationLog.ts, and the
// pre-2025 chatServiceImpl.ts `interactive.sessions` persistence) — they are
// NOT copied from any external implementation.

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    const WS_SESSION_ID: &str = "0a63f42a-0000-4000-8000-000000000001";
    const EMPTY_SESSION_ID: &str = "0a63f42a-0000-4000-8000-000000000002";
    const LOG_SESSION_ID: &str = "0a63f42a-0000-4000-8000-000000000003";

    fn copilot_agent() -> Value {
        json!({
            "id": "github.copilot.default",
            "name": "GitHub Copilot",
            "extensionId": {"value": "GitHub.copilot-chat", "_lower": "github.copilot-chat"},
            "extensionPublisherId": "GitHub",
            "locations": ["panel"],
            "metadata": {}
        })
    }

    fn copilot_request(id: &str, prompt: &str, answer: &str, ts: i64) -> Value {
        json!({
            "requestId": id,
            "message": {
                "text": prompt,
                "parts": [{"kind": "text", "text": prompt, "range": {"start": 0, "endExclusive": prompt.len()}}]
            },
            "variableData": {"variables": []},
            "response": [{"value": answer, "isTrusted": false}],
            "agent": copilot_agent(),
            "timestamp": ts,
            "modelId": "gpt-5-codex",
            "result": {"timings": {"totalElapsed": 1234}}
        })
    }

    fn copilot_session(session_id: &str, prompt: &str, answer: &str) -> Value {
        json!({
            "version": 3,
            "sessionId": session_id,
            "creationDate": 1_755_000_000_000_i64,
            "customTitle": null,
            "initialLocation": "panel",
            "requesterUsername": "octocat",
            "responderUsername": "GitHub Copilot",
            "requests": [copilot_request("request_1", prompt, answer, 1_755_000_060_000)]
        })
    }

    fn other_provider_session(session_id: &str) -> Value {
        json!({
            "version": 3,
            "sessionId": session_id,
            "creationDate": 1_755_000_000_000_i64,
            "initialLocation": "panel",
            "requesterUsername": "octocat",
            "responderUsername": "Continue",
            "requests": [{
                "requestId": "request_1",
                "message": {"text": "hi", "parts": []},
                "variableData": {"variables": []},
                "response": [{"value": "hello from another provider"}],
                "agent": {
                    "id": "continue.continue",
                    "name": "Continue",
                    "extensionId": {"value": "Continue.continue", "_lower": "continue.continue"}
                },
                "timestamp": 1_755_000_060_000_i64
            }]
        })
    }

    fn write_file(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, contents).expect("write fixture");
    }

    /// Build a realistic `User` tree:
    /// - workspaceStorage/<hash>/chatSessions/<id>.json (+ workspace.json)
    /// - workspaceStorage/<hash>/chatSessions/<id>.jsonl (append log)
    /// - globalStorage/emptyWindowChatSessions/<id>.json
    /// - a non-Copilot session that must be filtered out
    fn build_user_tree(user_root: &Path) -> PathBuf {
        let storage_dir = user_root.join("workspaceStorage/1f0e2d3c4b5a6978");
        write_file(
            &storage_dir.join("workspace.json"),
            r#"{"folder": "file:///home/octocat/proj%20x"}"#,
        );
        write_file(
            &storage_dir
                .join("chatSessions")
                .join(format!("{WS_SESSION_ID}.json")),
            &copilot_session(
                WS_SESSION_ID,
                "Explain this borrow error",
                "Clone before the loop.",
            )
            .to_string(),
        );
        // Harness noise that must never be parsed as a session.
        write_file(&storage_dir.join("chatSessions/.DS_Store"), "junk");

        // Append log: snapshot, then a pushed second request, then a set that
        // rewrites the second answer, then a truncated final line.
        let log_path = storage_dir
            .join("chatSessions")
            .join(format!("{LOG_SESSION_ID}.jsonl"));
        let snapshot = copilot_session(LOG_SESSION_ID, "Add a unit test", "Draft test added.");
        let pushed = copilot_request(
            "request_2",
            "Now make it pass",
            "placeholder",
            1_755_000_120_000,
        );
        let lines = [
            json!({"kind": 0, "v": snapshot}).to_string(),
            json!({"kind": 1, "k": ["customTitle"], "v": "Unit test session"}).to_string(),
            json!({"kind": 2, "k": ["requests"], "v": [pushed]}).to_string(),
            json!({"kind": 1, "k": ["requests", 1, "response", 0, "value"], "v": "Assertion fixed."})
                .to_string(),
            json!({"kind": 3, "k": ["inputState"]}).to_string(),
            // Truncated final append (crash artifact) — must be tolerated.
            "{\"kind\":2,\"k\":[\"requests\"],\"v\":[{\"requestId\":\"request_3\"".to_string(),
        ];
        write_file(&log_path, &lines.join("\n"));

        write_file(
            &user_root
                .join("globalStorage/emptyWindowChatSessions")
                .join(format!("{EMPTY_SESSION_ID}.json")),
            &copilot_session(EMPTY_SESSION_ID, "Quick question", "Quick answer.").to_string(),
        );
        write_file(
            &user_root
                .join("globalStorage/emptyWindowChatSessions")
                .join("other-provider.json"),
            &other_provider_session("other-provider-1").to_string(),
        );
        storage_dir
    }

    fn roots(path: &Path) -> Vec<ScanRoot> {
        vec![ScanRoot::local(path.to_path_buf())]
    }

    #[test]
    fn flat_json_workspace_session_parses_with_workspace() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        build_user_tree(&user_root);

        let convs = scan_native(&roots(&user_root), None);
        let ws = convs
            .iter()
            .find(|c| c.external_id.as_deref() == Some(WS_SESSION_ID))
            .expect("workspace session");
        assert_eq!(ws.agent_slug, "copilot");
        // workspace.json file URI resolved, percent-decoding included.
        assert_eq!(ws.workspace, Some(PathBuf::from("/home/octocat/proj x")));
        assert_eq!(ws.metadata["store"], json!("vscode-workspace"));
        assert_eq!(ws.metadata["requester_username"], json!("octocat"));
        assert_eq!(ws.started_at, Some(1_755_000_000_000));
        assert_eq!(ws.ended_at, Some(1_755_000_060_000));

        let roles: Vec<&str> = ws.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant"]);
        assert_eq!(ws.messages[0].content, "Explain this borrow error");
        assert_eq!(ws.messages[1].content, "Clone before the loop.");
        assert_eq!(ws.messages[1].extra["model_id"], json!("gpt-5-codex"));
        assert_eq!(ws.title.as_deref(), Some("Explain this borrow error"));
    }

    #[test]
    fn append_log_replays_push_set_delete_and_tolerates_truncation() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        build_user_tree(&user_root);

        let convs = scan_native(&roots(&user_root), None);
        let log = convs
            .iter()
            .find(|c| c.external_id.as_deref() == Some(LOG_SESSION_ID))
            .expect("append-log session");
        // kind:1 set of customTitle applied.
        assert_eq!(log.title.as_deref(), Some("Unit test session"));
        // kind:2 push added the second request, kind:1 rewrote its answer.
        let contents: Vec<&str> = log.messages.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec![
                "Add a unit test",
                "Draft test added.",
                "Now make it pass",
                "Assertion fixed."
            ]
        );
        // Truncated final line was tolerated (session still parsed).
        assert_eq!(log.workspace, Some(PathBuf::from("/home/octocat/proj x")));
    }

    #[test]
    fn empty_window_sessions_are_scanned_and_other_providers_filtered() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        build_user_tree(&user_root);

        let convs = scan_native(&roots(&user_root), None);
        let empty = convs
            .iter()
            .find(|c| c.external_id.as_deref() == Some(EMPTY_SESSION_ID))
            .expect("empty-window session");
        assert_eq!(empty.metadata["store"], json!("vscode-empty-window"));
        assert_eq!(empty.workspace, None);

        // The non-Copilot session in the same shared store must NOT appear.
        assert!(
            convs
                .iter()
                .all(|c| c.external_id.as_deref() != Some("other-provider-1")),
            "non-Copilot session must be filtered out of the shared store"
        );
        assert_eq!(convs.len(), 3);
    }

    #[test]
    fn transferred_sessions_are_scanned() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        write_file(
            &user_root
                .join("globalStorage/transferredChatSessions")
                .join("transfer-1.json"),
            &copilot_session("transfer-1", "Moved chat", "Still here.").to_string(),
        );
        let convs = scan_native(&roots(&user_root), None);
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].metadata["store"], json!("vscode-transferred"));
    }

    #[test]
    fn duplicate_session_id_across_generations_prefers_append_log() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        let container = user_root.join("workspaceStorage/aa11/chatSessions");
        // Same session id as both migrated flat JSON and current append log.
        write_file(
            &container.join("dup-1.json"),
            &copilot_session("dup-1", "old copy", "old answer").to_string(),
        );
        write_file(
            &container.join("dup-1.jsonl"),
            &json!({"kind": 0, "v": copilot_session("dup-1", "new copy", "new answer")})
                .to_string(),
        );
        let convs = scan_native(&roots(&user_root), None);
        assert_eq!(convs.len(), 1, "one conversation per session id");
        assert_eq!(convs[0].messages[0].content, "new copy");
        assert!(
            convs[0]
                .source_path
                .extension()
                .is_some_and(|ext| ext == "jsonl"),
            "append-log generation must win the dedupe"
        );
    }

    #[test]
    fn scan_root_may_point_at_container_or_single_file() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        let storage_dir = build_user_tree(&user_root);

        // Directly at a chatSessions container.
        let container = storage_dir.join("chatSessions");
        let convs = scan_native(&roots(&container), None);
        assert_eq!(convs.len(), 2);
        assert!(
            convs
                .iter()
                .all(|c| c.workspace == Some(PathBuf::from("/home/octocat/proj x"))),
            "container scans must still resolve the workspace"
        );

        // Directly at one session file.
        let file = container.join(format!("{WS_SESSION_ID}.json"));
        let convs = scan_native(&roots(&file), None);
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].external_id.as_deref(), Some(WS_SESSION_ID));
    }

    #[test]
    fn config_and_home_shaped_bases_expand_to_user_roots() {
        let temp = TempDir::new().expect("tempdir");
        let home = temp.path().join("home");
        let user_root = home.join(".config/Code - Insiders/User");
        write_file(
            &user_root
                .join("workspaceStorage/bb22/chatSessions")
                .join("cfg-1.json"),
            &copilot_session("cfg-1", "From insiders", "Answered.").to_string(),
        );

        // Home-shaped base.
        assert_eq!(scan_native(&roots(&home), None).len(), 1);
        // .config-shaped base.
        assert_eq!(scan_native(&roots(&home.join(".config")), None).len(), 1);
        // Product-shaped base.
        assert_eq!(
            scan_native(&roots(&home.join(".config/Code - Insiders")), None).len(),
            1
        );
    }

    #[test]
    fn nonexistent_and_empty_bases_yield_nothing() {
        let temp = TempDir::new().expect("tempdir");
        assert!(scan_native(&roots(&temp.path().join("missing")), None).is_empty());
        let empty = temp.path().join("empty");
        fs::create_dir_all(&empty).expect("mkdir");
        assert!(scan_native(&roots(&empty), None).is_empty());
    }

    #[test]
    fn since_ts_filters_stale_files() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        build_user_tree(&user_root);
        let far_future = chrono::Utc::now().timestamp_millis() + 86_400_000;
        assert!(scan_native(&roots(&user_root), Some(far_future)).is_empty());
    }

    #[test]
    fn discovery_lists_scanned_files_and_workspace_sidecars() {
        let temp = TempDir::new().expect("tempdir");
        let user_root = temp.path().join("Code/User");
        build_user_tree(&user_root);

        let bases = roots(&user_root);
        let discovered = discover_native(&bases, None);
        let discovered_paths: HashSet<&Path> =
            discovered.iter().map(|s| s.source_path.as_path()).collect();
        for conv in scan_native(&bases, None) {
            assert!(
                discovered_paths.contains(conv.source_path.as_path()),
                "discovery must include scanned source {}",
                conv.source_path.display()
            );
        }
        assert!(
            discovered.iter().any(|s| {
                s.role == DiscoveredSourceRole::MetadataSidecar
                    && s.source_path.ends_with("workspace.json")
            }),
            "workspace.json sidecar should be discovered"
        );
        assert!(
            discovered
                .iter()
                .filter(|s| s.role == DiscoveredSourceRole::PrimarySessionLog)
                .all(|s| s.required_for_reconstruction && s.provider_slug == "copilot")
        );
    }

    #[test]
    fn malformed_interior_log_lines_are_skipped_not_fatal() {
        let path = PathBuf::from("/test/session.jsonl");
        let content = [
            json!({"kind": 0, "v": {"sessionId": "s", "responderUsername": "GitHub Copilot",
                "requests": [{"message": "hello", "response": [{"value": "hi"}],
                              "timestamp": 1_755_000_000_000_i64}]}})
            .to_string(),
            "garbage not json".to_string(),
            json!({"kind": 1, "k": ["customTitle"], "v": "kept"}).to_string(),
        ]
        .join("\n");
        let session = replay_append_log(&content, &path).expect("state survives");
        assert_eq!(session["customTitle"], json!("kept"));
    }

    #[test]
    fn append_log_without_snapshot_yields_none() {
        let path = PathBuf::from("/test/session.jsonl");
        let content = json!({"kind": 1, "k": ["customTitle"], "v": "x"}).to_string();
        assert!(replay_append_log(&content, &path).is_none());
    }

    #[test]
    fn append_log_push_truncates_from_index() {
        let path = PathBuf::from("/test/session.jsonl");
        let content = [
            json!({"kind": 0, "v": {"items": [1, 2, 3, 4]}}).to_string(),
            // Undo the last two entries, push one replacement.
            json!({"kind": 2, "k": ["items"], "v": [9], "i": 2}).to_string(),
        ]
        .join("\n");
        let state = replay_append_log(&content, &path).expect("state");
        assert_eq!(state["items"], json!([1, 2, 9]));
    }

    #[test]
    fn session_is_copilot_requires_copilot_evidence() {
        assert!(session_is_copilot(&copilot_session("a", "q", "a")));
        assert!(!session_is_copilot(&other_provider_session("b")));
        // extensionId evidence alone suffices even without responderUsername.
        let by_agent = json!({
            "sessionId": "c",
            "requests": [{"agent": {"extensionId": {"value": "GitHub.copilot-chat"}}}]
        });
        assert!(session_is_copilot(&by_agent));
        // No evidence at all — never attribute.
        assert!(!session_is_copilot(
            &json!({"sessionId": "d", "requests": []})
        ));
    }

    #[test]
    fn legacy_string_message_and_old_shapes_parse() {
        // Pre-parsed-request era: message is a plain string, response parts
        // are bare markdown strings, version key absent.
        let session = json!({
            "sessionId": "legacy-1",
            "creationDate": 1_700_000_000_000_i64,
            "requesterUsername": "octocat",
            "responderUsername": "GitHub Copilot",
            "requests": [{
                "message": "How do I sort a vec?",
                "response": [{"value": "Use .sort()."}]
            }]
        });
        let conv =
            session_to_conversation(&session, Path::new("/db/state.vscdb"), STORE_STATE_DB, None)
                .expect("legacy session parses");
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "How do I sort a vec?");
        assert_eq!(conv.messages[1].content, "Use .sort().");
        assert_eq!(conv.started_at, Some(1_700_000_000_000));
    }

    #[test]
    fn tool_invocations_and_non_text_parts_are_handled() {
        let session = json!({
            "sessionId": "tools-1",
            "responderUsername": "GitHub Copilot",
            "requests": [{
                "message": "run the tests",
                "timestamp": 1_755_000_000_000_i64,
                "response": [
                    {"kind": "inlineReference", "inlineReference": {"uri": "file:///x"}},
                    {"kind": "toolInvocationSerialized", "toolId": "run_tests",
                     "toolCallId": "call-9", "isComplete": true,
                     "invocationMessage": "Running tests",
                     "toolSpecificData": {"kind": "input", "rawInput": {"filter": "unit"}}},
                    {"value": "All 12 tests pass."},
                    {"kind": "thinking", "value": "internal reasoning"}
                ]
            }]
        });
        let conv = session_to_conversation(
            &session,
            Path::new("/x/tools-1.json"),
            STORE_WORKSPACE,
            None,
        )
        .expect("session parses");
        let assistant = &conv.messages[1];
        assert_eq!(assistant.content, "All 12 tests pass.");
        assert_eq!(assistant.invocations.len(), 1);
        assert_eq!(assistant.invocations[0].name, "run_tests");
        assert_eq!(assistant.invocations[0].call_id.as_deref(), Some("call-9"));
        assert_eq!(
            assistant.invocations[0].arguments,
            Some(json!({"filter": "unit"}))
        );
    }

    #[test]
    fn hidden_requests_and_empty_sessions_are_skipped() {
        let mut session = copilot_session("hidden-1", "visible", "answer");
        session["requests"][0]["isHidden"] = json!(true);
        assert!(
            session_to_conversation(
                &session,
                Path::new("/x/hidden-1.json"),
                STORE_WORKSPACE,
                None
            )
            .is_none(),
            "session with only hidden requests has no content"
        );
    }

    #[test]
    fn parse_file_uri_handles_plain_and_encoded_paths() {
        assert_eq!(
            parse_file_uri("file:///home/user/project"),
            Some(PathBuf::from("/home/user/project"))
        );
        assert_eq!(
            parse_file_uri("file:///home/user/my%20project"),
            Some(PathBuf::from("/home/user/my project"))
        );
        assert_eq!(parse_file_uri("vscode-remote://ssh/x"), None);
    }

    // --- Legacy SQLite generation (feature "copilot-vscdb") ---

    #[cfg(feature = "copilot-vscdb")]
    mod state_db {
        use super::*;
        use crate::connectors::sqlite_sync::{Connection, ConnectionExt};
        use frankensqlite::params;

        fn write_state_db(db_path: &Path, sessions: &Value) {
            fs::create_dir_all(db_path.parent().expect("parent")).expect("mkdir");
            let conn = Connection::open(db_path.to_string_lossy().as_ref()).expect("open db");
            conn.execute("CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value TEXT)")
                .expect("create table");
            conn.execute_compat(
                "INSERT INTO ItemTable (key, value) VALUES (?, ?)",
                params!["interactive.sessions", sessions.to_string()],
            )
            .expect("insert sessions");
            // Index metadata key that must never be treated as a transcript.
            conn.execute_compat(
                "INSERT INTO ItemTable (key, value) VALUES (?, ?)",
                params![
                    "chat.ChatSessionStore.index",
                    "{\"version\":1,\"entries\":{}}"
                ],
            )
            .expect("insert index");
        }

        #[test]
        fn legacy_workspace_state_db_sessions_parse() {
            let temp = TempDir::new().expect("tempdir");
            let user_root = temp.path().join("Code/User");
            let storage_dir = user_root.join("workspaceStorage/cc33");
            write_file(
                &storage_dir.join("workspace.json"),
                r#"{"folder": "file:///work/legacy"}"#,
            );
            write_state_db(
                &storage_dir.join("state.vscdb"),
                &json!([
                    copilot_session("sql-1", "Legacy question", "Legacy answer."),
                    other_provider_session("sql-other"),
                ]),
            );

            let convs = scan_native(&roots(&user_root), None);
            assert_eq!(convs.len(), 1, "only the Copilot session is admitted");
            assert_eq!(convs[0].external_id.as_deref(), Some("sql-1"));
            assert_eq!(convs[0].workspace, Some(PathBuf::from("/work/legacy")));
            assert_eq!(convs[0].metadata["store"], json!("vscode-state-db"));
        }

        #[test]
        fn global_state_db_carries_empty_window_scope_sessions() {
            let temp = TempDir::new().expect("tempdir");
            let user_root = temp.path().join("Code/User");
            write_state_db(
                &user_root.join("globalStorage/state.vscdb"),
                &json!([copilot_session("sql-global-1", "No folder open", "Sure.")]),
            );
            let convs = scan_native(&roots(&user_root), None);
            assert_eq!(convs.len(), 1);
            assert_eq!(convs[0].workspace, None);
        }

        #[test]
        fn newer_generation_wins_over_state_db_copy() {
            let temp = TempDir::new().expect("tempdir");
            let user_root = temp.path().join("Code/User");
            let storage_dir = user_root.join("workspaceStorage/dd44");
            write_state_db(
                &storage_dir.join("state.vscdb"),
                &json!([copilot_session("mig-1", "old sqlite copy", "old")]),
            );
            write_file(
                &storage_dir.join("chatSessions/mig-1.json"),
                &copilot_session("mig-1", "migrated copy", "new").to_string(),
            );
            let convs = scan_native(&roots(&user_root), None);
            assert_eq!(convs.len(), 1);
            assert_eq!(convs[0].messages[0].content, "migrated copy");
        }

        #[test]
        fn map_shaped_interactive_sessions_payload_is_accepted() {
            let temp = TempDir::new().expect("tempdir");
            let user_root = temp.path().join("Code/User");
            write_state_db(
                &user_root.join("workspaceStorage/ee55/state.vscdb"),
                &json!({"map-1": copilot_session("map-1", "Map shaped", "Yes.")}),
            );
            let convs = scan_native(&roots(&user_root), None);
            assert_eq!(convs.len(), 1);
            assert_eq!(convs[0].external_id.as_deref(), Some("map-1"));
        }
    }

    #[test]
    fn append_log_reader_skips_corrupt_utf8_and_discards_on_io_error() {
        use std::io::{self, Cursor, Read};

        struct FailingAfterPrefixReader {
            prefix: Cursor<Vec<u8>>,
        }

        impl Read for FailingAfterPrefixReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let available = self.fill_buf()?;
                let len = available.len().min(buf.len());
                buf[..len].copy_from_slice(&available[..len]);
                self.consume(len);
                Ok(len)
            }
        }

        impl BufRead for FailingAfterPrefixReader {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if usize::try_from(self.prefix.position()).unwrap() < self.prefix.get_ref().len() {
                    return self.prefix.fill_buf();
                }
                Err(io::Error::other("simulated mid-stream I/O error"))
            }

            fn consume(&mut self, amt: usize) {
                self.prefix.consume(amt);
            }
        }

        let snapshot = json!({
            "kind": 0,
            "v": copilot_session("append-utf8", "Initial question", "Initial answer.")
        });
        let push = json!({
            "kind": 1,
            "k": ["customTitle"],
            "v": "Updated title after corrupt line"
        });
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF");
        bytes.extend_from_slice(snapshot.to_string().as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(b"{\"kind\":1,\"v\":\"\xFFcorrupt utf8\"}\n");
        bytes.extend_from_slice(push.to_string().as_bytes());
        bytes.push(b'\n');

        let state = replay_append_log_reader(
            Cursor::new(bytes.clone()),
            Path::new("/tmp/append-utf8.jsonl"),
        )
        .expect("corrupt UTF-8 should not fail the source read")
        .expect("corrupt UTF-8 line should be skipped without dropping valid append log");
        assert_eq!(
            state.get("customTitle").and_then(Value::as_str),
            Some("Updated title after corrupt line")
        );

        let failing = FailingAfterPrefixReader {
            prefix: Cursor::new(bytes),
        };
        let error = replay_append_log_reader(failing, Path::new("/tmp/append-utf8.jsonl"))
            .expect_err("mid-stream I/O error must discard partial append-log state");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Other
        );
        assert!(format!("{error:#}").contains("simulated mid-stream I/O error"));
    }

    #[test]
    fn append_log_record_limit_discards_an_otherwise_valid_prefix() {
        use std::io::{self, Cursor};

        let snapshot = json!({"kind": 0, "v": {"customTitle": "valid prefix"}});
        let bytes = format!("{snapshot}\n{}\n", " ".repeat(129));
        let lines = JsonlLines::with_line_byte_limit(Cursor::new(bytes), 128);
        let error = replay_append_log_lines(lines, Path::new("oversized.jsonl"))
            .expect_err("a record limit is a source failure, not a tolerated JSON error");
        let error = error.downcast_ref::<io::Error>().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(super::super::jsonl::is_jsonl_read_limit_error(error));
    }
}
