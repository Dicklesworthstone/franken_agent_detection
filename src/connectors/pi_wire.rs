//! Shared session-store primitives for the pi-mono agent family.
//!
//! Oh My Pi (`omp`, <https://omp.sh>) is a pi-mono derivative that kept the
//! JSONL session-store layout: sessions live under
//! `<agent-home>/sessions/<safe-path>/<timestamp>_<uuid>.jsonl` and each file
//! is an append-only log of typed entries (`session` header, `message`,
//! `model_change`, `thinking_level_change`; omp additionally writes `title`
//! entries). Because the two distributions share this wire format, the
//! traversal and parsing primitives live here once and are consumed by both
//! the [`crate::connectors::pi_agent`] and [`crate::connectors::omp`]
//! connectors — only root discovery differs between them.
//!
//! Entry kinds beyond plain turns are preserved with identifiable provenance
//! (`extra.cass.entry_kind` / `source_role`): `compaction` and
//! `branch_summary` summaries (role `system`, prefixed `[compaction]` /
//! `[branch summary]`), extension `custom_message`s and in-message `custom`
//! roles, and `bashExecution` shell runs. System messages and compaction
//! system checkpoints (prompt sections, tool declarations) are never indexed.
//! Every branch in the file is kept (archive semantics) and annotated with
//! `on_active_branch` / `in_active_context`; see [`parse_session_file`].
//!
//! omp-specific extensions handled tolerantly:
//! - `title` entries (`{"type":"title","title":...}`) supply the
//!   conversation title when present; otherwise the `session` header title,
//!   then the first user message, is used.
//! - `model_change` entries carry a bare `model` field (pi-mono writes
//!   `provider` + `modelId`); either spelling updates the tracked model.

pub(super) mod attachments;
mod compact;
pub(crate) mod import;
pub(crate) mod mirror;
mod session_state;

pub(super) const fn compact_session_extras(source_bytes: u64) -> bool {
    source_bytes >= compact::THRESHOLD_BYTES
}

use super::jsonl::{JsonlLines, parse_jsonl_line};
use super::source_read::{BudgetReader, SourceSnapshot};
use super::utils::{
    dedupe_path_key, excluded_scan_paths_from_env, path_is_excluded, unwrap_skill_invocations,
};
use crate::types::{NormalizedConversation, NormalizedMessage};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// The sessions directory under a pi-family agent home, or the home itself
/// when no `sessions/` child exists (older layouts scanned the home directly).
#[must_use]
pub fn sessions_dir(home: &Path) -> PathBuf {
    let sessions = home.join("sessions");
    if sessions.exists() {
        sessions
    } else {
        home.to_path_buf()
    }
}

/// Both producers write the same session JSON. An outer native store owns
/// nested project and worker directories, even when their names look like
/// the other application's store. Unmarked custom stores keep their existing
/// connector-specific admission rules.
pub(crate) fn native_store_owner(path: &Path) -> Option<&'static str> {
    path.ancestors()
        .filter_map(|ancestor| {
            if ancestor.ends_with(".pi/agent") {
                Some("pi_agent")
            } else if ancestor.ends_with(".omp/agent")
                || ancestor.ends_with(".omp/profiles")
                || ancestor.ends_with(".local/share/omp")
                || ancestor.ends_with("omp/sessions")
                || ancestor.ends_with("omp/profiles")
            {
                Some("omp")
            } else {
                None
            }
        })
        .last()
}

/// Resolve a selected directory alias once. Explicit native path spellings
/// take precedence over the backing directory of a relocated native store.
pub(crate) fn selected_store_owner(path: &Path) -> Option<&'static str> {
    native_store_owner(path).or_else(|| {
        std::fs::canonicalize(path)
            .ok()
            .and_then(|resolved| native_store_owner(&resolved))
    })
}

/// Check an explicitly configured store without making its basename part of
/// provider admission. Existing aliases compare by canonical path; a missing
/// watcher path retains its lexical scope and discovers no source.
pub(crate) fn path_within_root(path: &Path, root: &Path) -> bool {
    match (std::fs::canonicalize(path), std::fs::canonicalize(root)) {
        (Ok(path), Ok(root)) => path.starts_with(root),
        _ => path.starts_with(root),
    }
}

/// A WAL watcher event belongs to its one SQLite session. Other exact source
/// paths stay exact; never turn a file event into a directory scan.
pub(crate) fn selected_source_root(root: &super::ScanRoot) -> super::ScanRoot {
    if root.path.is_dir() {
        return root.clone();
    }
    let Some(name) = root.path.file_name().and_then(|name| name.to_str()) else {
        return root.clone();
    };
    if let Some(database) = name.strip_suffix("-wal")
        && database.contains('_')
        && Path::new(database)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("sqlite"))
    {
        return root.with_path(root.path.with_file_name(database));
    }
    root.clone()
}

/// Resolve a home path through symlinks so per-file dedupe keys stay stable
/// regardless of whether a caller reached the store via a symlinked ancestor.
fn dedupe_home(home: &Path) -> PathBuf {
    std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf())
}

/// Find all session JSONL files under the given pi-family root, in
/// deterministic (sorted) order.
///
/// Pi-agent session files are named `<timestamp>_<uuid>.jsonl`. Oh My Pi
/// additionally writes sub-agent transcripts as `<AgentName>.jsonl` inside a
/// sibling directory named after the session
/// (`…/<timestamp>_<uuid>/<AgentName>.jsonl`); each is a complete session
/// document with its own `session` header, so it parses like any main
/// transcript. A `.jsonl` is accepted when it is named like a session, or it
/// lives inside a session directory — recognized by its `_` marker AND the
/// main transcript `<dir>.jsonl` sitting beside it. The sibling requirement
/// matters: workspace-slug directories preserve underscores from the original
/// cwd (path encoding only rewrites `/`, `\`, `:`), so "parent contains `_`"
/// alone would sweep stray `.jsonl` exports under any project whose path
/// contains an underscore.
/// An explicitly selected JSONL file is already scoped by the connector and
/// does not need its parent's transcript alongside it. This retains standalone
/// subagent copies without relaxing directory-walk admission.
#[must_use]
pub fn session_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_file()) {
        if root
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
        {
            out.push(root.to_path_buf());
        }
        return out;
    }
    let sessions = sessions_dir(root);
    if !sessions.exists() {
        return out;
    }
    for entry in WalkDir::new(&sessions).into_iter().flatten() {
        if entry.file_type().is_file() {
            let name = entry.file_name().to_str().unwrap_or("");
            let is_jsonl = Path::new(name)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
            if is_jsonl && is_session_transcript(entry.path(), &sessions) {
                out.push(entry.path().to_path_buf());
            }
        }
    }
    // Keep connector traversal deterministic across filesystems/runs.
    out.sort();
    out
}

/// A `.jsonl` under `sessions` is a session transcript when its name carries
/// the `<timestamp>_<uuid>` marker, or when the directory holding it is named
/// after a transcript beside it (`<dir>.jsonl`) that is itself a session: a
/// sub-agent's transcript sits in a directory named after its parent's, and
/// omp nests sub-agents of sub-agents the same way, at any depth. A stray
/// `.jsonl` in a workspace slug stays out unless `<slug>.jsonl` is a session.
fn is_session_transcript(path: &Path, sessions: &Path) -> bool {
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains('_'))
    {
        return true;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent == sessions || !parent.starts_with(sessions) {
        return false;
    }
    let mut parent_transcript = parent.as_os_str().to_owned();
    parent_transcript.push(".jsonl");
    let parent_transcript = PathBuf::from(parent_transcript);
    parent_transcript.is_file() && is_session_transcript(&parent_transcript, sessions)
}

/// Flatten a pi-family message content value to a searchable string.
///
/// Handles the message.content shapes seen across the family:
/// - A bare string (simple user messages)
/// - An array of content blocks:
///   - `TextContent`: `{type: "text", text: "..."}`
///   - `ThinkingContent`: `{type: "thinking", thinking: "..."}`
///   - `ToolCall`: `{type: "toolCall", name: "...", arguments: {...}}`
///   - `ImageContent`: `{type: "image", data: ..., mimeType: "image/..."}`
///     (a bounded image placeholder, never its encoded payload)
///   - `MediaContent`: `{type: "media", data: ..., mimeType: "audio/..." | "video/..."}`
///     (a bounded native media placeholder, never its encoded payload)
#[must_use]
pub fn flatten_message_content(content: &Value) -> String {
    // Direct string content (simple user messages)
    if let Some(s) = content.as_str() {
        return s.to_string();
    }

    // Array of content blocks
    if let Some(arr) = content.as_array() {
        let parts: Vec<String> = arr
            .iter()
            .filter_map(|item| {
                let item_type = item.get("type").and_then(|v| v.as_str());

                match item_type {
                    Some("text") => item.get("text").and_then(|v| v.as_str()).map(String::from),
                    Some("thinking") => {
                        // Include thinking content - valuable for search
                        item.get("thinking")
                            .and_then(|v| v.as_str())
                            .map(|t| format!("[Thinking] {t}"))
                    }
                    Some("toolCall") => {
                        // Include tool calls for searchability
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown");
                        let args = item
                            .get("arguments")
                            .map(|a| {
                                // Extract key argument values for context
                                a.as_object().map_or_else(String::new, |obj| {
                                    obj.iter()
                                        .filter_map(|(k, v)| v.as_str().map(|s| format!("{k}={s}")))
                                        .take(3) // Limit to avoid huge strings
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                })
                            })
                            .unwrap_or_default();
                        if args.is_empty() {
                            Some(format!("[Tool: {name}]"))
                        } else {
                            Some(format!("[Tool: {name}] {args}"))
                        }
                    }
                    Some("image") => attachments::image(item).map(|image| image.label),
                    Some("media") => attachments::media(item).map(|media| media.label),
                    _ => None, // Skip unsupported content blocks
                }
            })
            .collect();
        return parts.join("\n");
    }

    String::new()
}

