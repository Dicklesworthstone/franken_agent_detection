//! Shared connector infrastructure.
//!
//! Utilities, data structures, and scan primitives used by all 15 connectors.

pub mod aider;
#[cfg(feature = "alma")]
pub mod alma;
pub mod amp;
pub mod antigravity;
pub mod chatgpt;
pub mod claude_code;
pub mod clawdbot;
pub mod cline;
#[cfg(feature = "codebuff")]
pub mod codebuff;
pub mod codex;
pub mod continue_dev;
pub mod copilot;
pub mod copilot_cli;
pub(crate) mod copilot_vscode;
pub mod craft_agent;
#[cfg(feature = "crush")]
pub mod crush;
pub mod cursor;
pub mod devin;
#[cfg(feature = "dsh")]
pub mod dsh;
pub mod factory;
pub mod gemini;
#[cfg(feature = "goose")]
pub mod goose;
pub mod grok;
#[cfg(feature = "grok-bot")]
pub mod grok_bot;
#[cfg(feature = "hermes")]
pub mod hermes;
pub mod jsonl;
pub mod kimi;
pub mod kiro;
#[cfg(feature = "maka")]
pub mod maka;
pub mod mcode;
pub mod muse;
pub mod omp;
pub mod openclaw;
pub mod opencode;
pub mod openhands;
pub mod path_trie;
pub mod pi_agent;
pub mod pi_durable;
pub mod pi_wire;
pub mod prime_agent;
pub mod qwen;
pub mod scan;
#[cfg(feature = "shelley")]
pub mod shelley;
mod source_read;
mod sqlite_source;
#[cfg(any(
    feature = "alma",
    feature = "antigravity-sqlite",
    feature = "kiro-sqlite",
    feature = "cursor",
    feature = "opencode",
    feature = "maka",
    feature = "mcode",
    feature = "t3code",
    feature = "zcode",
    feature = "goose",
    feature = "hermes",
    feature = "crush",
    feature = "devin",
    feature = "shelley",
    feature = "openclaw-sqlite",
    feature = "copilot-vscdb",
    feature = "pi-sqlite",
    feature = "pi-durable"
))]
pub mod sqlite_sync;
#[cfg(feature = "t3code")]
pub mod t3code;
pub mod token_extraction;
pub mod transcript;
pub mod usage_summary;
pub mod utils;
pub mod vibe;
pub mod windsurf;
pub mod workspace_cache;
#[cfg(feature = "zcode")]
pub mod zcode;

#[cfg(test)]
mod conformance_tests;

pub use path_trie::PathTrie;
pub use scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanProgressTick, ScanRoot,
    SourceCompletion, SourceGroup, SourceGroupHooks, SourceScanHooks,
};
pub use source_read::UnreadSources;
pub use token_extraction::{
    ExtractedTokenUsage, ModelInfo, TokenDataSource, estimate_tokens_from_content,
    extract_antigravity_tokens, extract_claude_code_tokens, extract_codex_tokens,
    extract_tokens_for_agent, normalize_model,
};
pub use usage_summary::{
    ConversationTokenUsage, TokenTotals, TokenUsageOverflow, summarize_conversation_usage,
};
pub use utils::{
    extract_invocations_from_content_blocks, file_modified_since, flatten_content, parse_timestamp,
    percent_decode_utf8, unwrap_skill_invocations,
};
pub use workspace_cache::WorkspaceCache;

use std::path::PathBuf;

use crate::types::{DetectionResult, NormalizedConversation};
use crate::{AgentDetectError, AgentDetectOptions, detect_installed_agents};

/// The interface that all agent connectors implement.
///
/// Each connector knows how to detect whether a particular coding agent
/// is installed and how to scan its conversation history.
pub trait Connector {
    /// Detect whether this agent is installed on the system.
    fn detect(&self) -> DetectionResult;

    /// Scan conversation history for this agent.
    fn scan(&self, ctx: &ScanContext) -> anyhow::Result<Vec<NormalizedConversation>>;

    /// Whether this connector implements true callback-based streaming.
    ///
    /// Connectors that return `true` guarantee `scan_with_callback()` does not
    /// first materialize the full corpus via `scan()`.
    fn supports_streaming_scan(&self) -> bool {
        false
    }

    /// Discover the raw source files this connector will consume for a scan.
    ///
    /// Implementations must use the same provider-specific root expansion,
    /// filtering, and deduplication logic as `scan()` / `scan_with_callback()`.
    /// The contract is intentionally file-oriented and pre-parse: callers such
    /// as CASS can mirror precious source artifacts before parser failures,
    /// malformed records, or projection bugs can make a session invisible.
    fn discover_source_files(
        &self,
        _ctx: &ScanContext,
    ) -> anyhow::Result<Vec<DiscoveredSourceFile>> {
        Ok(Vec::new())
    }

