//! Connector for Kiro CLI coding-agent session logs (cass gh#415 / PR#385
//! reimplemented at the FAD boundary).
//!
//! # Storage layout (Kiro CLI — the primary, richest surface)
//!
//! Kiro CLI (`kiro-cli chat`) writes a flat session store at:
//!
//! - `~/.kiro/sessions/cli/<session_uuid>.jsonl` — append-only event log
//!   (the primary parse target). Each line is a record:
//!   `{"version": "v1", "kind": <RecordKind>, "data": { … }}`.
//! - `~/.kiro/sessions/cli/<session_uuid>.json` — session-state snapshot read
//!   as a metadata sidecar (`session_id`, `cwd`, `title`, `created_at`,
//!   `updated_at`, `session_state.model_info.model_id`).
//! - `<session_uuid>.lock` / `sess_<uuid>.history` — ignored (not logs).
//!
//! Since Kiro 2.3, `KIRO_HOME` replaces `~/.kiro`, including this v2 store.
//! See <https://kiro.dev/changelog/cli/2-3/> and
//! <https://kiro.dev/docs/cli/acp/>. V3/KAS histories additionally live under
//! `sessions/<workspace-bucket>/sess_<id>/`, with `messages.jsonl` and a
//! `session.json` metadata sidecar. Both generations are read without migration.
//!
//! Record `kind` → normalized role:
//! - `Prompt` → `user` (carries `data.meta.timestamp` as **epoch seconds**).
//! - `AssistantMessage` → `assistant` (no timestamp of its own).
//! - `ToolResults` → `tool` (no timestamp of its own).
//!
//! Content blocks (`data.content[]`, each `{kind, data}`):
//! - `text` → indexed text (`data` is the string, or `{…, "data": "…"}`).
//! - `thinking` → **excluded** from indexed content (assistant reasoning).
//! - `toolUse` → `[Tool: <name>]\n<input-json>` plus a `NormalizedInvocation`.
//! - `toolResult` → `[Tool output: <id>]\n<text>`.
//!
//! Unknown record kinds, malformed JSON and corrupt UTF-8 lines are skipped.
//! An underlying I/O error discards the incomplete session. Explicit roots
//! admit `kiro`/`.kiro` path components and native `sessions/cli` layouts, so
//! renamed profiles work without claiming lookalikes such as `/Users/kiroshi`.
//! V3 retains archived dialogue in physical order, including history before
//! compaction. Reasoning and bootstrap context are not indexed as user dialogue.

mod exports;
mod legacy;
#[cfg(feature = "kiro-sqlite")]
mod sqlite;
mod v3;

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::Result;
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::JsonlLines;
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceGroupHooks,
};
#[cfg(feature = "kiro-sqlite")]
use super::source_read::SourceSnapshot;
use super::source_read::{GroupSnapshot, SourceFailures};
use super::utils::{
    dedupe_path_key, excluded_scan_paths_from_env, path_is_excluded, read_capped_bytes,
    unwrap_skill_invocations,
};
use super::{Connector, file_modified_since, franken_detection_for_connector, parse_timestamp};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct KiroConnector;