/// Roles a pi-family `message` entry can carry that map to a fixed
/// normalized role. Anything else keeps its raw role (pi's `AgentMessage`
/// union is open: extensions may add roles via declaration merging).
const fn normalized_role(role: &str) -> Option<&'static str> {
    match role.as_bytes() {
        // Besides plain user turns: direct shell commands (`bashExecution`:
        // `!cmd` in the TUI, the RPC `bash` command) and extension-injected
        // context (`custom`; `hookMessage` before v3). Pi converts both to
        // user-role text before the next model request, which is also how
        // the Prime connector normalizes them.
        b"user" | b"bashExecution" | b"custom" | b"hookMessage" => Some("user"),
        b"assistant" => Some("assistant"),
        b"toolResult" => Some("tool"),
        // Context messages synthesized from summary entries.
        b"branchSummary" | b"compactionSummary" => Some("system"),
        _ => None,
    }
}

/// One tree entry of a pi-family session file (everything except the
/// `session` header, which is metadata only and not part of the tree).
struct WireEntry {
    value: Value,
    /// 1-based physical line in the source file: a stable source locator.
    line: usize,
    /// Position among all parsed records including the header; v1 compaction
    /// entries address their first kept entry by this index.
    file_index: usize,
    /// The entry's own id, when the file carries one (v2+).
    id: Option<String>,
    /// Resolved parent entry. v1 entries without ids are linked in file
    /// order, exactly as pi's v1→v2 migration links them.
    parent: Option<usize>,
}

impl WireEntry {
    fn entry_type(&self) -> &str {
        self.value.get("type").and_then(Value::as_str).unwrap_or("")
    }

    fn message_role(&self) -> Option<&str> {
        self.value
            .get("message")
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
    }

    fn is_system_message(&self) -> bool {
        self.entry_type() == "message" && self.message_role() == Some("system")
    }
}

/// Integrity of the reconstructed `id`/`parentId` tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TreeIntegrity {
    /// v2+ tree with every parent present.
    Ok,
    /// v1 linear log (no entry ids); file order is the only branch.
    Linear,
    /// At least one `parentId` names an entry absent from the file. Branches
    /// cannot be told apart, so the file falls back to file order.
    MissingParent,
    /// The `parentId` links loop; the file falls back to file order.
    Cycle,
}

impl TreeIntegrity {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Linear => "linear",
            Self::MissingParent => "missing_parent",
            Self::Cycle => "cycle",
        }
    }
}

/// Branch- and context-aware view over the entries of one session file.
///
/// Pi stores every branch of a conversation in one append-only file. This
/// crate indexes the whole archive (abandoned branches included, so archive
/// search never silently loses them), and annotates each emitted message with
/// whether it lies on the ACTIVE branch (pi's current leaf, which on load is
/// the last entry in the file, walked to its root) and whether it is part of
/// the ACTIVE MODEL CONTEXT (that branch after the latest compaction and the
/// latest `context_edit` for each target are applied — mirroring pi's
/// `buildContextEntries` / `buildSessionProjection`).
struct WireTree {
    on_active_branch: Vec<bool>,
    in_active_context: Vec<bool>,
    /// The newest compaction on the active branch: the only one whose
    /// summary is part of the model context.
    context_compaction: Option<usize>,
    /// `context_edit` effects on in-context targets: `"omitted"` or
    /// `"replaced"`.
    context_edits: HashMap<usize, &'static str>,
    /// Effective `(provider, model)` selection after each entry, inherited
    /// along its OWN ancestor chain only.
    model_state: Vec<(Option<String>, Option<String>)>,
    branch_leaf_count: usize,
    active_branch_len: usize,
    /// The active leaf entry and the producer state that selected it.
    active_leaf: Option<usize>,
    active_leaf_source: &'static str,
    integrity: TreeIntegrity,
}

