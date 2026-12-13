//! Scan root and context types for multi-root connector scanning.

mod mirror;

use crate::connectors::path_trie::PathTrie;
use crate::types::{Origin, PathMapping, Platform};
use once_cell::sync::OnceCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

/// A root directory to scan with associated provenance.
#[derive(Debug)]
pub struct ScanRoot {
    /// Path to scan.
    pub path: PathBuf,

    /// Provenance for conversations found under this root.
    pub origin: Origin,

    /// Optional platform hint (affects path interpretation for workspace mapping).
    pub platform: Option<Platform>,

    /// Optional path rewrite rules.
    pub workspace_rewrites: Vec<PathMapping>,

    /// Configured source path whose basename was copied inside this mirror
    /// container. This is identity metadata, never a local filesystem path.
    pub mirrored_source_path: Option<String>,

    /// Cached trie for fast workspace rewriting.
    rewrite_trie: OnceCell<(Vec<PathMapping>, PathTrie)>,
}

impl Clone for ScanRoot {
    fn clone(&self) -> Self {
        Self {
            path: self.path.clone(),
            origin: self.origin.clone(),
            platform: self.platform,
            workspace_rewrites: self.workspace_rewrites.clone(),
            mirrored_source_path: self.mirrored_source_path.clone(),
            rewrite_trie: OnceCell::new(),
        }
    }
}

impl ScanRoot {
    /// Create a local scan root with default provenance.
    #[must_use]
    pub fn local(path: PathBuf) -> Self {
        Self {
            path,
            origin: Origin::local(),
            platform: None,
            workspace_rewrites: Vec::new(),
            mirrored_source_path: None,
            rewrite_trie: OnceCell::new(),
        }
    }

    /// Create a remote scan root.
    #[must_use]
    pub const fn remote(path: PathBuf, origin: Origin, platform: Option<Platform>) -> Self {
        Self {
            path,
            origin,
            platform,
            workspace_rewrites: Vec::new(),
            mirrored_source_path: None,
            rewrite_trie: OnceCell::new(),
        }
    }

    /// Add a workspace rewrite rule.
    #[must_use]
    pub fn with_rewrite(
        mut self,
        src_prefix: impl Into<String>,
        dst_prefix: impl Into<String>,
    ) -> Self {
        self.workspace_rewrites
            .push(PathMapping::new(src_prefix, dst_prefix));
        self.rewrite_trie = OnceCell::new();
        self
    }

    /// Add an agent-scoped workspace rewrite rule.
    #[must_use]
    pub fn with_agent_rewrite(
        mut self,
        src_prefix: impl Into<String>,
        dst_prefix: impl Into<String>,
        agents: Vec<String>,
    ) -> Self {
        self.workspace_rewrites
            .push(PathMapping::with_agents(src_prefix, dst_prefix, agents));
        self.rewrite_trie = OnceCell::new();
        self
    }

    /// Add a pre-constructed [`PathMapping`] workspace rewrite rule.
    #[must_use]
    pub fn with_mapping(mut self, mapping: PathMapping) -> Self {
        self.workspace_rewrites.push(mapping);
        self.rewrite_trie = OnceCell::new();
        self
    }

    /// Return the same root metadata pointed at a derived source path.
    #[must_use]
    pub fn with_path(&self, path: PathBuf) -> Self {
        Self {
            path,
            origin: self.origin.clone(),
            platform: self.platform,
            workspace_rewrites: self.workspace_rewrites.clone(),
            // A derived root is no longer the transport's container.
            mirrored_source_path: None,
            rewrite_trie: OnceCell::new(),
        }
    }

    /// Mark an SSH transport container that holds `<source basename>/...`.
    #[must_use]
    pub fn with_mirrored_source_path(mut self, path: impl Into<String>) -> Self {
        self.mirrored_source_path = Some(path.into());
        self
    }

    /// Resolve a provider store or a configured subtree inside an SSH mirror.
    /// Ancestor sources expand to the store; sources inside the complete store
    /// stay narrow. Ownership uses whole source components, never a generic
    /// basename or a substring of the hashed container name. Inferred paths
    /// must be directories without symlinks at or below the container boundary.
    #[must_use]
    pub fn mirrored_store(&self, store: &[&str]) -> Option<PathBuf> {
        if !self.origin.is_remote() {
            return None;
        }
        mirror::resolve(&self.path, self.mirrored_source_path.as_deref()?, store)
    }

    /// Classify an owned remote subtree without treating identity as a path.
    /// Derived roots may retain this identity when parsing copied agent stores.
    pub(crate) fn mirrored_source_suffix(&self, store: &[&str]) -> Option<Vec<&str>> {
        if !self.origin.is_remote() {
            return None;
        }
        mirror::source_suffix(self.mirrored_source_path.as_deref()?, store)
    }

