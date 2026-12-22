//! Local coding-agent detection and session-history connectors.
//!
//! Two layers, both synchronous, local and read-only:
//!
//! - **Detection** (always available): [`detect_installed_agents`] runs
//!   filesystem probes for known coding agents and returns one stable,
//!   JSON-serializable report.
//! - **Connectors** (`connectors` feature; SQLite- and crypto-backed stores
//!   behind their own features, all of them via `all-connectors`): each
//!   connector reads one agent's session history into the normalized
//!   conversation model, with source discovery, provenance, streaming and
//!   resumable per-source ingestion. See `connectors::Connector` and
//!   `get_connector_factories`.
//!
//! ## Types
//!
//! The [`types`] module contains normalized types for representing agent conversations:
//! - [`DetectionResult`] — always available
//! - `NormalizedConversation`, `NormalizedMessage`, `NormalizedSnippet`
//!   — available with the `connectors` feature

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::uninlined_format_args, clippy::redundant_clone))]

mod claude_desktop;
#[cfg(feature = "connectors")]
pub mod connectors;
mod copilot_roots;
mod cursor_roots;
mod devin_roots;
mod hermes_roots;
mod mcode_paths;
mod omp_roots;
mod openclaw_roots;
pub mod types;

// Re-export core types at crate root for convenience.
pub use types::DetectionResult;
#[cfg(feature = "connectors")]
pub use types::{
    // Scan & provenance types
    LOCAL_SOURCE_ID,
    NormalizedConversation,
    NormalizedInvocation,
    NormalizedMessage,
    NormalizedSnippet,
    Origin,
    PathMapping,
    Platform,
    SourceKind,
    reindex_messages,
};
// Re-export connector infrastructure at crate root.
#[cfg(feature = "alma")]
pub use connectors::alma::{AlmaConnector, is_alma_container};
#[cfg(feature = "connectors")]
pub use connectors::chatgpt::ChatGptConnector;
#[cfg(feature = "codebuff")]
pub use connectors::codebuff::CodebuffConnector;
#[cfg(feature = "connectors")]
pub use connectors::craft_agent::CraftAgentConnector;
#[cfg(feature = "crush")]
pub use connectors::crush::CrushConnector;
#[cfg(feature = "connectors")]
pub use connectors::cursor::CursorConnector;
#[cfg(feature = "dsh")]
pub use connectors::dsh::DshConnector;
#[cfg(feature = "goose")]
pub use connectors::goose::GooseConnector;
#[cfg(feature = "grok-bot")]
pub use connectors::grok_bot::GrokBotConnector;
#[cfg(feature = "hermes")]
pub use connectors::hermes::{HermesConnector, HermesSessionDigest, HermesStoreRead};
#[cfg(feature = "maka")]
pub use connectors::maka::{MakaConnector, is_maka_container};
#[cfg(feature = "connectors")]
pub use connectors::mcode::McodeConnector;
#[cfg(feature = "mcode")]
pub use connectors::mcode::is_mcode_container;
#[cfg(feature = "connectors")]
pub use connectors::opencode::OpenCodeConnector;
#[cfg(feature = "connectors")]
pub use connectors::pi_durable::BonsaiConnector;
#[cfg(feature = "shelley")]
pub use connectors::shelley::ShelleyConnector;
#[cfg(feature = "t3code")]
pub use connectors::t3code::T3CodeConnector;
#[cfg(feature = "connectors")]
pub use connectors::token_extraction::{ExtractedTokenUsage, ModelInfo, TokenDataSource};
#[cfg(feature = "connectors")]
pub use connectors::transcript;
#[cfg(feature = "connectors")]
pub use connectors::usage_summary::{
    ConversationTokenUsage, TokenTotals, TokenUsageOverflow, summarize_conversation_usage,
};
#[cfg(feature = "zcode")]
pub use connectors::zcode::ZCodeConnector;
#[cfg(feature = "connectors")]
pub use connectors::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, PathTrie, ScanContext, ScanProgressTick,
    ScanRoot, SourceCompletion, SourceGroup, SourceGroupHooks, SourceScanHooks, UnreadSources,
    WorkspaceCache, aider::AiderConnector, amp::AmpConnector, antigravity::AntigravityConnector,
    claude_code::ClaudeCodeConnector, clawdbot::ClawdbotConnector, cline::ClineConnector,
    codex::CodexConnector, continue_dev::ContinueConnector, copilot::CopilotConnector,
    copilot_cli::CopilotCliConnector, devin::DevinConnector, estimate_tokens_from_content,
    extract_antigravity_tokens, extract_claude_code_tokens, extract_codex_tokens,
    extract_invocations_from_content_blocks, extract_tokens_for_agent, factory::FactoryConnector,
    file_modified_since, flatten_content, franken_detection_for_connector, gemini::GeminiConnector,
    get_connector_factories, grok::GrokConnector, kimi::KimiConnector, kiro::KiroConnector,
    muse::MuseConnector, normalize_model, omp::OmpConnector, openclaw::OpenClawConnector,
    openhands::OpenHandsConnector, parse_timestamp, percent_decode_utf8,
    pi_agent::PiAgentConnector, pi_durable::PiDurableConnector, prime_agent::PrimeAgentConnector,
    qwen::QwenConnector, token_extraction, unwrap_skill_invocations, vibe::VibeConnector,
    windsurf::WindsurfConnector,
};

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct AgentDetectOptions {
    /// Restrict detection to specific connector slugs (e.g. `["codex", "gemini"]`).
    ///
    /// When `None`, all known connectors are evaluated.
    pub only_connectors: Option<Vec<String>>,

    /// When false, omit entries that were not detected.
    pub include_undetected: bool,

    /// Optional per-connector root overrides for deterministic detection (tests/fixtures).
    pub root_overrides: Vec<AgentDetectRootOverride>,
}

#[derive(Debug, Clone)]
pub struct AgentDetectRootOverride {
    pub slug: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledAgentDetectionSummary {
    pub detected_count: usize,
    pub total_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledAgentDetectionEntry {
    /// Stable connector/agent identifier (e.g. `codex`, `claude`, `gemini`).
    pub slug: String,
    pub detected: bool,
    pub evidence: Vec<String>,
    pub root_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledAgentDetectionReport {
    pub format_version: u32,
    pub generated_at: String,
    pub installed_agents: Vec<InstalledAgentDetectionEntry>,
    pub summary: InstalledAgentDetectionSummary,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentDetectError {
    #[error("agent detection is disabled (compile with feature `agent-detect`)")]
    FeatureDisabled,

    #[error("unknown connector(s): {connectors:?}")]
    UnknownConnectors { connectors: Vec<String> },
}

const CODEX_SESSION_STORES: [&str; 2] = ["sessions", "archived_sessions"];

const KNOWN_CONNECTORS: &[&str] = &[
    "aider",
    "alma",
    "amp",
    "antigravity",
    "bonsai",
    "chatgpt",
    "claude",
    "clawdbot",
    "cline",
    "codebuff",
    "codex",
    "continue",
    "copilot_cli",
    "craft_agent",
    "crush",
    "cursor",
    "devin",
    "dsh",
    "factory",
    "gemini",
    "github-copilot",
    "goose",
    "grok",
    "grok_bot",
    "hermes",
    "kimi",
    "kiro",
    "maka",
    "mcode",
    "muse",
    "omp",
    "opencode",
    "openclaw",
    "openhands",
    "pi_agent",
    "pi_durable",
    "prime_agent",
    "qwen",
    "shelley",
    "t3code",
    "vibe",
    "windsurf",
    "zcode",
];

/// Resolve any known connector slug, alias, or emitted conversation `agent_slug`
/// (including qualified `openclaw/<agent>` slugs) to its canonical entry in
/// `KNOWN_CONNECTORS`.
#[must_use]
pub fn canonical_connector_slug(slug: &str) -> Option<&'static str> {
    let trimmed = slug.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "aider" | "aider-cli" => Some("aider"),
        "alma" => Some("alma"),
        "amp" | "amp-cli" => Some("amp"),
        "antigravity" | "agy" | "antigravity-cli" | "antigravity-ide" => Some("antigravity"),
        "chatgpt" | "chat-gpt" | "chatgpt-desktop" => Some("chatgpt"),
        // The connector emits `agent_slug = "claude_code"`; the registry's
        // public slug stays `claude`. Both must resolve.
        "claude" | "claude-code" | "claude_code" => Some("claude"),
        "clawdbot" | "clawd-bot" => Some("clawdbot"),
        "cline" => Some("cline"),
        "codebuff" | "freebuff" | "manicode" | "codebuff-lineage" => Some("codebuff"),
        "codex" | "codex-cli" => Some("codex"),
        "continue" | "continue-dev" | "continue_dev" => Some("continue"),
        "copilot_cli" | "copilot-cli" | "gh-copilot" => Some("copilot_cli"),
        "craft_agent" | "craft-agent" | "craft-agents" => Some("craft_agent"),
        "crush" | "charm-crush" => Some("crush"),
        "cursor" => Some("cursor"),
        "devin" | "devin-cli" => Some("devin"),
        "dsh" | "deepseek-harness" => Some("dsh"),
        "factory" | "factory-droid" => Some("factory"),
        "gemini" | "gemini-cli" => Some("gemini"),
        "github-copilot" | "github_copilot" | "copilot" | "copilot_vscode" | "copilot-vscode" => {
            Some("github-copilot")
        }
        "goose" | "goose-ai" => Some("goose"),
        "grok" | "grok-cli" | "grok-build" | "xai-grok" => Some("grok"),
        "grok_bot" | "grok-bot" => Some("grok_bot"),
        "hermes" | "hermes-agent" => Some("hermes"),
        "kimi" | "kimi-code" | "kimi-ai" => Some("kimi"),
        "kiro" | "kiro-cli" | "kirocli" => Some("kiro"),
        "muse" | "muse-code" | "muse_code" | "musecode" | "meta-muse" => Some("muse"),
        "omp" | "oh-my-pi" | "oh_my_pi" => Some("omp"),
        "opencode" | "open-code" => Some("opencode"),
        "openclaw" | "open-claw" => Some("openclaw"),
        s if s.starts_with("openclaw/") && !s["openclaw/".len()..].trim().is_empty() => {
            Some("openclaw")
        }
        "openhands" | "open-hands" => Some("openhands"),
        "pi_agent" | "pi-agent" | "piagent" | "pi_mono" | "pi-mono" => Some("pi_agent"),
        "bonsai" => Some("bonsai"),
        "pi_durable" | "pi-durable" | "pidurable" => Some("pi_durable"),
        "prime_agent" | "prime-agent" | "primeagent" => Some("prime_agent"),
        "qwen" | "qwen-code" | "qwen-cli" => Some("qwen"),
        "maka" => Some("maka"),
        "mcode" | "minimax-code" => Some("mcode"),
        "t3code" | "t3-code" => Some("t3code"),
        "shelley" | "shelley-db" => Some("shelley"),
        "vibe" | "vibe-cli" => Some("vibe"),
        "windsurf" => Some("windsurf"),
        "zcode" | "zcode-cli" | "zcode-desktop" => Some("zcode"),
        _ => None,
    }
}

fn normalize_slug(raw: &str) -> Option<String> {
    let slug = raw.trim().to_ascii_lowercase();
    if slug.is_empty() { None } else { Some(slug) }
}

fn canonical_or_normalized_slug(raw: &str) -> Option<String> {
    let normalized = normalize_slug(raw)?;
    Some(canonical_connector_slug(&normalized).map_or(normalized, std::string::ToString::to_string))
}

/// Expand a leading `~` in a configured path value.
///
/// Only a bare `~` or a `~/rest` (`~\rest` on Windows) prefix is expanded, the
/// way agents that document tilde support in their own env overrides do it;
/// `~user` has no portable meaning here and is preserved verbatim. When the
/// home directory is unknown the raw value survives rather than being silently
/// rooted at the process working directory.
pub(crate) fn expand_leading_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(home) = home {
        if trimmed == "~" {
            return home.to_path_buf();
        }
        if let Some(rest) = trimmed
            .strip_prefix("~/")
            .or_else(|| trimmed.strip_prefix("~\\"))
        {
            return home.join(rest);
        }
    }
    PathBuf::from(trimmed)
}

fn home_join(parts: &[&str]) -> Option<PathBuf> {
    let mut path = dirs::home_dir()?;
    for part in parts {
        path.push(part);
    }
    Some(path)
}

fn cwd_join(parts: &[&str]) -> Option<PathBuf> {
    let mut path = std::env::current_dir().ok()?;
    for part in parts {
        path.push(part);
    }
    Some(path)
}

/// Crush scans the current project independently of its global database.
pub(crate) fn crush_project_database() -> Option<PathBuf> {
    cwd_join(&[".crush", "crush.db"]).filter(|path| path.is_file())
}

/// Qwen's runtime store follows its own environment precedence, including
/// tilde expansion and paths relative to the process working directory.
/// Keep this shared by detection and scanning so relocated stores agree.
pub(crate) fn qwen_runtime_root_from_env() -> Option<PathBuf> {
    let raw = ["QWEN_RUNTIME_DIR", "QWEN_HOME"]
        .into_iter()
        .find_map(|key| std::env::var(key).ok().filter(|value| !value.is_empty()))?;
    let path = if raw == "~" {
        dirs::home_dir()?
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        let mut home = dirs::home_dir()?;
        for segment in rest.split(['/', '\\']).filter(|part| !part.is_empty()) {
            home.push(segment);
        }
        home
    } else {
        PathBuf::from(raw)
    };
    lexical_absolute(path)
}

fn lexical_absolute(path: PathBuf) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    // Storage resolves its runtime base lexically before filesystem lookup.
    // Canonicalizing instead would follow symlinks and require every prefix
    // to exist, potentially selecting a different store for `link/../root`.
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Some(normalized)
}