impl WireTree {
    #[allow(clippy::too_many_lines)]
    fn build(
        entries: &mut [WireEntry],
        header_provider: Option<&String>,
        header_model: Option<&String>,
        header_leaf: Option<&str>,
        use_entry_leaf: bool,
        mut trace: Option<&mut import::Trace>,
    ) -> Self {
        let n = entries.len();
        if let Some(trace) = trace.as_deref_mut() {
            trace.tree(entries);
        }
        // v1 logs carry no ids: every entry is a tree node, linked in file
        // order (pi's v1→v2 migration). In v2+ files, id-less lines (e.g.
        // omp's standalone `title` records) are metadata, not tree nodes.
        let has_ids = entries.iter().any(|e| e.id.is_some());
        let is_node = |e: &WireEntry| !has_ids || e.id.is_some();
        let mut integrity = if has_ids {
            TreeIntegrity::Ok
        } else {
            TreeIntegrity::Linear
        };

        // Resolve parents. Last write wins for duplicated ids, matching pi's
        // `Map.set` index.
        let mut by_id: HashMap<String, usize> = HashMap::new();
        for (idx, entry) in entries.iter().enumerate() {
            if let Some(id) = &entry.id {
                by_id.insert(id.clone(), idx);
            }
        }
        if has_ids {
            for (idx, entry) in entries.iter_mut().enumerate() {
                if entry.id.is_none() {
                    continue;
                }
                let parent_id = entry.value.get("parentId").and_then(Value::as_str);
                entry.parent = parent_id.and_then(|parent_id| match by_id.get(parent_id) {
                    Some(&parent_idx) if parent_idx != idx => Some(parent_idx),
                    _ => {
                        integrity = TreeIntegrity::MissingParent;
                        if let Some(trace) = trace.as_deref_mut() {
                            trace.integrity.get_or_insert(entry.file_index);
                        }
                        None
                    }
                });
            }
            if integrity == TreeIntegrity::Ok
                && let Some(cycle) = parent_cycle(entries)
            {
                integrity = TreeIntegrity::Cycle;
                if let Some(trace) = trace.as_deref_mut() {
                    trace.integrity = Some(entries[cycle].file_index);
                }
            }
        }
        if integrity != TreeIntegrity::Ok {
            // Linear log, or a broken tree whose branches cannot be told
            // apart: file order is the only defensible branch (the same
            // fallback the Prime connector uses). A broken tree is reported
            // through `tree.integrity` instead of emitting an apparently
            // complete orphan suffix.
            let mut previous = None;
            for (idx, entry) in entries.iter_mut().enumerate() {
                if is_node(entry) {
                    entry.parent = previous;
                    previous = Some(idx);
                } else {
                    entry.parent = None;
                }
            }
        }

        // pi_agent_rust can select the leaf in its header. OMP can preserve
        // the selected leaf on a late entry written to a different branch.
        // Otherwise Pi's leaf on load is the last tree entry in file order.
        let mut on_active_branch = vec![false; n];
        let mut path = Vec::new();
        // pi_agent_rust persists an empty leafId when navigation resets to the
        // root. The archive still exists, but no entry is in the active path.
        let explicit_root = header_leaf == Some("");
        let explicit_leaf = header_leaf
            .filter(|_| integrity == TreeIntegrity::Ok)
            .and_then(|leaf| by_id.get(leaf).copied());
        let (leaf, active_leaf_source) = if explicit_root {
            (None, "header_root")
        } else if let Some(leaf) = explicit_leaf {
            (Some(leaf), "header_leaf_id")
        } else if use_entry_leaf && integrity == TreeIntegrity::Ok {
            omp_active_leaf(entries, &by_id)
        } else {
            (entries.iter().rposition(is_node), "last_entry")
        };
        if let Some(trace) = trace.as_deref_mut() {
            trace.leaf = leaf.map(|index| entries[index].file_index);
            // OMP's last native entry selects the restored leaf, including
            // explicit-root and invalid-pointer fallback selections. The
            // selected leaf alone does not identify that decision's source.
            trace.selection = match active_leaf_source {
                "entry_root" | "entry_active_leaf_id" | "last_self_selected_entry" => entries
                    .iter()
                    .rfind(|entry| entry.id.is_some())
                    .map(|entry| entry.file_index),
                _ => None,
            };
        }
        let mut cursor = leaf;
        while let Some(idx) = cursor {
            if on_active_branch[idx] {
                break;
            }
            on_active_branch[idx] = true;
            path.push(idx);
            cursor = entries[idx].parent;
        }
        path.reverse();

        let mut has_child = vec![false; n];
        for entry in entries.iter() {
            if let Some(parent) = entry.parent {
                has_child[parent] = true;
            }
        }
        let branch_leaf_count = entries
            .iter()
            .zip(&has_child)
            .filter(|(entry, has_child)| is_node(entry) && !**has_child)
            .count();

        // Active context: the latest compaction on the path replaces the
        // entries before its first kept entry (system messages in the kept
        // range fold into the compaction checkpoint).
        let mut in_active_context = vec![false; n];
        let context_compaction = path
            .iter()
            .rposition(|&idx| entries[idx].entry_type() == "compaction");
        match context_compaction {
            None => {
                for &idx in &path {
                    in_active_context[idx] = true;
                }
            }
            Some(pos) => {
                let compaction = &entries[path[pos]];
                let first_kept_id = compaction
                    .value
                    .get("firstKeptEntryId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                // v1 compactions address the first kept record by its index
                // among all file records (header included).
                let first_kept_index = compaction
                    .value
                    .get("firstKeptEntryIndex")
                    .and_then(Value::as_u64)
                    .and_then(|i| usize::try_from(i).ok());
                in_active_context[path[pos]] = true;
                let mut found = false;
                for &idx in &path[..pos] {
                    let entry = &entries[idx];
                    if (first_kept_id.is_some() && entry.id == first_kept_id)
                        || (first_kept_id.is_none() && Some(entry.file_index) == first_kept_index)
                    {
                        found = true;
                    }
                    if found && !entry.is_system_message() {
                        in_active_context[idx] = true;
                    }
                }
                for &idx in &path[pos + 1..] {
                    in_active_context[idx] = true;
                }
            }
        }
        let context_compaction = context_compaction.map(|pos| path[pos]);

        // Context edits among the context entries; the latest edit per
        // target wins. Edits change model context only, never raw history.
        let mut latest_edit: HashMap<usize, bool> = HashMap::new();
        for &idx in &path {
            let entry = &entries[idx];
            if !in_active_context[idx] || entry.entry_type() != "context_edit" {
                continue;
            }
            let Some(target) = entry
                .value
                .get("targetId")
                .and_then(Value::as_str)
                .and_then(|t| by_id.get(t).copied())
            else {
                continue;
            };
            let omitted = entry.value.get("replacement").is_none_or(Value::is_null);
            latest_edit.insert(target, omitted);
            if let Some(trace) = trace.as_deref_mut() {
                trace.edits.insert(target, entry.file_index);
            }
        }
        let mut context_edits = HashMap::new();
        for (target, omitted) in latest_edit {
            if !in_active_context[target] {
                if let Some(trace) = trace.as_deref_mut() {
                    trace.edits.remove(&target);
                }
                continue;
            }
            if omitted {
                in_active_context[target] = false;
                context_edits.insert(target, "omitted");
            } else {
                context_edits.insert(target, "replaced");
            }
        }

        let model_state = resolve_model_states(entries, header_provider, header_model, trace);

        Self {
            on_active_branch,
            in_active_context,
            context_compaction,
            context_edits,
            model_state,
            branch_leaf_count,
            active_branch_len: path.len(),
            active_leaf: leaf,
            active_leaf_source,
            integrity,
        }
    }
}

/// OMP's `resolveSessionLeafId` restores the selection captured by a late
/// entry. A missing target falls back to the newest entry that selected itself,
/// not another late usage marker. Invalid pointer types use the same fallback.
fn omp_active_leaf(
    entries: &[WireEntry],
    by_id: &HashMap<String, usize>,
) -> (Option<usize>, &'static str) {
    let Some(last) = entries.iter().rposition(|entry| entry.id.is_some()) else {
        return (None, "last_entry");
    };
    match entries[last].value.get("activeLeafId") {
        None => return (Some(last), "last_entry"),
        Some(Value::Null) => return (None, "entry_root"),
        Some(Value::String(id)) => {
            if let Some(&leaf) = by_id.get(id) {
                return (Some(leaf), "entry_active_leaf_id");
            }
        }
        Some(_) => {}
    }
    let leaf = entries.iter().rposition(|entry| {
        let Some(id) = entry.id.as_deref() else {
            return false;
        };
        match entry.value.get("activeLeafId") {
            None => true,
            Some(Value::String(selected)) => selected == id,
            Some(_) => false,
        }
    });
    (leaf, "last_self_selected_entry")
}

/// A witness entry when following `parent` links loops.
fn parent_cycle(entries: &[WireEntry]) -> Option<usize> {
    // 0 = unvisited, 1 = on the current walk, 2 = known to reach a root.
    let mut state = vec![0_u8; entries.len()];
    for start in 0..entries.len() {
        let mut walk = Vec::new();
        let mut cursor = Some(start);
        while let Some(idx) = cursor {
            match state[idx] {
                1 => return Some(idx),
                2 => break,
                _ => {}
            }
            state[idx] = 1;
            walk.push(idx);
            cursor = entries[idx].parent;
        }
        for idx in walk {
            state[idx] = 2;
        }
    }
    None
}

/// Effective `(provider, model)` selection after each entry.
///
/// Each entry inherits the selection of its PARENT, never of whatever entry
/// happens to precede it in the file: a sibling branch's `model_change` must
/// not leak into another branch's attribution. `model_change` updates each
/// field it carries (pi-mono writes `provider` + `modelId`; omp writes a bare
/// `model`) and leaves the other one inherited.
fn resolve_model_states(
    entries: &[WireEntry],
    header_provider: Option<&String>,
    header_model: Option<&String>,
    mut trace: Option<&mut import::Trace>,
) -> Vec<(Option<String>, Option<String>)> {
    let root_state = (header_provider.cloned(), header_model.cloned());
    let root_sources = trace
        .as_ref()
        .map(|trace| trace.root_models(header_provider.is_some(), header_model.is_some()));
    let mut states: Vec<Option<(Option<String>, Option<String>)>> = vec![None; entries.len()];
    for start in 0..entries.len() {
        if states[start].is_some() {
            continue;
        }
        // Collect the unresolved ancestor chain, stopping at a resolved
        // ancestor, a root, or a cycle.
        let mut chain = Vec::new();
        let mut on_chain = HashSet::new();
        let mut cursor = Some(start);
        let mut base = root_state.clone();
        let mut sources = root_sources;
        while let Some(idx) = cursor {
            if let Some(state) = &states[idx] {
                base = state.clone();
                if let Some(trace) = trace.as_ref() {
                    sources = Some(trace.models[idx]);
                }
                break;
            }
            if !on_chain.insert(idx) {
                break;
            }
            chain.push(idx);
            cursor = entries[idx].parent;
        }
        for &idx in chain.iter().rev() {
            let value = &entries[idx].value;
            if entries[idx].entry_type() == "model_change" {
                if let Some(provider) = value.get("provider").and_then(Value::as_str) {
                    base.0 = Some(provider.to_string());
                    if let Some(sources) = sources.as_mut() {
                        sources.provider = Some(entries[idx].file_index);
                    }
                }
                if let Some(model) = value
                    .get("modelId")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("model").and_then(Value::as_str))
                {
                    base.1 = Some(model.to_string());
                    if let Some(sources) = sources.as_mut() {
                        sources.model = Some(entries[idx].file_index);
                    }
                }
            }
            states[idx] = Some(base.clone());
            if let Some(trace) = trace.as_deref_mut() {
                trace.models[idx] = sources.unwrap_or_default();
            }
        }
    }
    states
        .into_iter()
        .map(|state| state.unwrap_or_else(|| root_state.clone()))
        .collect()
}

/// Extract structured tool invocations from an assistant content array.
fn tool_invocations(content: Option<&Value>) -> Vec<crate::types::NormalizedInvocation> {
    let mut invocations: Vec<_> = content
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("toolCall"))
                .map(|item| crate::types::NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_string(),
                    raw_name: None,
                    call_id: item.get("id").and_then(Value::as_str).map(String::from),
                    arguments: item.get("arguments").cloned(),
                })
                .collect()
        })
        .unwrap_or_default();
    unwrap_skill_invocations(&mut invocations);
    invocations
}

/// Valid zero counters are meaningful recorded usage as well.
pub(super) fn has_pi_usage(usage: Option<&Value>) -> bool {
    ["input", "output", "cacheRead", "cacheWrite"]
        .iter()
        .any(|key| {
            usage
                .and_then(|value| value.get(*key))
                .and_then(Value::as_i64)
                .is_some_and(|count| count >= 0)
        })
}