    /// Resolve an explicitly mirrored file, scoped to its exact basename.
    pub(crate) fn mirrored_file(&self) -> Option<PathBuf> {
        if !self.origin.is_remote() {
            return None;
        }
        mirror::resolve_file(&self.path, self.mirrored_source_path.as_deref()?)
    }

    /// Resolve an exact mirrored file after checking its provider-owned parent.
    /// Retain remote identity for parsers whose fallback session ID is the
    /// original parent directory; it is never used as a local path.
    pub(crate) fn mirrored_file_in_store(&self, store: &[&str]) -> Option<Self> {
        if !self.origin.is_remote() {
            return None;
        }
        let source = self.mirrored_source_path.as_deref()?;
        let path = mirror::resolve_owned_file(&self.path, source, store)?;
        let mut root = self.with_path(path);
        root.mirrored_source_path
            .clone_from(&self.mirrored_source_path);
        Some(root)
    }

    pub(crate) fn mirrored_file_parent_name(&self) -> Option<&str> {
        if !self.origin.is_remote() || !self.path.is_file() {
            return None;
        }
        mirror::file_source_parent(self.mirrored_source_path.as_deref()?)
    }

    /// Get or build the cached rewrite trie.
    fn get_trie(&self) -> Option<&PathTrie> {
        let (mappings, trie) = self.rewrite_trie.get_or_init(|| {
            (
                self.workspace_rewrites.clone(),
                PathTrie::from_mappings(&self.workspace_rewrites),
            )
        });
        // The mapping vector is public and may be edited directly after a
        // lookup. Builders invalidate the cache; direct edits use the linear
        // path until a builder or clone creates a fresh cache.
        (mappings == &self.workspace_rewrites).then_some(trie)
    }

    /// Apply workspace rewriting rules to a path.
    #[must_use]
    pub fn rewrite_workspace(&self, path: &str, agent: Option<&str>) -> String {
        if self.workspace_rewrites.is_empty() {
            return path.to_string();
        }

        self.get_trie().map_or_else(
            || self.rewrite_workspace_linear(path, agent),
            |trie| trie.lookup(path, agent),
        )
    }

    /// Apply workspace rewriting using linear search (original algorithm).
    #[allow(dead_code)]
    #[must_use]
    pub fn rewrite_workspace_linear(&self, path: &str, agent: Option<&str>) -> String {
        let mut mappings: Vec<_> = self
            .workspace_rewrites
            .iter()
            .filter(|m| m.applies_to_agent(agent))
            .collect();
        mappings.sort_by_key(|m| std::cmp::Reverse(m.from.len()));

        for mapping in mappings {
            if let Some(rewritten) = mapping.apply(path) {
                return rewritten;
            }
        }

        path.to_string()
    }

    /// Apply workspace rewriting rules to a conversation in-place, preserving
    /// the original pre-rewrite path in `metadata.cass.workspace_original` when
    /// a rule modifies `conv.workspace`.
    pub fn apply_workspace_rewrite(&self, conv: &mut crate::types::NormalizedConversation) {
        if self.workspace_rewrites.is_empty() {
            return;
        }
        let Some(original_workspace) = conv
            .workspace
            .as_ref()
            .map(|ws| ws.to_string_lossy().to_string())
        else {
            return;
        };
        let rewritten = self.rewrite_workspace(&original_workspace, Some(&conv.agent_slug));
        if rewritten != original_workspace {
            if !conv.metadata.is_object() {
                conv.metadata = serde_json::json!({});
            }
            if let Some(obj) = conv.metadata.as_object_mut() {
                let cass = obj
                    .entry("cass".to_string())
                    .or_insert_with(|| serde_json::json!({}));
                if !cass.is_object() {
                    *cass = serde_json::json!({});
                }
                if let Some(cass_obj) = cass.as_object_mut() {
                    cass_obj
                        .entry("workspace_original".to_string())
                        .or_insert_with(|| serde_json::Value::String(original_workspace));
                }
            }
            conv.workspace = Some(PathBuf::from(rewritten));
        }
    }
}

/// A cheap "still alive" tick a connector may call during a long internal scan.
///
/// Lets the host's stall watchdog observe liveness BEFORE the first
/// conversation is yielded (cass#373 Variant A) — e.g. while decoding a large
/// SQLite store. `Send + Sync` so it can ride the (thread-crossing)
/// `ScanContext`; typically wired to the host's per-activity progress tick.
pub type ScanProgressTick = Arc<dyn Fn() + Send + Sync>;

/// Shared scan context parameters.
#[derive(Clone)]
pub struct ScanContext {
    /// Primary data directory (cass internal state).
    pub data_dir: PathBuf,