fn amp_xdg_probe_root_from_env_value(xdg_data_home: &str) -> Option<PathBuf> {
    let trimmed = xdg_data_home.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed).join("amp"))
}

fn amp_xdg_probe_root_from_env() -> Option<PathBuf> {
    std::env::var("XDG_DATA_HOME")
        .ok()
        .and_then(|value| amp_xdg_probe_root_from_env_value(&value))
}

fn dsh_home() -> Option<PathBuf> {
    let Some(raw) = std::env::var("DSH_HOME")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return home_join(&[".dsh"]);
    };
    let path = if raw == "~" {
        dirs::home_dir()?
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        dirs::home_dir()?.join(rest.trim_start_matches(std::path::is_separator))
    } else {
        PathBuf::from(raw)
    };
    lexical_absolute(path)
}

fn kiro_env_home() -> Option<PathBuf> {
    std::env::var_os("KIRO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Kiro 2.3 introduced `KIRO_HOME` for relocating its global state, including
/// the v2 CLI session store. A configured path replaces the default even when
/// missing; explicit scan and detection roots are handled separately.
#[cfg(feature = "connectors")]
pub(crate) fn kiro_home() -> Option<PathBuf> {
    kiro_env_home().or_else(|| home_join(&[".kiro"]))
}

/// Cline SDK histories are independent of the legacy extension task stores.
/// Match `resolveSessionDataDir` in Cline's shared storage paths: trim blank
/// overrides, keep literal tildes, and normalize joined paths without following
/// symlinks. Explicit scan/detection roots still take precedence over this.
pub(crate) fn cline_sdk_sessions_root() -> Option<PathBuf> {
    let read = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let path = read("CLINE_SESSION_DATA_DIR")
        .or_else(|| read("CLINE_DATA_DIR").map(|root| root.join("sessions")))
        .or_else(|| read("CLINE_DIR").map(|root| root.join("data/sessions")))
        .or_else(|| {
            // The SDK deliberately uses HOME first on every platform, then
            // USERPROFILE and the Windows drive/path pair before OS lookup.
            let home = read("HOME")
                .filter(|home| home != Path::new("~"))
                .or_else(|| read("USERPROFILE"))
                .or_else(|| {
                    let mut home = read("HOMEDRIVE")?.into_os_string();
                    home.push(read("HOMEPATH")?.as_os_str());
                    Some(PathBuf::from(home))
                })
                .or_else(|| {
                    dirs::home_dir().and_then(|home| {
                        home.to_str()
                            .map(str::trim)
                            .filter(|home| !home.is_empty() && *home != "~")
                            .map(PathBuf::from)
                    })
                })?;
            Some(home.join(".cline/data/sessions"))
        })?;

    // Node's path.join removes `..` lexically. Canonicalization would resolve
    // symlinks first and would require missing intermediate paths to exist.
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if normalized.file_name().is_some_and(|name| name != "..") {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    Some(normalized)
}

// VS Code's server.main.ts places User data under <server folder>/data.
const CLINE_SERVER_FOLDERS: [&str; 5] = [
    ".vscode-server",
    ".vscode-server-insiders",
    ".cursor-server",
    ".vscodium-server",
    ".vscodium-server-insiders",
];

fn cline_storage_probe_roots_from_home(home: &std::path::Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for ext in ["saoudrizwan.claude-dev", "rooveterinaryinc.roo-cline"] {
        roots.push(home.join(".config/Code/User/globalStorage").join(ext));
        roots.push(
            home.join(".config/Code - Insiders/User/globalStorage")
                .join(ext),
        );
        roots.push(home.join(".config/VSCodium/User/globalStorage").join(ext));
        roots.push(home.join(".config/Cursor/User/globalStorage").join(ext));
        roots.push(
            home.join("Library/Application Support/Code/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("Library/Application Support/Code - Insiders/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("Library/Application Support/VSCodium/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("Library/Application Support/Cursor/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("AppData/Roaming/Code/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("AppData/Roaming/Code - Insiders/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("AppData/Roaming/VSCodium/User/globalStorage")
                .join(ext),
        );
        roots.push(
            home.join("AppData/Roaming/Cursor/User/globalStorage")
                .join(ext),
        );
        for server in CLINE_SERVER_FOLDERS {
            roots.push(home.join(server).join("data/User/globalStorage").join(ext));
        }
    }
    roots
}

/// Aider passes its configured chat-history filename to Python's Path as-is.
/// Keep a relative name tied to the caller's working directory.
pub(crate) fn aider_env_history_file() -> Option<PathBuf> {
    let raw = std::env::var_os("AIDER_CHAT_HISTORY_FILE").filter(|value| !value.is_empty())?;
    std::path::absolute(raw).ok()
}

/// Continue's native global-home override, shared by detection and ingestion.
/// `core/util/paths.ts` resolves relative paths against CWD and treats `~`
/// literally. An empty value selects the ordinary home-directory default.
pub(crate) fn continue_env_global_dir() -> Option<PathBuf> {
    let raw = std::env::var_os("CONTINUE_GLOBAL_DIR").filter(|value| !value.is_empty())?;
    let root = PathBuf::from(raw);
    Some(if root.is_absolute() {
        root
    } else {
        std::env::current_dir().unwrap_or_default().join(root)
    })
}

/// Codebuff / Freebuff's native config-directory override, shared by
/// detection and ingestion. Both shipped binaries resolve their config root
/// through `cli/src/utils/config-dir.ts`: a non-empty `FREEBUFF_CONFIG_DIR`
/// replaces `~/.config/manicode` verbatim, and a relative value makes the CLI
/// refuse to start, so it never holds history. Only absolute values apply.
pub(crate) fn codebuff_env_config_dir() -> Option<PathBuf> {
    codebuff_config_dir_from(std::env::var_os("FREEBUFF_CONFIG_DIR"))
}

fn codebuff_config_dir_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(raw?);
    path.is_absolute().then_some(path)
}

#[allow(clippy::too_many_lines)]
fn env_override_roots(slug: &str) -> Option<Vec<PathBuf>> {
    let read = |key: &str| std::env::var(key).ok().map(|v| v.trim().to_string());
    let read_path = |key: &str| read(key).filter(|v| !v.is_empty()).map(PathBuf::from);

    match slug {
        "codebuff" => {
            if let Some(root) = read("CASS_CODEBUFF_DATA_ROOT").filter(|root| !root.is_empty()) {
                return Some(vec![expand_leading_tilde(
                    &root,
                    dirs::home_dir().as_deref(),
                )]);
            }
            // The native override replaces the default store for both
            // binaries; a configured but missing directory does not fall
            // back to `~/.config/manicode`.
            Some(vec![codebuff_env_config_dir()?.join("projects")])
        }
        "aider" => {
            if let Some(root) = read_path("CASS_AIDER_DATA_ROOT") {
                return Some(vec![root]);
            }
            let file = aider_env_history_file()?;
            Some(file.is_file().then_some(file).into_iter().collect())
        }
        "antigravity" => {
            let root = read("CASS_ANTIGRAVITY_DATA_ROOT")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![PathBuf::from(root)])
        }
        "kiro" => {
            let home = kiro_env_home()?;
            // A configured but missing or invalid home remains an explicit
            // override, so detection cannot fall back to another profile.
            Some(
                [home.join("sessions/cli"), home]
                    .into_iter()
                    .filter(|path| path.is_dir())
                    .collect(),
            )
        }
        "claude" => claude_env_override_roots(read("CLAUDE_CONFIG_DIR").as_deref()),
        "cline" => {
            ["CLINE_SESSION_DATA_DIR", "CLINE_DATA_DIR", "CLINE_DIR"]
                .into_iter()
                .find_map(read_path)?;
            // Only the SDK store moves. Existing extension UI/API task
            // histories remain independently discoverable after migration.
            Some(default_probe_roots(slug))
        }
        "continue" => {
            // Continue resolves this global home relative to the process CWD,
            // without shell-style tilde expansion. It replaces the default
            // store even when the configured directory has not been created.
            let root = continue_env_global_dir()?;
            Some(
                [root.join("sessions"), root]
                    .into_iter()
                    .filter(|path| path.is_dir())
                    .collect(),
            )
        }
        "devin" => {
            // Mirrors DevinConnector's CASS_DEVIN_DATA_ROOT resolution (the
            // sessions.db file, its `cli` dir, or the `devin` data root) so a
            // relocated store is detected exactly where it is scanned.
            let root = read("CASS_DEVIN_DATA_ROOT")?;
            if root.is_empty() {
                return None;
            }
            let root = PathBuf::from(root);
            if root.extension().is_some_and(|ext| ext == "db") {
                return Some(vec![root]);
            }
            Some(vec![
                root.join("sessions.db"),
                root.join("cli").join("sessions.db"),
                root,
            ])
        }
        "codex" => {
            let root = read("CODEX_HOME")?;
            if root.is_empty() {
                return None;
            }
            Some(
                CODEX_SESSION_STORES
                    .map(|store| Path::new(&root).join(store))
                    .into(),
            )
        }
        "crush" => {
            let global = read_path("CRUSH_SQLITE_DB").filter(|path| path.is_file())?;
            let project = crush_project_database().filter(|path| path != &global);
            Some(std::iter::once(global).chain(project).collect())
        }
        "cursor" => {
            let projects = read_path("CASS_CURSOR_PROJECTS_ROOT");
            if projects.is_none() && cursor_roots::cli_config_override().is_none() {
                return None;
            }
            // Replacing the CLI chat store and replacing IDE Agent transcripts
            // are independent. A broad ~/.cursor probe would revive old chats.
            let projects = projects.or_else(|| home_join(&[".cursor", "projects"]));
            let mut roots: Vec<_> = projects.filter(|p| p.is_dir()).into_iter().collect();
            let agent_home = home_join(&[".cursor"]);
            for root in default_probe_roots(slug) {
                if Some(&root) != agent_home.as_ref() && !roots.contains(&root) {
                    roots.push(root);
                }
            }
            Some(roots)
        }
        "gemini" => {
            if let Some(root) = read_path("GEMINI_HOME") {
                // The explicit store selection can be a single watched file.
                let admitted = root.is_dir() || (root.is_file() && is_gemini_session_file(&root));
                return Some(admitted.then_some(root).into_iter().collect());
            }
            // The CLI's homedir() treats this literal path as an alternative
            // home. The regular and sandbox-exec histories can coexist there.
            let home = std::env::var_os("GEMINI_CLI_HOME").filter(|p| !p.is_empty())?;
            let home = PathBuf::from(home);
            Some(
                [home.join(".gemini/tmp"), home.join(".cache/.gemini/tmp")]
                    .into_iter()
                    .filter(|p| p.is_dir())
                    .collect(),
            )
        }
        "hermes" => {
            if let Some(db) = read_path("HERMES_SQLITE_DB").filter(|path| path.is_file()) {
                return Some(vec![db]);
            }
            let roots = hermes_roots::probe_databases(&read_path("HERMES_HOME")?);
            (!roots.is_empty()).then_some(roots)
        }
        "kimi" => {
            let root = read("KIMI_CODE_HOME")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![PathBuf::from(root).join("sessions")])
        }
        "qwen" => {
            let root = qwen_runtime_root_from_env()?;
            // The runtime override replaces the default store even when it
            // is absent. Native histories live in projects; tmp is legacy.
            Some(
                [root.join("projects"), root.join("tmp"), root]
                    .into_iter()
                    .filter(|path| path.is_dir())
                    .collect(),
            )
        }
        "openhands" => {
            let root = read("CASS_OPENHANDS_DATA_ROOT")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![PathBuf::from(root)])
        }
        "opencode" => {
            // The legacy storage root and SQLite databases are independent.
            // SQLite overrides add a candidate; they never hide default DBs.
            let mut roots: Vec<_> = [
                read_path("OPENCODE_SQLITE_DB").filter(|path| path.is_file()),
                read_path("OPENCODE_STORAGE_ROOT").filter(|path| path.is_dir()),
            ]
            .into_iter()
            .flatten()
            .collect();
            if roots.is_empty() {
                return None;
            }
            for root in default_probe_roots(slug) {
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
            Some(roots)
        }
        "pi_agent" => {
            // A sessions-only override is additive: the connector still
            // scans ~/.pi/agent unless PI_CODING_AGENT_DIR pins its home.
            // Keep that fallback even when PI_SESSIONS_DIR does not exist.
            let mut roots = Vec::new();
            if let Some(sessions) = read("PI_SESSIONS_DIR").filter(|v| !v.is_empty()) {
                roots.push(PathBuf::from(sessions));
            }
            if let Some(agent) = read("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
                roots.push(PathBuf::from(agent).join("sessions"));
            } else if !roots.is_empty() {
                roots.extend(default_probe_roots(slug));
            }
            (!roots.is_empty()).then_some(roots)
        }
        "pi_durable" => {
            // The durable host keeps its stores under the same agent dir.
            let root = read("PI_CODING_AGENT_DIR")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![
                expand_leading_tilde(&root, dirs::home_dir().as_deref())
                    .join("experimental")
                    .join("durable-sessions"),
            ])
        }
        "prime_agent" => {
            // Prime's own precedence: PRIME_AGENT_SESSION_DIR (direct
            // sessions dir) > legacy PRIME_AGENT_CODING_AGENT_SESSION_DIR >
            // PRIME_AGENT_CODING_AGENT_DIR (agent home; sessions beneath).
            // Prime expands a leading `~` in all three, so detection must
            // resolve the same directory the connector will scan.
            let home = dirs::home_dir();
            let expand = |raw: &str| expand_leading_tilde(raw, home.as_deref());
            if let Some(dir) = read("PRIME_AGENT_SESSION_DIR").filter(|v| !v.is_empty()) {
                return Some(vec![expand(&dir)]);
            }
            if let Some(dir) =
                read("PRIME_AGENT_CODING_AGENT_SESSION_DIR").filter(|v| !v.is_empty())
            {
                return Some(vec![expand(&dir)]);
            }
            let root = read("PRIME_AGENT_CODING_AGENT_DIR")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![expand(&root).join("sessions")])
        }
        "goose" => {
            let explicit_db = read_path("GOOSE_SQLITE_DB");
            let explicit_root = read_path("GOOSE_PATH_ROOT");
            if explicit_db.is_none() && explicit_root.is_none() {
                return None;
            }
            let mut sessions: Vec<_> = explicit_root
                .map(|root| root.join("data/sessions"))
                .into_iter()
                .collect();
            if let Some(data) = dirs::data_local_dir() {
                sessions.push(data.join("goose/sessions"));
            }
            if let Some(home) = dirs::home_dir() {
                sessions.push(home.join(".local/share/goose/sessions"));
                sessions.push(home.join(".goose/sessions"));
            }
            let mut seen = HashSet::new();
            sessions.retain(|path| seen.insert(path.clone()));

            // SQLite and legacy JSONL select their fallbacks independently.
            // In particular, a missing GOOSE_PATH_ROOT must not mask an
            // explicit database, nor may that DB hide default JSONL history.
            let db = explicit_db
                .into_iter()
                .chain(sessions.iter().map(|root| root.join("sessions.db")))
                .find(|path| path.is_file());
            let directory = sessions.into_iter().find(|path| path.is_dir());
            let roots: Vec<_> = db.into_iter().chain(directory).collect();
            (!roots.is_empty()).then_some(roots)
        }
        "muse" => {
            let root = read("CASS_MUSE_DATA_ROOT")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![PathBuf::from(root)])
        }
        "grok" => {
            // Mirrors GrokConnector::base_root(): scans honor $GROK_HOME,
            // so detection must too — otherwise a relocated install reports
            // not-found while scan finds sessions.
            let root = read("GROK_HOME")?;
            if root.is_empty() {
                return None;
            }
            let root = PathBuf::from(root);
            Some(vec![
                root.join("sessions"),
                root.join("agent-host/sessions"),
                root,
            ])
        }
        "grok_bot" => {
            let root = read("CASS_GROK_BOT_DATA_ROOT")?;
            if root.trim().is_empty() {
                return None;
            }
            Some(vec![expand_leading_tilde(
                &root,
                dirs::home_dir().as_deref(),
            )])
        }
        "omp" => {
            let root = read("CASS_OMP_DATA_ROOT")?;
            if root.is_empty() {
                return None;
            }
            Some(vec![PathBuf::from(root)])
        }
        _ => None,
    }
}