/// Both producers journal separately billed calls outside model context:
/// Pi uses `usage` / `kind`, while OMP uses `model_usage` / `purpose`.
/// Share admission with tree reconstruction so a malformed OMP billing row
/// cannot redirect the active branch or introduce a spurious missing parent.
pub(in crate::connectors) fn standalone_usage_attribution(
    value: &Value,
) -> Option<(&str, &str, &str)> {
    let kind_field = match value.get("type")?.as_str()? {
        "usage" => "kind",
        "model_usage" => "purpose",
        _ => return None,
    };
    let nonempty = |key: &str| {
        value
            .get(key)?
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let kind = nonempty(kind_field)?;
    let provider = nonempty("provider")?;
    let model = nonempty("model")?;
    has_pi_usage(value.get("usage")).then_some((kind, provider, model))
}

/// What one tree entry contributes as a normalized message, before
/// provenance is attached.
struct EmittedEntry {
    role: String,
    /// The pi role (or entry kind) it was derived from.
    source_role: String,
    content: String,
    author: Option<String>,
    invocations: Vec<crate::types::NormalizedInvocation>,
    created_at: Option<i64>,
    /// Kind-specific provenance merged into `extra.cass`.
    provenance: serde_json::Map<String, Value>,
}

/// Map one tree entry to its normalized message, preserving reported API usage
/// even when the entry has no searchable text. Branch-local model attribution
/// is applied after reconstructing the tree, including forward parent links.
#[allow(clippy::too_many_lines)]
fn emit_entry(entry: &WireEntry) -> Option<EmittedEntry> {
    let value = &entry.value;
    let entry_ts = value.get("timestamp").and_then(super::parse_timestamp);
    let mut provenance = serde_json::Map::new();
    match entry.entry_type() {
        "message" => {
            let msg = value.get("message")?;
            let raw_role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
            if raw_role == "system" {
                // Prompt sections and tool declarations, not conversation.
                return None;
            }
            let created_at =
                entry_ts.or_else(|| msg.get("timestamp").and_then(super::parse_timestamp));
            let role = normalized_role(raw_role).unwrap_or(raw_role).to_string();
            let content = match raw_role {
                "bashExecution" => {
                    let command = msg.get("command").and_then(Value::as_str).unwrap_or("");
                    let output = msg.get("output").and_then(Value::as_str).unwrap_or("");
                    for key in ["exitCode", "cancelled", "truncated", "excludeFromContext"] {
                        if let Some(v) = msg.get(key) {
                            provenance.insert(key.to_string(), v.clone());
                        }
                    }
                    if command.trim().is_empty() && output.trim().is_empty() {
                        String::new()
                    } else {
                        format!("$ {command}\n{output}")
                    }
                }
                "branchSummary" | "compactionSummary" => {
                    let summary = msg.get("summary").and_then(Value::as_str).unwrap_or("");
                    let label = if raw_role == "branchSummary" {
                        "branch summary"
                    } else {
                        "compaction"
                    };
                    if summary.trim().is_empty() {
                        String::new()
                    } else {
                        format!("[{label}] {summary}")
                    }
                }
                "custom" | "hookMessage" => {
                    for (key, out) in [("customType", "custom_type"), ("display", "display")] {
                        if let Some(v) = msg.get(key) {
                            provenance.insert(out.to_string(), v.clone());
                        }
                    }
                    msg.get("content")
                        .map(flatten_message_content)
                        .unwrap_or_default()
                }
                _ => msg
                    .get("content")
                    .map(flatten_message_content)
                    .unwrap_or_default(),
            };
            if content.trim().is_empty() {
                if raw_role != "assistant" || !has_pi_usage(msg.get("usage")) {
                    return None;
                }
                provenance.insert("usage_only".into(), Value::Bool(true));
            }
            attachments::annotate(msg.get("content"), &mut provenance);
            // Record an explicit model now; resolve inherited selections only
            // after the complete branch tree is available.
            let author = (role == "assistant")
                .then(|| msg.get("model").and_then(Value::as_str).map(String::from));
            let invocations = if role == "assistant" {
                tool_invocations(msg.get("content"))
            } else {
                Vec::new()
            };
            Some(EmittedEntry {
                role,
                source_role: raw_role.to_string(),
                content,
                author: author.flatten(),
                invocations,
                created_at,
                provenance,
            })
        }
        "usage" | "model_usage" => {
            // Pi's appendUsage and OMP's appendModelUsage carry independent
            // charges, including the usage of discarded OMP assistant turns.
            // Keep auxiliary completion/judgment details in the raw extra.
            let (kind, provider, model) = standalone_usage_attribution(value)?;
            provenance.insert("usage_only".into(), Value::Bool(true));
            provenance.insert("usage_kind".into(), Value::from(kind));
            provenance.insert("provider".into(), Value::from(provider));
            provenance.insert("model".into(), Value::from(model));
            Some(EmittedEntry {
                role: "system".into(),
                source_role: entry.entry_type().into(),
                content: String::new(),
                author: None,
                invocations: Vec::new(),
                created_at: entry_ts,
                provenance,
            })
        }
        "custom_message" => {
            let content = value
                .get("content")
                .map(flatten_message_content)
                .unwrap_or_default();
            if content.trim().is_empty() {
                return None;
            }
            attachments::annotate(value.get("content"), &mut provenance);
            for (key, out) in [("customType", "custom_type"), ("display", "display")] {
                if let Some(v) = value.get(key) {
                    provenance.insert(out.to_string(), v.clone());
                }
            }
            Some(EmittedEntry {
                role: "user".to_string(),
                source_role: "custom".to_string(),
                content,
                author: None,
                invocations: Vec::new(),
                created_at: entry_ts,
                provenance,
            })
        }
        "compaction" => {
            let summary = value.get("summary").and_then(Value::as_str).unwrap_or("");
            if summary.trim().is_empty() {
                return None;
            }
            for (key, out) in [
                ("firstKeptEntryId", "first_kept_entry_id"),
                ("tokensBefore", "tokens_before"),
                ("fromHook", "from_hook"),
            ] {
                if let Some(v) = value.get(key) {
                    provenance.insert(out.to_string(), v.clone());
                }
            }
            // The checkpoint replays the full system prompt and tool
            // declarations at the compaction boundary: context-boundary
            // metadata, never conversation text. Keep only the fact that it
            // exists so the raw extra cannot smuggle it into an index.
            if value.get("systemMessage").is_some() {
                provenance.insert("system_checkpoint".to_string(), Value::Bool(true));
            }
            Some(EmittedEntry {
                role: "system".to_string(),
                source_role: "compaction".to_string(),
                content: format!("[compaction] {summary}"),
                author: None,
                invocations: Vec::new(),
                created_at: entry_ts,
                provenance,
            })
        }
        "branch_summary" => {
            let summary = value.get("summary").and_then(Value::as_str).unwrap_or("");
            if summary.trim().is_empty() {
                return None;
            }
            for (key, out) in [("fromId", "from_id"), ("fromHook", "from_hook")] {
                if let Some(v) = value.get(key) {
                    provenance.insert(out.to_string(), v.clone());
                }
            }
            Some(EmittedEntry {
                role: "system".to_string(),
                source_role: "branch_summary".to_string(),
                content: format!("[branch summary] {summary}"),
                author: None,
                invocations: Vec::new(),
                created_at: entry_ts,
                provenance,
            })
        }
        _ => None,
    }
}

/// Parse one pi-family session JSONL file into a normalized conversation.
///
/// Returns `None` for unreadable files (logged at debug with `agent_slug`
/// context) and for files that yield zero usable messages — mirroring the
/// skip semantics of the original per-connector scan loops.
///
/// `sessions_dir` is used to derive the conversation's external id as a path
/// relative to the sessions directory (falling back to the file stem).
///
/// # Archive semantics
///
/// Every branch stored in the file is emitted, in file order, so abandoned
/// branches stay searchable. Each message's `extra.cass` records where it
/// came from and how it relates to the live conversation:
///
/// - `entry_kind` (`message`, `compaction`, `branch_summary`,
///   `custom_message`) and `source_role` (the pi role, e.g. `bashExecution`,
///   `custom`, `toolResult`), so summaries and injected context are never
///   mistaken for original turns;
/// - `entry_id` / `parent_id` / `source_line`: the tree link and a source
///   locator;
/// - `on_active_branch`: on the path from pi's current leaf to its root;
/// - `in_active_context`: part of the model context pi would rebuild (latest
///   compaction and `context_edit`s applied); `context_edit` says whether an
///   edit `omitted` or `replaced` the message for the model;
/// - `model` / `provider`: the selection inherited along the entry's own
///   branch.
///
/// Standalone `usage` / `model_usage` entries become empty-content system
/// messages, retaining their kind / purpose in `extra.cass.usage_kind` and their
/// reported counters in `extra.usage`. Empty assistant messages with valid usage also
/// remain available to token extraction. Both carry `extra.cass.usage_only`,
/// and standalone operations have `in_active_context = false`.
///
/// System messages (prompt sections and tool declarations) and compaction
/// system checkpoints are never indexed as conversation text.
#[must_use]
pub fn parse_session_file(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
) -> Option<NormalizedConversation> {
    try_parse_session_file(path, sessions_dir, agent_slug).unwrap_or_else(|error| {
        tracing::debug!(path = %path.display(), %error, "{agent_slug}: skipping unreadable session");
        None
    })
}

/// Checked parser used by scans so an unreadable selected source cannot be
/// mistaken for a successful, empty ingestion. The public compatibility
/// parser above retains its established optional-result API.
pub(crate) fn try_parse_session_file(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    parse_session_file_with_tick(path, sessions_dir, agent_slug, None)
}

fn parse_session_file_with_tick(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
    progress_tick: Option<&super::scan::ScanProgressTick>,
) -> Result<Option<NormalizedConversation>> {
    let source_path = path.to_path_buf();

    // Use the parent directory name + filename as external_id
    // e.g., "--Users-foo-project--/2024-01-15T10-30-00_uuid.jsonl"
    let external_id = source_path
        .strip_prefix(sessions_dir)
        .ok()
        .and_then(|rel| rel.to_str().map(String::from))
        .or_else(|| {
            source_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(String::from)
        });

    // Bound the read to this opened snapshot, not to the lifetime length of
    // an append-only session. Individual records still have a hard limit.
    // BudgetReader probes EOF so concurrent growth cannot produce a successful
    // truncated conversation or an endless scan of a live producer.
    let file = std::fs::File::open(&source_path)
        .with_context(|| format!("open {agent_slug} session {}", source_path.display()))?;
    let length = file
        .metadata()
        .with_context(|| format!("stat {agent_slug} session {}", source_path.display()))?
        .len();
    let reader = BufReader::new(BudgetReader::new(file, length));
    parse_session_reader(
        reader,
        source_path,
        external_id,
        agent_slug,
        compact_session_extras(length),
        progress_tick,
    )
}

#[cfg(test)]
fn parse_session_file_reader(
    reader: impl BufRead,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
) -> Option<NormalizedConversation> {
    try_parse_session_file_reader(reader, source_path, external_id, agent_slug)
        .ok()
        .flatten()
}

#[cfg(test)]
fn try_parse_session_file_reader(
    reader: impl BufRead,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    parse_session_reader(reader, source_path, external_id, agent_slug, false, None)
}

fn parse_session_reader(
    reader: impl BufRead,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
    compact_extra: bool,
    progress_tick: Option<&super::scan::ScanProgressTick>,
) -> Result<Option<NormalizedConversation>> {
    let mut bytes_since_tick = 0_usize;
    let batches = JsonlLines::new(reader).map(|line| {
        line.map(|line| {
            bytes_since_tick = bytes_since_tick.saturating_add(line.len());
            if bytes_since_tick >= 4 * 1024 * 1024 {
                if let Some(tick) = progress_tick {
                    tick();
                }
                bytes_since_tick = 0;
            }
            parse_jsonl_line(&line)
        })
    });
    parse_session_batches_with_options(batches, source_path, external_id, agent_slug, compact_extra)
}

/// Parse pi-family session records — one JSON document per item, in storage
/// order (a JSONL file's lines, or a SQLite session's header row followed by
/// its entry rows by `seq`). `extra.cass.source_line` is the 1-based position
/// of the record in that sequence.
#[cfg(feature = "pi-sqlite")]
pub(crate) fn try_parse_session_records<S: AsRef<str>>(
    records: impl IntoIterator<Item = std::io::Result<S>>,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    let batches = records
        .into_iter()
        .map(|line| line.map(|line| parse_jsonl_line(line.as_ref())));
    parse_session_batches(batches, source_path, external_id, agent_slug)
}

/// A transaction may contain several entries at the same physical source line.
#[cfg(feature = "pi-sqlite")]
pub(super) fn parse_session_batches<B: IntoIterator<Item = Value>>(
    batches: impl IntoIterator<Item = std::io::Result<B>>,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    parse_session_batches_with_options(batches, source_path, external_id, agent_slug, false)
}

pub(super) fn parse_session_batches_with_options<B: IntoIterator<Item = Value>>(
    batches: impl IntoIterator<Item = std::io::Result<B>>,
    source_path: PathBuf,
    external_id: Option<String>,
    agent_slug: &str,
    compact_extra: bool,
) -> Result<Option<NormalizedConversation>> {
    let mut session = Session::new(agent_slug, compact_extra, None);
    let mut ordinal = 0_usize;
    for (line_idx, batch) in batches.into_iter().enumerate() {
        for value in
            batch.with_context(|| format!("read {agent_slug} session {}", source_path.display()))?
        {
            session.push(import::LocatedRecord {
                value,
                line: line_idx + 1,
                ordinal,
            });
            ordinal += 1;
        }
    }
    let output = session.finish(source_path, external_id)?;
    Ok((!output.conversation.messages.is_empty()).then_some(output.conversation))
}

/// One shared collector/projector for ordinary scans and located imports.
/// Scanners do not allocate or reconstruct supporting-source provenance.
struct Session<'a> {
    agent_slug: &'a str,
    compact_extra: bool,
    entries: Vec<WireEntry>,
    projections: Vec<Option<EmittedEntry>>,
    session_id: Option<String>,
    session_cwd: Option<PathBuf>,
    session_version: Option<Value>,
    parent_session: Option<String>,
    header_ts: Option<i64>,
    provider: Option<String>,
    model_id: Option<String>,
    header_title: Option<String>,
    title_entry: Option<String>,
    session_name: Option<String>,
    labels: HashMap<String, String>,
    header_leaf: Option<String>,
    trace: Option<import::Trace>,
}