    /// Scan conversation history and emit conversations incrementally.
    ///
    /// Connectors that can stream their traversal should override this to avoid
    /// materializing their full corpus in memory. The default implementation
    /// preserves current behavior by delegating to `scan()`.
    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        for conversation in self.scan(ctx)? {
            on_conversation(conversation)?;
        }
        Ok(())
    }

    /// Whether this connector offers pre-parse decisions on complete groups
    /// of inputs, including optional metadata and newly added fragments.
    fn supports_source_groups(&self) -> bool {
        false
    }

    /// Stream with opt-in group checkpoints. Unlike single-file boundaries,
    /// both hooks receive the entire current set of reconstruction inputs.
    /// No completion is issued for an empty, failed or changed group. Consumer
    /// and completion errors abort immediately. Unsupported connectors stream
    /// normally without consulting either hook.
    fn scan_with_source_groups(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceGroupHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let _ = hooks;
        self.scan_with_callback(ctx, on_conversation)
    }

    /// Whether `scan_with_source_boundaries()` emits trustworthy per-source
    /// lifecycle events (FAD#22).
    ///
    /// `false` (the default) means the connector cannot prove source
    /// boundaries; hosts must keep conservative resume behavior for it.
    fn supports_source_boundaries(&self) -> bool {
        false
    }

    /// Streaming scan with a per-source lifecycle for resumable ingestion
    /// (FAD#22; cass gh#426).
    ///
    /// Contract for implementations that return `true` from
    /// `supports_source_boundaries()`:
    /// - source identity (provider slug, scan root, origin, canonical path,
    ///   observed size/mtime) matches `discover_source_files()` exactly, with
    ///   size/mtime captured BEFORE parsing begins;
    /// - `hooks.should_scan()` runs before the source is parsed; a skipped
    ///   source emits no conversations and no completion event;
    /// - `hooks.complete()` fires only after EVERY conversation derived from
    ///   that source has been delivered successfully — never on parse
    ///   failure, conversation-callback failure, or cancellation;
    /// - multi-file reconstruction sets name their required sidecars in the
    ///   completion so the host knows which fingerprints authorize a skip.
    ///
    /// The default implementation is a truthful no-boundary fallback: it
    /// delegates to `scan_with_callback()` and never invokes the hooks,
    /// rather than fabricating guessed file boundaries.
    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let _ = hooks;
        self.scan_with_callback(ctx, on_conversation)
    }
}

#[cfg(test)]
pub(crate) fn assert_discovery_covers_scan_sources<C: Connector + ?Sized>(
    connector: &C,
    ctx: &ScanContext,
) {
    let discovered_paths = connector
        .discover_source_files(ctx)
        .expect("source discovery should succeed")
        .into_iter()
        .map(|source| source.source_path)
        .collect::<std::collections::HashSet<_>>();
    let scanned_paths = connector
        .scan(ctx)
        .expect("scan should succeed")
        .into_iter()
        .map(|conversation| conversation.source_path)
        .collect::<std::collections::HashSet<_>>();

    assert!(
        !scanned_paths.is_empty(),
        "fixture should produce at least one scanned conversation"
    );
    for scanned_path in scanned_paths {
        assert!(
            discovered_paths.contains(&scanned_path),
            "discovery should include scanned source path {}",
            scanned_path.display()
        );
    }
}

/// Map connector slugs to franken-agent-detection slugs.
fn connector_to_franken_slug(connector_slug: &str) -> String {
    match connector_slug.trim().to_ascii_lowercase().as_str() {
        "claude_code" | "claude-code" => "claude".to_string(),
        "copilot" => "github-copilot".to_string(),
        "copilot_cli" | "copilot-cli" | "gh-copilot" => "copilot_cli".to_string(),
        other => other.to_string(),
    }
}

/// Best-effort detection from franken-agent-detection for supported connectors.
///
/// Returns `None` when a connector is not mapped to the franken slug set.
/// Returns `Some(DetectionResult)` (including `detected=false`) for mapped
/// connectors when the franken report is available.
pub fn franken_detection_for_connector(connector_slug: &str) -> Option<DetectionResult> {
    let slug = connector_to_franken_slug(connector_slug);
    let dashed = slug.replace('_', "-");
    let candidates = if dashed == slug {
        vec![slug]
    } else {
        vec![slug, dashed]
    };

    for candidate in candidates {
        let opts = AgentDetectOptions {
            only_connectors: Some(vec![candidate.clone()]),
            include_undetected: true,
            root_overrides: Vec::new(),
        };

        let report = match detect_installed_agents(&opts) {
            Ok(report) => report,
            Err(AgentDetectError::UnknownConnectors { .. }) => continue,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "franken-agent-detection unavailable; connector detection will report not found"
                );
                return None;
            }
        };

        let entry = report.installed_agents.into_iter().next()?;
        let mut evidence = entry.evidence;
        if evidence.is_empty() {
            evidence.push(format!("franken detect slug={}", entry.slug));
        }
        return Some(DetectionResult {
            detected: entry.detected,
            evidence,
            root_paths: entry.root_paths.into_iter().map(PathBuf::from).collect(),
        });
    }
    None
}