/// Path admission shared by Gemini detection and session scanning.
fn is_gemini_session_file(path: &Path) -> bool {
    gemini_subagent_path_identity(path).is_some()
        || (path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("session-"))
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("jsonl")
                })
            && path
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                == Some("chats"))
}

/// Native delegated histories live one level below `chats`, under the full
/// sanitized parent ID. Their filenames contain the full sanitized agent ID.
/// Schema validation belongs to the connector; detection only admits this
/// producer-owned shape, never a parentless arbitrary JSONL file.
fn gemini_subagent_path_identity(path: &Path) -> Option<(&str, &str)> {
    if !path.extension()?.to_str()?.eq_ignore_ascii_case("jsonl") {
        return None;
    }
    let parent = path.parent()?;
    if parent.parent()?.file_name()? != "chats" {
        return None;
    }
    let parent_id = parent.file_name()?.to_str()?;
    let agent_id = path.file_stem()?.to_str()?;
    let safe_component = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    (safe_component(parent_id) && safe_component(agent_id)).then_some((parent_id, agent_id))
}

/// Claude Code detection roots when `CLAUDE_CONFIG_DIR` is set (cass #448).
///
/// Mirrors `ClaudeCodeConnector::projects_root_resolved`: an explicit
/// `CLAUDE_CONFIG_DIR` REPLACES the default roots, and the connector scans
/// `$CLAUDE_CONFIG_DIR/projects`. Both the projects dir and the config dir
/// itself are probed so a freshly redirected profile with no sessions yet is
/// still reported as installed (the scan then simply finds nothing).
fn claude_env_override_roots(claude_config_dir: Option<&str>) -> Option<Vec<PathBuf>> {
    let root = claude_config_dir?.trim();
    if root.is_empty() {
        return None;
    }
    let root = PathBuf::from(root);
    Some(vec![root.join("projects"), root])
}

/// Claude Code default detection roots (cass #448).
///
/// `XDG_CONFIG_HOME` is additive, not a replacement: the connector's resolver
/// scans `$XDG_CONFIG_HOME/claude-code/projects` when the variable is set, and
/// `~/.claude` users who export `XDG_CONFIG_HOME` globally (common on Linux)
/// must stay detected too.
fn claude_default_probe_roots(
    xdg_config_home: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(xdg) = xdg_config_home {
        out.push(xdg.join("claude-code"));
    }
    if let Some(home) = home {
        out.push(home.join(".claude"));
        out.push(home.join(".config").join("claude"));
        let default_xdg = home.join(".config/claude-code");
        if !out.contains(&default_xdg) {
            out.push(default_xdg);
        }
    }
    out.extend(claude_desktop::native_roots(xdg_config_home, home));
    out
}