impl<'a> Session<'a> {
    fn new(agent_slug: &'a str, compact_extra: bool, trace: Option<import::Trace>) -> Self {
        Self {
            agent_slug,
            compact_extra,
            entries: Vec::new(),
            projections: Vec::new(),
            session_id: None,
            session_cwd: None,
            session_version: None,
            parent_session: None,
            header_ts: None,
            provider: None,
            model_id: None,
            header_title: None,
            title_entry: None,
            session_name: None,
            labels: HashMap::new(),
            header_leaf: None,
            trace,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn push(&mut self, record: import::LocatedRecord) {
        if let Some(trace) = self.trace.as_mut() {
            trace.record(&record, self.agent_slug);
        }
        let val = record.value;
        match val.get("type").and_then(Value::as_str).unwrap_or("") {
            "session" => {
                // Session header: metadata only, not part of the tree.
                self.session_id = val.get("id").and_then(Value::as_str).map(String::from);
                self.session_cwd = val.get("cwd").and_then(Value::as_str).map(PathBuf::from);
                self.provider = val
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(String::from);
                self.model_id = val.get("modelId").and_then(Value::as_str).map(String::from);
                self.header_title = val
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|t| !t.is_empty());
                self.session_version = val.get("version").cloned();
                // Fork/clone ancestry. Keep the parent's file name (pi file
                // names embed the session UUID) rather than its absolute path.
                // pi_agent_rust names the active leaf explicitly.
                self.header_leaf = val
                    .get("leafId")
                    .and_then(Value::as_str)
                    .filter(|leaf| {
                        matches!(self.agent_slug, "pi_agent" | "bonsai") || !leaf.is_empty()
                    })
                    .map(String::from);
                self.parent_session = val
                    .get("parentSession")
                    .or_else(|| val.get("branchedFrom"))
                    .and_then(Value::as_str)
                    .filter(|p| !p.is_empty())
                    .map(|parent| {
                        Path::new(parent)
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or(parent)
                            .to_string()
                    });
                if let Some(ts_val) = val.get("timestamp") {
                    self.header_ts = super::parse_timestamp(ts_val);
                }
                return;
            }
            "title" => {
                // omp writes standalone title lines; prefer the most recent
                // non-empty one over the session-header title.
                if let Some(title) = val
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|t| !t.is_empty())
                {
                    self.title_entry = Some(title);
                }
            }
            "session_info" => {
                // User-defined display name (`/name`, `--name`); the latest
                // entry wins, as in pi's session selector.
                self.session_name = val
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string);
            }
            "label" => {
                if let Some(target) = val.get("targetId").and_then(Value::as_str) {
                    match val
                        .get("label")
                        .and_then(Value::as_str)
                        .filter(|l| !l.is_empty())
                    {
                        Some(label) => {
                            self.labels.insert(target.to_string(), label.to_string());
                        }
                        None => {
                            self.labels.remove(target);
                        }
                    }
                }
            }
            "model_usage" if standalone_usage_attribution(&val).is_none() => {
                // Unsupported/malformed billing rows have no transcript or
                // branch-state contribution. Do not let their ids, parents
                // or activeLeafId override an otherwise intact OMP history.
                return;
            }
            _ => {}
        }