impl Default for KiroConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl KiroConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// The configured v2 store, or `~/.kiro/sessions/cli` when unset.
    fn default_sessions_root() -> Option<PathBuf> {
        crate::kiro_home().map(|home| home.join("sessions/cli"))
    }

    /// Structural check: an exact `kiro` or `.kiro` path component is the
    /// stable signal. Substring matching would misclassify `/Users/kiroshi`.
    fn looks_like_kiro_storage(path: &Path) -> bool {
        path.components().any(|component| {
            component.as_os_str().to_str().is_some_and(|value| {
                value.eq_ignore_ascii_case("kiro") || value.eq_ignore_ascii_case(".kiro")
            })
        })
    }

    fn is_cli_sessions_dir(path: &Path) -> bool {
        path.file_name().is_some_and(|name| name == "cli")
            && path
                .parent()
                .is_some_and(|parent| parent.file_name().is_some_and(|name| name == "sessions"))
    }

    /// Resolve only the supplied scope, including renamed `KIRO_HOME` copies.
    /// Recognizable missing paths stay scoped instead of selecting live data.
    fn scoped_root(path: &Path) -> Option<PathBuf> {
        if Self::looks_like_kiro_storage(path)
            || Self::is_cli_sessions_dir(path)
            || (path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("jsonl")
                        || extension.eq_ignore_ascii_case("json")
                })
                && path.parent().is_some_and(Self::is_cli_sessions_dir))
        {
            return Some(path.to_path_buf());
        }
        for candidate in [path.join(".kiro/sessions/cli"), path.join("sessions/cli")] {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
        if path.file_name().is_some_and(|name| name == "sessions") {
            return Some(path.join("cli"));
        }
        None
    }

    fn selected_database_scope(path: &Path) -> bool {
        #[cfg(feature = "kiro-sqlite")]
        {
            sqlite::selected(path)
        }
        #[cfg(not(feature = "kiro-sqlite"))]
        {
            let _ = path;
            false
        }
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        if ctx.use_default_detection() {
            if exports::loose_path(&ctx.data_dir)
                || Self::selected_database_scope(&ctx.data_dir)
                    && Self::scoped_root(&ctx.data_dir).is_none()
            {
                return roots;
            }
            if let Some(root) = Self::scoped_root(&ctx.data_dir) {
                roots.push(ScanRoot::local(root));
            } else if v3::selected_scope(&ctx.data_dir) {
                // A selected V3-only profile/file owns the request even when
                // it has no legacy store. Do not import a different live home.
            } else if let Some(default_root) = Self::default_sessions_root() {
                roots.push(ScanRoot::local(default_root));
            }
        } else {
            for root in &ctx.scan_roots {
                if let Some(file) = root.mirrored_file_in_store(&[".kiro", "sessions", "cli"])
                    && file
                        .path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .is_some_and(|extension| {
                            extension.eq_ignore_ascii_case("jsonl")
                                || extension.eq_ignore_ascii_case("json")
                        })
                {
                    roots.push(file);
                    continue;
                }
                if let Some(mirrored) = root.mirrored_store(&[".kiro", "sessions", "cli"]) {
                    roots.push(root.with_path(mirrored));
                    continue;
                }
                if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                    continue;
                }
                if !exports::loose_path(&root.path)
                    && let Some(candidate) = Self::scoped_root(&root.path)
                {
                    roots.push(root.with_path(candidate));
                }
            }
        }
        // Compare resolved scope depth so a long directory alias cannot
        // outrank an exact source. Select ownership before freshness to keep
        // each source's origin and workspace mapping stable.
        roots.sort_by_cached_key(|root| {
            (
                std::cmp::Reverse(Self::source_identity(&root.path).components().count()),
                root.path.clone(),
            )
        });
        roots.dedup_by(|a, b| a.path == b.path);
        roots
    }

    /// A metadata event selects its transcript even after the sidecar is removed.
    fn metadata_event_transcript(path: &Path) -> Option<PathBuf> {
        (!path.is_dir()
            && path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json")))
        .then(|| path.with_extension("jsonl"))
    }

    fn selected_metadata(file: &Path, excluded_paths: &[PathBuf]) -> Option<PathBuf> {
        let sidecar = file.with_extension("json");
        (!path_is_excluded(&sidecar, excluded_paths) && sidecar.is_file()).then_some(sidecar)
    }

    fn source_identity(file: &Path) -> PathBuf {
        // Ancestor-directory aliases must share one owner as well as leaf
        // symlinks; retain original paths in the emitted source descriptors.
        fs::canonicalize(file).unwrap_or_else(|_| {
            // Deleted metadata events still resolve through their existing
            // parent, so aliases retain the same identity and scope depth.
            file.parent()
                .and_then(|parent| fs::canonicalize(parent).ok())
                .zip(file.file_name())
                .map_or_else(|| dedupe_path_key(file), |(parent, name)| parent.join(name))
        })
    }

    fn metadata_events(roots: &[ScanRoot], excluded_paths: &[PathBuf]) -> HashSet<PathBuf> {
        roots
            .iter()
            .filter(|root| !path_is_excluded(&root.path, excluded_paths))
            .filter_map(|root| Self::metadata_event_transcript(&root.path))
            .filter(|file| !path_is_excluded(file, excluded_paths))
            .map(|file| Self::source_identity(&file))
            .collect()
    }

    fn source_modified_since(
        file: &Path,
        sidecar: Option<&Path>,
        since_ts: Option<i64>,
        metadata_event: bool,
    ) -> bool {
        // An exact metadata event is change evidence even after deletion,
        // including when an overlapping root owns an alias of the transcript.
        // Timestamp-only directory scans cannot observe an absent sidecar.
        metadata_event
            || file_modified_since(file, since_ts)
            || sidecar.is_some_and(|path| file_modified_since(path, since_ts))
    }

    /// Enumerate the non-empty `*.jsonl` session logs under `root`
    /// (recursively), in deterministic order. Empty (0-byte) logs are
    /// skipped: they yield no conversations by contract.
    pub(crate) fn session_files(root: &Path) -> Vec<PathBuf> {
        let target = Self::metadata_event_transcript(root);
        let root = target.as_deref().unwrap_or(root);
        let mut out = Vec::new();
        if !root.exists() {
            return out;
        }
        if root.is_file() {
            if !v3::belongs_to_v3(root) && is_nonempty_jsonl(root) {
                out.push(root.to_path_buf());
            }
            return out;
        }
        for entry in WalkDir::new(root).into_iter().flatten() {
            if entry.file_type().is_file()
                && !v3::belongs_to_v3(entry.path())
                && is_nonempty_jsonl(entry.path())
            {
                out.push(entry.path().to_path_buf());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Parse one Kiro CLI `<uuid>.jsonl` log (with its optional `<uuid>.json`
    /// metadata sidecar) into a normalized conversation. Empty/unsupported
    /// logs are skipped; underlying transcript read failures require a retry.
    fn parse_session_file(
        root: &ScanRoot,
        file: &Path,
        sidecar: Option<&Path>,
    ) -> Result<Option<NormalizedConversation>> {
        let handle = fs::File::open(file)?;
        Self::parse_session_reader(root, file, BufReader::new(handle), sidecar)
    }

    #[allow(clippy::too_many_lines)]
    fn parse_session_reader(
        root: &ScanRoot,
        file: &Path,
        reader: impl BufRead,
        sidecar: Option<&Path>,
    ) -> Result<Option<NormalizedConversation>> {
        let source_path = file.to_path_buf();

        // Root-relative external id (fall back to the bare file stem/uuid).
        let external_id = source_path
            .strip_prefix(&root.path)
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .and_then(|rel| rel.with_extension("").to_str().map(ToString::to_string))
            .or_else(|| {
                source_path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(ToString::to_string)
            });

        // Use only the metadata admitted by the scan's exclusion policy.
        // Rediscovering the sidecar here would reopen excluded files.
        let meta = sidecar
            .map(read_capped_bytes)
            .transpose()?
            .flatten()
            .and_then(|raw| {
                let bytes = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw);
                serde_json::from_slice::<Value>(bytes).ok()
            });

        let created_val = meta.as_ref().and_then(|m| m.get("created_at"));
        let conv_created_ms = created_val.and_then(parse_timestamp);
        let created_at_str = created_val.and_then(Value::as_str).map(ToString::to_string);
        let updated_at_str = meta
            .as_ref()
            .and_then(|m| m.get("updated_at"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let session_id = meta
            .as_ref()
            .and_then(|m| m.get("session_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .or_else(|| {
                source_path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(ToString::to_string)
            });
        let cwd = meta
            .as_ref()
            .and_then(|m| m.get("cwd"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let json_title = meta
            .as_ref()
            .and_then(|m| m.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(ToString::to_string);
        let model_id = meta
            .as_ref()
            .and_then(|m| m.pointer("/session_state/model_info/model_id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let workspace = cwd.as_ref().map(PathBuf::from);

        // Best-effort timestamp for records without their own value. Keep it
        // absent when neither sidecar metadata nor file mtime is available
        // rather than fabricating the Unix epoch and mis-ranking the session.
        let base_ts = conv_created_ms.or_else(|| file_mtime_ms(file));

        let mut messages: Vec<NormalizedMessage> = Vec::new();
        // Timestamp of the previously emitted message. Kept separate from
        // `base_ts` so a Prompt's own `meta.timestamp` is honored verbatim
        // rather than being clamped up to `created_at`/file mtime.
        let mut last_ts: Option<i64> = None;
        for line in JsonlLines::new(reader) {
            let line = line?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };

            let role = match record.get("kind").and_then(Value::as_str) {
                Some("Prompt") => "user",
                Some("AssistantMessage") => "assistant",
                Some("ToolResults") => "tool",
                // Tolerate unknown/other record kinds (system, summary, …).
                _ => continue,
            };

            let data = record.get("data");
            let (content, invocations) = data
                .and_then(|d| d.get("content"))
                .map_or_else(|| (String::new(), Vec::new()), flatten_kiro_content);
            if content.trim().is_empty() {
                continue;
            }

            // Only Prompt records carry a timestamp (epoch seconds).
            let raw_ts = if role == "user" {
                data.and_then(|d| d.pointer("/meta/timestamp"))
                    .and_then(kiro_epoch_ms)
            } else {
                None
            };
            // A message with its own timestamp uses it directly (only raised
            // to stay >= the prior message); one without carries the prior
            // value forward, falling back to `base_ts` when available.
            let effective_ts = raw_ts.map_or_else(
                || last_ts.or(base_ts),
                |ts| Some(last_ts.map_or(ts, |prev| ts.max(prev))),
            );
            if let Some(ts) = effective_ts {
                last_ts = Some(ts);
            }

            let mut extra = record;
            let author = if role == "assistant" {
                model_id.clone()
            } else {
                None
            };
            if let Some(obj) = extra.as_object_mut() {
                if role == "assistant"
                    && let Some(ref model) = model_id
                {
                    obj.insert("model".to_string(), Value::String(model.clone()));
                }
                if !invocations.is_empty() {
                    obj.insert(
                        "cass".to_string(),
                        serde_json::json!({ "tool_call_count": invocations.len() }),
                    );
                }
            }

            messages.push(NormalizedMessage {
                idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
                role: role.to_string(),
                author,
                created_at: effective_ts,
                content,
                extra,
                invocations,
                snippets: Vec::new(),
            });
        }

        if messages.is_empty() {
            return Ok(None);
        }

        let title = json_title
            .or_else(|| {
                messages
                    .iter()
                    .find(|m| m.role == "user")
                    .map(|m| first_line_capped(&m.content))
            })
            .or_else(|| messages.first().map(|m| first_line_capped(&m.content)));

        // Append order with monotonic timestamps: first/last bound the span.
        let started_at = messages.first().and_then(|m| m.created_at);
        let ended_at = messages.last().and_then(|m| m.created_at);

        let metadata = serde_json::json!({
            "source": "kiro",
            "format": "cli",
            "origin": root.origin,
            "session_id": session_id,
            "cwd": cwd,
            "model_id": model_id,
            "created_at": created_at_str,
            "updated_at": updated_at_str,
        });

        Ok(Some(NormalizedConversation {
            agent_slug: "kiro".to_string(),
            external_id,
            title,
            workspace,
            source_path,
            started_at,
            ended_at,
            metadata,
            messages,
        }))
    }
}

impl Connector for KiroConnector {
    fn detect(&self) -> DetectionResult {
        // Registry-driven detection (probe roots in lib.rs) with a direct
        // store probe as evidence enrichment.
        let mut detection =
            franken_detection_for_connector("kiro").unwrap_or_else(DetectionResult::not_found);
        if let Some(root) = Self::default_sessions_root()
            && root.is_dir()
        {
            let count = Self::session_files(&root).len();
            detection.evidence.push(format!(
                "Kiro CLI session store present at {} ({count} session log(s))",
                root.display()
            ));
            if !detection.root_paths.contains(&root) {
                detection.root_paths.push(root);
            }
            detection.detected = true;
        }
        detection
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_groups(ctx, &mut SourceGroupHooks::default(), on_conversation)
    }

    fn supports_source_groups(&self) -> bool {
        // SQLite deduplication needs the session IDs from every file, even
        // when a host could otherwise skip an unchanged transcript.
        !cfg!(feature = "kiro-sqlite")
    }

    fn scan_with_source_groups(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceGroupHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut fallback = SourceGroupHooks::default();
        let hooks = if self.supports_source_groups() {
            hooks
        } else {
            &mut fallback
        };
        #[cfg(feature = "kiro-sqlite")]
        let mut file_sessions = sqlite::FileSessions::default();
        #[cfg(feature = "kiro-sqlite")]
        let mut emit_file = |conversation: NormalizedConversation| {
            file_sessions.record(&conversation);
            on_conversation(conversation)
        };
        #[cfg(not(feature = "kiro-sqlite"))]
        let mut emit_file = &mut *on_conversation;
        let excluded_paths = excluded_scan_paths_from_env()?;
        let roots = Self::source_roots(ctx);
        let metadata_events = Self::metadata_events(&roots, &excluded_paths);
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut failures = SourceFailures::default();
        for root in roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::session_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                let identity = Self::source_identity(&file);
                let metadata_event = metadata_events.contains(&identity);
                if !seen_files.insert(identity) {
                    continue;
                }
                let sidecar = Self::selected_metadata(&file, &excluded_paths);
                if !Self::source_modified_since(
                    &file,
                    sidecar.as_deref(),
                    ctx.since_ts,
                    metadata_event,
                ) {
                    continue;
                }
                let candidate = file.with_extension("json");
                let missing = (sidecar.is_none() && !path_is_excluded(&candidate, &excluded_paths))
                    .then_some(candidate.as_path());
                let snapshot = GroupSnapshot::transcript("kiro", &root, &file, sidecar.as_deref());
                let snapshot = match snapshot {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        ctx.tick();
                        failures.record(&file, error);
                        continue;
                    }
                };
                let check = || snapshot.check_with_missing(missing);
                if !hooks.should_scan(&snapshot.group) {
                    if let Err(error) = check() {
                        failures.record(&file, error);
                    }
                    continue;
                }
                ctx.tick();
                let parsed = check().and_then(|()| {
                    let conversation = Self::parse_session_file(&root, &file, sidecar.as_deref())?;
                    check()?;
                    Ok(conversation)
                });
                match parsed {
                    Ok(Some(mut conversation)) => {
                        root.apply_workspace_rewrite(&mut conversation);
                        emit_file(conversation)?;
                        match check() {
                            Ok(()) => hooks.complete(&snapshot.group, 1)?,
                            Err(error) => failures.record(&file, error),
                        }
                    }
                    Ok(None) => {}
                    Err(error) => failures.record(&file, error),
                }
            }
        }
        v3::scan(ctx, &excluded_paths, &mut failures, hooks, &mut emit_file)?;
        exports::scan(ctx, &excluded_paths, &mut failures, hooks, &mut emit_file)?;
        #[cfg(feature = "kiro-sqlite")]
        sqlite::scan(
            ctx,
            &excluded_paths,
            &mut file_sessions,
            &mut failures,
            on_conversation,
        )?;
        failures.finish("kiro")
    }

    fn supports_source_boundaries(&self) -> bool {
        // A .json metadata snapshot can first appear after its transcript was
        // indexed. Existing-file receipts cannot represent that absence, so
        // the trait's streaming fallback must not consult a stale skip ledger.
        false
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let roots = Self::source_roots(ctx);
        let metadata_events = Self::metadata_events(&roots, &excluded_paths);
        let mut out = Vec::new();
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        for root in roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::session_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                let identity = Self::source_identity(&file);
                let metadata_event = metadata_events.contains(&identity);
                if !seen_files.insert(identity) {
                    continue;
                }
                let sidecar = Self::selected_metadata(&file, &excluded_paths);
                if !Self::source_modified_since(
                    &file,
                    sidecar.as_deref(),
                    ctx.since_ts,
                    metadata_event,
                ) {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "kiro",
                        &root,
                        file,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
                if let Some(sidecar) = sidecar {
                    out.push(
                        DiscoveredSourceFile::new(
                            "kiro",
                            &root,
                            sidecar,
                            DiscoveredSourceRole::MetadataSidecar,
                            false,
                        )
                        .with_fs_metadata(),
                    );
                }
            }
        }
        v3::discover(ctx, &excluded_paths, &mut out);
        exports::discover(ctx, &excluded_paths, &mut out)?;
        Ok(out)
    }
}

/// True for a non-empty regular `.jsonl` file.
fn is_nonempty_jsonl(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        && fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

/// Interpret a Kiro timestamp as epoch milliseconds.
///
/// Kiro CLI `Prompt` records store `meta.timestamp` as epoch **seconds**
/// (numeric); values that already look like milliseconds (>= ~1e11) pass
/// through unscaled. ISO-8601 strings fall back to [`parse_timestamp`].
fn kiro_epoch_ms(value: &Value) -> Option<i64> {
    const MS_THRESHOLD: i64 = 100_000_000_000;
    #[allow(clippy::cast_possible_truncation)]
    let numeric = value.as_i64().or_else(|| value.as_f64().map(|f| f as i64));
    if let Some(secs) = numeric {
        return Some(if secs.abs() < MS_THRESHOLD {
            secs.saturating_mul(1000)
        } else {
            secs
        });
    }
    parse_timestamp(value)
}

/// Best-effort file mtime in epoch milliseconds.
fn file_mtime_ms(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
}

/// First non-empty line of `content`, capped at 100 characters.
fn first_line_capped(content: &str) -> String {
    content
        .lines()
        .next()
        .unwrap_or(content)
        .chars()
        .take(100)
        .collect()
}

/// Push a trimmed, non-empty string onto `out`.
fn push_text(out: &mut Vec<String>, text: &str) {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
}

/// Flatten a Kiro `content` array into indexed text plus tool invocations.
///
/// `thinking` blocks are deliberately excluded from the indexed text.
fn flatten_kiro_content(content: &Value) -> (String, Vec<NormalizedInvocation>) {
    let mut texts: Vec<String> = Vec::new();
    let mut invocations: Vec<NormalizedInvocation> = Vec::new();

    if let Some(text) = content.as_str() {
        push_text(&mut texts, text);
        return (texts.join("\n"), invocations);
    }

    let Some(blocks) = content.as_array() else {
        return (String::new(), invocations);
    };

    for block in blocks {
        let kind = block.get("kind").and_then(Value::as_str).unwrap_or("");
        let data = block.get("data");
        match kind {
            "text" => {
                if let Some(data) = data {
                    if let Some(text) = data.as_str() {
                        push_text(&mut texts, text);
                    } else if let Some(text) = data.get("data").and_then(Value::as_str) {
                        push_text(&mut texts, text);
                    }
                }
            }
            // Assistant reasoning — excluded from indexed content.
            "thinking" => {}
            "toolUse" => {
                let name = data
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let call_id = data
                    .and_then(|d| d.get("toolUseId"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let input = data.and_then(|d| d.get("input")).cloned();
                let mut rendered = format!("[Tool: {name}]");
                if let Some(input) = &input
                    && !input.is_null()
                    && let Ok(json) = serde_json::to_string(input)
                    && !json.is_empty()
                {
                    rendered.push('\n');
                    rendered.push_str(&json);
                }
                texts.push(rendered);
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: name.to_string(),
                    raw_name: None,
                    call_id,
                    arguments: input,
                });
            }
            "toolResult" => {
                let call_id = data
                    .and_then(|d| d.get("toolUseId"))
                    .and_then(Value::as_str);
                let mut parts: Vec<String> = Vec::new();
                if let Some(inner) = data
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_array)
                {
                    for item in inner {
                        if let Some(text) = item.get("data").and_then(Value::as_str) {
                            push_text(&mut parts, text);
                        } else if let Some(nested) = item
                            .get("data")
                            .and_then(|d| d.get("content"))
                            .and_then(Value::as_array)
                        {
                            for leaf in nested {
                                if let Some(text) = leaf.get("data").and_then(Value::as_str) {
                                    push_text(&mut parts, text);
                                } else if let Some(text) = leaf.as_str() {
                                    push_text(&mut parts, text);
                                }
                            }
                        } else if let Some(text) = item.as_str() {
                            push_text(&mut parts, text);
                        }
                    }
                }
                let label = call_id.map_or_else(
                    || "[Tool output]".to_string(),
                    |id| format!("[Tool output: {id}]"),
                );
                let body = parts.join("\n");
                texts.push(if body.is_empty() {
                    label
                } else {
                    format!("{label}\n{body}")
                });
            }
            // Tolerate unknown block kinds: index any bare-string payload.
            _ => {
                if let Some(text) = data.and_then(Value::as_str) {
                    push_text(&mut texts, text);
                }
            }
        }
    }

    unwrap_skill_invocations(&mut invocations);
    (texts.join("\n"), invocations)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{self, Cursor, Read};
    use std::rc::Rc;
    use std::sync::Arc;

    use super::*;
    use crate::connectors::SourceScanHooks;
    use tempfile::TempDir;

    fn kiro_cli_dir(tmp: &TempDir) -> PathBuf {
        let dir = tmp.path().join(".kiro").join("sessions").join("cli");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn scan_parses_cli_session_with_metadata() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let uuid = "916d2b72-aaaa-bbbb-cccc-000000000001";

        write(
            &cli.join(format!("{uuid}.jsonl")),
            &[
                r#"{"version":"v1","kind":"Prompt","data":{"message_id":"m1","content":[{"kind":"text","data":"Add Kiro support to the connector"}],"meta":{"timestamp":1785939877}}}"#,
                r#"{"version":"v1","kind":"AssistantMessage","data":{"message_id":"m2","content":[{"kind":"thinking","data":{"text":"internal reasoning that must not be indexed","signature":"sig"}},{"kind":"text","data":"On it — here is the plan."}]}}"#,
            ]
            .join("\n"),
        );
        write(
            &cli.join(format!("{uuid}.json")),
            r#"{"session_id":"916d2b72-aaaa-bbbb-cccc-000000000001","cwd":"/work/repo","title":"Kiro connector work","created_at":"2026-08-06T08:44:02.921363Z","updated_at":"2026-08-06T08:59:00.000000Z","session_state":{"version":"v1","model_info":{"model_name":"claude-opus-4.8","model_id":"claude-opus-4.8"}}}"#,
        );

        let connector = KiroConnector::new();
        let ctx = ScanContext::local_default(cli, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.agent_slug, "kiro");
        assert_eq!(conv.title.as_deref(), Some("Kiro connector work"));
        assert_eq!(conv.workspace.as_deref(), Some(Path::new("/work/repo")));
        assert_eq!(conv.messages.len(), 2);

        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].created_at, Some(1_785_939_877_000));
        assert_eq!(conv.messages[1].role, "assistant");
        assert!(conv.messages[1].created_at.unwrap() >= conv.messages[0].created_at.unwrap());
        assert_eq!(conv.started_at, conv.messages[0].created_at);
        assert_eq!(conv.ended_at, conv.messages[1].created_at);
        assert_eq!(conv.messages[0].idx, 0);
        assert_eq!(conv.messages[1].idx, 1);

        // `thinking` excluded; visible text preserved.
        assert!(conv.messages[1].content.contains("here is the plan"));
        assert!(!conv.messages[1].content.contains("internal reasoning"));

        assert_eq!(
            conv.metadata.get("model_id").and_then(Value::as_str),
            Some("claude-opus-4.8")
        );
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_extracts_tool_use_and_tool_result() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let uuid = "916d2b72-aaaa-bbbb-cccc-000000000002";

        write(
            &cli.join(format!("{uuid}.jsonl")),
            &[
                r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"run the tests"}],"meta":{"timestamp":1785939900}}}"#,
                r#"{"version":"v1","kind":"AssistantMessage","data":{"content":[{"kind":"toolUse","data":{"toolUseId":"tool-1","name":"execute_bash","input":{"command":"cargo test"}}}]}}"#,
                r#"{"version":"v1","kind":"ToolResults","data":{"content":[{"kind":"toolResult","data":{"toolUseId":"tool-1","content":[{"kind":"text","data":"test result: ok. 39 passed"}]}}]}}"#,
            ]
            .join("\n"),
        );

        let connector = KiroConnector::new();
        let ctx = ScanContext::local_default(cli, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        let conv = &convs[0];
        assert_eq!(conv.messages.len(), 3);

        let tool_use = &conv.messages[1];
        assert_eq!(tool_use.role, "assistant");
        assert!(tool_use.content.contains("[Tool: execute_bash]"));
        assert!(tool_use.content.contains("cargo test"));
        assert_eq!(tool_use.invocations.len(), 1);
        assert_eq!(tool_use.invocations[0].name, "execute_bash");
        assert_eq!(tool_use.invocations[0].call_id.as_deref(), Some("tool-1"));

        let tool_result = &conv.messages[2];
        assert_eq!(tool_result.role, "tool");
        assert!(tool_result.content.contains("[Tool output: tool-1]"));
        assert!(tool_result.content.contains("39 passed"));
    }

    #[test]
    fn scan_skips_empty_logs_and_tolerates_unknown_kinds() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);

        // 0-byte log: must be skipped entirely.
        write(&cli.join("empty.jsonl"), "");

        // Unknown record kind + malformed line; only the valid Prompt
        // survives.
        write(
            &cli.join("mixed.jsonl"),
            &[
                "",
                "not-json",
                r#"{"version":"v1","kind":"SystemPrompt","data":{"content":[{"kind":"text","data":"system"}]}}"#,
                r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"real user message"}],"meta":{"timestamp":1785939999}}}"#,
            ]
            .join("\n"),
        );

        let connector = KiroConnector::new();
        let ctx = ScanContext::local_default(cli, None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1, "empty log must not yield a conversation");
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].role, "user");
        assert!(convs[0].messages[0].content.contains("real user message"));
    }

    #[test]
    fn discover_source_files_lists_log_and_sidecar() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let uuid = "916d2b72-aaaa-bbbb-cccc-000000000003";
        write(
            &cli.join(format!("{uuid}.jsonl")),
            r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"hi"}],"meta":{"timestamp":1785939877}}}"#,
        );
        write(&cli.join(format!("{uuid}.json")), r#"{"session_id":"s"}"#);

        let connector = KiroConnector::new();
        let ctx = ScanContext::local_default(cli, None);
        let discovered = connector.discover_source_files(&ctx).unwrap();

        assert_eq!(discovered.len(), 2);
        assert!(discovered.iter().all(|d| d.provider_slug == "kiro"));
        assert!(
            discovered
                .iter()
                .any(|d| d.role == DiscoveredSourceRole::PrimarySessionLog
                    && d.required_for_reconstruction)
        );
        assert!(
            discovered
                .iter()
                .any(|d| d.role == DiscoveredSourceRole::MetadataSidecar
                    && !d.required_for_reconstruction)
        );
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_respects_file_level_since_ts() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let log = cli.join("session.jsonl");
        write(
            &log,
            r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"old"}],"meta":{"timestamp":1000}}}"#,
        );

        let mtime_ms = file_mtime_ms(&log).unwrap();
        let connector = KiroConnector::new();
        let ctx = ScanContext::local_default(cli, Some(mtime_ms.saturating_add(60_000)));

        let convs = connector.scan(&ctx).unwrap();
        assert!(
            convs.is_empty(),
            "a file older than since_ts must be skipped"
        );
    }

    #[test]
    fn explicit_copied_home_root_expands_kiro_layout() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        write(
            &cli.join("s1.jsonl"),
            r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"via root"}],"meta":{"timestamp":1785939877}}}"#,
        );

        let connector = KiroConnector::new();
        let ctx = ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(tmp.path().to_path_buf())],
            None,
        );
        let convs = connector.scan(&ctx).unwrap();
        assert_eq!(convs.len(), 1);
        assert!(convs[0].messages[0].content.contains("via root"));
    }

    #[test]
    fn renamed_profile_scopes_keep_source_identity_and_remote_provenance() {
        let tmp = TempDir::new().unwrap();
        let profile = tmp.path().join("profile-copy");
        let cli = profile.join("sessions/cli");
        fs::create_dir_all(&cli).unwrap();
        let file = cli.join("native-session.jsonl");
        let contents = r#"{"version":"v1","kind":"Prompt","data":{"content":[{"kind":"text","data":"copied profile"}],"meta":{"timestamp":1785939877}}}"#;
        write(&file, contents);
        let metadata =
            r#"{"session_id":"native-session","cwd":"/work/repo","title":"Native session"}"#;
        write(&file.with_extension("json"), metadata);
        let connector = KiroConnector::new();
        for scope in [&profile, &profile.join("sessions"), &cli, &file] {
            for remote in [false, true] {
                let root = if remote {
                    ScanRoot::remote(
                        scope.clone(),
                        crate::types::Origin::remote("remote-host"),
                        None,
                    )
                } else {
                    ScanRoot::local(scope.clone())
                };
                let origin = root.origin.clone();
                let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
                let sources = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(sources.len(), 2);
                assert!(sources.iter().all(|source| source.origin == origin));
                let conversations = connector.scan(&ctx).unwrap();
                assert_eq!(conversations.len(), 1);
                let conversation = &conversations[0];
                assert_eq!(conversation.source_path, file);
                assert_eq!(conversation.external_id.as_deref(), Some("native-session"));
                assert_eq!(conversation.title.as_deref(), Some("Native session"));
                assert_eq!(conversation.messages[0].content, "copied profile");
            }
            let local = connector
                .scan(&ScanContext::local_default(scope.clone(), None))
                .unwrap();
            assert_eq!(local.len(), 1);
            assert_eq!(local[0].source_path, file);
            assert_eq!(local[0].external_id.as_deref(), Some("native-session"));
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), contents);
        assert_eq!(
            fs::read_to_string(file.with_extension("json")).unwrap(),
            metadata
        );
    }

    #[test]
    fn unrelated_roots_and_non_cli_siblings_are_not_admitted() {
        let tmp = TempDir::new().unwrap();
        let lookalike = tmp.path().join("kiroshi");
        fs::create_dir_all(&lookalike).unwrap();
        write(
            &lookalike.join("unrelated.jsonl"),
            r#"{"kind":"Prompt","data":{"content":"not a Kiro store"}}"#,
        );
        let profile = tmp.path().join("profile-copy");
        let cli = profile.join("sessions/cli");
        fs::create_dir_all(&cli).unwrap();
        write(
            &profile.join("unrelated.jsonl"),
            r#"{"kind":"Prompt","data":{"content":"outside the CLI store"}}"#,
        );
        for root in [lookalike, profile] {
            let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(root)], None);
            let connector = KiroConnector::new();
            assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
            assert!(connector.scan(&ctx).unwrap().is_empty());
        }
    }

    #[test]
    fn corrupt_utf8_line_preserves_later_messages_without_source_receipts() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let file = cli.join("recoverable.jsonl");
        let mut bytes = br#"{"version":"v1","kind":"Prompt","data":{"content":"before","meta":{"timestamp":1785939877}}}"#.to_vec();
        bytes.extend_from_slice(b"\r\n\xff\xfe broken UTF-8\nmalformed JSON\n");
        bytes.extend_from_slice(
            br#"{"version":"v1","kind":"AssistantMessage","data":{"content":"after"}}"#,
        );
        fs::write(&file, &bytes).unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let ctx = ScanContext::local_default(cli, None);
        let connector = KiroConnector::new();
        let mut conversations = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                    ..SourceScanHooks::default()
                },
                &mut |conversation| {
                    conversations.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(conversations.len(), 1);
        assert!(completed.is_empty());
        let messages = &conversations[0].messages;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "before");
        assert_eq!(messages[1].content, "after");
        assert_eq!(messages[0].idx, 0);
        assert_eq!(messages[1].idx, 1);
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
    }

    struct FailingReader {
        prefix: Cursor<Vec<u8>>,
        kind: io::ErrorKind,
        attempts: Rc<Cell<usize>>,
    }

    impl Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!("the transcript reader uses BufRead directly")
        }
    }

    impl BufRead for FailingReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if usize::try_from(self.prefix.position()).unwrap() < self.prefix.get_ref().len() {
                return self.prefix.fill_buf();
            }
            self.attempts.set(self.attempts.get() + 1);
            Err(io::Error::new(
                self.kind,
                "injected transcript read failure",
            ))
        }

        fn consume(&mut self, amount: usize) {
            self.prefix.consume(amount);
        }
    }

    #[test]
    fn reader_failure_discards_the_complete_prefix_without_retrying() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let file = cli.join("failing.jsonl");
        let root = ScanRoot::local(cli);
        let prefix = concat!(
            "{\"version\":\"v1\",\"kind\":\"Prompt\",\"data\":{\"content\":\"complete prefix\"}}\n",
            "{\"version\":\"v1\",\"kind\":\"AssistantMessage\",\"data\":{\"content\":\"partial",
        );
        let healthy = KiroConnector::parse_session_reader(&root, &file, Cursor::new(prefix), None)
            .unwrap()
            .expect("a clean EOF retains the complete record and ignores malformed JSON");
        assert_eq!(healthy.messages[0].content, "complete prefix");
        for kind in [
            io::ErrorKind::Other,
            io::ErrorKind::InvalidData,
            io::ErrorKind::Interrupted,
        ] {
            let attempts = Rc::new(Cell::new(0));
            let error = KiroConnector::parse_session_reader(
                &root,
                &file,
                FailingReader {
                    prefix: Cursor::new(prefix.as_bytes().to_vec()),
                    kind,
                    attempts: Rc::clone(&attempts),
                },
                None,
            )
            .unwrap_err();
            assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
            assert_eq!(error.to_string(), "injected transcript read failure");
            assert_eq!(attempts.get(), 1, "the failed read must not be retried");
        }
    }

    #[test]
    fn unreadable_source_emits_no_conversation_or_completion_and_scan_continues() {
        let tmp = TempDir::new().unwrap();
        let cli = kiro_cli_dir(&tmp);
        let failed = cli.join("a-failed.jsonl");
        let healthy = cli.join("b-healthy.jsonl");
        let bytes = r#"{"version":"v1","kind":"Prompt","data":{"content":"healthy source"}}"#;
        write(&failed, bytes);
        write(&healthy, bytes);
        let saved = cli.join("saved-original");
        let failed_at_tick = failed.clone();
        let saved_at_tick = saved.clone();
        let ctx = ScanContext::local_default(cli, None).with_progress_tick(Arc::new(move || {
            if failed_at_tick.is_file() {
                // Make the selected source unreadable immediately before parsing.
                fs::rename(&failed_at_tick, &saved_at_tick).unwrap();
                fs::create_dir(&failed_at_tick).unwrap();
            }
        }));
        let mut emitted = Vec::new();
        let mut completed = Vec::new();
        let error = KiroConnector::new()
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |_| {
                        panic!("Kiro must not consult incomplete source receipts");
                    }),
                    on_source_complete: Some(&mut |completion| {
                        completed.push(completion.source.source_path.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    emitted.push(conversation.source_path);
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(format!("{error:#}").contains("retry required"));
        assert_eq!(emitted, std::slice::from_ref(&healthy));
        assert!(completed.is_empty());
        assert_eq!(fs::read_to_string(saved).unwrap(), bytes);
        assert_eq!(fs::read_to_string(healthy).unwrap(), bytes);
    }
}