    /// Scan roots to search for agent logs.
    /// If empty, connectors use their default detection logic (backward compat).
    pub scan_roots: Vec<ScanRoot>,

    /// High-water mark for incremental indexing (milliseconds since epoch).
    pub since_ts: Option<i64>,

    /// Optional liveness tick for long pre-first-yield scans (cass#373 Variant A).
    pub progress_tick: Option<ScanProgressTick>,
}

impl std::fmt::Debug for ScanContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanContext")
            .field("data_dir", &self.data_dir)
            .field("scan_roots", &self.scan_roots)
            .field("since_ts", &self.since_ts)
            .field(
                "progress_tick",
                &self.progress_tick.as_ref().map(|_| "<fn>"),
            )
            .finish()
    }
}

impl ScanContext {
    /// Create a context for local-only scanning (backward compatible).
    #[must_use]
    pub const fn local_default(data_dir: PathBuf, since_ts: Option<i64>) -> Self {
        Self {
            data_dir,
            scan_roots: Vec::new(),
            since_ts,
            progress_tick: None,
        }
    }

    /// Create a context with explicit scan roots.
    #[must_use]
    pub const fn with_roots(
        data_dir: PathBuf,
        scan_roots: Vec<ScanRoot>,
        since_ts: Option<i64>,
    ) -> Self {
        Self {
            data_dir,
            scan_roots,
            since_ts,
            progress_tick: None,
        }
    }

    /// Attach a liveness tick called periodically during long scans (cass#373).
    #[must_use]
    pub fn with_progress_tick(mut self, tick: ScanProgressTick) -> Self {
        self.progress_tick = Some(tick);
        self
    }

    /// Invoke the configured liveness tick, if any (cass#373 Variant A).
    #[inline]
    pub fn tick(&self) {
        if let Some(tick) = &self.progress_tick {
            tick();
        }
    }

    /// Apply workspace rewrites from the most specific matching [`ScanRoot`]
    /// in `scan_roots` for a discovered source path or root path.
    pub fn apply_workspace_rewrite_for_path(
        &self,
        path: &Path,
        conv: &mut crate::types::NormalizedConversation,
    ) {
        if let Some(root) = self
            .scan_roots
            .iter()
            .filter(|r| path == r.path || path.starts_with(&r.path))
            .max_by_key(|r| r.path.as_os_str().len())
        {
            root.apply_workspace_rewrite(conv);
        }
    }

    /// Legacy accessor for backward compatibility.
    #[deprecated(note = "Use data_dir directly or check scan_roots for explicit roots")]
    #[must_use]
    pub const fn data_root(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Check if we should use default detection logic (no explicit roots).
    #[must_use]
    pub fn use_default_detection(&self) -> bool {
        self.scan_roots.is_empty()
    }
}

/// Connector-declared role for a file used during source reconstruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveredSourceRole {
    /// Main conversation log or message container.
    PrimarySessionLog,
    /// Optional or required metadata file read alongside the primary source.
    MetadataSidecar,
    /// `SQLite` database file used as the storage source of truth.
    SqliteDatabase,
}

impl DiscoveredSourceRole {
    /// Stable string name for diagnostics and downstream JSON contracts.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrimarySessionLog => "primary_session_log",
            Self::MetadataSidecar => "metadata_sidecar",
            Self::SqliteDatabase => "sqlite_database",
        }
    }
}

/// A file a connector is about to consume or consult while building sessions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredSourceFile {
    pub provider_slug: String,
    pub scan_root: PathBuf,
    pub source_path: PathBuf,
    pub role: DiscoveredSourceRole,
    pub origin: Origin,
    pub platform: Option<Platform>,
    pub required_for_reconstruction: bool,
    pub size_bytes: Option<u64>,
    pub modified_at_ms: Option<i64>,
}

impl DiscoveredSourceFile {
    /// Create a discovered source file preserving scan-root provenance.
    #[must_use]
    pub fn new(
        provider_slug: impl Into<String>,
        root: &ScanRoot,
        source_path: PathBuf,
        role: DiscoveredSourceRole,
        required_for_reconstruction: bool,
    ) -> Self {
        Self {
            provider_slug: provider_slug.into(),
            scan_root: root.path.clone(),
            source_path,
            role,
            origin: root.origin.clone(),
            platform: root.platform,
            required_for_reconstruction,
            size_bytes: None,
            modified_at_ms: None,
        }
    }

    /// Attach best-effort file metadata without making discovery fail.
    #[must_use]
    pub fn with_fs_metadata(mut self) -> Self {
        if let Ok(metadata) = std::fs::metadata(&self.source_path) {
            self.size_bytes = Some(metadata.len());
            self.modified_at_ms = metadata.modified().ok().and_then(|mtime| {
                mtime
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .and_then(|duration| i64::try_from(duration.as_millis()).ok())
            });
        }
        self
    }