        let mut entry = WireEntry {
            id: val.get("id").and_then(Value::as_str).map(String::from),
            value: val,
            line: record.line,
            file_index: record.ordinal,
            parent: None,
        };
        // Project one raw record at a time, before retaining the tree.
        // Large stores keep content and tool arguments exactly once;
        // media bytes and non-conversation checkpoints can be released
        // immediately. Parent/model resolution still uses the complete
        // tree, including forward references and abandoned branches.
        self.projections.push(emit_entry(&entry));
        if self.compact_extra {
            compact::entry(&mut entry.value);
        }
        self.entries.push(entry);
    }

    #[allow(clippy::too_many_lines)]
    fn finish(
        self,
        source_path: PathBuf,
        external_id: Option<String>,
    ) -> std::result::Result<import::Output, import::Limit> {
        let Self {
            agent_slug,
            compact_extra,
            mut entries,
            projections,
            session_id,
            session_cwd,
            session_version,
            parent_session,
            header_ts,
            provider,
            model_id,
            header_title,
            title_entry,
            session_name,
            labels,
            header_leaf,
            mut trace,
        } = self;
        let tree = WireTree::build(
            &mut entries,
            provider.as_ref(),
            model_id.as_ref(),
            header_leaf.as_deref(),
            agent_slug == "omp",
            trace.as_mut(),
        );

        let (session_cwd, workspace_binding) =
            session_state::workspace(session_cwd, &entries, agent_slug);
        let total_entry_count = entries.len();
        let active_leaf_id = tree.active_leaf.and_then(|leaf| entries[leaf].id.clone());

        let mut messages = Vec::new();
        let mut started_at = header_ts;
        let mut ended_at: Option<i64> = None;
        let mut system_message_count = 0_usize;
        let mut compaction_count = 0_usize;
        let mut off_branch_message_count = 0_usize;

        for (idx, (entry, projected)) in entries.into_iter().zip(projections).enumerate() {
            match entry.entry_type() {
                "compaction" => compaction_count += 1,
                "message" if entry.is_system_message() => system_message_count += 1,
                _ => {}
            }
            let Some(mut emitted) = projected else {
                continue;
            };
            if let Some(trace) = trace.as_mut() {
                trace.message(idx, &entry, &tree, emitted.role == "assistant")?;
            }
            if emitted.role == "assistant" && emitted.author.is_none() {
                emitted.author.clone_from(&tree.model_state[idx].1);
            }

            if let Some(ts) = emitted.created_at {
                started_at = Some(started_at.map_or(ts, |curr| curr.min(ts)));
                ended_at = Some(ended_at.map_or(ts, |curr| curr.max(ts)));
            }

            let on_active_branch = tree.on_active_branch[idx];
            if !on_active_branch {
                off_branch_message_count += 1;
            }
            // An older compaction retained inside the newest kept range is raw
            // history only. Shell runs marked `excludeFromContext` and failed or
            // aborted answers never reach a model request either (pi's
            // `convertToLlm` / pi-ai message transform drop them).
            let message = entry.value.get("message");
            let excluded_from_requests = message
                .and_then(|m| m.get("excludeFromContext"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || (emitted.role == "assistant"
                    && matches!(
                        message
                            .and_then(|m| m.get("stopReason"))
                            .and_then(Value::as_str),
                        Some("aborted" | "error" | "deferred")
                    ));
            let in_active_context = tree.in_active_context[idx]
                && !matches!(entry.entry_type(), "usage" | "model_usage")
                && !excluded_from_requests
                && (entry.entry_type() != "compaction" || tree.context_compaction == Some(idx));

            let mut cass = serde_json::Map::new();
            cass.insert("entry_kind".into(), Value::from(entry.entry_type()));
            cass.insert("source_role".into(), Value::from(emitted.source_role));
            if let Some(id) = &entry.id {
                cass.insert("entry_id".into(), Value::from(id.as_str()));
            }
            if let Some(parent_id) = entry.value.get("parentId").and_then(Value::as_str) {
                cass.insert("parent_id".into(), Value::from(parent_id));
            }
            cass.insert("source_line".into(), Value::from(entry.line));
            cass.insert("on_active_branch".into(), Value::Bool(on_active_branch));
            cass.insert("in_active_context".into(), Value::Bool(in_active_context));
            if let Some(edit) = tree.context_edits.get(&idx) {
                cass.insert("context_edit".into(), Value::from(*edit));
            }
            if let Some(label) = entry.id.as_ref().and_then(|id| labels.get(id)) {
                cass.insert("label".into(), Value::from(label.as_str()));
            }
            if emitted.role == "assistant" {
                if let Some(model) = &emitted.author {
                    cass.insert("model".into(), Value::from(model.as_str()));
                }
                let provider = entry
                    .value
                    .pointer("/message/provider")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| tree.model_state[idx].0.clone());
                if let Some(provider) = provider {
                    cass.insert("provider".into(), Value::from(provider));
                }
            }
            cass.extend(emitted.provenance);
            if compact_extra {
                cass.insert("compact_extra".into(), Value::Bool(true));
                cass.insert(
                    "tool_call_count".into(),
                    Value::from(emitted.invocations.len()),
                );
            }

            // Move each remaining record into the result instead of cloning the
            // whole raw tree into a second payload-sized allocation.
            let is_compaction = entry.entry_type() == "compaction";
            let mut extra = entry.value;
            if let Some(obj) = extra.as_object_mut() {
                if is_compaction {
                    obj.remove("systemMessage");
                }
                obj.insert("cass".to_string(), Value::Object(cass));
            }

            messages.push(NormalizedMessage {
                idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
                role: emitted.role,
                author: emitted.author,
                created_at: emitted.created_at,
                content: emitted.content,
                extra,
                invocations: emitted.invocations,
                snippets: Vec::new(),
            });
        }

        // Title precedence: the user-defined session name, then an explicit omp
        // `title` entry, then the session-header title, then the first ORIGINAL
        // user message (never injected context or a shell command), then any
        // message at all.
        let is_original_user = |m: &&NormalizedMessage| {
            m.role == "user"
                && m.extra.pointer("/cass/source_role").and_then(Value::as_str) == Some("user")
        };
        let title = session_name
            .or(title_entry)
            .or(header_title)
            .or_else(|| {
                messages
                    .iter()
                    .find(is_original_user)
                    .or_else(|| messages.iter().find(|m| m.role == "user"))
                    .map(|m| first_line_truncated(&m.content))
            })
            .or_else(|| {
                messages
                    .iter()
                    .find(|m| !m.content.trim().is_empty())
                    .map(|m| first_line_truncated(&m.content))
            });

        // The conversation-level selection is the ACTIVE branch's, i.e. the
        // state at pi's current leaf.
        let (active_provider, active_model) = tree
            .active_leaf
            .and_then(|leaf| tree.model_state.get(leaf).cloned())
            .unwrap_or((provider, model_id));

        let mut metadata = serde_json::json!({
            "source": agent_slug,
            "session_id": session_id,
            "provider": active_provider,
            "model_id": active_model,
            "tree": {
                "integrity": tree.integrity.as_str(),
                "total_entry_count": total_entry_count,
                "active_branch_entry_count": tree.active_branch_len,
                "branch_leaf_count": tree.branch_leaf_count,
                "off_branch_message_count": off_branch_message_count,
                "active_leaf_id": active_leaf_id,
                "active_leaf_source": tree.active_leaf_source,
                "active_context": "compaction_and_context_edit_aware",
            },
        });
        if let Some(meta) = metadata.as_object_mut() {
            if let Some(binding) = workspace_binding {
                meta.insert("workspace_binding".into(), binding);
            }
            if let Some(version) = session_version {
                meta.insert("session_version".into(), version);
            }
            if let Some(parent) = parent_session {
                meta.insert("parent_session".into(), Value::from(parent));
            }
            if compaction_count > 0 {
                meta.insert("compaction_count".into(), Value::from(compaction_count));
            }
            if system_message_count > 0 {
                meta.insert(
                    "system_message_count".into(),
                    Value::from(system_message_count),
                );
            }
        }

        Ok(import::Output {
            conversation: NormalizedConversation {
                agent_slug: agent_slug.to_string(),
                external_id,
                title,
                workspace: session_cwd,
                source_path,
                started_at,
                ended_at,
                metadata,
                messages,
            },
            integrity_source: trace.as_ref().and_then(|trace| trace.integrity),
            origins: trace.map(import::Trace::finish).unwrap_or_default(),
        })
    }
}

/// `pi_agent_rust` SQLite session files (`<timestamp>_<uuid>.sqlite`) under a
/// pi-family root, sorted. The always-present `session-index.sqlite`
/// metadata index has no `_` and is never returned.
#[must_use]
pub fn sqlite_session_files(root: &Path) -> Vec<PathBuf> {
    let sessions = sessions_dir(root);
    if !sessions.exists() {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = WalkDir::new(sessions)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .filter(|entry| {
            let name = entry.file_name().to_str().unwrap_or("");
            name.contains('_')
                && Path::new(name)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("sqlite"))
        })
        .map(walkdir::DirEntry::into_path)
        .collect();
    out.sort();
    out
}

/// A SQLite session that also has a same-stem JSONL file is read from the
/// JSONL (the established source) so the session is never indexed twice.
#[cfg(feature = "pi-sqlite")]
fn has_jsonl_twin(sqlite: &Path) -> bool {
    sqlite.with_extension("jsonl").is_file()
}