#[allow(clippy::too_many_lines)]
fn default_probe_roots(slug: &str) -> Vec<PathBuf> {
    fn maybe_push(out: &mut Vec<PathBuf>, parts: &[&str]) {
        if let Some(path) = home_join(parts) {
            out.push(path);
        }
    }

    let mut out = Vec::new();

    match slug {
        "maka" => {
            if let Some(config) = dirs::config_dir() {
                out.extend(["Maka", "maka"].map(|name| config.join(name).join("workspaces")));
            }
        }
        "alma" => out.extend(alma_database()),
        "mcode" => out.extend(mcode_paths::data_root()),
        "t3code" => out.extend(t3_home()),
        "craft_agent" => out.extend(craft_config_dir()),
        "aider" => {
            maybe_push(&mut out, &[".aider.chat.history.md"]);
            maybe_push(&mut out, &[".aider"]);
            if let Some(cwd_marker) = cwd_join(&[".aider.chat.history.md"]) {
                out.push(cwd_marker);
            }
        }
        "amp" => {
            if let Some(path) = amp_xdg_probe_root_from_env() {
                out.push(path);
            }
            maybe_push(&mut out, &[".local", "share", "amp"]);
            maybe_push(&mut out, &["Library", "Application Support", "amp"]);
            maybe_push(&mut out, &["AppData", "Roaming", "amp"]);
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "Code",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "Code",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "Code",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "sourcegraph.amp",
                ],
            );
        }
        "chatgpt" => {
            maybe_push(
                &mut out,
                &["Library", "Application Support", "com.openai.chat"],
            );
        }
        "codebuff" => {
            maybe_push(&mut out, &[".config", "manicode", "projects"]);
        }
        "claude" => {
            let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| !path.as_os_str().is_empty());
            out.extend(claude_default_probe_roots(
                xdg_config_home.as_deref(),
                dirs::home_dir().as_deref(),
            ));
        }
        "clawdbot" => {
            maybe_push(&mut out, &[".clawdbot"]);
            maybe_push(&mut out, &[".clawdbot", "sessions"]);
        }
        "cline" => {
            if let Some(sessions) = cline_sdk_sessions_root().filter(|path| path.is_dir()) {
                out.push(sessions);
            }
            if let Some(home) = dirs::home_dir() {
                out.extend(cline_storage_probe_roots_from_home(&home));
            }
        }
        "codex" => {
            for store in CODEX_SESSION_STORES {
                maybe_push(&mut out, &[".codex", store]);
            }
        }
        "continue" => {
            maybe_push(&mut out, &[".continue", "sessions"]);
            maybe_push(&mut out, &[".continue"]);
        }
        "copilot_cli" => {
            maybe_push(&mut out, &[".copilot", "session-state"]);
            maybe_push(&mut out, &[".copilot", "history-session-state"]);
            maybe_push(&mut out, &[".config", "gh-copilot"]);
            maybe_push(&mut out, &[".config", "gh", "copilot"]);
            maybe_push(&mut out, &[".local", "share", "github-copilot"]);
        }
        "crush" => {
            maybe_push(&mut out, &[".crush"]);
            maybe_push(&mut out, &[".crush", "crush.db"]);
            if let Some(db) = crush_project_database().filter(|path| !out.contains(path)) {
                out.push(db);
            }
        }
        "cursor" => {
            maybe_push(&mut out, &[".cursor"]);
            if let Some(chats) = cursor_roots::cli_config_dir().map(|dir| dir.join("chats"))
                && chats.is_dir()
            {
                out.push(chats);
            }
            maybe_push(&mut out, &[".config", "Cursor"]);
            maybe_push(&mut out, &[".config", "Cursor", "User"]);
            maybe_push(
                &mut out,
                &["Library", "Application Support", "Cursor", "User"],
            );
            maybe_push(&mut out, &["AppData", "Roaming", "Cursor", "User"]);
        }
        "devin" => out.extend(devin_roots::default_roots().probe_paths()),
        "factory" => {
            maybe_push(&mut out, &[".factory"]);
            maybe_push(&mut out, &[".factory", "sessions"]);
            maybe_push(&mut out, &[".factory-droid"]);
            maybe_push(&mut out, &[".config", "factory-droid"]);
        }
        "antigravity" => {
            // Two products, two stores (cass #454): the Antigravity IDE
            // (`~/.gemini/antigravity`) and the `agy` CLI
            // (`~/.gemini/antigravity-cli`). The connector scans both.
            maybe_push(&mut out, &[".gemini", "antigravity", "conversations"]);
            maybe_push(&mut out, &[".gemini", "antigravity", "brain"]);
            maybe_push(&mut out, &[".gemini", "antigravity"]);
            maybe_push(&mut out, &[".gemini", "antigravity-cli", "conversations"]);
            maybe_push(&mut out, &[".gemini", "antigravity-cli", "brain"]);
            maybe_push(&mut out, &[".gemini", "antigravity-cli"]);
        }
        "gemini" => {
            maybe_push(&mut out, &[".gemini"]);
            maybe_push(&mut out, &[".cache", ".gemini", "tmp"]);
            maybe_push(&mut out, &[".config", "gemini"]);
        }
        "github-copilot" => {
            maybe_push(&mut out, &[".github-copilot"]);
            maybe_push(&mut out, &[".config", "github-copilot"]);
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "Code",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    ".config",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "Code",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "Code",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "Code - Insiders",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            maybe_push(
                &mut out,
                &[
                    "AppData",
                    "Roaming",
                    "VSCodium",
                    "User",
                    "globalStorage",
                    "github.copilot-chat",
                ],
            );
            out.extend(copilot_roots::native_history_roots());
        }
        "goose" => {
            // The connector checks the platform data directory before the
            // HOME fallbacks. On Linux this honors XDG_DATA_HOME; on macOS
            // and Windows it reaches the native application-data store.
            if let Some(data) = dirs::data_local_dir() {
                out.push(data.join("goose/sessions"));
            }
            maybe_push(&mut out, &[".local", "share", "goose", "sessions"]);
            maybe_push(&mut out, &[".config", "goose"]);
            maybe_push(&mut out, &[".goose", "sessions"]);
            maybe_push(&mut out, &[".goose"]);
            let mut seen = HashSet::new();
            out.retain(|path| seen.insert(path.clone()));
        }
        "grok" => {
            // xAI Grok CLI / Grok Build TUI keep their state under ~/.grok/.
            // Probe the legacy and unified agent-host sessions directories first,
            // then the parent so detection still fires for fresh installs that
            // haven't created a session yet. The auth.json file is universally
            // present once `grok` has been authenticated and is a useful
            // additional probe target for accounts that wipe sessions between
            // runs.
            maybe_push(&mut out, &[".grok", "sessions"]);
            maybe_push(&mut out, &[".grok", "agent-host", "sessions"]);
            maybe_push(&mut out, &[".grok", "auth.json"]);
            maybe_push(&mut out, &[".grok"]);
        }
        "grok_bot" => {
            maybe_push(
                &mut out,
                &[
                    "Library",
                    "Application Support",
                    "Grok Bot",
                    "sand-client-persistence",
                ],
            );
        }
        "hermes" => {
            for home in hermes_roots::default_homes() {
                let mut stores = hermes_roots::probe_databases(&home);
                if !stores.is_empty() {
                    if !stores.contains(&home) {
                        stores.push(home);
                    }
                    return stores;
                }
                out.push(home.join("state.db"));
                out.push(home);
            }
        }
        "kimi" => {
            // Modern Kimi Code (0.28+) stores sessions under ~/.kimi-code/;
            // probe it first so detection surfaces the current layout. The
            // legacy ~/.kimi/ layout is retained for older installs.
            maybe_push(&mut out, &[".kimi-code", "sessions"]);
            maybe_push(&mut out, &[".kimi-code"]);
            maybe_push(&mut out, &[".kimi", "sessions"]);
            maybe_push(&mut out, &[".kimi"]);
        }
        "muse" => {
            // Meta's Muse Code CLI (Aug 2026). Layout per a field report
            // (issue #15): XDG data dir holds sessions, XDG config holds
            // auth. Probe the sessions tree first (highest-signal), then
            // auth.json (present once authenticated, survives session
            // wipes), then the parents. macOS placement is unverified —
            // XDG paths only until confirmed.
            maybe_push(&mut out, &[".local", "share", "muse", "sessions"]);
            maybe_push(&mut out, &[".config", "muse", "auth.json"]);
            maybe_push(&mut out, &[".local", "share", "muse"]);
            maybe_push(&mut out, &[".config", "muse"]);
        }
        "zcode" => {
            maybe_push(&mut out, &[".zcode", "cli", "db", "db.sqlite"]);
        }
        "opencode" => {
            // The canonical v1.2+ SQLite database. Probed first so diagnostic
            // output surfaces the data file (not the sibling config directory)
            // whenever it exists. See cass issue #188 — `~/.config/opencode/`
            // is the config dir and does NOT hold session data.
            maybe_push(&mut out, &[".local", "share", "opencode", "opencode.db"]);
            maybe_push(&mut out, &[".local", "share", "opencode"]);
            maybe_push(&mut out, &[".config", "opencode", "opencode.db"]);
            maybe_push(&mut out, &[".config", "opencode"]);
            // SQLite and legacy storage also use platform-native data and
            // config directories. Omitting these would let direct scans find
            // histories that a detection-gated host never attempts to read.
            for root in [dirs::data_local_dir(), dirs::config_dir()]
                .into_iter()
                .flatten()
            {
                for candidate in [root.join("opencode/opencode.db"), root.join("opencode")] {
                    if !out.contains(&candidate) {
                        out.push(candidate);
                    }
                }
            }
        }
        "openclaw" => {
            if let Some(state_dir) = openclaw_roots::state_dir() {
                if state_dir.is_dir() {
                    out.push(state_dir.clone());
                }
                out.push(state_dir.join("agents"));
            }
        }
        "openhands" => {
            maybe_push(&mut out, &[".openhands", "conversations"]);
            maybe_push(&mut out, &[".openhands"]);
            maybe_push(&mut out, &[".openhands-state", "sessions"]);
            maybe_push(&mut out, &[".openhands-state", "users"]);
        }
        "omp" => {
            // Use the scanner's profile-aware root policy even in a
            // detection-only build. In particular, PI_CODING_AGENT_DIR is
            // ignored under a named profile and CASS_OMP_DATA_ROOT replaces
            // native locations.
            let roots =
                omp_roots::homes_from(dirs::home_dir().as_deref(), &|key| std::env::var(key).ok());
            let mut seen = HashSet::new();
            for (root, _) in roots {
                for candidate in [root.join("sessions"), root] {
                    if seen.insert(candidate.clone()) {
                        out.push(candidate);
                    }
                }
            }
        }
        "pi_agent" => {
            maybe_push(&mut out, &[".pi", "agent", "sessions"]);
        }
        "dsh" => out.extend(dsh_home()),
        "bonsai" => {
            if let Some(config) = dirs::config_dir() {
                out.push(config.join("Bonsai/config/agent/sessions"));
            }
        }
        "pi_durable" => {
            maybe_push(
                &mut out,
                &[".pi", "agent", "experimental", "durable-sessions"],
            );
        }
        "prime_agent" => {
            maybe_push(&mut out, &[".prime", "agent", "sessions"]);
            maybe_push(&mut out, &[".prime", "agent"]);
        }
        "kiro" => {
            #[cfg(feature = "kiro-sqlite")]
            if let Some(root) = dirs::data_local_dir() {
                out.push(
                    root.join(if cfg!(windows) {
                        "Kiro-Cli"
                    } else {
                        "kiro-cli"
                    })
                    .join("data.sqlite3"),
                );
            }
            maybe_push(&mut out, &[".kiro", "sessions", "cli"]);
            maybe_push(&mut out, &[".kiro"]);
        }
        "shelley" => {
            // Display/probe hints only: Shelley detection never trusts bare
            // path existence — entry_from_detect routes the slug through
            // schema-aware admission (cass gh#415).
            maybe_push(&mut out, &[".config", "shelley", "shelley.db"]);
            if let Some(cwd_db) = cwd_join(&["shelley.db"]) {
                out.push(cwd_db);
            }
            maybe_push(&mut out, &["shelley.db"]);
        }
        "qwen" => {
            maybe_push(&mut out, &[".qwen", "projects"]);
            maybe_push(&mut out, &[".qwen", "tmp"]);
            maybe_push(&mut out, &[".qwen"]);
        }
        "vibe" => {
            maybe_push(&mut out, &[".vibe"]);
            maybe_push(&mut out, &[".vibe", "logs", "session"]);
        }
        "windsurf" => {
            maybe_push(&mut out, &[".windsurf", "transcripts"]);
            maybe_push(&mut out, &[".windsurf"]);
            maybe_push(&mut out, &[".config", "windsurf"]);
        }
        _ => {}
    }

    out
}

fn detect_roots(
    slug: &'static str,
    roots: &[PathBuf],
    source_label: &str,
) -> InstalledAgentDetectionEntry {
    let mut detected = false;
    let mut evidence: Vec<String> = Vec::new();
    let mut root_paths: Vec<String> = Vec::new();

    if roots.is_empty() {
        evidence.push("no probe roots available".to_string());
    }

    for root in roots {
        let root_str = root.display().to_string();
        if root.exists() {
            detected = true;
            root_paths.push(root_str.clone());
            evidence.push(format!("{source_label} root exists: {root_str}"));
        } else {
            evidence.push(format!("{source_label} root missing: {root_str}"));
        }
    }

    // Preserve probe order — probes are already arranged by priority
    // (see default_probe_roots), so the first existing root is the most
    // preferred display path. A lexicographic sort would cause config
    // directories to shadow data directories — e.g. `.config/opencode`
    // would mask `.local/share/opencode/opencode.db` (cass issue #188).
    InstalledAgentDetectionEntry {
        slug: slug.to_string(),
        detected,
        evidence,
        root_paths,
    }
}