    /// Whether the file's current size/mtime no longer match the observation
    /// recorded by `with_fs_metadata()` — i.e. the source changed while it
    /// was being parsed. Used by source-boundary implementations (FAD#22) to
    /// suppress a completion event for a file changed mid-parse; a missing
    /// file or unreadable metadata also counts as changed.
    #[must_use]
    pub fn fs_metadata_changed(&self) -> bool {
        let Ok(metadata) = std::fs::metadata(&self.source_path) else {
            return true;
        };
        let size_now = Some(metadata.len());
        let mtime_now = metadata.modified().ok().and_then(|mtime| {
            mtime
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        });
        size_now != self.size_bytes || mtime_now != self.modified_at_ms
    }
}

/// All inputs selected together to reconstruct one or more conversations.
///
/// Persist the whole value from the completion hook and compare by equality
/// with the next candidate. This detects membership changes (including the
/// first appearance or deletion of an optional sidecar) as well as changes
/// to individual files. Revisions include native timestamp precision and,
/// on Unix, inode and change time. They are metadata observations, not hashes.
///
/// Scope saved values to the same connector version and scan configuration
/// (including workspace rewrites, mirror layout and environment options).
/// A full enumeration with `since_ts: None` is needed to detect deletions
/// without an explicit file event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceGroup {
    /// Ordered reconstruction inputs, starting with the primary transcript
    /// or first event. Shared metadata belongs to each group that reads it.
    pub files: Vec<DiscoveredSourceFile>,
    pub(super) revisions: Vec<super::source_read::SourceRevision>,
}

/// Optional host callbacks for [`super::Connector::scan_with_source_groups`].
/// A skipped group receives no completion. A completion error stops traversal.
#[derive(Default)]
pub struct SourceGroupHooks<'a> {
    /// Called before parsing. Return false only for a matching saved group.
    /// Explicit candidates can still turn out to be unrelated file formats.
    pub should_scan_group: Option<&'a mut dyn FnMut(&SourceGroup) -> bool>,
    /// Called after all conversations have been accepted and the group
    /// rechecked. The second argument counts conversations delivered.
    #[allow(clippy::type_complexity)]
    pub on_group_complete: Option<&'a mut dyn FnMut(&SourceGroup, usize) -> anyhow::Result<()>>,
}

impl SourceGroupHooks<'_> {
    /// Select a group, defaulting to a full scan.
    pub fn should_scan(&mut self, group: &SourceGroup) -> bool {
        self.should_scan_group
            .as_mut()
            .is_none_or(|predicate| predicate(group))
    }

    /// Notify the host of a successfully delivered group.
    pub fn complete(&mut self, group: &SourceGroup, count: usize) -> anyhow::Result<()> {
        self.on_group_complete
            .as_mut()
            .map_or_else(|| Ok(()), |sink| sink(group, count))
    }
}

/// Completion record for one fully-emitted source (FAD#22).
///
/// Emitted by `Connector::scan_with_source_boundaries()` only after EVERY
/// conversation derived from the source has been delivered successfully.
/// Hosts persist this identity transactionally with the final committed
/// batch for the source, then use the pre-parse skip predicate on resume.
#[derive(Debug, Clone)]
pub struct SourceCompletion {
    /// The primary source, carrying the size/mtime observed BEFORE parsing
    /// began. Identity (provider slug, scan root, origin, canonical path)
    /// matches `discover_source_files()` exactly.
    pub source: DiscoveredSourceFile,
    /// Required reconstruction sidecars whose fingerprints ALSO authorize
    /// the completion (e.g. a SQLite WAL). A host must treat the source as
    /// changed when any of these no longer match. Optional sidecars are
    /// excluded.
    pub required_sidecars: Vec<DiscoveredSourceFile>,
    /// Conversations delivered from this source during this scan.
    pub conversations_emitted: usize,
}

/// Host hooks for resumable per-source ingestion (FAD#22).
///
/// Both hooks are optional; a `Default` value never skips and never observes
/// completions, which preserves plain full-scan semantics.
#[derive(Default)]
pub struct SourceScanHooks<'a> {
    /// Cheap pre-parse predicate: return `false` to skip a discovered source
    /// whose durable ledger fingerprint already matches. A skipped source
    /// emits no conversations and no completion event.
    pub should_scan_source: Option<&'a mut dyn FnMut(&DiscoveredSourceFile) -> bool>,
    /// Invoked only after every conversation derived from the source has
    /// been yielded successfully — never on parse failure, callback failure,
    /// or cancellation. An error return aborts the scan.
    #[allow(clippy::type_complexity)]
    pub on_source_complete: Option<&'a mut dyn FnMut(&SourceCompletion) -> anyhow::Result<()>>,
}