/// Read a `pi_agent_rust` SQLite session's records in storage order: the
/// single `pi_session_header` row, then every `pi_session_entries` row by
/// `seq`. The rows hold exactly the JSONL wire records (only image/media
/// blocks may be externalized to `pi_session_blobs`, and those carry no
/// searchable text), so they parse through the same branch-aware path.
///
/// The database is opened read-only inside one read transaction: a coherent
/// snapshot that includes a live WAL, with nothing recovered or written.
#[cfg(feature = "pi-sqlite")]
fn read_sqlite_records(path: &Path) -> Result<Option<Vec<String>>> {
    use super::sqlite_sync::{ConnectionExt, open_with_flags};
    use anyhow::bail;
    use frankensqlite::compat::{OpenFlags, RowExt};

    let conn = open_with_flags(
        path.to_string_lossy().as_ref(),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .with_context(|| format!("failed to open read-only: {}", path.display()))?;
    conn.execute("PRAGMA busy_timeout = 2000;")
        .with_context(|| "failed to set busy_timeout")?;
    for pragma in ["PRAGMA query_only = ON;", "PRAGMA trusted_schema = OFF;"] {
        if let Err(err) = conn.execute(pragma) {
            tracing::debug!("pi sqlite session: best-effort {pragma} failed: {err}");
        }
    }
    let objects: Vec<(String, String)> = conn.query_map_collect(
        "SELECT name, type FROM sqlite_master \
         WHERE name IN ('pi_session_header','pi_session_entries')",
        &[],
        |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
    )?;
    for required in ["pi_session_header", "pi_session_entries"] {
        if !objects
            .iter()
            .any(|(name, kind)| name == required && kind == "table")
        {
            tracing::debug!(path = %path.display(), "not a pi SQLite session: missing table {required}");
            return Ok(None);
        }
    }
    conn.read_transaction(|conn| -> Result<Vec<String>> {
        let headers: Vec<String> = conn.query_map_collect(
            "SELECT json FROM pi_session_header ORDER BY id LIMIT 2",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        if headers.len() != 1 {
            bail!(
                "pi SQLite session must have exactly one header row, found {}",
                headers.len()
            );
        }
        let mut records = headers;
        records.extend(conn.query_map_collect(
            "SELECT json FROM pi_session_entries ORDER BY seq",
            &[],
            |row| row.get_typed::<String>(0),
        )?);
        Ok(records)
    })
    .map(Some)
}

/// Parse one `pi_agent_rust` SQLite session into a normalized conversation.
///
/// Archive semantics match [`parse_session_file`]. The external id is the
/// sessions-relative path (`….sqlite`), and `metadata.storage = "sqlite"`.
#[cfg(feature = "pi-sqlite")]
#[must_use]
pub fn parse_sqlite_session(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
) -> Option<NormalizedConversation> {
    try_parse_sqlite_session(path, sessions_dir, agent_slug).unwrap_or_else(|error| {
        tracing::warn!(path = %path.display(), %error, "{agent_slug}: skipping unreadable pi SQLite session");
        None
    })
}

#[cfg(feature = "pi-sqlite")]
fn try_parse_sqlite_session(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    let Some(records) = read_sqlite_records(path)? else {
        // A readable foreign database is an intentional admission skip.
        return Ok(None);
    };
    let external_id = path
        .strip_prefix(sessions_dir)
        .ok()
        .and_then(|rel| rel.to_str().map(String::from))
        .or_else(|| path.file_name().and_then(|s| s.to_str()).map(String::from));
    let Some(mut conversation) = try_parse_session_records(
        records.iter().map(|s| Ok(s.as_str())),
        path.to_path_buf(),
        external_id,
        agent_slug,
    )?
    else {
        return Ok(None);
    };
    if let Some(meta) = conversation.metadata.as_object_mut() {
        meta.insert("storage".into(), Value::from("sqlite"));
    }
    Ok(Some(conversation))
}

fn first_line_truncated(content: &str) -> String {
    content
        .lines()
        .next()
        .unwrap_or(content)
        .chars()
        .take(100)
        .collect()
}

/// One pi-family source: the primary file, the sidecars whose fingerprints
/// also authorize a resume skip, and whether it is a SQLite session.
struct HomeSource {
    source: super::DiscoveredSourceFile,
    required_sidecars: Vec<super::DiscoveredSourceFile>,
    sqlite: bool,
}

impl HomeSource {
    fn check(&self, snapshot: Option<&SourceSnapshot>) -> Result<()> {
        if let Some(snapshot) = snapshot {
            return snapshot.check(&self.source.source_path);
        }
        // SQLite reads a transaction and never issues a completion receipt.
        // Keep its existing database/WAL freshness policy.
        if self.source.fs_metadata_changed()
            || self
                .required_sidecars
                .iter()
                .any(|part| part.fs_metadata_changed())
        {
            anyhow::bail!(std::io::Error::other(
                "session source changed during scan; retry required"
            ));
        }
        Ok(())
    }
}

/// Preserve one actionable error chain while healthy sibling sources keep
/// streaming. Callback errors are returned directly and never enter this list.
#[derive(Default)]
struct SourceReadFailures {
    first: Option<anyhow::Error>,
    count: usize,
}

impl SourceReadFailures {
    fn record(&mut self, path: &Path, error: anyhow::Error) {
        tracing::warn!(path = %path.display(), %error, "pi-family source could not be read");
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(error.context(format!("read source {}", path.display())));
        }
    }

    fn finish(self, agent_slug: &str) -> Result<()> {
        match self.first {
            Some(error) => Err(error.context(format!(
                "{agent_slug} scan could not read {} source(s)",
                self.count
            ))),
            None => Ok(()),
        }
    }
}

/// Every source under one pi-family root, in deterministic order, with
/// pre-parse identity: SQLite sessions (with `pi-sqlite`), then JSONL
/// sessions. Exclusions, cross-root path dedupe and `since_ts` apply exactly
/// as they do for scanning, so discovery and scans name the same sources.
fn home_sources(
    root: &super::ScanRoot,
    ctx: &super::ScanContext,
    agent_slug: &'static str,
    excluded_paths: &[PathBuf],
    seen_session_paths: &mut HashSet<PathBuf>,
) -> Vec<HomeSource> {
    use super::utils::source_file_modified_since;
    use super::{DiscoveredSourceFile, DiscoveredSourceRole};

    let home = &root.path;
    let mut out = Vec::new();
    // The mirror resolver has already checked ownership in the source host's
    // namespace. A local transport container name cannot overrule it.
    let known_owner = selected_store_owner(home);
    let owned = |path: &Path| {
        root.origin.is_remote()
            || known_owner
                .or_else(|| native_store_owner(path))
                .is_none_or(|owner| owner == agent_slug)
    };
    // A synced copy of a live SQLite database and its WAL is not one
    // consistent snapshot (the Shelley / pi_durable rule): remote SQLite
    // sessions are left to be indexed on their own host.
    #[cfg(feature = "pi-sqlite")]
    if !root.origin.is_remote() {
        for db in sqlite_session_files(home) {
            if !owned(&db) {
                continue;
            }
            // SQLite can consult the WAL/SHM implicitly, including sidecars
            // created after selection. Reject the whole excluded bundle.
            let Some(bundle) = super::sqlite_source::SqliteSource::new(
                agent_slug,
                root.clone(),
                db.clone(),
                excluded_paths,
            ) else {
                continue;
            };
            if super::pi_durable::is_bonsai_source(&db)
                || has_jsonl_twin(&db)
                || !seen_session_paths.insert(dedupe_path_key(&db))
                || !bundle.modified_since(ctx)
            {
                continue;
            }
            // Preserve the Pi discovery contract: only the existing WAL is
            // required for reconstruction; SHM is never a freshness clock.
            let required_sidecars = bundle
                .files()
                .skip(1)
                .filter(|source| source.required_for_reconstruction)
                .cloned()
                .collect();
            out.push(HomeSource {
                source: bundle.database,
                required_sidecars,
                sqlite: true,
            });
        }
    }
    for file in session_files(home) {
        // Match before deduplication and per-source metadata or pre-mirroring.
        if !owned(&file)
            || super::pi_durable::is_bonsai_source(&file)
            || path_is_excluded(&file, excluded_paths)
            || !seen_session_paths.insert(dedupe_path_key(&file))
            || !source_file_modified_since(&file, ctx.since_ts, &root.origin)
        {
            continue;
        }
        out.push(HomeSource {
            source: DiscoveredSourceFile::new(
                agent_slug,
                root,
                file,
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata(),
            required_sidecars: Vec::new(),
            sqlite: false,
        });
    }
    out
}

/// Discover deduplicated session sources across `roots`, filtered by
/// `since_ts`, attributed to `agent_slug`: JSONL session logs, plus (with
/// `pi-sqlite`) SQLite session databases and their required WAL sidecars.
///
/// Takes full [`super::ScanRoot`]s rather than bare paths so each discovered
/// source keeps its scan-root provenance (`origin`, `platform`) — remote
/// roots must not be downgraded to local during discovery.
///
/// Invalid exclusion settings fail closed: this compatibility helper logs the
/// error and discovers no sources. Use [`try_discover_sources`] to receive the
/// error, as the Pi-family [`super::Connector`] implementations do.
#[must_use]
pub fn discover_sources(
    roots: &[super::ScanRoot],
    ctx: &super::ScanContext,
    agent_slug: &'static str,
) -> Vec<super::DiscoveredSourceFile> {
    try_discover_sources(roots, ctx, agent_slug).unwrap_or_else(|error| {
        tracing::warn!(agent_slug, %error, "pi discovery blocked by invalid exclusion policy");
        Vec::new()
    })
}

/// Checked form of [`discover_sources`]; invalid exclusion settings are
/// reported before any source is discovered or opened.
pub fn try_discover_sources(
    roots: &[super::ScanRoot],
    ctx: &super::ScanContext,
    agent_slug: &'static str,
) -> Result<Vec<super::DiscoveredSourceFile>> {
    let excluded_paths = excluded_scan_paths_from_env()?;
    let mut seen_homes: HashSet<PathBuf> = HashSet::new();
    let mut seen_session_paths: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        if !seen_homes.insert(dedupe_path_key(&dedupe_home(&root.path))) {
            continue;
        }
        for found in home_sources(
            root,
            ctx,
            agent_slug,
            &excluded_paths,
            &mut seen_session_paths,
        ) {
            out.push(found.source);
            out.extend(found.required_sidecars);
        }
    }
    Ok(out)
}

/// Scan every deduplicated, time-filtered session file across `homes` into
/// normalized conversations attributed to `agent_slug`.
///
/// Empty or unsupported sources are skipped. Selected-source I/O failures
/// return an error, so a host cannot mistake an incomplete corpus for success.
pub fn scan_homes(
    homes: &[PathBuf],
    ctx: &super::ScanContext,
    agent_slug: &'static str,
) -> Result<Vec<NormalizedConversation>> {
    let tagged: Vec<(PathBuf, Option<String>)> =
        homes.iter().map(|home| (home.clone(), None)).collect();
    scan_homes_tagged(&tagged, ctx, agent_slug)
}

/// Like [`scan_homes`], but each home carries optional profile provenance.
///
/// Provenance covers Oh My Pi named profiles: when a home is tagged, every
/// conversation parsed from it gets `metadata.profile = "<name>"` so
/// downstream consumers can reconstruct `omp --profile <name> --resume <id>`
/// instead of losing the profile after normalization
/// (`franken_agent_detection#17`).
///
/// Dedup is first-wins across the whole list: a session file reachable
/// through two homes (symlinks, overlapping roots) keeps the provenance of
/// the first home that reached it, so callers should order roots
/// most-specific first.
pub fn scan_homes_tagged(
    homes: &[(PathBuf, Option<String>)],
    ctx: &super::ScanContext,
    agent_slug: &'static str,
) -> Result<Vec<NormalizedConversation>> {
    let roots: Vec<(super::ScanRoot, Option<String>)> = homes
        .iter()
        .map(|(home, profile)| (super::ScanRoot::local(home.clone()), profile.clone()))
        .collect();
    let mut convs = Vec::new();
    scan_roots_with_boundaries(
        &roots,
        ctx,
        agent_slug,
        &mut super::SourceScanHooks::default(),
        &mut |conversation| {
            convs.push(conversation);
            Ok(())
        },
    )?;
    Ok(convs)
}

/// Streaming pi-family scan with per-source lifecycle events (FAD#22).
///
/// Each JSONL session file is one source yielding at most one conversation. Source
/// identity (slug, scan root, origin, path, pre-parse size/mtime) is built
/// exactly as [`discover_sources`] builds it; `hooks.should_scan()` runs
/// before the source is opened, and `hooks.complete()` fires only after the
/// conversation was delivered and the source did not change while it was read.
///
/// With `pi-sqlite`, this is a conservative streaming fallback and the hooks
/// are not invoked: a database-only completion cannot cover a WAL that first
/// appears later, even if the database's size and mtime remain unchanged.
///
/// Roots carry optional Oh My Pi profile provenance (see
/// [`scan_homes_tagged`]); dedupe is first-wins across the whole list.
/// Source failures are deferred until healthy siblings have streamed; consumer
/// cancellation returns immediately. Changed sources require a retry and never
/// receive completion receipts.
pub fn scan_roots_with_boundaries(
    roots: &[(super::ScanRoot, Option<String>)],
    ctx: &super::ScanContext,
    agent_slug: &'static str,
    hooks: &mut super::SourceScanHooks<'_>,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    use super::SourceCompletion;

    let excluded_paths = excluded_scan_paths_from_env()?;
    #[cfg(feature = "pi-sqlite")]
    let hooks = {
        let _ = hooks;
        &mut super::SourceScanHooks::default()
    };
    // Symlink-aliased homes (e.g. `~/.omp/agent` -> `~/Library/...`) reach
    // the same session files twice. Canonicalizing every FILE would be far
    // too expensive for hot scans, so resolve each home ONCE and skip a
    // home whose canonical path was already processed; emitted paths keep
    // the raw (first-seen) form.
    let mut seen_homes: HashSet<PathBuf> = HashSet::new();
    let mut seen_session_paths: HashSet<PathBuf> = HashSet::new();
    let mut read_failures = SourceReadFailures::default();

    for (root, profile) in roots {
        let home = &root.path;
        let canonical_home = dedupe_home(home);
        if !seen_homes.insert(dedupe_path_key(&canonical_home)) {
            continue;
        }
        // File roots select one source, while its identity remains relative
        // to the containing directory just as in the previous watcher path.
        let sessions = if home.is_file() {
            home.parent().unwrap_or(home).to_path_buf()
        } else {
            sessions_dir(home)
        };
        let tag = |mut conversation: NormalizedConversation| {
            root.apply_workspace_rewrite(&mut conversation);
            if let Some(profile) = profile {
                if let Some(meta) = conversation.metadata.as_object_mut() {
                    meta.insert(
                        "profile".to_string(),
                        serde_json::Value::String(profile.clone()),
                    );
                }
            }
            conversation
        };

        let sources = home_sources(
            root,
            ctx,
            agent_slug,
            &excluded_paths,
            &mut seen_session_paths,
        );
        for found in sources {
            let path = &found.source.source_path;
            // Capture identity before host callbacks: transports can atomically
            // replace a transcript with different, equally long bytes and carry
            // forward its original mtime. A receipt for the old file cannot
            // certify its replacement.
            let snapshot = (!found.sqlite)
                .then(|| SourceSnapshot::capture(&found.source))
                .transpose();
            if !hooks.should_scan(&found.source) {
                continue;
            }
            ctx.tick();
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    read_failures.record(path, error);
                    continue;
                }
            };
            let check = || found.check(snapshot.as_ref());
            if !found.sqlite
                && let Err(error) = check()
            {
                read_failures.record(path, error);
                continue;
            }
            let parsed = if found.sqlite {
                parse_sqlite_source(path, &sessions, agent_slug)
            } else {
                parse_session_file_with_tick(
                    path,
                    &sessions,
                    agent_slug,
                    ctx.progress_tick.as_ref(),
                )
            };
            let conversation = match parsed {
                Ok(conversation) => conversation,
                Err(error) => {
                    read_failures.record(path, error);
                    continue;
                }
            };
            if let Err(error) = check() {
                read_failures.record(path, error);
                continue;
            }
            let Some(conversation) = conversation else {
                continue;
            };
            on_conversation(tag(conversation))?;
            if let Err(error) = check() {
                read_failures.record(path, error);
            } else {
                hooks.complete(&SourceCompletion {
                    source: found.source,
                    required_sidecars: found.required_sidecars,
                    conversations_emitted: 1,
                })?;
            }
        }
    }
    read_failures.finish(agent_slug)
}