/// Schema-aware detection for Shelley: path existence is never sufficient
/// because any SQLite file could be named `shelley.db` (and a real Shelley
/// database can have any name). Candidates are opened read-only and admitted
/// only on the Shelley schema signature (cass gh#415).
fn shelley_detection_entry(roots: Option<&[PathBuf]>) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "shelley")]
    {
        let mut detected = false;
        let mut evidence: Vec<String> = Vec::new();
        let mut root_paths: Vec<String> = Vec::new();
        let candidates: Vec<(PathBuf, bool)> = roots
            .map_or_else(connectors::shelley::detection_candidates, |roots| {
                roots.iter().map(|root| (root.clone(), true)).collect()
            });
        if candidates.is_empty() {
            evidence.push("no Shelley candidate databases available".to_string());
        }
        for (path, explicit) in candidates {
            let file = if path.is_dir() {
                path.join("shelley.db")
            } else {
                path
            };
            let file_display = file.display().to_string();
            if !file.is_file() {
                evidence.push(format!("candidate missing: {file_display}"));
                continue;
            }
            match connectors::shelley::probe_candidate(&file, explicit) {
                Ok(()) => {
                    detected = true;
                    root_paths.push(file_display.clone());
                    evidence.push(format!("schema-admitted Shelley database: {file_display}"));
                }
                Err(err) => {
                    evidence.push(format!("candidate rejected ({file_display}): {err:#}"));
                }
            }
        }
        InstalledAgentDetectionEntry {
            slug: "shelley".to_string(),
            detected,
            evidence,
            root_paths,
        }
    }
    #[cfg(not(feature = "shelley"))]
    {
        let _ = roots;
        InstalledAgentDetectionEntry {
            slug: "shelley".to_string(),
            detected: false,
            evidence: vec!["compiled without the `shelley` cargo feature".to_string()],
            root_paths: Vec::new(),
        }
    }
}

/// `ZCode` requires its own schema signature, including when a caller supplies
/// an explicit database path. A missing Cargo feature must not degrade this
/// into path-existence-only detection of arbitrary SQLite stores.
fn zcode_detection_entry(roots: Option<&[PathBuf]>) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "zcode")]
    {
        let candidates = roots.map_or_else(
            || {
                ZCodeConnector::configured_db_path()
                    .into_iter()
                    .collect::<Vec<_>>()
            },
            |roots| {
                roots
                    .iter()
                    .flat_map(|root| ZCodeConnector::db_paths_for_root(root))
                    .collect()
            },
        );
        let mut seen = HashSet::new();
        let root_paths = candidates
            .into_iter()
            .filter(|path| seen.insert(path.clone()) && connectors::zcode::is_zcode_database(path))
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        InstalledAgentDetectionEntry {
            slug: "zcode".into(),
            detected: !root_paths.is_empty(),
            evidence: root_paths
                .iter()
                .map(|path| format!("ZCode schema: {path}"))
                .collect(),
            root_paths,
        }
    }
    #[cfg(not(feature = "zcode"))]
    {
        let _ = roots;
        InstalledAgentDetectionEntry {
            slug: "zcode".into(),
            detected: false,
            root_paths: Vec::new(),
            evidence: vec!["compiled without the `zcode` cargo feature".into()],
        }
    }
}

// Only the macOS 0.4.977 location has been verified. On other platforms a
// caller can select the database explicitly and pass the same schema check.
pub(crate) fn alma_database() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        dirs::config_dir().map(|dir| dir.join("alma/chat_threads.db"))
    } else {
        None
    }
}

fn alma_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "alma")]
    {
        detect_roots(
            "alma",
            &connectors::alma::detect_paths(roots),
            "Alma schema",
        )
    }
    #[cfg(not(feature = "alma"))]
    {
        let _ = roots;
        InstalledAgentDetectionEntry {
            slug: "alma".into(),
            detected: false,
            evidence: vec!["compiled without the `alma` cargo feature".into()],
            root_paths: Vec::new(),
        }
    }
}

fn t3_home() -> Option<PathBuf> {
    let home = dirs::home_dir();
    if let Some(raw) = std::env::var("T3CODE_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let path = expand_leading_tilde(&raw, home.as_deref());
        return if path.is_absolute() {
            Some(path)
        } else {
            std::env::current_dir().ok().map(|cwd| cwd.join(path))
        };
    }
    home.map(|dir| dir.join(".t3"))
}

fn mcode_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    let found = roots
        .iter()
        .filter(|root| {
            #[cfg(feature = "mcode")]
            if connectors::mcode::has_local_catalog(root) {
                return true;
            }
            mcode_paths::has_session(root)
        })
        .cloned()
        .collect::<Vec<_>>();
    detect_roots("mcode", &found, "MiniMax Code v2 sessions")
}

fn maka_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "maka")]
    {
        detect_roots(
            "maka",
            &connectors::maka::detect_paths(roots),
            "Maka schema",
        )
    }
    #[cfg(not(feature = "maka"))]
    {
        let _ = roots;
        InstalledAgentDetectionEntry {
            slug: "maka".into(),
            detected: false,
            root_paths: Vec::new(),
            evidence: vec!["compiled without the `maka` cargo feature".into()],
        }
    }
}

fn t3_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "t3code")]
    {
        detect_roots(
            "t3code",
            &connectors::t3code::detect_paths(roots),
            "T3 Code schema",
        )
    }
    #[cfg(not(feature = "t3code"))]
    {
        let _ = roots;
        InstalledAgentDetectionEntry {
            slug: "t3code".into(),
            detected: false,
            evidence: vec!["compiled without the `t3code` cargo feature".into()],
            root_paths: Vec::new(),
        }
    }
}

fn craft_config_dir() -> Option<PathBuf> {
    std::env::var("CRAFT_CONFIG_DIR")
        .ok()
        .and_then(|s| {
            let value = s.trim();
            (!value.is_empty()).then(|| PathBuf::from(value))
        })
        .or_else(|| home_join(&[".craft-agent"]))
}

fn dsh_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "dsh")]
    let found = connectors::dsh::detect_paths(roots);
    #[cfg(not(feature = "dsh"))]
    let found: Vec<_> = roots
        .iter()
        .filter(|root| root.join("storages/session_projcache.json").is_file())
        .cloned()
        .collect();
    detect_roots("dsh", &found, "DeepSeek Harness")
}

fn craft_detection_entry(roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    #[cfg(feature = "connectors")]
    let found = connectors::craft_agent::detect_paths(roots);
    // The dependency-light detector recognizes the native installation marker.
    // Full builds can additionally verify workspace registration and JSONL headers.
    #[cfg(not(feature = "connectors"))]
    let found: Vec<_> = roots
        .iter()
        .filter(|p| {
            (Some(p.as_path()) == craft_config_dir().as_deref() || p.ends_with(".craft-agent"))
                && p.join("config.json").is_file()
        })
        .cloned()
        .collect();
    detect_roots("craft_agent", &found, "Craft Agents")
}

fn entry_from_detect(slug: &'static str) -> InstalledAgentDetectionEntry {
    if slug == "alma" {
        return alma_detection_entry(&default_probe_roots(slug));
    }
    if slug == "dsh" {
        return dsh_detection_entry(&default_probe_roots(slug));
    }
    if slug == "mcode" {
        return mcode_detection_entry(&default_probe_roots(slug));
    }
    if slug == "maka" {
        return maka_detection_entry(&default_probe_roots(slug));
    }
    if slug == "t3code" {
        return t3_detection_entry(&default_probe_roots(slug));
    }
    if slug == "craft_agent" {
        return craft_detection_entry(&default_probe_roots(slug));
    }
    if slug == "zcode" {
        return zcode_detection_entry(None);
    }
    if slug == "shelley" {
        // Never path-existence-only for Shelley; CASS_SHELLEY_DB is handled
        // inside the schema-aware candidate expansion.
        return shelley_detection_entry(None);
    }
    if let Some(override_roots) = env_override_roots(slug) {
        return detect_roots(slug, &override_roots, "env");
    }
    let roots = default_probe_roots(slug);
    detect_roots(slug, &roots, "default")
}

fn entry_from_override(slug: &'static str, roots: &[PathBuf]) -> InstalledAgentDetectionEntry {
    if slug == "alma" {
        return alma_detection_entry(roots);
    }
    if slug == "dsh" {
        return dsh_detection_entry(roots);
    }
    if slug == "mcode" {
        return mcode_detection_entry(roots);
    }
    if slug == "maka" {
        return maka_detection_entry(roots);
    }
    if slug == "t3code" {
        return t3_detection_entry(roots);
    }
    if slug == "craft_agent" {
        return craft_detection_entry(roots);
    }
    if slug == "zcode" {
        return zcode_detection_entry(Some(roots));
    }
    if slug == "shelley" {
        return shelley_detection_entry(Some(roots));
    }
    detect_roots(slug, roots, "override")
}

fn build_overrides_map(overrides: &[AgentDetectRootOverride]) -> HashMap<String, Vec<PathBuf>> {
    let mut out: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for override_root in overrides {
        let Some(slug) = canonical_or_normalized_slug(&override_root.slug) else {
            continue;
        };
        out.entry(slug)
            .or_default()
            .push(override_root.root.clone());
    }
    out
}

fn validate_known_connectors(
    available: &HashSet<&'static str>,
    only: Option<&HashSet<String>>,
    overrides: &HashMap<String, Vec<PathBuf>>,
) -> Result<(), AgentDetectError> {
    let mut unknown: Vec<String> = Vec::new();
    if let Some(only) = only {
        unknown.extend(
            only.iter()
                .filter(|slug| !available.contains(slug.as_str()))
                .cloned(),
        );
    }
    unknown.extend(
        overrides
            .keys()
            .filter(|slug| !available.contains(slug.as_str()))
            .cloned(),
    );
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort();
    unknown.dedup();
    Err(AgentDetectError::UnknownConnectors {
        connectors: unknown,
    })
}