/// Get all available connector factories.
///
/// Returns a vec of (slug, constructor) pairs for every connector compiled into
/// this build. Feature-gated connectors (such as alma and goose) are conditionally
/// included based on the enabled Cargo features.
#[must_use]
#[allow(clippy::type_complexity)]
#[allow(unused_mut)]
pub fn get_connector_factories() -> Vec<(&'static str, fn() -> Box<dyn Connector + Send>)> {
    let mut v: Vec<(&'static str, fn() -> Box<dyn Connector + Send>)> = vec![
        ("codex", || Box::new(codex::CodexConnector::new())),
        // Native Agent JSONL needs no SQLite; `cursor` adds Composer databases.
        ("cursor", || Box::new(cursor::CursorConnector::new())),
        ("cline", || Box::new(cline::ClineConnector::new())),
        ("craft_agent", || {
            Box::new(craft_agent::CraftAgentConnector::new())
        }),
        ("continue", || {
            Box::new(continue_dev::ContinueConnector::new())
        }),
        ("gemini", || Box::new(gemini::GeminiConnector::new())),
        ("claude", || {
            Box::new(claude_code::ClaudeCodeConnector::new())
        }),
        ("clawdbot", || Box::new(clawdbot::ClawdbotConnector::new())),
        ("vibe", || Box::new(vibe::VibeConnector::new())),
        ("windsurf", || Box::new(windsurf::WindsurfConnector::new())),
        ("amp", || Box::new(amp::AmpConnector::new())),
        ("antigravity", || {
            Box::new(antigravity::AntigravityConnector::new())
        }),
        ("aider", || Box::new(aider::AiderConnector::new())),
        ("pi_agent", || Box::new(pi_agent::PiAgentConnector::new())),
        // Always registered: JSONL commit-log stores need no SQLite; the
        // SQLite backend is read only with the `pi-durable` feature.
        ("bonsai", || Box::new(pi_durable::BonsaiConnector::new())),
        ("pi_durable", || {
            Box::new(pi_durable::PiDurableConnector::new())
        }),
        ("prime_agent", || {
            Box::new(prime_agent::PrimeAgentConnector::new())
        }),
        ("omp", || Box::new(omp::OmpConnector::new())),
        ("factory", || Box::new(factory::FactoryConnector::new())),
        ("kimi", || Box::new(kimi::KimiConnector::new())),
        ("kiro", || Box::new(kiro::KiroConnector::new())),
        ("mcode", || Box::new(mcode::McodeConnector::new())),
        ("muse", || Box::new(muse::MuseConnector::new())),
        ("opencode", || Box::new(opencode::OpenCodeConnector::new())),
        ("openclaw", || Box::new(openclaw::OpenClawConnector::new())),
        ("openhands", || {
            Box::new(openhands::OpenHandsConnector::new())
        }),
        ("copilot", || Box::new(copilot::CopilotConnector::new())),
        ("copilot_cli", || {
            Box::new(copilot_cli::CopilotCliConnector::new())
        }),
        ("qwen", || Box::new(qwen::QwenConnector::new())),
        ("grok", || Box::new(grok::GrokConnector::new())),
        ("devin", || Box::new(devin::DevinConnector::new())),
    ];
    #[cfg(feature = "alma")]
    v.push(("alma", || Box::new(alma::AlmaConnector::new())));
    #[cfg(feature = "dsh")]
    v.push(("dsh", || Box::new(dsh::DshConnector::new())));
    #[cfg(feature = "grok-bot")]
    v.push(("grok_bot", || Box::new(grok_bot::GrokBotConnector::new())));
    #[cfg(feature = "codebuff")]
    v.push(("codebuff", || Box::new(codebuff::CodebuffConnector::new())));
    #[cfg(feature = "maka")]
    v.push(("maka", || Box::new(maka::MakaConnector::new())));
    #[cfg(feature = "t3code")]
    v.push(("t3code", || Box::new(t3code::T3CodeConnector::new())));
    #[cfg(feature = "zcode")]
    v.push(("zcode", || Box::new(zcode::ZCodeConnector::new())));
    v.push(("chatgpt", || Box::new(chatgpt::ChatGptConnector::new())));
    #[cfg(feature = "goose")]
    v.push(("goose", || Box::new(goose::GooseConnector::new())));
    #[cfg(feature = "crush")]
    v.push(("crush", || Box::new(crush::CrushConnector::new())));
    #[cfg(feature = "hermes")]
    v.push(("hermes", || Box::new(hermes::HermesConnector::new())));
    #[cfg(feature = "shelley")]
    v.push(("shelley", || Box::new(shelley::ShelleyConnector::new())));
    v
}