#[cfg(feature = "pi-sqlite")]
fn parse_sqlite_source(
    path: &Path,
    sessions_dir: &Path,
    agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    try_parse_sqlite_session(path, sessions_dir, agent_slug)
}

#[cfg(not(feature = "pi-sqlite"))]
#[allow(clippy::unnecessary_wraps)] // Keep the enabled/disabled parser seam identical.
const fn parse_sqlite_source(
    _path: &Path,
    _sessions_dir: &Path,
    _agent_slug: &str,
) -> Result<Option<NormalizedConversation>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Cursor, Read};

    struct FailingAfterPrefixReader {
        prefix: Cursor<Vec<u8>>,
        kind: io::ErrorKind,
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
            Err(io::Error::new(self.kind, "simulated mid-stream I/O error"))
        }

        fn consume(&mut self, amt: usize) {
            self.prefix.consume(amt);
        }
    }

    #[test]
    fn pi_wire_jsonl_skips_corrupt_utf8_line_and_discards_on_io_error() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF{\"type\":\"session\",\"id\":\"pi-utf8\",\"timestamp\":\"2026-01-10T10:00:00Z\",\"cwd\":\"/work/pi\"}\n");
        bytes.extend_from_slice(b"{\"type\":\"message\",\"id\":\"m1\",\"parentId\":null,\"timestamp\":\"2026-01-10T10:00:01Z\",\"message\":{\"role\":\"user\",\"content\":\"first valid turn\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"message\",\"content\":\"\xFFcorrupt utf8\"}\n");
        bytes.extend_from_slice(b"{\"type\":\"message\",\"id\":\"m2\",\"parentId\":\"m1\",\"timestamp\":\"2026-01-10T10:00:02Z\",\"message\":{\"role\":\"assistant\",\"content\":\"second valid turn\"}}\n");

        let conv = parse_session_file_reader(
            Cursor::new(bytes.clone()),
            PathBuf::from("/tmp/pi-utf8.jsonl"),
            Some("pi-utf8".to_string()),
            "pi_agent",
        )
        .expect("corrupt UTF-8 line should be skipped without dropping valid turns");
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "first valid turn");
        assert_eq!(conv.messages[1].content, "second valid turn");

        let failing = FailingAfterPrefixReader {
            prefix: Cursor::new(bytes),
            kind: io::ErrorKind::Other,
        };
        assert!(
            parse_session_file_reader(
                failing,
                PathBuf::from("/tmp/pi-utf8.jsonl"),
                Some("pi-utf8".to_string()),
                "pi_agent",
            )
            .is_none(),
            "mid-stream I/O error must discard partial pi_wire session"
        );
    }

    #[test]
    fn checked_jsonl_parser_preserves_mid_read_failures_after_valid_records() {
        let prefix = concat!(
            "{\"type\":\"session\",\"id\":\"test\",\"cwd\":\"/work\"}\n",
            "{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,",
            "\"message\":{\"role\":\"user\",\"content\":\"valid prefix\"}}\n",
        );
        assert!(
            try_parse_session_file_reader(
                Cursor::new(prefix.as_bytes()),
                PathBuf::from("test_session.jsonl"),
                Some("test".into()),
                "pi_agent",
            )
            .unwrap()
            .is_some()
        );
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::Interrupted,
        ] {
            let error = try_parse_session_file_reader(
                FailingAfterPrefixReader {
                    prefix: Cursor::new(prefix.as_bytes().to_vec()),
                    kind,
                },
                PathBuf::from("test_session.jsonl"),
                Some("test".into()),
                "pi_agent",
            )
            .unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert!(format!("{error:#}").contains("test_session.jsonl"));
            assert!(format!("{error:#}").contains("simulated mid-stream I/O error"));
        }
    }

    #[test]
    #[cfg(feature = "pi-sqlite")]
    fn native_sqlite_failures_preserve_healthy_streaming_and_skip_foreign_databases() {
        use super::super::sqlite_sync::Connection;
        use super::super::{ScanContext, ScanRoot, SourceScanHooks};

        let directory = tempfile::tempdir().unwrap();
        let native = directory.path().join("a_native.sqlite");
        let foreign = directory.path().join("b_foreign.sqlite");
        let healthy = directory.path().join("c_healthy.jsonl");
        {
            let conn = Connection::open(native.to_str().unwrap()).unwrap();
            conn.execute_batch(
                "CREATE TABLE pi_session_header (id TEXT PRIMARY KEY, json TEXT NOT NULL);
                 CREATE TABLE pi_session_entries (seq INTEGER PRIMARY KEY, json TEXT NOT NULL);",
            )
            .unwrap();
            // This is recognizably Pi but lacks its required header row.
        }
        {
            let conn = Connection::open(foreign.to_str().unwrap()).unwrap();
            conn.execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY);")
                .unwrap();
        }
        std::fs::write(
            &healthy,
            "{\"type\":\"message\",\"id\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"healthy prompt\"}}\n",
        )
        .unwrap();
        assert!(
            try_parse_sqlite_session(&foreign, directory.path(), "pi_agent")
                .unwrap()
                .is_none()
        );
        let root = ScanRoot::local(directory.path().to_path_buf());
        let context =
            ScanContext::with_roots(directory.path().join("state"), vec![root.clone()], None);
        let mut emitted = Vec::new();
        let error = scan_roots_with_boundaries(
            &[(root, None)],
            &context,
            "pi_agent",
            &mut SourceScanHooks::default(),
            &mut |conversation| {
                emitted.push(conversation.source_path);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(emitted, [healthy]);
        assert!(error.to_string().contains("1 source(s)"));
        assert!(format!("{error:#}").contains("exactly one header row"));
        assert!(format!("{error:#}").contains(native.to_str().unwrap()));
    }
}