/// Returns default probe paths for all known connectors using tilde-relative paths.
///
/// These paths use `~/` prefix instead of resolved home directories, making them
/// suitable for SSH probe scripts where the remote home directory is unknown.
/// Each entry is `(slug, paths)` where `paths` are bash-friendly strings like
/// `~/.claude/projects`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn default_probe_paths_tilde() -> Vec<(&'static str, Vec<String>)> {
    fn tilde(parts: &[&str]) -> String {
        let mut path = String::from("~/");
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                path.push('/');
            }
            path.push_str(part);
        }
        path
    }

    KNOWN_CONNECTORS
        .iter()
        .map(|&slug| {
            let paths: Vec<String> = match slug {
                "craft_agent" => Vec::new(), // config directory also holds encrypted credentials
                "codebuff" => vec![tilde(&[".config", "manicode", "projects"])],
                // Mixed-content store: never copy it as a raw remote source.
                "alma" | "zcode" | "t3code" | "maka" | "mcode" => Vec::new(),
                "aider" => vec![tilde(&[".aider.chat.history.md"]), tilde(&[".aider"])],
                "amp" => vec![
                    tilde(&[".local", "share", "amp"]),
                    tilde(&["Library", "Application Support", "amp"]),
                    tilde(&["AppData", "Roaming", "amp"]),
                    tilde(&[
                        ".config",
                        "Code",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        ".config",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        ".config",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "Code",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "Code",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "sourcegraph.amp",
                    ]),
                ],
                "chatgpt" => vec![tilde(&[
                    "Library",
                    "Application Support",
                    "com.openai.chat",
                ])],
                "claude" => {
                    let mut paths = vec![
                        tilde(&[".claude", "projects"]),
                        tilde(&[".config", "claude", "projects"]),
                        tilde(&[".config", "claude-code", "projects"]),
                    ];
                    paths.extend(claude_desktop::stores().map(|store| tilde(&store)));
                    paths
                }
                "clawdbot" => vec![tilde(&[".clawdbot", "sessions"]), tilde(&[".clawdbot"])],
                "cline" => {
                    let mut paths = vec![tilde(&[".cline", "data", "sessions"])];
                    for ext in ["saoudrizwan.claude-dev", "rooveterinaryinc.roo-cline"] {
                        for server in CLINE_SERVER_FOLDERS {
                            paths.push(tilde(&[
                                server,
                                "data",
                                "User",
                                "globalStorage",
                                ext,
                                "tasks",
                            ]));
                        }
                        paths.push(tilde(&[".config", "Code", "User", "globalStorage", ext]));
                        paths.push(tilde(&[
                            ".config",
                            "Code - Insiders",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            ".config",
                            "VSCodium",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[".config", "Cursor", "User", "globalStorage", ext]));
                        paths.push(tilde(&[
                            "Library",
                            "Application Support",
                            "Code",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "Library",
                            "Application Support",
                            "Code - Insiders",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "Library",
                            "Application Support",
                            "VSCodium",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "Library",
                            "Application Support",
                            "Cursor",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "AppData",
                            "Roaming",
                            "Code",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "AppData",
                            "Roaming",
                            "Code - Insiders",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "AppData",
                            "Roaming",
                            "VSCodium",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                        paths.push(tilde(&[
                            "AppData",
                            "Roaming",
                            "Cursor",
                            "User",
                            "globalStorage",
                            ext,
                        ]));
                    }
                    paths
                }
                "codex" => CODEX_SESSION_STORES
                    .map(|store| tilde(&[".codex", store]))
                    .into(),
                "continue" => vec![tilde(&[".continue", "sessions"]), tilde(&[".continue"])],
                "copilot_cli" => vec![
                    tilde(&[".copilot", "session-state"]),
                    tilde(&[".copilot", "history-session-state"]),
                    tilde(&[".config", "gh-copilot"]),
                    tilde(&[".config", "gh", "copilot"]),
                    tilde(&[".local", "share", "github-copilot"]),
                ],
                "crush" => vec![tilde(&[".crush", "crush.db"]), tilde(&[".crush"])],
                "cursor" => vec![
                    // The CLI chats store can contain encryption keys and opaque
                    // model snapshots. Select the readable Agent transcripts.
                    tilde(&[".cursor", "projects"]),
                    tilde(&[".config", "Cursor"]),
                    tilde(&[".config", "Cursor", "User"]),
                    tilde(&["Library", "Application Support", "Cursor", "User"]),
                    tilde(&["AppData", "Roaming", "Cursor", "User"]),
                ],
                "devin" => vec![
                    tilde(&[".local", "bin", "devin"]),
                    tilde(&[".local", "share", "devin"]),
                    tilde(&[".local", "share", "devin", "cli"]),
                    tilde(&["AppData", "Roaming", "devin"]),
                    tilde(&["AppData", "Roaming", "devin", "cli"]),
                ],
                "factory" => vec![
                    tilde(&[".factory"]),
                    tilde(&[".factory", "sessions"]),
                    tilde(&[".factory-droid"]),
                    tilde(&[".config", "factory-droid"]),
                ],
                "antigravity" => vec![
                    tilde(&[".gemini", "antigravity", "conversations"]),
                    tilde(&[".gemini", "antigravity", "brain"]),
                    tilde(&[".gemini", "antigravity"]),
                    tilde(&[".gemini", "antigravity-cli", "conversations"]),
                    tilde(&[".gemini", "antigravity-cli", "brain"]),
                    tilde(&[".gemini", "antigravity-cli"]),
                ],
                "gemini" => vec![
                    tilde(&[".gemini", "tmp"]),
                    tilde(&[".cache", ".gemini", "tmp"]),
                    tilde(&[".gemini"]),
                    tilde(&[".config", "gemini"]),
                ],
                "github-copilot" => vec![
                    tilde(&[".github-copilot"]),
                    tilde(&[".config", "github-copilot"]),
                    tilde(&[
                        ".config",
                        "Code",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        ".config",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        ".config",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "Code",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "Library",
                        "Application Support",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "Code",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "Code - Insiders",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                    tilde(&[
                        "AppData",
                        "Roaming",
                        "VSCodium",
                        "User",
                        "globalStorage",
                        "github.copilot-chat",
                    ]),
                ],
                "goose" => vec![
                    tilde(&[".local", "share", "goose", "sessions"]),
                    tilde(&[".config", "goose"]),
                    tilde(&[".goose", "sessions"]),
                    tilde(&[".goose"]),
                ],
                "grok" => vec![
                    tilde(&[".grok", "sessions"]),
                    tilde(&[".grok", "auth.json"]),
                    tilde(&[".grok"]),
                ],
                "grok_bot" => vec![tilde(&[
                    "Library",
                    "Application Support",
                    "Grok Bot",
                    "sand-client-persistence",
                ])],
                "hermes" => vec![
                    tilde(&[".hermes", "state.db"]),
                    tilde(&[".hermes"]),
                    tilde(&["AppData", "Local", "hermes", "state.db"]),
                ],
                "kimi" => vec![
                    tilde(&[".kimi-code", "sessions"]),
                    tilde(&[".kimi-code"]),
                    tilde(&[".kimi", "sessions"]),
                    tilde(&[".kimi"]),
                ],
                "muse" => vec![
                    tilde(&[".local", "share", "muse", "sessions"]),
                    tilde(&[".config", "muse", "auth.json"]),
                    tilde(&[".local", "share", "muse"]),
                    tilde(&[".config", "muse"]),
                ],
                "opencode" => vec![
                    // Direct path to the v1.2+ SQLite database — probed first
                    // so display/diagnostics surface the data file (not the
                    // sibling config dir). See cass issue #188.
                    tilde(&[".local", "share", "opencode", "opencode.db"]),
                    tilde(&[".local", "share", "opencode"]),
                    tilde(&[".config", "opencode", "opencode.db"]),
                    tilde(&[".config", "opencode"]),
                ],
                "openclaw" => vec![tilde(&[".openclaw", "agents"]), tilde(&[".openclaw"])],
                "openhands" => vec![
                    tilde(&[".openhands", "conversations"]),
                    tilde(&[".openhands"]),
                    tilde(&[".openhands-state", "sessions"]),
                    tilde(&[".openhands-state", "users"]),
                ],
                "omp" => vec![
                    // Oh My Pi (`omp`, https://omp.sh) canonical stores; the
                    // dedicated omp connector owns these roots. Remote
                    // probes are static paths, so named profiles use the
                    // profiles parent and XDG uses the conventional
                    // ~/.local/share location.
                    tilde(&[".omp", "agent", "sessions"]),
                    tilde(&[".omp", "agent"]),
                    tilde(&[".omp", "profiles"]),
                    tilde(&[".local", "share", "omp", "sessions"]),
                    tilde(&[".local", "share", "omp"]),
                ],
                "dsh" => vec![tilde(&[".dsh", "sessions"])],
                "pi_agent" => vec![tilde(&[".pi", "agent", "sessions"])],
                // Like Shelley, deliberately no remote probes: the default
                // durable store is a live WAL-mode SQLite database, which
                // cannot be SSH-synced as one consistent bundle.
                #[allow(clippy::match_same_arms)]
                "pi_durable" | "bonsai" => vec![],
                "prime_agent" => vec![
                    tilde(&[".prime", "agent", "sessions"]),
                    tilde(&[".prime", "agent"]),
                ],
                "kiro" => vec![tilde(&[".kiro", "sessions", "cli"]), tilde(&[".kiro"])],
                // Shelley intentionally has NO remote tilde probes: a live
                // SQLite database plus WAL cannot be SSH-synced as one
                // consistent bundle yet (cass gh#415). The explicit arm (vs
                // the wildcard) documents that this emptiness is deliberate.
                #[allow(clippy::match_same_arms)]
                "shelley" => vec![],
                "qwen" => vec![
                    tilde(&[".qwen", "projects"]),
                    tilde(&[".qwen", "tmp"]),
                    tilde(&[".qwen"]),
                ],
                "vibe" => vec![tilde(&[".vibe", "logs", "session"]), tilde(&[".vibe"])],
                "windsurf" => vec![
                    tilde(&[".windsurf", "transcripts"]),
                    tilde(&[".windsurf"]),
                    tilde(&[".config", "windsurf"]),
                ],
                _ => vec![],
            };
            (slug, paths)
        })
        .collect()
}

/// Detect installed/available coding agents by running local filesystem probes.
///
/// This returns a stable JSON shape (via `serde`) intended for CLI/resource consumption.
///
/// # Errors
/// Returns [`AgentDetectError::UnknownConnectors`] when `only_connectors`
/// includes unknown slugs.
#[allow(clippy::missing_const_for_fn)]
pub fn detect_installed_agents(
    opts: &AgentDetectOptions,
) -> Result<InstalledAgentDetectionReport, AgentDetectError> {
    let available: HashSet<&'static str> = KNOWN_CONNECTORS.iter().copied().collect();
    let overrides = build_overrides_map(&opts.root_overrides);

    let only: Option<HashSet<String>> = opts.only_connectors.as_ref().map(|slugs| {
        slugs
            .iter()
            .filter_map(|slug| canonical_or_normalized_slug(slug))
            .collect()
    });

    validate_known_connectors(&available, only.as_ref(), &overrides)?;

    let mut all_entries: Vec<InstalledAgentDetectionEntry> = KNOWN_CONNECTORS
        .iter()
        .copied()
        .filter(|slug| only.as_ref().is_none_or(|set| set.contains(*slug)))
        .map(|slug| {
            overrides.get(slug).map_or_else(
                || entry_from_detect(slug),
                |roots| entry_from_override(slug, roots),
            )
        })
        .collect();

    all_entries.sort_by(|a, b| a.slug.cmp(&b.slug));

    let detected_count = all_entries.iter().filter(|entry| entry.detected).count();
    let total_count = all_entries.len();

    Ok(InstalledAgentDetectionReport {
        format_version: 1,
        generated_at: chrono::Utc::now().to_rfc3339(),
        installed_agents: if opts.include_undetected {
            all_entries
        } else {
            all_entries
                .into_iter()
                .filter(|entry| entry.detected)
                .collect()
        },
        summary: InstalledAgentDetectionSummary {
            detected_count,
            total_count,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh423_product_aliases_resolve_to_one_shared_lineage() {
        for alias in ["codebuff", "freebuff", "manicode", "codebuff-lineage"] {
            assert_eq!(canonical_connector_slug(alias), Some("codebuff"));
        }
        assert_eq!(
            KNOWN_CONNECTORS
                .iter()
                .filter(|slug| **slug == "codebuff")
                .count(),
            1
        );
        assert!(!KNOWN_CONNECTORS.contains(&"freebuff"));
        let dir = tempfile::tempdir().unwrap();
        let report = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["freebuff".into(), "codebuff".into()]),
            include_undetected: true,
            root_overrides: vec![AgentDetectRootOverride {
                slug: "freebuff".into(),
                root: dir.path().into(),
            }],
        })
        .unwrap();
        assert_eq!(report.installed_agents.len(), 1);
        assert_eq!(report.installed_agents[0].slug, "codebuff");
        #[cfg(feature = "codebuff")]
        assert_eq!(
            get_connector_factories()
                .iter()
                .filter(|(slug, _)| *slug == "codebuff")
                .count(),
            1
        );
    }

    // cass #448: the Claude Code detection probe must agree with the
    // connector's root resolver (CLAUDE_CONFIG_DIR, then XDG_CONFIG_HOME,
    // then ~/.claude), otherwise a redirected install with no legacy
    // ~/.claude is "not detected" and never scanned.
    #[test]
    fn claude_env_override_replaces_defaults_with_the_redirected_profile() {
        let roots = claude_env_override_roots(Some("/srv/tenant-a")).expect("override");
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/srv/tenant-a/projects"),
                PathBuf::from("/srv/tenant-a")
            ]
        );
        assert_eq!(
            claude_env_override_roots(Some("  ~/.claude-work  ")).expect("trimmed"),
            vec![
                PathBuf::from("~/.claude-work/projects"),
                PathBuf::from("~/.claude-work")
            ]
        );
    }

    #[test]
    fn claude_env_override_ignores_unset_or_blank_config_dir() {
        assert!(claude_env_override_roots(None).is_none());
        assert!(claude_env_override_roots(Some("")).is_none());
        assert!(claude_env_override_roots(Some("   ")).is_none());
    }

    #[test]
    fn codebuff_config_dir_accepts_only_absolute_native_overrides() {
        let absolute = std::env::temp_dir().join("freebuff-config");
        assert_eq!(
            codebuff_config_dir_from(Some(absolute.clone().into_os_string())),
            Some(absolute)
        );
        // The CLI refuses relative and blank values, so they hold no history.
        for ignored in ["", "   ", "relative/config", "~/.config/freebuff"] {
            assert_eq!(codebuff_config_dir_from(Some(ignored.into())), None);
        }
        assert_eq!(codebuff_config_dir_from(None), None);
    }

    #[test]
    fn claude_default_probe_roots_add_xdg_claude_code_before_home_defaults() {
        let home = PathBuf::from("/home/u");
        let xdg = PathBuf::from("/home/u/xdg");
        let roots = claude_default_probe_roots(Some(&xdg), Some(&home));
        assert_eq!(roots[0], PathBuf::from("/home/u/xdg/claude-code"));
        assert_eq!(roots[1], PathBuf::from("/home/u/.claude"));
        assert!(roots.contains(&PathBuf::from("/home/u/.config/claude")));
        assert!(roots.contains(&PathBuf::from(
            "/home/u/Library/Application Support/Claude/claude-code-sessions"
        )));
        assert!(roots.contains(&PathBuf::from(
            "/home/u/Library/Application Support/Claude/local-agent-mode-sessions"
        )));
        // XDG is additive: the legacy home roots survive a globally exported
        // XDG_CONFIG_HOME.
        let without_xdg = claude_default_probe_roots(None, Some(&home));
        assert!(without_xdg.iter().all(|root| roots.contains(root)));
        for name in ["claude-code-sessions", "local-agent-mode-sessions"] {
            let redirected = xdg.join("Claude").join(name);
            assert!(roots.contains(&redirected));
            assert!(!without_xdg.contains(&redirected));
        }
        assert_eq!(without_xdg[0], PathBuf::from("/home/u/.claude"));
    }

    #[test]
    fn claude_default_probe_roots_without_home_keep_only_xdg() {
        let xdg = PathBuf::from("/x");
        let roots = claude_default_probe_roots(Some(&xdg), None);
        assert_eq!(roots.first(), Some(&PathBuf::from("/x/claude-code")));
        assert!(roots.contains(&xdg.join("Claude/local-agent-mode-sessions")));
        assert!(!roots.iter().any(|p| p == &PathBuf::from(".claude")));
    }

    #[test]
    fn claude_detection_reports_the_redirected_profile_root() {
        // Exercise the same `detect_roots` path `entry_from_detect` takes for
        // an env override, against a real directory, without touching the
        // process environment.
        let tmp = tempfile::tempdir().expect("tempdir");
        let profile = tmp.path().join("claude-cfg");
        std::fs::create_dir_all(profile.join("projects")).expect("projects dir");
        let roots = claude_env_override_roots(profile.to_str()).expect("override");
        let entry = detect_roots("claude", &roots, "env");
        assert!(entry.detected);
        assert_eq!(
            entry.root_paths,
            vec![
                profile.join("projects").display().to_string(),
                profile.display().to_string()
            ]
        );

        let xdg = tmp.path().join("xdg");
        std::fs::create_dir_all(xdg.join("claude-code").join("projects")).expect("xdg dir");
        let missing_home = tmp.path().join("no-such-home");
        let roots = claude_default_probe_roots(Some(&xdg), Some(&missing_home));
        let entry = detect_roots("claude", &roots, "default");
        assert!(entry.detected);
        assert_eq!(
            entry.root_paths,
            vec![xdg.join("claude-code").display().to_string()]
        );
    }

    #[test]
    fn detect_installed_agents_can_be_scoped_to_specific_connectors() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let codex_root = tmp.path().join("codex-home").join("sessions");
        std::fs::create_dir_all(&codex_root).expect("create codex sessions");

        let gemini_root = tmp.path().join("gemini-home").join("tmp");
        std::fs::create_dir_all(&gemini_root).expect("create gemini root");

        let report = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["codex".to_string(), "gemini".to_string()]),
            include_undetected: true,
            root_overrides: vec![
                AgentDetectRootOverride {
                    slug: "codex".to_string(),
                    root: codex_root,
                },
                AgentDetectRootOverride {
                    slug: "gemini".to_string(),
                    root: gemini_root.clone(),
                },
            ],
        })
        .expect("detect");

        assert_eq!(report.format_version, 1);
        assert!(!report.generated_at.is_empty());
        assert_eq!(report.summary.total_count, 2);
        assert_eq!(report.summary.detected_count, 2);

        let slugs: Vec<&str> = report
            .installed_agents
            .iter()
            .map(|entry| entry.slug.as_str())
            .collect();
        assert_eq!(slugs, vec!["codex", "gemini"]);

        let codex = report
            .installed_agents
            .iter()
            .find(|entry| entry.slug == "codex")
            .expect("codex entry");
        assert!(codex.detected);
        assert!(
            codex
                .root_paths
                .iter()
                .any(|path| path.ends_with("/sessions"))
        );

        let gemini = report
            .installed_agents
            .iter()
            .find(|entry| entry.slug == "gemini")
            .expect("gemini entry");
        assert!(gemini.detected);
        assert_eq!(gemini.root_paths, vec![gemini_root.display().to_string()]);
    }

    #[test]
    fn omp_connector_detects_via_overrides_and_aliases() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sessions = tmp.path().join(".omp").join("agent").join("sessions");
        std::fs::create_dir_all(&sessions).expect("mkdir omp sessions");

        // "oh-my-pi" alias must canonicalize to the omp connector.
        let report = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["oh-my-pi".to_string()]),
            include_undetected: true,
            root_overrides: vec![AgentDetectRootOverride {
                slug: "omp".to_string(),
                root: sessions,
            }],
        })
        .expect("detect");

        assert_eq!(report.summary.total_count, 1);
        assert_eq!(report.summary.detected_count, 1);
        let entry = &report.installed_agents[0];
        assert_eq!(entry.slug, "omp");
        assert!(entry.detected);
    }

    #[test]
    fn unknown_connectors_are_rejected() {
        let err = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["not-a-real-connector".to_string()]),
            include_undetected: true,
            root_overrides: vec![],
        })
        .expect_err("should error");

        let err_msg = err.to_string();
        assert!(
            matches!(
                err,
                AgentDetectError::UnknownConnectors { connectors }
                    if connectors == vec!["not-a-real-connector".to_string()]
            ),
            "unexpected error: {err_msg}"
        );
    }

    #[test]
    fn unknown_overrides_are_rejected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec!["codex".to_string()]),
            include_undetected: true,
            root_overrides: vec![AgentDetectRootOverride {
                slug: "definitely-unknown".to_string(),
                root: tmp.path().join("does-not-matter"),
            }],
        })
        .expect_err("should error");

        let err_msg = err.to_string();
        assert!(
            matches!(
                err,
                AgentDetectError::UnknownConnectors { connectors }
                    if connectors == vec!["definitely-unknown".to_string()]
            ),
            "unexpected error: {err_msg}"
        );
    }

    #[test]
    fn cass_connectors_and_aliases_detect_via_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");

        let aider_file = tmp.path().join("aider").join(".aider.chat.history.md");
        std::fs::create_dir_all(aider_file.parent().expect("aider parent")).expect("mkdir aider");
        std::fs::write(&aider_file, "stub").expect("write aider file");

        let amp_root = tmp.path().join("amp-root");
        std::fs::create_dir_all(&amp_root).expect("mkdir amp");

        let chatgpt_root = tmp.path().join("chatgpt-root");
        std::fs::create_dir_all(&chatgpt_root).expect("mkdir chatgpt");

        let clawdbot_sessions = tmp.path().join("clawdbot").join("sessions");
        std::fs::create_dir_all(&clawdbot_sessions).expect("mkdir clawdbot");

        let openclaw_agents = tmp.path().join("openclaw").join("agents");
        std::fs::create_dir_all(&openclaw_agents).expect("mkdir openclaw");

        let pi_sessions = tmp.path().join("pi").join("agent").join("sessions");
        std::fs::create_dir_all(&pi_sessions).expect("mkdir pi");

        let vibe_sessions = tmp.path().join("vibe").join("logs").join("session");
        std::fs::create_dir_all(&vibe_sessions).expect("mkdir vibe");

        let report = detect_installed_agents(&AgentDetectOptions {
            only_connectors: Some(vec![
                "aider".to_string(),
                "amp".to_string(),
                "chatgpt".to_string(),
                "clawdbot".to_string(),
                "open-claw".to_string(),
                "pi-agent".to_string(),
                "vibe".to_string(),
            ]),
            include_undetected: true,
            root_overrides: vec![
                AgentDetectRootOverride {
                    slug: "aider-cli".to_string(),
                    root: aider_file,
                },
                AgentDetectRootOverride {
                    slug: "amp".to_string(),
                    root: amp_root,
                },
                AgentDetectRootOverride {
                    slug: "chatgpt-desktop".to_string(),
                    root: chatgpt_root,
                },
                AgentDetectRootOverride {
                    slug: "clawdbot".to_string(),
                    root: clawdbot_sessions,
                },
                AgentDetectRootOverride {
                    slug: "open-claw".to_string(),
                    root: openclaw_agents,
                },
                AgentDetectRootOverride {
                    slug: "pi-agent".to_string(),
                    root: pi_sessions.clone(),
                },
                AgentDetectRootOverride {
                    slug: "vibe-cli".to_string(),
                    root: vibe_sessions,
                },
            ],
        })
        .expect("detect");

        assert_eq!(report.summary.total_count, 7);
        assert_eq!(report.summary.detected_count, 7);

        let slugs: Vec<&str> = report
            .installed_agents
            .iter()
            .map(|entry| entry.slug.as_str())
            .collect();
        assert_eq!(
            slugs,
            vec![
                "aider", "amp", "chatgpt", "clawdbot", "openclaw", "pi_agent", "vibe"
            ]
        );

        let pi = report
            .installed_agents
            .iter()
            .find(|entry| entry.slug == "pi_agent")
            .expect("pi_agent entry");
        assert_eq!(pi.root_paths, vec![pi_sessions.display().to_string()]);
    }

    #[test]
    fn amp_xdg_probe_root_uses_trimmed_env_value() {
        let root = amp_xdg_probe_root_from_env_value("  /tmp/cass-xdg  ").expect("amp xdg root");
        assert_eq!(root, PathBuf::from("/tmp/cass-xdg").join("amp"));
    }

    #[test]
    fn amp_xdg_probe_root_rejects_blank_env_value() {
        assert!(amp_xdg_probe_root_from_env_value("   ").is_none());
    }

    #[test]
    fn cline_storage_probe_roots_cover_vscode_and_cursor_layouts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = cline_storage_probe_roots_from_home(tmp.path());

        assert!(
            roots.contains(
                &tmp.path()
                    .join(".config/Code/User/globalStorage/saoudrizwan.claude-dev")
            ),
            "expected VS Code Cline storage root in {roots:?}"
        );
        assert!(
            roots.contains(
                &tmp.path()
                    .join(".config/Code - Insiders/User/globalStorage/saoudrizwan.claude-dev")
            ),
            "expected VS Code Insiders Cline storage root in {roots:?}"
        );
        assert!(
            roots.contains(
                &tmp.path()
                    .join(".config/VSCodium/User/globalStorage/saoudrizwan.claude-dev")
            ),
            "expected VSCodium Cline storage root in {roots:?}"
        );
        assert!(
            roots.contains(
                &tmp.path()
                    .join(".config/Cursor/User/globalStorage/rooveterinaryinc.roo-cline")
            ),
            "expected Cursor Roo-Cline storage root in {roots:?}"
        );
    }

    #[test]
    fn default_probe_paths_tilde_covers_expected_roots() {
        let mut by_slug: std::collections::HashMap<&'static str, Vec<String>> =
            std::collections::HashMap::new();
        for (slug, paths) in default_probe_paths_tilde() {
            by_slug.insert(slug, paths);
        }

        let factory = by_slug.get("factory").expect("factory paths");
        assert!(factory.contains(&"~/.factory".to_string()));
        assert!(factory.contains(&"~/.factory/sessions".to_string()));
        assert!(factory.contains(&"~/.factory-droid".to_string()));
        assert!(factory.contains(&"~/.config/factory-droid".to_string()));

        let amp = by_slug.get("amp").expect("amp paths");
        assert!(
            amp.contains(
                &"~/.config/Code - Insiders/User/globalStorage/sourcegraph.amp".to_string()
            )
        );
        assert!(
            amp.contains(
                &"~/Library/Application Support/VSCodium/User/globalStorage/sourcegraph.amp"
                    .to_string()
            )
        );

        let opencode = by_slug.get("opencode").expect("opencode paths");
        assert!(opencode.contains(&"~/.local/share/opencode".to_string()));
        assert!(opencode.contains(&"~/.config/opencode".to_string()));

        let copilot = by_slug.get("github-copilot").expect("github-copilot paths");
        assert!(
            copilot.contains(&"~/.config/Code/User/globalStorage/github.copilot-chat".to_string())
        );
        assert!(
            copilot.contains(
                &"~/Library/Application Support/Code/User/globalStorage/github.copilot-chat"
                    .to_string()
            )
        );
        assert!(copilot.contains(
            &"~/AppData/Roaming/Code/User/globalStorage/github.copilot-chat".to_string()
        ));
        assert!(copilot.contains(&"~/.github-copilot".to_string()));
        assert!(copilot.contains(&"~/.config/github-copilot".to_string()));

        let cursor = by_slug.get("cursor").expect("cursor paths");
        assert!(cursor.contains(&"~/.config/Cursor".to_string()));
        assert!(cursor.contains(&"~/.config/Cursor/User".to_string()));
        assert!(cursor.contains(&"~/Library/Application Support/Cursor/User".to_string()));
        assert!(cursor.contains(&"~/AppData/Roaming/Cursor/User".to_string()));

        let windsurf = by_slug.get("windsurf").expect("windsurf paths");
        assert!(windsurf.contains(&"~/.config/windsurf".to_string()));

        let hermes = by_slug.get("hermes").expect("hermes paths");
        assert!(hermes.contains(&"~/.hermes/state.db".to_string()));
        assert!(hermes.contains(&"~/.hermes".to_string()));
        assert!(hermes.contains(&"~/AppData/Local/hermes/state.db".to_string()));

        let grok = by_slug.get("grok").expect("grok paths");
        assert!(grok.contains(&"~/.grok/sessions".to_string()));
        assert!(grok.contains(&"~/.grok/auth.json".to_string()));
        assert!(grok.contains(&"~/.grok".to_string()));
        assert_eq!(
            by_slug.get("grok_bot").expect("Grok Bot paths"),
            &vec!["~/Library/Application Support/Grok Bot/sand-client-persistence".to_string()]
        );

        let muse = by_slug.get("muse").expect("muse paths");
        assert!(muse.contains(&"~/.local/share/muse/sessions".to_string()));
        assert!(muse.contains(&"~/.config/muse/auth.json".to_string()));
        assert!(muse.contains(&"~/.local/share/muse".to_string()));
        assert!(muse.contains(&"~/.config/muse".to_string()));

        let kimi = by_slug.get("kimi").expect("kimi paths");
        assert!(kimi.contains(&"~/.kimi-code/sessions".to_string()));
        assert!(kimi.contains(&"~/.kimi-code".to_string()));
        assert!(kimi.contains(&"~/.kimi/sessions".to_string()));
        assert!(kimi.contains(&"~/.kimi".to_string()));

        // Oh My Pi (`omp`) now has its own first-class connector; pi_agent
        // is scoped back to the upstream pi-mono home only.
        let pi_agent = by_slug.get("pi_agent").expect("pi_agent paths");
        assert!(pi_agent.contains(&"~/.pi/agent/sessions".to_string()));
        assert!(!pi_agent.iter().any(|p| p.contains(".omp")));

        let omp = by_slug.get("omp").expect("omp paths");
        assert!(omp.contains(&"~/.omp/agent/sessions".to_string()));
        assert!(omp.contains(&"~/.omp/agent".to_string()));

        let cline = by_slug.get("cline").expect("cline paths");
        assert!(
            cline.contains(&"~/.config/Code/User/globalStorage/saoudrizwan.claude-dev".to_string())
        );
        assert!(cline.contains(
            &"~/.config/Code - Insiders/User/globalStorage/saoudrizwan.claude-dev".to_string()
        ));
        assert!(
            cline.contains(
                &"~/.config/VSCodium/User/globalStorage/saoudrizwan.claude-dev".to_string()
            )
        );
        assert!(cline.contains(
            &"~/AppData/Roaming/Cursor/User/globalStorage/rooveterinaryinc.roo-cline".to_string()
        ));
    }

    /// Registry invariants: the five registration points
    /// (`KNOWN_CONNECTORS`, `canonical_connector_slug`,
    /// `default_probe_roots`, `default_probe_paths_tilde`, and the factory
    /// list) must agree exactly. Range-editing one table has twice silently
    /// dropped a sibling row (kimi/openclaw module arms, "open-claw" alias);
    /// this pins every table to the slug set mechanically.
    /// Every `agent_slug` a connector writes into its conversations must be
    /// accepted by detection, so a consumer can go from a conversation back
    /// to `detect_installed_agents` (bead 8np: `claude_code` vs `claude`).
    #[test]
    fn emitted_conversation_slugs_resolve_in_the_registry() {
        for (emitted, canonical) in [
            ("claude_code", "claude"),
            ("copilot", "github-copilot"),
            ("copilot_vscode", "github-copilot"),
            ("copilot_cli", "copilot_cli"),
            ("continue", "continue"),
            ("continue_dev", "continue"),
            ("openclaw/main", "openclaw"),
            ("openclaw/coder", "openclaw"),
            ("pi_agent", "pi_agent"),
            ("pi_mono", "pi_agent"),
            ("pi_durable", "pi_durable"),
            ("omp", "omp"),
            ("oh_my_pi", "omp"),
            ("prime_agent", "prime_agent"),
            ("grok_bot", "grok_bot"),
        ] {
            assert_eq!(
                canonical_connector_slug(emitted),
                Some(canonical),
                "{emitted}"
            );
        }
        for (query, expected_slug) in [("claude_code", "claude"), ("openclaw/main", "openclaw")] {
            let report = detect_installed_agents(&AgentDetectOptions {
                only_connectors: Some(vec![query.into()]),
                include_undetected: true,
                root_overrides: Vec::new(),
            })
            .expect("emitted slug resolves");
            assert_eq!(report.installed_agents[0].slug, expected_slug);
        }
    }

    #[test]
    fn registry_tables_agree_exactly() {
        let known: HashSet<&str> = KNOWN_CONNECTORS.iter().copied().collect();
        assert!(!known.is_empty());

        // 1. Every known connector resolves to itself (canonical self-arm).
        for slug in KNOWN_CONNECTORS {
            assert_eq!(
                canonical_connector_slug(slug),
                Some(*slug),
                "connector {slug} must be its own canonical slug"
            );
        }

        // 2. Every known connector has default probe roots.
        for slug in KNOWN_CONNECTORS {
            if *slug == "alma" && !cfg!(target_os = "macos") {
                assert!(default_probe_roots(slug).is_empty());
                continue;
            }
            assert!(
                !default_probe_roots(slug).is_empty(),
                "connector {slug} must have at least one default probe root"
            );
        }

        // 3. The tilde table covers exactly the known set — no missing rows,
        // no orphaned rows for retired slugs.
        let tilde_slugs: Vec<&str> = default_probe_paths_tilde()
            .into_iter()
            .map(|(slug, _)| slug)
            .collect();
        let tilde_set: HashSet<&str> = tilde_slugs.iter().copied().collect();
        assert_eq!(
            tilde_set,
            known,
            "tilde table slugs must equal KNOWN_CONNECTORS; missing={:?} extra={:?}",
            known.difference(&tilde_set).collect::<Vec<_>>(),
            tilde_set.difference(&known).collect::<Vec<_>>(),
        );
        assert_eq!(
            tilde_slugs.len(),
            tilde_set.len(),
            "tilde table must not repeat a connector"
        );
        for (slug, paths) in default_probe_paths_tilde() {
            // Shelley's arm is intentionally empty: no safe remote
            // export/sync of a live SQLite database exists yet (cass gh#415).
            assert!(
                !paths.is_empty()
                    || matches!(
                        slug,
                        "alma"
                            | "craft_agent"
                            | "shelley"
                            | "pi_durable"
                            | "bonsai"
                            | "zcode"
                            | "t3code"
                            | "maka"
                            | "mcode"
                    ),
                "connector {slug} has empty tilde paths"
            );
        }

        // 4. The compiled factory registry covers every scanning connector.
        // Connectors with optional dependencies register when their feature is enabled.
        #[cfg(feature = "connectors")]
        {
            let feature_gated: HashMap<&str, bool> = HashMap::from([
                ("alma", cfg!(feature = "alma")),
                ("codebuff", cfg!(feature = "codebuff")),
                ("crush", cfg!(feature = "crush")),
                ("dsh", cfg!(feature = "dsh")),
                ("goose", cfg!(feature = "goose")),
                ("grok_bot", cfg!(feature = "grok-bot")),
                ("hermes", cfg!(feature = "hermes")),
                ("zcode", cfg!(feature = "zcode")),
                ("maka", cfg!(feature = "maka")),
                ("t3code", cfg!(feature = "t3code")),
                ("shelley", cfg!(feature = "shelley")),
            ]);
            // Factory slugs are the connector-native names (e.g. `copilot`
            // for VS Code Copilot chat, which this registry knows as
            // `github-copilot`), so compare after canonicalising. Every
            // factory must map into KNOWN_CONNECTORS: a factory registered
            // under a slug the registry cannot name is unreachable from
            // `franken_detection_for_connector`, and a slug registered twice
            // means two factories fight over one connector.
            let mut factory_slugs: HashSet<&str> = HashSet::new();
            for (raw, _) in get_connector_factories() {
                let canonical = canonical_connector_slug(raw).unwrap_or_else(|| {
                    // ubs:ignore[rust.ownership.panic-macro] — Fail this registry invariant test if a factory has no canonical public connector name.
                    panic!("factory slug {raw} does not canonicalise into KNOWN_CONNECTORS")
                });
                assert!(
                    factory_slugs.insert(canonical),
                    "connector {canonical} is registered twice in the factory list (via {raw})"
                );
            }
            for slug in KNOWN_CONNECTORS {
                match feature_gated.get(slug) {
                    Some(false) => assert!(
                        !factory_slugs.contains(slug),
                        "connector {slug} registered a factory although its cargo feature is off"
                    ),
                    Some(true) | None => assert!(
                        factory_slugs.contains(slug),
                        "connector {slug} needs a factory registration, a feature gate entry, or a detection-only listing"
                    ),
                }
            }
        }
    }
}