impl SourceScanHooks<'_> {
    /// Apply the pre-parse predicate (default: scan everything).
    pub fn should_scan(&mut self, source: &DiscoveredSourceFile) -> bool {
        self.should_scan_source
            .as_mut()
            .is_none_or(|predicate| predicate(source))
    }

    /// Deliver a completion event (default: no-op).
    pub fn complete(&mut self, completion: &SourceCompletion) -> anyhow::Result<()> {
        self.on_source_complete
            .as_mut()
            .map_or_else(|| Ok(()), |sink| sink(completion))
    }
}

impl std::fmt::Debug for SourceScanHooks<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceScanHooks")
            .field(
                "should_scan_source",
                &self.should_scan_source.as_ref().map(|_| "<fn>"),
            )
            .field(
                "on_source_complete",
                &self.on_source_complete.as_ref().map(|_| "<fn>"),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Origin;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn remote_mirrors_discover_and_scan_provider_stores() {
        #[cfg(feature = "codebuff")]
        use crate::connectors::codebuff::CodebuffConnector;
        #[cfg(feature = "goose")]
        use crate::connectors::goose::GooseConnector;
        use crate::connectors::{
            Connector, amp::AmpConnector, antigravity::AntigravityConnector,
            clawdbot::ClawdbotConnector, cline::ClineConnector, copilot::CopilotConnector,
            copilot_cli::CopilotCliConnector, factory::FactoryConnector, gemini::GeminiConnector,
            openclaw::OpenClawConnector, openhands::OpenHandsConnector,
            prime_agent::PrimeAgentConnector, vibe::VibeConnector,
        };
        struct MirrorCase {
            slug: &'static str,
            store: &'static str,
            relative: &'static str,
            content: &'static str,
            connector: Box<dyn Connector>,
        }
        let cases = vec![
            MirrorCase {
                slug: "factory",
                store: ".factory/sessions",
                relative: "project/session.jsonl",
                content: concat!(
                    r#"{"type":"session_start","id":"factory-test","cwd":"/work/project"}"#,
                    "\n",
                    r#"{"type":"message","timestamp":"2026-01-05T10:00:01Z","message":{"role":"user","content":"Hello"}}"#
                ),
                connector: Box::new(FactoryConnector::new()),
            },
            MirrorCase {
                slug: "gemini",
                store: ".gemini/tmp",
                relative: "hash/chats/session-test.json",
                content: r#"{"sessionId":"gemini-test","projectHash":"hash","messages":[{"type":"user","content":"Hello","timestamp":"2026-01-05T10:00:01Z"}]}"#,
                connector: Box::new(GeminiConnector::new()),
            },
            MirrorCase {
                slug: "vibe",
                store: ".vibe/logs/session",
                relative: "session-test/messages.jsonl",
                content: r#"{"role":"user","content":"Hello","timestamp":"2026-01-05T10:00:01Z"}"#,
                connector: Box::new(VibeConnector::new()),
            },
            MirrorCase {
                slug: "prime_agent",
                store: ".prime/agent/sessions",
                relative: "session.jsonl",
                content: concat!(
                    r#"{"type":"session","version":3,"id":"prime-test","timestamp":"2026-01-05T10:00:00Z","cwd":"/work/project"}"#,
                    "\n",
                    r#"{"type":"message","id":"aaaa0001","parentId":null,"timestamp":"2026-01-05T10:00:01Z","message":{"role":"user","content":"Hello"}}"#
                ),
                connector: Box::new(PrimeAgentConnector::new()),
            },
            MirrorCase {
                slug: "clawdbot",
                store: ".clawdbot/sessions",
                relative: "session.jsonl",
                content: r#"{"role":"user","content":"Hello","timestamp":"2026-01-05T10:00:01Z"}"#,
                connector: Box::new(ClawdbotConnector::new()),
            },
            MirrorCase {
                slug: "openclaw",
                store: ".openclaw/agents",
                relative: "openclaw/sessions/session.jsonl",
                content: r#"{"type":"message","id":"m1","timestamp":"2026-01-05T10:00:01Z","message":{"role":"user","content":"Hello"}}"#,
                connector: Box::new(OpenClawConnector::new()),
            },
            MirrorCase {
                slug: "openhands",
                store: ".openhands/conversations",
                relative: "conv-1/events/event-00000-1.json",
                content: r#"{"kind":"MessageEvent","source":"user","timestamp":"2026-01-05T10:00:01Z","llm_message":{"role":"user","content":[{"type":"text","text":"Hello"}]}}"#,
                connector: Box::new(OpenHandsConnector::new()),
            },
            MirrorCase {
                slug: "copilot_cli",
                store: ".copilot/session-state",
                relative: "sess-1/events.jsonl",
                content: r#"{"type":"user.message","id":"e1","timestamp":"2026-01-05T10:00:01Z","data":{"content":"Hello"}}"#,
                connector: Box::new(CopilotCliConnector::new()),
            },
            #[cfg(feature = "goose")]
            MirrorCase {
                slug: "goose",
                store: ".local/share/goose/sessions",
                relative: "sess.jsonl",
                content: r#"{"role":"user","content":[{"type":"text","text":"Hello"}],"created_at":1700000000}"#,
                connector: Box::new(GooseConnector::new()),
            },
            #[cfg(feature = "codebuff")]
            MirrorCase {
                slug: "codebuff",
                store: ".config/manicode/projects",
                relative: "demo/chats/2026-01-05T10-00-00.000Z/chat-messages.json",
                content: r#"[{"id":"user-1700000000000","variant":"user","content":"Hello","timestamp":"2026-01-05T10:00:00.000Z"}]"#,
                connector: Box::new(CodebuffConnector::new()),
            },
            MirrorCase {
                slug: "antigravity",
                store: ".gemini/antigravity/brain",
                relative: "00000000-0000-0000-0000-000000000001/.system_generated/logs/transcript.jsonl",
                content: r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-01-05T10:00:01Z","content":"Hello"}"#,
                connector: Box::new(AntigravityConnector::new()),
            },
            MirrorCase {
                slug: "amp",
                store: ".local/share/amp",
                relative: "thread-1.json",
                content: r#"{"id":"thread-1","title":"Test","messages":[{"role":"user","content":"Hello","createdAt":1700000000000}]}"#,
                connector: Box::new(AmpConnector::new()),
            },
            MirrorCase {
                slug: "cline",
                store: ".config/Code/User/globalStorage",
                relative: "saoudrizwan.claude-dev/tasks/task-1/ui_messages.json",
                content: r#"[{"ts":1700000000000,"type":"say","say":"text","text":"Hello"}]"#,
                connector: Box::new(ClineConnector::new()),
            },
            MirrorCase {
                slug: "copilot",
                store: ".config/Code/User/globalStorage/github.copilot-chat",
                relative: "session-1.json",
                content: r#"{"id":"conv-1","workspaceFolder":"/work/project","turns":[{"request":{"message":"Hello","timestamp":1700000000000}}]}"#,
                connector: Box::new(CopilotConnector::new()),
            },
        ];
        for MirrorCase {
            slug,
            store,
            relative,
            content,
            connector,
        } in cases
        {
            let parts: Vec<_> = store.split('/').collect();
            // Every configured ancestor: rsync, scp and SFTP retain its leaf
            // inside an opaque safe_path_hash container.
            for depth in 1..=parts.len() {
                let tmp = tempfile::tempdir().unwrap();
                let wrapper = tmp
                    .path()
                    .join(format!("{}_0123456789abcdef", parts[..depth].join("_")));
                let target = wrapper.join(parts[depth - 1..].join("/")).join(relative);
                std::fs::create_dir_all(target.parent().unwrap()).unwrap();
                std::fs::write(&target, content).unwrap();
                let origin = Origin::remote_with_host("laptop", "user@laptop");
                let root = ScanRoot::remote(wrapper, origin.clone(), Some(Platform::Linux))
                    .with_mirrored_source_path(format!("~/{}", parts[..depth].join("/")))
                    .with_rewrite("/work", "/local/work");
                assert_eq!(
                    root.with_path(target.clone())
                        .rewrite_workspace("/work/project", Some(slug)),
                    "/local/work/project"
                );
                let ctx = ScanContext::with_roots(
                    tmp.path().join("state"),
                    vec![root.clone(), root],
                    None,
                );
                let discovered = connector.discover_source_files(&ctx).unwrap();
                assert_eq!(discovered.len(), 1, "{slug} at depth {depth}");
                assert_eq!(discovered[0].source_path, target);
                assert_eq!(discovered[0].origin, origin);
                assert_eq!(discovered[0].platform, Some(Platform::Linux));
                let conversations = connector.scan(&ctx).unwrap();
                assert_eq!(conversations.len(), 1, "{slug} at depth {depth}");
                assert_eq!(conversations[0].agent_slug, slug);
                assert_eq!(conversations[0].source_path, target);
                if matches!(slug, "factory" | "prime_agent" | "copilot") {
                    assert_eq!(
                        conversations[0].workspace,
                        Some(PathBuf::from("/local/work/project"))
                    );
                    assert_eq!(
                        conversations[0]
                            .metadata
                            .pointer("/cass/workspace_original"),
                        Some(&serde_json::json!("/work/project"))
                    );
                }
            }
        }
    }

    #[test]
    fn mirrored_store_requires_remote_provider_identity_and_safe_containment() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join("opaque_hash");
        let sessions = wrapper.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let store = [".prime", "agent", "sessions"];
        for source in [
            "~/sessions",
            "~/.pi/agent/sessions",
            "~/.prime/agent/../sessions",
            "~/.prime/agent/sessions-extra",
        ] {
            let root = ScanRoot::remote(wrapper.clone(), Origin::remote("laptop"), None)
                .with_mirrored_source_path(source);
            assert!(root.mirrored_store(&store).is_none(), "{source}");
        }
        let root = ScanRoot::remote(wrapper.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path("/home/u/.prime/agent/sessions/");
        assert_eq!(root.mirrored_store(&store), Some(sessions.clone()));
        assert!(root.clone().mirrored_store(&store).is_some());
        assert!(root.with_path(sessions).mirrored_store(&store).is_none());
        assert!(
            ScanRoot::local(wrapper)
                .with_mirrored_source_path("~/.prime/agent/sessions")
                .mirrored_store(&store)
                .is_none()
        );
    }

    #[test]
    fn mirrored_store_supports_rsync_contents_and_missing_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join(".vibe_logs_hash");
        std::fs::create_dir_all(wrapper.join("session")).unwrap();
        let root = ScanRoot::remote(wrapper.clone(), Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/.vibe/logs/");
        assert_eq!(
            root.mirrored_store(&[".vibe", "logs", "session"]),
            Some(wrapper.join("session"))
        );
        assert!(root.mirrored_store(&[".factory", "sessions"]).is_none());
        let missing = ScanRoot::remote(tmp.path().join("missing"), Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/.vibe/logs");
        assert!(
            missing
                .mirrored_store(&[".vibe", "logs", "session"])
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn mirrored_store_rejects_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join("mirror");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&wrapper).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, wrapper.join("sessions")).unwrap();
        let root = ScanRoot::remote(wrapper, Origin::remote("laptop"), None)
            .with_mirrored_source_path("~/.factory/sessions");
        assert!(root.mirrored_store(&[".factory", "sessions"]).is_none());
    }

    #[test]
    fn scan_root_local_creates_with_defaults() {
        let root = ScanRoot::local(PathBuf::from("/home/user/.claude"));
        assert_eq!(root.path, PathBuf::from("/home/user/.claude"));
        assert!(root.origin.is_local());
        assert!(root.platform.is_none());
    }

    #[test]
    fn scan_root_remote_sets_origin() {
        let origin = Origin::remote("laptop");
        let root = ScanRoot::remote(
            PathBuf::from("/data/remotes/laptop/mirror/.claude"),
            origin,
            Some(Platform::Linux),
        );
        assert_eq!(
            root.path,
            PathBuf::from("/data/remotes/laptop/mirror/.claude")
        );
        assert!(root.origin.is_remote());
        assert_eq!(root.platform, Some(Platform::Linux));
    }

    #[test]
    fn scan_root_with_rewrite_adds_rule() {
        let root = ScanRoot::local(PathBuf::from("/home/user/.claude"))
            .with_rewrite("/remote/path", "/local/path");
        assert_eq!(root.workspace_rewrites.len(), 1);
        assert_eq!(root.workspace_rewrites[0].from, "/remote/path");
        assert_eq!(root.workspace_rewrites[0].to, "/local/path");
    }

    #[test]
    fn scan_root_rewrite_workspace_applies_rules() {
        let root =
            ScanRoot::local(PathBuf::from("/home")).with_rewrite("/remote/home", "/local/home");
        assert_eq!(
            root.rewrite_workspace("/remote/home/project/file.rs", None),
            "/local/home/project/file.rs"
        );
    }

    #[test]
    fn scan_root_with_path_preserves_provenance() {
        let origin = Origin::remote("workstation");
        let root = ScanRoot::remote(
            PathBuf::from("/mirror"),
            origin.clone(),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/local");

        let derived = root.with_path(PathBuf::from("/mirror/session.jsonl"));

        assert_eq!(derived.path, PathBuf::from("/mirror/session.jsonl"));
        assert_eq!(derived.origin, origin);
        assert_eq!(derived.platform, Some(Platform::Linux));
        assert_eq!(derived.workspace_rewrites, root.workspace_rewrites);
    }

    #[test]
    fn discovered_source_file_preserves_root_metadata() {
        let root = ScanRoot::remote(
            PathBuf::from("/remote/.codex"),
            Origin::remote_with_host("css", "css.example"),
            Some(Platform::Linux),
        );

        let source = DiscoveredSourceFile::new(
            "codex",
            &root,
            PathBuf::from("/remote/.codex/sessions/rollout-a.jsonl"),
            DiscoveredSourceRole::PrimarySessionLog,
            true,
        );

        assert_eq!(source.provider_slug, "codex");
        assert_eq!(source.scan_root, root.path);
        assert_eq!(
            source.source_path,
            PathBuf::from("/remote/.codex/sessions/rollout-a.jsonl")
        );
        assert_eq!(source.role.as_str(), "primary_session_log");
        assert!(source.required_for_reconstruction);
        assert!(source.origin.is_remote());
    }

    #[test]
    fn scan_root_rewrite_with_agent_filter() {
        let mut root = ScanRoot::local(PathBuf::from("/home"));
        root.workspace_rewrites.push(PathMapping::with_agents(
            "/remote".to_string(),
            "/local/claude".to_string(),
            vec!["claude_code".to_string()],
        ));
        root.workspace_rewrites.push(PathMapping::with_agents(
            "/remote".to_string(),
            "/local/copilot".to_string(),
            vec!["copilot".to_string()],
        ));

        assert_eq!(
            root.rewrite_workspace("/remote/project", Some("claude_code")),
            "/local/claude/project"
        );
        assert_eq!(
            root.rewrite_workspace("/remote/project", Some("copilot")),
            "/local/copilot/project"
        );
    }

    #[test]
    fn scan_root_rewrite_uses_trie() {
        let root = ScanRoot::local(PathBuf::from("/home")).with_rewrite("/a", "/b");

        // First call builds the trie
        assert_eq!(root.rewrite_workspace("/a/file", None), "/b/file");
        // Second call uses cached trie
        assert_eq!(root.rewrite_workspace("/a/other", None), "/b/other");
    }

    #[test]
    fn scan_root_rewrite_empty() {
        let root = ScanRoot::local(PathBuf::from("/home"));
        assert_eq!(root.rewrite_workspace("/any/path", None), "/any/path");
    }

    #[test]
    fn scan_root_trie_vs_linear_equivalence() {
        let root = ScanRoot::local(PathBuf::from("/home"))
            .with_rewrite("/remote/a", "/local/a")
            .with_rewrite("/remote/b", "/local/b");

        let test_paths = ["/remote/a/file", "/remote/b/file", "/other/path"];
        for path in &test_paths {
            assert_eq!(
                root.rewrite_workspace(path, None),
                root.rewrite_workspace_linear(path, None),
                "trie and linear disagree on {path}"
            );
        }
    }

    #[test]
    fn scan_context_local_default_has_empty_roots() {
        let ctx = ScanContext::local_default(PathBuf::from("/data"), None);
        assert!(ctx.scan_roots.is_empty());
        assert!(ctx.use_default_detection());
    }

    #[test]
    fn scan_context_with_roots_sets_roots() {
        let roots = vec![ScanRoot::local(PathBuf::from("/home/.claude"))];
        let ctx = ScanContext::with_roots(PathBuf::from("/data"), roots, Some(1000));
        assert_eq!(ctx.scan_roots.len(), 1);
        assert!(!ctx.use_default_detection());
        assert_eq!(ctx.since_ts, Some(1000));
    }

    #[test]
    fn scan_root_apply_workspace_rewrite_preserves_workspace_original() {
        let root = ScanRoot::local(PathBuf::from("/home")).with_rewrite("/remote/work", "/local");
        let mut conv = crate::types::NormalizedConversation {
            agent_slug: "openhands".to_string(),
            external_id: Some("oh-1".to_string()),
            title: Some("test".to_string()),
            workspace: Some(PathBuf::from("/remote/work/app")),
            source_path: PathBuf::from("/tmp/oh-1"),
            started_at: None,
            ended_at: None,
            metadata: serde_json::json!({"source": "openhands"}),
            messages: Vec::new(),
        };

        root.apply_workspace_rewrite(&mut conv);
        assert_eq!(conv.workspace, Some(PathBuf::from("/local/app")));
        assert_eq!(
            conv.metadata
                .pointer("/cass/workspace_original")
                .and_then(serde_json::Value::as_str),
            Some("/remote/work/app")
        );

        // A second pass with a chained rule must not overwrite the original pre-rewrite path.
        let chained = ScanRoot::local(PathBuf::from("/home")).with_rewrite("/local", "/final");
        chained.apply_workspace_rewrite(&mut conv);
        assert_eq!(conv.workspace, Some(PathBuf::from("/final/app")));
        assert_eq!(
            conv.metadata
                .pointer("/cass/workspace_original")
                .and_then(serde_json::Value::as_str),
            Some("/remote/work/app")
        );
    }
}
