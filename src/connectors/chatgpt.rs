//! Connector for ChatGPT desktop history and explicitly selected JSON exports.
//!
//! ChatGPT stores conversations in:
//! - macOS: ~/Library/Application Support/com.openai.chat/
//!
//! Plaintext desktop history and exports are available with `connectors`.
//! The `chatgpt` feature enables key discovery and AES-256-GCM decryption.
//!
//! Exact `conversations.json` and numbered shard roots import plaintext export arrays.
//! Export directories and unrelated JSON files are not automatically discovered.
//!
//! ## Conversation storage versions:
//! - v1 (legacy): Plain JSON files in `conversations-{uuid}/` (unencrypted)
//! - v2/v3: Encrypted files in `conversations-v2-{uuid}/` or `conversations-v3-{uuid}/`
//!
//! ## Encryption Details (v2/v3):
//! ChatGPT desktop encrypts conversations using AES-256-GCM with a key stored in the
//! macOS Keychain under access group `2DC432GLL2.com.openai.shared`.
//!
//! **Important**: The encryption key is protected by Apple's Keychain Access Groups
//! mechanism, which requires the accessing app to be signed with OpenAI's Team ID
//! (2DC432GLL2). This means third-party apps cannot directly access the key.
//!
//! ## Decryption Options:
//! To decrypt v2/v3 conversations, you can:
//! 1. Set the `CHATGPT_ENCRYPTION_KEY` environment variable to the base64-encoded key
//! 2. Create a key file at `~/.config/cass/chatgpt_key.bin` containing the raw 32-byte key
//!
//! The key can potentially be extracted by:
//! - Using Keychain Access.app to export the key (requires user authorization)
//! - Running a helper tool signed with appropriate entitlements
//!
//! ## File Format:
//! Encrypted files appear to use AES-256-GCM with:
//! - 12-byte nonce at the start
//! - Encrypted JSON data
//! - 16-byte authentication tag at the end

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::doc_markdown,
    clippy::map_unwrap_or,
    clippy::missing_const_for_fn,
    clippy::must_use_candidate,
    clippy::redundant_closure_for_method_calls,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unreadable_literal
)]

mod export_reader;
#[cfg(feature = "chatgpt-zip")]
mod export_zip;
use export_reader::ExportInput;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[cfg(feature = "chatgpt")]
use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use anyhow::{Context, Result};
use base64::prelude::*;
use serde::de::{self, SeqAccess, Visitor};
use serde_json::Value;
use walkdir::WalkDir;

use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{
    excluded_scan_paths_from_env, path_is_excluded, read_capped_bytes, unwrap_skill_invocations,
};
use super::{
    Connector, extract_invocations_from_content_blocks, file_modified_since,
    franken_detection_for_connector, parse_timestamp,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

/// Nonce size for AES-GCM (12 bytes)
#[cfg(feature = "chatgpt")]
const NONCE_SIZE: usize = 12;
/// Authentication tag size for AES-GCM (16 bytes)
#[cfg(feature = "chatgpt")]
const TAG_SIZE: usize = 16;
/// AES-256 key size (32 bytes)
const KEY_SIZE: usize = 32;

pub struct ChatGptConnector {
    /// Optional encryption key for v2/v3 conversations
    encryption_key: Option<[u8; KEY_SIZE]>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceFormat {
    Native {
        encrypted: bool,
    },
    Export,
    #[cfg(feature = "chatgpt-zip")]
    Archive,
}

enum Selection {
    File(SourceFormat),
    Profile { encrypted: bool },
    App { follow_profile_links: bool },
}

struct ValidatedExport {
    input: ExportInput<fs::File>,
    reserved_ids: HashSet<String>,
}

/// Deserialize one export entry at a time without retaining the full corpus.
struct ExportValuesVisitor<'a> {
    on_value: &'a mut dyn FnMut(Value, usize) -> Result<()>,
    callback_error: &'a mut Option<anyhow::Error>,
}

impl<'de> Visitor<'de> for ExportValuesVisitor<'_> {
    type Value = usize;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an array of ChatGPT conversations")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<usize, A::Error> {
        let mut index = 0;
        while let Some(value) = sequence.next_element::<Value>()? {
            if let Err(error) = (self.on_value)(value, index) {
                // Preserve the original sink error rather than replacing it
                // with serde's text-only error, and stop before the next item.
                *self.callback_error = Some(error);
                return Err(de::Error::custom("ChatGPT export processing stopped"));
            }
            index += 1;
        }
        Ok(index)
    }
}

impl Default for ChatGptConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatGptConnector {
    pub fn new() -> Self {
        #[cfg(feature = "chatgpt")]
        let encryption_key = Self::load_encryption_key();
        #[cfg(feature = "chatgpt")]
        if encryption_key.is_some() {
            tracing::info!(
                "chatgpt encryption key loaded, encrypted conversations will be decrypted"
            );
        }
        #[cfg(not(feature = "chatgpt"))]
        let encryption_key = None;
        Self { encryption_key }
    }

    /// Construct with an explicitly supplied AES-256 key, bypassing the
    /// `CHATGPT_ENCRYPTION_KEY` / key-file discovery entirely.
    ///
    /// This is the env-free injection seam (cass qu81y): hosts and tests
    /// that already hold key material pass it directly instead of mutating
    /// process-global environment, which is unsound under parallel test
    /// scheduling and leaks state on panic.
    #[cfg(feature = "chatgpt")]
    #[must_use]
    pub fn with_encryption_key(key: [u8; KEY_SIZE]) -> Self {
        Self {
            encryption_key: Some(key),
        }
    }

    /// Load encryption key from environment variable or key file
    #[cfg(feature = "chatgpt")]
    fn load_encryption_key() -> Option<[u8; KEY_SIZE]> {
        // Try environment variable first (base64-encoded)
        if let Ok(key_b64) = dotenvy::var("CHATGPT_ENCRYPTION_KEY") {
            if let Ok(key_bytes) = BASE64_STANDARD.decode(key_b64.trim()) {
                if key_bytes.len() == KEY_SIZE {
                    let mut key = [0u8; KEY_SIZE];
                    key.copy_from_slice(&key_bytes);
                    tracing::debug!(
                        "chatgpt encryption key loaded from CHATGPT_ENCRYPTION_KEY env var"
                    );
                    return Some(key);
                }
                tracing::warn!(
                    "CHATGPT_ENCRYPTION_KEY has wrong length: {} (expected {})",
                    key_bytes.len(),
                    KEY_SIZE
                );
            } else {
                tracing::warn!("CHATGPT_ENCRYPTION_KEY is not valid base64");
            }
        }

        // Try key file
        let key_file_paths = [
            dirs::config_dir().map(|p| p.join("cass/chatgpt_key.bin")),
            dirs::home_dir().map(|p| p.join(".config/cass/chatgpt_key.bin")),
            dirs::home_dir().map(|p| p.join(".cass/chatgpt_key.bin")),
        ];

        for path_opt in key_file_paths.iter().flatten() {
            if path_opt.exists() {
                // [coding_agent_session_search-srzwm] Refuse symlinks
                // and refuse mode > 0600. The AES-256 key in this file
                // decrypts the operator's ChatGPT conversation history;
                // an OS-shared dev box where another user has read
                // access to ~/.config/cass/ would expose every
                // ChatGPT conversation. SSH refuses to use a private
                // key with mode > 0600 for this exact reason — apply
                // the same discipline here.
                if !Self::chatgpt_key_file_mode_is_safe(path_opt) {
                    continue;
                }
                match fs::read(path_opt) {
                    Ok(key_bytes) if key_bytes.len() == KEY_SIZE => {
                        let mut key = [0u8; KEY_SIZE];
                        key.copy_from_slice(&key_bytes);
                        tracing::debug!(path = %path_opt.display(), "chatgpt encryption key loaded from file");
                        return Some(key);
                    }
                    Ok(key_bytes) => {
                        tracing::warn!(
                            path = %path_opt.display(),
                            "chatgpt key file has wrong size: {} (expected {})",
                            key_bytes.len(),
                            KEY_SIZE
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            path = %path_opt.display(),
                            error = %e,
                            "failed to read chatgpt key file"
                        );
                    }
                }
            }
        }

        None
    }

    /// `coding_agent_session_search-srzwm`: gate the chatgpt key file
    /// by the same permission rules SSH applies to private keys.
    /// Refuses symlinks (a symlink to /etc/passwd or /dev/null would
    /// silently load garbage as a "key"), and refuses any mode where
    /// group/other have read/write/exec bits set (mode & 0o077 != 0).
    /// Returns false on Windows / non-Unix where mode bits are not
    /// meaningful in the same way; the caller will then proceed to
    /// fs::read on those platforms (cass desktop encryption is
    /// macOS-only anyway, so this is mostly defensive).
    #[cfg(all(feature = "chatgpt", unix))]
    fn chatgpt_key_file_mode_is_safe(path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let symlink_meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "failed to stat chatgpt key file"
                );
                return false;
            }
        };
        if symlink_meta.file_type().is_symlink() {
            tracing::warn!(
                path = %path.display(),
                "refusing to load chatgpt key file: path is a symlink — \
                 the key file MUST be a regular file owned by the operator"
            );
            return false;
        }
        let mode = symlink_meta.mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:#o}"),
                "refusing to load chatgpt key file: mode {mode:#o} grants \
                 group/other access. Set permissions to 0600 (chmod 600 {})",
                path.display()
            );
            return false;
        }
        true
    }

    #[cfg(all(feature = "chatgpt", not(unix)))]
    fn chatgpt_key_file_mode_is_safe(_path: &Path) -> bool {
        // Windows: mode bits don't carry the same meaning. Fall through
        // to the read; ChatGPT desktop encryption is macOS-only
        // currently, so this branch is largely unreachable.
        true
    }

    /// Get the ChatGPT app support directory
    pub fn app_support_dir() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            dirs::home_dir().map(|h| h.join("Library/Application Support/com.openai.chat"))
        }
        #[cfg(not(target_os = "macos"))]
        {
            // ChatGPT desktop is currently macOS only
            None
        }
    }

    /// Native files keep their directory's storage version when selected by a
    /// watcher. Do not claim arbitrary JSON files from other providers.
    fn native_file_encryption(path: &Path) -> Option<bool> {
        if path.is_dir()
            || !matches!(
                path.extension().and_then(|extension| extension.to_str()),
                Some("json" | "data")
            )
        {
            return None;
        }
        Self::conversation_dir_encryption(path.parent()?)
    }

    fn conversation_dir_encryption(path: &Path) -> Option<bool> {
        Self::profile_encryption(path.file_name()?.to_str()?)
    }

    fn profile_encryption(name: &str) -> Option<bool> {
        name.starts_with("conversations-")
            .then(|| name.contains("-v2-") || name.contains("-v3-"))
    }

    fn is_export_path(path: &Path) -> bool {
        let name = path.file_name().and_then(|name| name.to_str());
        !path.is_dir() && Self::native_file_encryption(path).is_none() && Self::is_export_name(name)
    }

    fn is_export_name(name: Option<&str>) -> bool {
        let numbered_shard = name
            .and_then(|name| name.strip_prefix("conversations-"))
            .and_then(|suffix| suffix.strip_suffix(".json"))
            .is_some_and(|digits| digits.len() >= 3 && digits.bytes().all(|b| b.is_ascii_digit()));
        name == Some("conversations.json") || numbered_shard
    }

    // Current account downloads include index.html; earlier downloads use chat.html.
    // Only a selected bundle may discover loose shards. Never descend into attachments.
    fn has_export_viewer(dir: &Path) -> bool {
        ["chat.html", "index.html"]
            .iter()
            .any(|name| fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file()))
    }

    fn export_members(dir: &Path) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if Self::is_export_name(entry.file_name().to_str()) && entry.file_type()?.is_file() {
                files.push(entry.path());
            }
        }
        files.sort();
        Ok(files)
    }

    /// Enumerate only the immediate profile directories of a selected app.
    fn find_conversation_dirs(base: &Path, follow_profile_links: bool) -> Vec<(PathBuf, bool)> {
        let mut dirs = Vec::new();
        for entry in fs::read_dir(base).into_iter().flatten().flatten() {
            let path = entry.path();
            let is_dir = if follow_profile_links {
                path.is_dir()
            } else {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
            };
            if !is_dir {
                continue;
            }

            if let Some(is_encrypted) = Self::conversation_dir_encryption(&path) {
                dirs.push((path, is_encrypted));
            }
        }

        // Keep connector traversal deterministic across filesystems/runs.
        dirs.sort_by(|a, b| a.0.cmp(&b.0));
        dirs
    }

    fn looks_like_base(path: &Path) -> bool {
        // Recognizable missing or empty stores remain scoped rather than
        // falling back to another live profile on macOS.
        if path
            .file_name()
            .is_some_and(|name| name == "com.openai.chat")
            || Self::conversation_dir_encryption(path).is_some()
        {
            return true;
        }
        if !path.is_dir() {
            return false;
        }

        fs::read_dir(path)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry.file_name().to_str().is_some_and(|name| {
                        name.starts_with("conversations-") && entry.path().is_dir()
                    })
                })
            })
            .unwrap_or(false)
    }

    fn append_explicit_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        if Self::native_file_encryption(base).is_some() || Self::is_export_path(base) {
            roots.push(base.to_path_buf());
            return;
        }
        #[cfg(feature = "chatgpt-zip")]
        if export_zip::is_candidate(base) {
            roots.push(base.to_path_buf());
            return;
        }
        if Self::looks_like_base(base) || Self::has_export_viewer(base) {
            roots.push(base.to_path_buf());
        }

        let candidates = [
            base.join("com.openai.chat"),
            base.join("Library/Application Support/com.openai.chat"),
            base.join("AppData/Roaming/com.openai.chat"),
        ];

        for candidate in candidates {
            if candidate.is_dir() && Self::looks_like_base(&candidate) {
                roots.push(candidate);
            }
        }
    }

    fn conversation_files(dir_path: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in WalkDir::new(dir_path).max_depth(1).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let ext = path.extension().and_then(|s| s.to_str());
            if ext == Some("json") || ext == Some("data") {
                files.push(path.to_path_buf());
            }
        }
        // Keep connector traversal deterministic across filesystems/runs.
        files.sort();
        files
    }

    fn local_selection(path: &Path) -> Selection {
        #[cfg(feature = "chatgpt-zip")]
        if export_zip::is_candidate(path) {
            return Selection::File(SourceFormat::Archive);
        }
        if let Some(encrypted) = Self::native_file_encryption(path) {
            Selection::File(SourceFormat::Native { encrypted })
        } else if Self::is_export_path(path) {
            Selection::File(SourceFormat::Export)
        } else if let Some(encrypted) = Self::conversation_dir_encryption(path) {
            Selection::Profile { encrypted }
        } else {
            Selection::App {
                follow_profile_links: true,
            }
        }
    }

    /// The transport container is not the selected source. Classify using the
    /// original basename and parent, then resolve the file or store through
    /// the mirror helpers (which reject traversal and symlinks).
    fn mirrored_selections(root: &ScanRoot, source: &str) -> Vec<(ScanRoot, Selection)> {
        let mut parts = source.rsplit(['/', '\\']).filter(|part| !part.is_empty());
        let Some(leaf) = parts.next() else {
            return Vec::new();
        };
        #[cfg(feature = "chatgpt-zip")]
        if export_zip::is_candidate(Path::new(leaf)) {
            return root
                .mirrored_file()
                .map(|path| (root.with_path(path), Selection::File(SourceFormat::Archive)))
                .into_iter()
                .collect();
        }
        if matches!(
            Path::new(leaf).extension().and_then(|ext| ext.to_str()),
            Some("json" | "data")
        ) {
            let format = if let Some(encrypted) = parts.next().and_then(Self::profile_encryption) {
                SourceFormat::Native { encrypted }
            } else if Self::is_export_name(Some(leaf)) {
                SourceFormat::Export
            } else {
                return Vec::new();
            };
            return root
                .mirrored_file()
                .map(|path| (root.with_path(path), Selection::File(format)))
                .into_iter()
                .collect();
        }
        if let Some(encrypted) = Self::profile_encryption(leaf) {
            return root
                .mirrored_store(&[leaf])
                .map(|path| (root.with_path(path), Selection::Profile { encrypted }))
                .into_iter()
                .collect();
        }
        let stores: &[&[&str]] = &[
            &["Library", "Application Support", "com.openai.chat"],
            &["AppData", "Roaming", "com.openai.chat"],
            &["com.openai.chat"],
        ];
        let mut selections: Vec<_> = stores
            .iter()
            .filter_map(|store| {
                root.mirrored_store(store).map(|path| {
                    (
                        root.with_path(path),
                        Selection::App {
                            follow_profile_links: false,
                        },
                    )
                })
            })
            .collect();
        if let Some(dir) = root.mirrored_store(&[leaf])
            && Self::has_export_viewer(&dir)
        {
            selections.push((
                root.with_path(dir),
                Selection::App {
                    follow_profile_links: false,
                },
            ));
        }
        selections
    }

    fn source_roots(ctx: &ScanContext) -> Vec<(ScanRoot, Selection)> {
        let mut roots = Vec::new();
        if ctx.use_default_detection() {
            #[cfg(feature = "chatgpt-zip")]
            if export_zip::is_candidate(&ctx.data_dir) {
                return vec![(
                    ScanRoot::local(ctx.data_dir.clone()),
                    Selection::File(SourceFormat::Archive),
                )];
            }
            let base = if Self::native_file_encryption(&ctx.data_dir).is_some()
                || Self::is_export_path(&ctx.data_dir)
                || Self::has_export_viewer(&ctx.data_dir)
                || Self::looks_like_base(&ctx.data_dir)
            {
                Some(ctx.data_dir.clone())
            } else {
                Self::app_support_dir()
            };
            if let Some(base) = base {
                let selection = Self::local_selection(&base);
                roots.push((ScanRoot::local(base), selection));
            }
        } else {
            for root in &ctx.scan_roots {
                if root.origin.is_remote()
                    && let Some(source) = &root.mirrored_source_path
                {
                    roots.extend(Self::mirrored_selections(root, source));
                    continue;
                }
                let mut candidates = Vec::new();
                Self::append_explicit_roots(&mut candidates, &root.path);
                roots.extend(candidates.into_iter().map(|path| {
                    let selection = Self::local_selection(&path);
                    (root.with_path(path), selection)
                }));
            }
        }

        // Exact files and narrower stores own overlapping sources before
        // freshness filtering. A long directory alias must not steal ownership.
        roots.sort_by_cached_key(|(root, _)| {
            (
                std::cmp::Reverse(Self::source_identity(&root.path).components().count()),
                root.path.clone(),
            )
        });
        roots.dedup_by(|(a, _), (b, _)| a.path == b.path);
        roots
    }

    fn source_identity(path: &Path) -> PathBuf {
        fs::canonicalize(path).unwrap_or_else(|_| {
            path.parent()
                .and_then(|parent| fs::canonicalize(parent).ok())
                .zip(path.file_name())
                .map_or_else(|| path.to_path_buf(), |(parent, name)| parent.join(name))
        })
    }

    /// Visit the same admitted files for discovery and every scan entry point.
    /// Enumerate one conversation directory at a time so sink errors stop
    /// before later directories or transcripts are read.
    fn visit_sources(
        &self,
        ctx: &ScanContext,
        excluded_paths: &[PathBuf],
        on_source: &mut dyn FnMut(&ScanRoot, PathBuf, SourceFormat) -> Result<()>,
    ) -> Result<()> {
        let mut seen_files = HashSet::new();
        let mut visit_file = |root: &ScanRoot, path: PathBuf, format: SourceFormat| {
            if (matches!(format, SourceFormat::Native { encrypted: true })
                && self.encryption_key.is_none())
                || path_is_excluded(&path, excluded_paths)
                || !seen_files.insert(Self::source_identity(&path))
                || !file_modified_since(&path, ctx.since_ts)
            {
                return Ok(());
            }
            #[cfg(feature = "chatgpt-zip")]
            if format == SourceFormat::Archive && !export_zip::admitted(&path) {
                return Ok(());
            }
            on_source(root, path, format)
        };

        for (root, selection) in Self::source_roots(ctx) {
            if !root.path.exists() || path_is_excluded(&root.path, excluded_paths) {
                continue;
            }
            let profiles = match selection {
                Selection::File(format) => {
                    if root.path.is_file() {
                        visit_file(&root, root.path.clone(), format)?;
                    }
                    continue;
                }
                Selection::Profile { encrypted } => {
                    if !root.path.is_dir() {
                        continue;
                    }
                    vec![(root.path.clone(), encrypted)]
                }
                Selection::App {
                    follow_profile_links,
                } => {
                    if Self::has_export_viewer(&root.path) {
                        for path in Self::export_members(&root.path)? {
                            visit_file(&root, path, SourceFormat::Export)?;
                        }
                    }
                    Self::find_conversation_dirs(&root.path, follow_profile_links)
                }
            };
            for (dir_path, is_encrypted) in profiles {
                if path_is_excluded(&dir_path, excluded_paths)
                    || (is_encrypted && self.encryption_key.is_none())
                {
                    continue;
                }
                for path in Self::conversation_files(&dir_path) {
                    visit_file(
                        &root,
                        path,
                        SourceFormat::Native {
                            encrypted: is_encrypted,
                        },
                    )?;
                }
            }
        }
        Ok(())
    }

    fn discover_sources(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut out = Vec::new();
        self.visit_sources(ctx, &excluded_paths, &mut |root, path, _| {
            out.push(
                DiscoveredSourceFile::new(
                    "chatgpt",
                    root,
                    path,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata(),
            );
            Ok(())
        })?;
        Ok(out)
    }

    /// Decrypt an encrypted conversation file
    #[cfg(feature = "chatgpt")]
    fn decrypt_file(&self, data: &[u8]) -> Result<Vec<u8>> {
        let key = self.encryption_key.ok_or_else(|| {
            anyhow::anyhow!(
                "No encryption key available. Set CHATGPT_ENCRYPTION_KEY env var or create key file."
            )
        })?;

        if data.len() < NONCE_SIZE + TAG_SIZE {
            anyhow::bail!("Encrypted data too short: {} bytes", data.len());
        }

        // Extract nonce from the beginning. (`Nonce::from_slice` is
        // deprecated in aes-gcm 0.11; TryFrom keeps the length check
        // explicit.)
        let nonce = Nonce::try_from(&data[..NONCE_SIZE])
            .map_err(|_| anyhow::anyhow!("invalid nonce length in encrypted file"))?;

        // The rest is ciphertext + tag
        let ciphertext = &data[NONCE_SIZE..];

        // Create cipher and decrypt
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| anyhow::anyhow!("Failed to create cipher: {}", e))?;

        let plaintext = cipher
            .decrypt(&nonce, ciphertext)
            .map_err(|e| anyhow::anyhow!("Decryption failed: {}", e))?;

        Ok(plaintext)
    }

    /// Parse a conversation file (JSON or encrypted data format)
    fn parse_conversation_file(
        &self,
        path: &Path,
        _since_ts: Option<i64>,
        is_encrypted: bool,
    ) -> Result<Option<NormalizedConversation>> {
        let Some(content_bytes) =
            read_capped_bytes(path).with_context(|| format!("read {}", path.display()))?
        else {
            tracing::warn!(path = %path.display(), "skipping large file (>100MB)");
            return Ok(None);
        };

        let bytes = if is_encrypted {
            #[cfg(feature = "chatgpt")]
            {
                self.decrypt_file(&content_bytes)?
            }
            #[cfg(not(feature = "chatgpt"))]
            anyhow::bail!("ChatGPT encrypted history requires the chatgpt feature");
        } else {
            content_bytes
        };
        let content = std::str::from_utf8(&bytes)
            .with_context(|| format!("content is not valid UTF-8 from {}", path.display()))?;

        let val: Value = serde_json::from_str(content)
            .with_context(|| format!("parse JSON from {}", path.display()))?;

        Ok(Self::project_conversation(&val, path, is_encrypted))
    }

    /// Walk through structural nodes too: the selected leaf can have no message.
    /// A broken chain cannot establish which replies the user selected.
    fn active_branch<'a>(
        mapping: &'a serde_json::Map<String, Value>,
        current: Option<&'a Value>,
    ) -> Option<HashSet<&'a str>> {
        let mut cursor = current?.as_str()?;
        let mut active = HashSet::new();
        loop {
            let node = mapping.get(cursor)?.as_object()?;
            if !active.insert(cursor) {
                return None;
            }
            match node.get("parent") {
                None | Some(Value::Null) => return Some(active),
                Some(parent) => cursor = parent.as_str()?,
            }
        }
    }

    /// Rank independent nodes by timestamp and ID, emitting parents first even
    /// when their timestamps are missing or clocks run backwards.
    fn ordered_mapping(mapping: &serde_json::Map<String, Value>) -> Vec<(&str, &Value)> {
        let mut nodes: Vec<_> = mapping
            .iter()
            .map(|(id, node)| (id.as_str(), node))
            .collect();
        nodes.sort_unstable_by(|(id_a, a), (id_b, b)| {
            let timestamp = |node: &Value| node.get("message")?.get("create_time")?.as_f64();
            match (timestamp(a), timestamp(b)) {
                (Some(a), Some(b)) => a.total_cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| id_a.cmp(id_b))
        });
        let ranks: HashMap<_, _> = nodes
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (*id, i))
            .collect();
        let mut children = vec![Vec::new(); nodes.len()];
        let mut ready = BinaryHeap::new();
        for (i, (_, node)) in nodes.iter().enumerate() {
            if let Some(parent) = node
                .get("parent")
                .and_then(Value::as_str)
                .and_then(|id| ranks.get(id))
            {
                children[*parent].push(i);
            } else {
                ready.push(Reverse(i));
            }
        }
        let mut ordered = Vec::with_capacity(nodes.len());
        let mut emitted = vec![false; nodes.len()];
        while let Some(Reverse(i)) = ready.pop() {
            emitted[i] = true;
            ordered.push(nodes[i]);
            ready.extend(children[i].iter().copied().map(Reverse));
        }
        // Cyclic components have no topological order. Keep them searchable in
        // deterministic order rather than dropping them from the archive.
        ordered.extend(
            nodes
                .into_iter()
                .zip(emitted)
                .filter_map(|(node, seen)| (!seen).then_some(node)),
        );
        ordered
    }

    // Both native multimodal parts and Chat Completions content arrays may
    // carry asset pointers alongside speech or text. Only rendered fields
    // from known part types belong in searchable text.
    fn part_text<'a>(part: &'a Value, role: &str) -> Option<&'a str> {
        if let Some(text) = part.as_str() {
            return Some(text);
        }
        let kind = part
            .get("content_type")
            .or_else(|| part.get("type"))?
            .as_str()?;
        let field = match kind {
            "audio_transcription" | "text" | "input_text" | "output_text" => "text",
            "refusal" if role == "assistant" => "refusal",
            _ => return None,
        };
        part.get(field)?.as_str()
    }

    /// Interactive text replies can carry widget markup in `parts` while the
    /// provider stores the readable answer separately. Tool recipients still
    /// need their original content for invocation argument extraction.
    fn interactive_reply_markdown(msg: &Value) -> Option<&str> {
        if msg.pointer("/author/role")?.as_str()? != "assistant"
            || msg.pointer("/content/content_type")?.as_str()? != "text"
            || msg
                .get("recipient")
                .is_some_and(|r| !r.is_null() && r != "all")
        {
            return None;
        }
        msg.pointer("/metadata/model_dil_v2/fallbackMarkdown")?
            .as_str()
            .filter(|markdown| !markdown.trim().is_empty())
    }

    fn message_text(content: &Value, role: &str) -> String {
        if let Some(text) = content.as_str() {
            return text.to_owned();
        }
        if role == "assistant" {
            match content.get("content_type").and_then(Value::as_str) {
                Some("thoughts") => {
                    // Native exports store the summaries as an array; some exported
                    // histories encode that same array as a JSON string.
                    let thoughts = &content["thoughts"];
                    let decoded = thoughts
                        .as_str()
                        .and_then(|value| serde_json::from_str::<Vec<Value>>(value).ok());
                    if let Some(items) = thoughts.as_array().or(decoded.as_ref()) {
                        let mut parts = Vec::new();
                        for item in items {
                            let summary = item.get("summary").and_then(Value::as_str);
                            let body = item.get("content").and_then(Value::as_str);
                            parts.extend(summary.filter(|s| !s.trim().is_empty()));
                            parts.extend(
                                body.filter(|s| !s.trim().is_empty() && Some(*s) != summary),
                            );
                        }
                        if !parts.is_empty() {
                            return parts.join("\n");
                        }
                    }
                }
                Some("reasoning_recap") => {
                    if let Some(recap) = content.get("content").and_then(Value::as_str)
                        && !recap.trim().is_empty()
                    {
                        return recap.to_owned();
                    }
                }
                _ => {}
            }
        }

        if let Some(parts) = content.as_array().or_else(|| content["parts"].as_array()) {
            return parts
                .iter()
                .filter_map(|part| Self::part_text(part, role))
                .collect::<Vec<_>>()
                .join("\n");
        }
        content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn project_conversation(
        val: &Value,
        path: &Path,
        is_encrypted: bool,
    ) -> Option<NormalizedConversation> {
        let mut messages = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;

        // Extract conversation ID
        let conv_id = val
            .get("id")
            .or_else(|| val.get("conversation_id"))
            .and_then(|v| v.as_str())
            .or_else(|| path.file_stem().and_then(|s| s.to_str()))
            .map(String::from);

        // Extract title
        let title = val.get("title").and_then(|v| v.as_str()).map(String::from);

        // Parse messages from mapping structure (ChatGPT format)
        if let Some(mapping) = val.get("mapping").and_then(|v| v.as_object()) {
            let active = Self::active_branch(mapping, val.get("current_node"));
            for (node_id, node) in Self::ordered_mapping(mapping) {
                let Some(msg) = node.get("message").filter(|msg| msg.is_object()) else {
                    continue;
                };
                // Get role
                let role = msg
                    .get("author")
                    .and_then(|a| a.get("role"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("assistant");

                // Skip system messages
                if role == "system" {
                    continue;
                }

                let raw_content_str = Self::interactive_reply_markdown(msg)
                    .map_or_else(|| Self::message_text(&msg["content"], role), str::to_owned);

                let invocations = Self::extract_message_invocations(msg, role, &raw_content_str);
                let content_str = if raw_content_str.trim().is_empty() {
                    if invocations.is_empty() {
                        continue;
                    }
                    invocations
                        .iter()
                        .map(|inv| format!("[Tool: {}]", inv.name))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    raw_content_str
                };

                // Get timestamp (ChatGPT uses float seconds)
                let created_at = msg
                    .get("create_time")
                    .and_then(|v| v.as_f64())
                    .map(|ts| (ts * 1000.0).round() as i64);

                // NOTE: Do NOT filter individual messages by timestamp here!
                // The file-level check in file_modified_since() is sufficient.
                // Filtering messages would cause older messages to be lost when
                // the file is re-indexed after new messages are added.

                started_at = match (started_at, created_at) {
                    (Some(curr), Some(ts)) => Some(curr.min(ts)),
                    (None, Some(ts)) => Some(ts),
                    (other, None) => other,
                };
                ended_at = match (ended_at, created_at) {
                    (Some(curr), Some(ts)) => Some(curr.max(ts)),
                    (None, Some(ts)) => Some(ts),
                    (Some(curr), None) => Some(curr),
                    (None, None) => None,
                };

                // Get model info
                let model = msg
                    .get("metadata")
                    .and_then(|m| m.get("model_slug"))
                    .and_then(|v| v.as_str())
                    .map(String::from);

                // Positions shift when previously unsupported messages become
                // readable. Preserve provider identity so archive consumers can
                // reconcile the full snapshot without treating idx as identity.
                let mut extra = msg.clone();
                if let Some(object) = extra.as_object_mut() {
                    let native_id = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .unwrap_or(node_id);
                    object.insert(
                        "chatgpt_message_id".to_string(),
                        Value::String(native_id.to_owned()),
                    );
                    let mut cass = object
                        .remove("cass")
                        .filter(Value::is_object)
                        .unwrap_or_else(|| serde_json::json!({}));
                    cass["node_id"] = Value::String(node_id.to_owned());
                    if let Some(parent) = node.get("parent").and_then(Value::as_str) {
                        cass["parent_node_id"] = Value::String(parent.to_owned());
                    }
                    if let Some(branch) = &active {
                        cass["on_active_branch"] = Value::Bool(branch.contains(node_id));
                    }
                    if !invocations.is_empty() {
                        cass["tool_call_count"] = serde_json::json!(invocations.len());
                    }
                    object.insert("cass".to_owned(), cass);
                }

                messages.push(NormalizedMessage {
                    idx: messages.len() as i64,
                    role: role.to_string(),
                    author: model,
                    created_at,
                    content: content_str,
                    extra,
                    invocations,
                    snippets: Vec::new(),
                });
            }
        }

        // Also try simple messages array format
        if messages.is_empty()
            && let Some(msgs) = val.get("messages").and_then(|v| v.as_array())
        {
            for item in msgs {
                let role = item
                    .get("role")
                    .and_then(|v| v.as_str())
                    .unwrap_or("assistant");

                if role == "system" {
                    continue;
                }

                // Flat exports use a string or an array of typed content parts.
                let raw_content = item
                    .get("content")
                    .filter(|value| value.is_string() || value.is_array())
                    .map(|value| Self::message_text(value, role))
                    .unwrap_or_default();
                let invocations = Self::extract_message_invocations(item, role, &raw_content);
                let content = if raw_content.trim().is_empty() {
                    if invocations.is_empty() {
                        continue;
                    }
                    invocations
                        .iter()
                        .map(|inv| format!("[Tool: {}]", inv.name))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    raw_content
                };

                let created_at = item
                    .get("timestamp")
                    .or_else(|| item.get("create_time"))
                    .and_then(parse_timestamp);

                // NOTE: Do NOT filter individual messages by timestamp here!
                // File-level check is sufficient for incremental indexing.

                started_at = match (started_at, created_at) {
                    (Some(curr), Some(ts)) => Some(curr.min(ts)),
                    (None, Some(ts)) => Some(ts),
                    (other, None) => other,
                };
                ended_at = match (ended_at, created_at) {
                    (Some(curr), Some(ts)) => Some(curr.max(ts)),
                    (None, Some(ts)) => Some(ts),
                    (Some(curr), None) => Some(curr),
                    (None, None) => None,
                };

                let mut extra = item.clone();
                if let Some(native_id) = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.trim().is_empty())
                    && let Some(object) = extra.as_object_mut()
                {
                    object.insert(
                        "chatgpt_message_id".to_string(),
                        Value::String(native_id.to_owned()),
                    );
                }
                if !invocations.is_empty()
                    && let Some(obj) = extra.as_object_mut()
                {
                    obj.insert(
                        "cass".to_string(),
                        serde_json::json!({ "tool_call_count": invocations.len() }),
                    );
                }

                messages.push(NormalizedMessage {
                    idx: messages.len() as i64,
                    role: role.to_string(),
                    author: match role {
                        "assistant" => item
                            .pointer("/metadata/model_slug")
                            .and_then(Value::as_str)
                            .or_else(|| item.get("model").and_then(Value::as_str)),
                        "tool" | "function" => item.get("name").and_then(Value::as_str),
                        _ => None,
                    }
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_owned),
                    created_at,
                    content,
                    extra,
                    invocations,
                    snippets: Vec::new(),
                });
            }
        }

        if messages.is_empty() {
            return None;
        }

        Some(NormalizedConversation {
            agent_slug: "chatgpt".to_string(),
            external_id: conv_id,
            title,
            workspace: None, // ChatGPT doesn't have workspace concept
            source_path: path.to_path_buf(),
            started_at,
            ended_at,
            metadata: serde_json::json!({
                "source": if is_encrypted { "chatgpt_desktop_encrypted" } else { "chatgpt_desktop" },
                "model": val.get("model").and_then(|v| v.as_str()),
                "encrypted": is_encrypted,
            }),
            messages,
        })
    }

    fn visit_export_values(
        bytes: &[u8],
        on_value: &mut dyn FnMut(Value, usize) -> Result<()>,
    ) -> Result<()> {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        let mut deserializer = serde_json::Deserializer::from_slice(bytes);
        let mut callback_error = None;
        let parsed = serde::Deserializer::deserialize_seq(
            &mut deserializer,
            ExportValuesVisitor {
                on_value,
                callback_error: &mut callback_error,
            },
        );
        if let Some(error) = callback_error {
            return Err(error);
        }
        parsed?;
        deserializer.end()?;
        Ok(())
    }

    fn export_conversation_id(value: &Value) -> Option<&str> {
        ["id", "conversation_id"].into_iter().find_map(|key| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
        })
    }

    fn read_export(path: &Path, snapshot: &SourceSnapshot) -> Result<ValidatedExport> {
        let file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let size = file.metadata()?.len();
        let mut input = ExportInput::open(file, size, export_reader::configured_limit()?)?;
        let mut reserved_ids = HashSet::new();
        Self::validate_export(&mut input, &mut reserved_ids)
            .with_context(|| format!("parse ChatGPT export {}", path.display()))?;
        if input.streamed() {
            snapshot.check(path)?;
            input.rewind()?;
        }
        Ok(ValidatedExport {
            input,
            reserved_ids,
        })
    }

    fn validate_export<R: std::io::Read>(
        input: &mut ExportInput<R>,
        reserved_ids: &mut HashSet<String>,
    ) -> Result<()> {
        // Validate and reserve provider IDs before delivery: a later explicit
        // ID must not collide with an earlier generated fallback. Each Value
        // is discarded before reading the next, never collected as a corpus.
        input.visit(&mut |value, index| {
            if !value.get("mapping").is_some_and(Value::is_object)
                && !value.get("messages").is_some_and(Value::is_array)
            {
                anyhow::bail!(
                    "ChatGPT export entry {index} must contain a mapping object or messages array"
                );
            }
            if let Some(id) = Self::export_conversation_id(&value) {
                reserved_ids.insert(id.to_string());
            }
            Ok(())
        })
    }

    fn emit_export<R: std::io::Read>(
        path: &Path,
        input: &mut ExportInput<R>,
        reserved_ids: &mut HashSet<String>,
        member: Option<&str>,
        snapshot: &SourceSnapshot,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
        defer: &mut dyn FnMut(&Path, anyhow::Error),
    ) -> Result<Option<usize>> {
        let identity = Self::source_identity(path);
        let mut source_key = BASE64_URL_SAFE_NO_PAD.encode(identity.as_os_str().as_encoded_bytes());
        if let Some(member) = member {
            source_key.push('/');
            source_key.push_str(member);
        }
        let mut emitted = 0;
        let mut sink_error = None;
        let streaming = input.streamed();
        let result = input.visit(&mut |value, index| {
            let Some(mut conversation) = Self::project_conversation(&value, path, false) else {
                return Ok(());
            };
            conversation.external_id = Some(Self::export_conversation_id(&value).map_or_else(
                || {
                    let base = format!("chatgpt-export:{source_key}:{index}");
                    let mut id = base.clone();
                    let mut collision = 0;
                    while !reserved_ids.insert(id.clone()) {
                        collision += 1;
                        id = format!("{base}:{collision}");
                    }
                    id
                },
                str::to_string,
            ));
            conversation.metadata["source"] = Value::String("chatgpt_export".to_string());
            conversation.metadata["export_index"] = serde_json::json!(index);
            if let Some(member) = member {
                conversation.metadata["export_member"] = Value::from(member);
            }
            if streaming {
                snapshot.check(path)?;
            }
            if let Err(error) = on_conversation(conversation) {
                sink_error = Some(error);
                anyhow::bail!("ChatGPT export consumer stopped");
            }
            emitted += 1;
            Ok(())
        });
        if let Some(error) = sink_error {
            return Err(error);
        }
        match result.and_then(|()| {
            if streaming {
                snapshot.check(path)
            } else {
                Ok(())
            }
        }) {
            Ok(()) => Ok(Some(emitted)),
            Err(error) => {
                defer(
                    path,
                    error.context(format!("read ChatGPT export {}", path.display())),
                );
                Ok(None)
            }
        }
    }

    fn extract_message_invocations(
        msg: &Value,
        role: &str,
        content_text: &str,
    ) -> Vec<NormalizedInvocation> {
        let parse_json_or_clone = |v: &Value| -> Value {
            v.as_str()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| v.clone())
        };
        let mut invocations = Vec::new();

        // 1. OpenAI-style tool_calls array (top-level or under metadata)
        for ptr in ["/tool_calls", "/metadata/tool_calls"] {
            if let Some(arr) = msg.pointer(ptr).and_then(Value::as_array) {
                for item in arr {
                    let func = item.get("function");
                    let Some(name) = item
                        .get("name")
                        .or_else(|| func.and_then(|f| f.get("name")))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    let call_id = item
                        .get("id")
                        .or_else(|| item.get("call_id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let arguments = item
                        .get("arguments")
                        .or_else(|| item.get("input"))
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

        // 2. ChatGPT invoked_plugin metadata
        if let Some(plugin) = msg
            .pointer("/metadata/invoked_plugin")
            .and_then(Value::as_object)
            && let Some(namespace) = plugin
                .get("namespace")
                .or_else(|| plugin.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            let call_id = plugin
                .get("plugin_id")
                .or_else(|| plugin.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            invocations.push(NormalizedInvocation {
                kind: "tool".to_string(),
                name: namespace.to_string(),
                raw_name: None,
                call_id,
                arguments: None,
            });
        }

        // 3. ChatGPT assistant messages directed at a tool recipient (e.g. "python", "browser", "dalle.text2im", "web.run", "bio")
        if role == "assistant"
            && let Some(recipient) = msg
                .get("recipient")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|r| !r.is_empty() && *r != "all")
        {
            let arguments = if content_text.trim().is_empty() {
                None
            } else {
                Some(
                    serde_json::from_str::<Value>(content_text.trim())
                        .unwrap_or_else(|_| serde_json::json!({ "input": content_text })),
                )
            };
            invocations.push(NormalizedInvocation {
                kind: "tool".to_string(),
                name: recipient.to_string(),
                raw_name: None,
                call_id: msg
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from),
                arguments,
            });
        }

        // 4. Content block arrays (tool_use)
        if let Some(blocks) = msg.get("content").filter(|v| v.is_array()) {
            invocations.extend(extract_invocations_from_content_blocks(blocks));
        }

        unwrap_skill_invocations(&mut invocations);
        invocations
    }
}

impl Connector for ChatGptConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("chatgpt").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut all_convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            all_convs.push(conv);
            Ok(())
        })?;
        Ok(all_convs)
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
        true
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut failures = SourceFailures::default();
        let mut defer = |path: &Path, error: anyhow::Error| failures.record(path, error);
        self.visit_sources(ctx, &excluded_paths, &mut |root, path, format| {
            let discovered = DiscoveredSourceFile::new(
                "chatgpt",
                root,
                path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            let snapshot = SourceSnapshot::capture(&discovered);
            let is_encrypted = matches!(format, SourceFormat::Native { encrypted: true });
            if !hooks.should_scan(&discovered) {
                return Ok(());
            }
            ctx.tick();
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    defer(&path, error.context(format!("inspect {}", path.display())));
                    return Ok(());
                }
            };

            let mut deliver = |mut conversation: NormalizedConversation| {
                root.apply_workspace_rewrite(&mut conversation);
                on_conversation(conversation)
            };
            let emitted = match format {
                SourceFormat::Export => {
                    let mut export = match Self::read_export(&path, &snapshot) {
                        Ok(export) => export,
                        Err(error) => {
                            defer(&path, error);
                            return Ok(());
                        }
                    };
                    let Some(count) = Self::emit_export(
                        &path,
                        &mut export.input,
                        &mut export.reserved_ids,
                        None,
                        &snapshot,
                        &mut deliver,
                        &mut defer,
                    )?
                    else {
                        return Ok(());
                    };
                    count
                }
                #[cfg(feature = "chatgpt-zip")]
                SourceFormat::Archive => {
                    let Some(emitted) =
                        export_zip::scan(&path, &snapshot, &mut deliver, &mut defer)?
                    else {
                        return Ok(());
                    };
                    emitted
                }
                SourceFormat::Native { .. } => {
                    match self.parse_conversation_file(&path, ctx.since_ts, is_encrypted) {
                        Ok(Some(conversation)) => {
                            deliver(conversation)?;
                            1
                        }
                        Ok(None) => return Ok(()),
                        Err(error) => {
                            if error.is::<std::io::Error>() {
                                defer(&path, error);
                            } else {
                                tracing::warn!(path = %path.display(), %error,
                                "ChatGPT native conversation could not be decoded");
                            }
                            return Ok(());
                        }
                    }
                }
            };
            // A receipt certifies the exact source observed before delivery.
            if snapshot.check(&path).is_ok() {
                hooks.complete(&SourceCompletion {
                    source: discovered,
                    required_sidecars: Vec::new(),
                    conversations_emitted: emitted,
                })?;
            }
            Ok(())
        })?;
        // Hosts often show only the top message, so it names the source and the
        // reason, such as an export over the size limit.
        failures.finish_with(|count, first| {
            format!(
                "chatgpt: {count} source(s) could not be read completely, first {}: {}",
                first.path.display(),
                first.error
            )
        })
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        self.discover_sources(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::ScanRoot;
    use serde_json::json;
    use std::fs;
    use tempfile::TempDir;

    // =========================================================================
    // Constructor tests
    // =========================================================================

    #[test]
    #[cfg(feature = "chatgpt")]
    fn connector_with_key_stores_key() {
        let key_bytes = [42u8; KEY_SIZE];
        let connector = ChatGptConnector {
            encryption_key: Some(key_bytes),
        };
        assert!(connector.encryption_key.is_some());
        assert_eq!(connector.encryption_key.unwrap(), key_bytes);
    }

    /// `coding_agent_session_search-srzwm`: pin the SSH-style key-file
    /// permission discipline. Mode 0644 / 0664 / any group-or-other
    /// permission MUST be refused; 0600 (and stricter) MUST pass.
    #[test]
    #[cfg(all(feature = "chatgpt", unix))]
    fn chatgpt_key_file_mode_is_safe_refuses_permissive_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let key_path = dir.path().join("chatgpt_key.bin");
        fs::write(&key_path, [0u8; KEY_SIZE]).unwrap();

        // 0600 — strict, must pass.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            ChatGptConnector::chatgpt_key_file_mode_is_safe(&key_path),
            "0600 mode must be accepted"
        );

        // 0644 — world-readable, must be refused.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            !ChatGptConnector::chatgpt_key_file_mode_is_safe(&key_path),
            "0644 mode (world-readable) MUST be refused — leaks AES-256 key to other users"
        );

        // 0660 — group-readable, must be refused.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o660)).unwrap();
        assert!(
            !ChatGptConnector::chatgpt_key_file_mode_is_safe(&key_path),
            "0660 mode (group-readable) MUST be refused"
        );

        // 0400 — read-only owner, must pass.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o400)).unwrap();
        assert!(
            ChatGptConnector::chatgpt_key_file_mode_is_safe(&key_path),
            "0400 mode must be accepted"
        );
    }

    /// `coding_agent_session_search-srzwm`: symlinks at the key file
    /// path MUST be refused. A symlink to /dev/null or /etc/passwd
    /// would silently load the wrong bytes as a "key" — bad UX (the
    /// decrypt fails further downstream with a confusing error)
    /// AND a TOCTOU surface (the symlink target can change between
    /// stat and read).
    #[test]
    #[cfg(all(feature = "chatgpt", unix))]
    fn chatgpt_key_file_mode_is_safe_refuses_symlinks() {
        let dir = TempDir::new().unwrap();
        let real_key = dir.path().join("real_key.bin");
        fs::write(&real_key, [0u8; KEY_SIZE]).unwrap();
        let link_path = dir.path().join("symlinked_key.bin");
        std::os::unix::fs::symlink(&real_key, &link_path).unwrap();
        assert!(
            !ChatGptConnector::chatgpt_key_file_mode_is_safe(&link_path),
            "symlink at the chatgpt key file path MUST be refused"
        );
    }

    #[test]
    fn connector_without_key_stores_none() {
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        assert!(connector.encryption_key.is_none());
    }

    // =========================================================================
    // find_conversation_dirs tests
    // =========================================================================

    #[test]
    fn find_conversation_dirs_empty_for_nonexistent() {
        let dir = TempDir::new().unwrap();
        let base = dir.path().join("nonexistent");

        let dirs = ChatGptConnector::find_conversation_dirs(&base, true);
        assert!(dirs.is_empty());
    }

    #[test]
    fn find_conversation_dirs_detects_v1_unencrypted() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("conversations-abc123");
        fs::create_dir_all(&conv_dir).unwrap();

        let dirs = ChatGptConnector::find_conversation_dirs(dir.path(), true);

        assert_eq!(dirs.len(), 1);
        assert!(!dirs[0].1); // Not encrypted
    }

    #[test]
    fn find_conversation_dirs_detects_v2_encrypted() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("conversations-v2-abc123");
        fs::create_dir_all(&conv_dir).unwrap();

        let dirs = ChatGptConnector::find_conversation_dirs(dir.path(), true);

        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].1); // Encrypted
    }

    #[test]
    fn find_conversation_dirs_detects_v3_encrypted() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("conversations-v3-abc123");
        fs::create_dir_all(&conv_dir).unwrap();

        let dirs = ChatGptConnector::find_conversation_dirs(dir.path(), true);

        assert_eq!(dirs.len(), 1);
        assert!(dirs[0].1); // Encrypted
    }

    #[test]
    fn find_conversation_dirs_mixed_versions() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("conversations-old")).unwrap();
        fs::create_dir_all(dir.path().join("conversations-v2-new")).unwrap();
        fs::create_dir_all(dir.path().join("other-folder")).unwrap();

        let dirs = ChatGptConnector::find_conversation_dirs(dir.path(), true);

        assert_eq!(dirs.len(), 2);
        // One encrypted, one not
        let encrypted_count = dirs.iter().filter(|(_, enc)| *enc).count();
        let unencrypted_count = dirs.iter().filter(|(_, enc)| !*enc).count();
        assert_eq!(encrypted_count, 1);
        assert_eq!(unencrypted_count, 1);
    }

    #[test]
    fn find_conversation_dirs_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("conversations-zed")).unwrap();
        fs::create_dir_all(dir.path().join("conversations-alpha")).unwrap();

        let dirs = ChatGptConnector::find_conversation_dirs(dir.path(), true);
        assert_eq!(dirs.len(), 2);

        let names: Vec<_> = dirs
            .iter()
            .map(|(path, _)| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["conversations-alpha", "conversations-zed"]);
    }

    #[test]
    fn conversation_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("z.json"), "{}").unwrap();
        fs::write(dir.path().join("a.json"), "{}").unwrap();
        fs::write(dir.path().join("ignore.txt"), "x").unwrap();

        let files = ChatGptConnector::conversation_files(dir.path());
        assert_eq!(files.len(), 2);

        let names: Vec<_> = files
            .iter()
            .map(|path| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(names, vec!["a.json", "z.json"]);
    }

    // =========================================================================
    // decrypt_file tests
    // =========================================================================

    #[test]
    #[cfg(feature = "chatgpt")]
    fn decrypt_file_fails_without_key() {
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let data = vec![0u8; 100];

        let result = connector.decrypt_file(&data);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("No encryption key")
        );
    }

    #[test]
    #[cfg(feature = "chatgpt")]
    fn decrypt_file_fails_for_too_short_data() {
        let connector = ChatGptConnector {
            encryption_key: Some([0u8; KEY_SIZE]),
        };
        // Less than NONCE_SIZE + TAG_SIZE
        let data = vec![0u8; 10];

        let result = connector.decrypt_file(&data);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("too short"));
    }

    #[test]
    #[cfg(feature = "chatgpt")]
    fn decrypt_file_fails_with_wrong_key() {
        let connector = ChatGptConnector {
            encryption_key: Some([0u8; KEY_SIZE]),
        };
        // Valid-length but garbage data
        let data = vec![0u8; NONCE_SIZE + 50 + TAG_SIZE];

        let result = connector.decrypt_file(&data);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Decryption failed")
        );
    }

    // =========================================================================
    // parse_conversation_file tests (mapping format)
    // =========================================================================

    #[test]
    fn parse_mapping_format_conversation() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv1.json");

        let conv_json = json!({
            "id": "conv-123",
            "title": "Test Conversation",
            "mapping": {
                "node1": {
                    "parent": null,
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Hello, ChatGPT!"]},
                        "create_time": 1700000000.123
                    }
                },
                "node2": {
                    "parent": "node1",
                    "message": {
                        "author": {"role": "assistant"},
                        "content": {"parts": ["Hello! How can I help you?"]},
                        "create_time": 1700000001.456,
                        "metadata": {"model_slug": "gpt-4"}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        assert!(result.is_ok());
        let conv = result.unwrap().unwrap();

        assert_eq!(conv.agent_slug, "chatgpt");
        assert_eq!(conv.external_id, Some("conv-123".to_string()));
        assert_eq!(conv.title, Some("Test Conversation".to_string()));
        assert_eq!(conv.messages.len(), 2);

        // Check first message (user)
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Hello, ChatGPT!");

        // Check second message (assistant with model)
        assert_eq!(conv.messages[1].role, "assistant");
        assert!(conv.messages[1].content.contains("How can I help"));
        assert_eq!(conv.messages[1].author, Some("gpt-4".to_string()));
    }

    #[test]
    fn parse_mapping_reads_voice_transcriptions_in_part_order() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("voice.json");
        let conversation = json!({
            "id": "voice-conversation",
            "mapping": {
                "voice-in": {"message": {
                    "id": "native-voice-in",
                    "author": {"role": "user"},
                    "create_time": 1700000000.25,
                    "content": {"content_type": "multimodal_text", "parts": [
                        {"content_type": "real_time_user_audio_video_asset_pointer",
                         "text": "asset metadata is not speech"},
                        {"content_type": "audio_transcription", "text": "¿Dónde está la impresora?", "direction": "in"}
                    ]}
                }},
                "voice-out": {"message": {
                    "author": {"role": "assistant"},
                    "create_time": 1700000001.5,
                    "metadata": {"model_slug": "gpt-4o"},
                    "content": {"content_type": "multimodal_text", "parts": [
                        {"content_type": "audio_transcription", "text": "Check the Wi-Fi setting first.", "direction": "out"},
                        {"content_type": "audio_asset_pointer", "text": "not a transcript"}
                    ]}
                }},
                "mixed": {"message": {
                    "author": {"role": "user"},
                    "create_time": 1700000002.0,
                    "content": {"parts": [
                        "Before.",
                        {"content_type": "audio_transcription", "text": "Spoken middle."},
                        {"content_type": "image_asset_pointer", "text": "not image text"},
                        "After.",
                        {"content_type": "audio_transcription", "text": 42},
                        {"content_type": "audio_transcription"},
                        {"text": "untyped object"}, null, 7
                    ]}
                }},
                "assets-only": {"message": {
                    "author": {"role": "user"},
                    "create_time": 1700000003.0,
                    "content": {"parts": [
                        {"content_type": "image_asset_pointer", "text": "ignore this"},
                        {"content_type": "video_asset_pointer", "text": "ignore this too"},
                        {"content_type": "audio_transcription", "text": "  \n\t"}
                    ]}
                }}
            }
        });
        fs::write(&path, conversation.to_string()).unwrap();
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let parsed = connector
            .parse_conversation_file(&path, None, false)
            .unwrap()
            .unwrap();

        assert_eq!(parsed.messages.len(), 3);
        assert_eq!(parsed.messages[0].content, "¿Dónde está la impresora?");
        assert_eq!(parsed.messages[0].role, "user");
        assert_eq!(parsed.messages[1].content, "Check the Wi-Fi setting first.");
        assert_eq!(parsed.messages[1].role, "assistant");
        assert_eq!(parsed.messages[1].author.as_deref(), Some("gpt-4o"));
        assert_eq!(
            parsed.messages[2].content,
            "Before.\nSpoken middle.\nAfter."
        );
        assert_eq!(parsed.started_at, Some(1_700_000_000_250));
        assert_eq!(parsed.ended_at, Some(1_700_000_002_000));
        assert_eq!(
            parsed.messages[0].extra["chatgpt_message_id"],
            "native-voice-in"
        );
        assert_eq!(parsed.messages[0].extra["id"], "native-voice-in");
        assert_eq!(parsed.messages[1].extra["chatgpt_message_id"], "voice-out");
    }

    #[test]
    fn parse_preserves_message_identity_when_filtered_positions_shift() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("snapshot.json");
        let mut conversation = json!({
            "id": "mutable-snapshot",
            "mapping": {
                "earlier": {"message": {
                    "author": {"role": "user"},
                    "create_time": 1700000000.0,
                    "content": {"parts": []}
                }},
                "later": {"message": {
                    "id": "native-later",
                    "author": {"role": "assistant"},
                    "create_time": 1700000001.0,
                    "content": {"parts": ["Existing reply"]}
                }}
            }
        });
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        fs::write(&path, conversation.to_string()).unwrap();
        let before = connector
            .parse_conversation_file(&path, None, false)
            .unwrap()
            .unwrap();
        conversation["mapping"]["earlier"]["message"]["content"]["parts"] =
            json!([{"content_type": "audio_transcription", "text": "Recovered prompt"}]);
        fs::write(&path, conversation.to_string()).unwrap();
        let after = connector
            .parse_conversation_file(&path, None, false)
            .unwrap()
            .unwrap();
        assert_eq!(before.messages.len(), 1);
        assert_eq!(after.messages.len(), 2);
        assert_eq!(before.messages[0].idx, 0);
        assert_eq!(after.messages[1].idx, 1);
        assert_eq!(
            before.messages[0].extra["chatgpt_message_id"],
            "native-later"
        );
        assert_eq!(before.messages[0].extra, after.messages[1].extra);
        assert_eq!(after.messages[0].extra["chatgpt_message_id"], "earlier");
    }

    #[test]
    fn parse_mapping_preserves_ended_at_with_missing_timestamp() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv_missing_ts.json");

        let conv_json = json!({
            "id": "conv-missing-ts",
            "mapping": {
                "node1": {
                    "parent": null,
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["First message"]},
                        "create_time": 1700000000.0
                    }
                },
                "node2": {
                    "parent": "node1",
                    "message": {
                        "author": {"role": "assistant"},
                        "content": {"parts": ["Second message without timestamp"]}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].content, "First message");
        assert_eq!(conv.messages[1].content, "Second message without timestamp");
        assert_eq!(conv.started_at, Some(1_700_000_000_000));
        assert_eq!(conv.ended_at, Some(1_700_000_000_000));
    }

    #[test]
    fn parse_skips_system_messages() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv.json");

        let conv_json = json!({
            "id": "conv-sys",
            "mapping": {
                "sys": {
                    "parent": null,
                    "message": {
                        "author": {"role": "system"},
                        "content": {"parts": ["You are a helpful assistant."]},
                        "create_time": 1700000000.0
                    }
                },
                "user": {
                    "parent": "sys",
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Hi!"]},
                        "create_time": 1700000001.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        // System message should be skipped
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
    }

    #[test]
    fn parse_skips_empty_content() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv.json");

        let conv_json = json!({
            "id": "conv-empty",
            "mapping": {
                "empty": {
                    "parent": null,
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": [""]},
                        "create_time": 1700000000.0
                    }
                },
                "whitespace": {
                    "parent": "empty",
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["   \n\t  "]},
                        "create_time": 1700000001.0
                    }
                },
                "valid": {
                    "parent": "whitespace",
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Valid message"]},
                        "create_time": 1700000002.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        // Empty/whitespace messages should be skipped
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content, "Valid message");
    }

    // =========================================================================
    // parse_conversation_file tests (simple messages array format)
    // =========================================================================

    #[test]
    fn parse_simple_messages_array_format() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv.json");

        let conv_json = json!({
            "id": "simple-conv",
            "title": "Simple Format",
            "messages": [
                {
                    "role": "user",
                    "content": "Question?",
                    "timestamp": 1700000000000i64
                },
                {
                    "role": "assistant",
                    "content": "Answer!",
                    "timestamp": 1700000001000i64
                }
            ]
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[0].content, "Question?");
        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(conv.messages[1].content, "Answer!");
    }

    #[test]
    fn parse_content_with_text_field() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv.json");

        let conv_json = json!({
            "id": "text-content",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"text": "Using text field instead of parts"},
                        "create_time": 1700000000.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert!(conv.messages[0].content.contains("text field"));
    }

    // =========================================================================
    // Edge case tests
    // =========================================================================

    #[test]
    fn parse_returns_none_for_empty_conversation() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("empty.json");

        let conv_json = json!({
            "id": "empty-conv",
            "mapping": {}
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn parse_handles_missing_optional_fields() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("minimal.json");

        // Minimal conversation - no id, no title, no timestamps
        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Minimal message"]}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 1);
        // external_id falls back to filename stem
        assert!(conv.external_id.is_some());
        assert!(conv.title.is_none());
        assert!(conv.started_at.is_none());
    }

    #[test]
    fn parse_extracts_id_from_conversation_id_field() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("conv.json");

        let conv_json = json!({
            "conversation_id": "alt-id-123",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Test"]}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.external_id, Some("alt-id-123".to_string()));
    }

    #[test]
    fn parse_fails_gracefully_for_invalid_json() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("invalid.json");

        fs::write(&conv_file, "not valid json {{{").unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        assert!(result.is_err());
    }

    #[test]
    fn parse_multipart_content_joins_with_newlines() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("multipart.json");

        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Part 1", "Part 2", "Part 3"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages[0].content, "Part 1\nPart 2\nPart 3");
    }

    #[test]
    fn parse_sets_metadata_correctly() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("meta.json");

        let conv_json = json!({
            "model": "gpt-4-turbo",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Test"]}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.metadata["source"], "chatgpt_desktop");
        assert_eq!(conv.metadata["model"], "gpt-4-turbo");
        assert_eq!(conv.metadata["encrypted"], false);
    }

    #[test]
    fn parse_encrypted_flag_in_metadata() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("enc.json");

        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Test"]}
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        // Parse as unencrypted first to test flag
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);
        let conv = result.unwrap().unwrap();
        assert_eq!(conv.metadata["encrypted"], false);
    }

    // =========================================================================
    // Timestamps and ordering tests
    // =========================================================================

    #[test]
    fn parse_orders_messages_by_create_time() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("ordered.json");

        // Messages in reverse order in JSON
        let conv_json = json!({
            "mapping": {
                "late": {
                    "message": {
                        "author": {"role": "assistant"},
                        "content": {"parts": ["Second"]},
                        "create_time": 1700000002.0
                    }
                },
                "early": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["First"]},
                        "create_time": 1700000001.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        // Should be ordered by create_time
        assert_eq!(conv.messages[0].content, "First");
        assert_eq!(conv.messages[1].content, "Second");
    }

    #[test]
    fn parse_converts_float_timestamp_to_millis() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("ts.json");

        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Test"]},
                        "create_time": 1700000000.5  // .5 seconds
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        // Should be converted to milliseconds
        assert_eq!(conv.messages[0].created_at, Some(1700000000500));
    }

    // =========================================================================
    // Detection tests
    // =========================================================================

    #[test]
    fn detect_not_found_without_app_dir() {
        let connector = ChatGptConnector {
            encryption_key: None,
        };

        let result = connector.detect();
        let _ = result.detected;
    }

    // =========================================================================
    // Scan tests
    // =========================================================================

    #[test]
    fn missing_native_sources_and_empty_stores_keep_default_context_scope() {
        let temp = TempDir::new().unwrap();
        for path in [
            temp.path().join("conversations-v3-profile/missing.data"),
            temp.path().join("conversations-missing"),
            temp.path().join("com.openai.chat"),
        ] {
            let ctx = ScanContext::local_default(path.clone(), None);
            let roots = ChatGptConnector::source_roots(&ctx);
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].0.path, path);
        }
    }

    #[test]
    fn scan_empty_directory_returns_empty() {
        let dir = TempDir::new().unwrap();
        let connector = ChatGptConnector {
            encryption_key: None,
        };

        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn scan_skips_encrypted_without_key() {
        let dir = TempDir::new().unwrap();

        // Create encrypted directory structure
        let conv_dir = dir.path().join("conversations-v2-abc123");
        fs::create_dir_all(&conv_dir).unwrap();

        // Create a conversation file (will be skipped as encrypted)
        let conv_json = json!({
            "id": "test",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Test"]}
                    }
                }
            }
        });
        fs::write(conv_dir.join("conv.json"), conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };

        // Use a context that will make it look for conversations in our dir
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        // Encrypted dirs are skipped without key
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn scan_processes_unencrypted_conversations() {
        let dir = TempDir::new().unwrap();

        // Create a directory structure that mimics com.openai.chat
        let openai_dir = dir.path().join("com.openai.chat");
        fs::create_dir_all(&openai_dir).unwrap();

        // Create unencrypted directory structure
        let conv_dir = openai_dir.join("conversations-uuid123");
        fs::create_dir_all(&conv_dir).unwrap();

        let conv_json = json!({
            "id": "test-conv",
            "title": "Test Title",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Hello!"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });
        fs::write(conv_dir.join("conv.json"), conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };

        // Pass the openai directory so scan recognizes it
        let ctx = ScanContext::local_default(openai_dir.clone(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, Some("Test Title".to_string()));
    }

    #[test]
    fn scan_accepts_base_with_conversations_dir() {
        let dir = TempDir::new().unwrap();

        let conv_dir = dir.path().join("conversations-uuid123");
        fs::create_dir_all(&conv_dir).unwrap();

        let conv_json = json!({
            "id": "test-conv",
            "title": "Direct Base",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Hello!"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });
        fs::write(conv_dir.join("conv.json"), conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };

        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, Some("Direct Base".to_string()));
    }

    #[test]
    fn scan_with_application_support_scan_root() {
        let dir = TempDir::new().unwrap();
        let app_support = dir.path().join("Library").join("Application Support");
        let openai_dir = app_support.join("com.openai.chat");
        let conv_dir = openai_dir.join("conversations-uuid123");
        fs::create_dir_all(&conv_dir).unwrap();

        let conv_json = json!({
            "id": "test-conv",
            "title": "App Support",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Hello!"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });
        fs::write(conv_dir.join("conv.json"), conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };

        let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(app_support)], None);
        let result = connector.scan(&ctx);

        assert!(result.is_ok());
        let convs = result.unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, Some("App Support".to_string()));
    }

    // =========================================================================
    // Edge case tests — malformed input robustness
    // =========================================================================

    #[test]
    fn parse_truncated_json_returns_error() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("truncated.json");
        fs::write(
            &conv_file,
            r#"{"id": "trunc", "mapping": {"node1": {"message":"#,
        )
        .unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);
        assert!(result.is_err(), "truncated JSON should return an error");
    }

    #[test]
    fn parse_type_mismatch_in_mapping_nodes_handled() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("mismatch.json");

        let conv_json = json!({
            "mapping": {
                // Node with string instead of object for message
                "bad1": {
                    "message": "not an object"
                },
                // Node with null message
                "bad2": {
                    "message": null
                },
                // Node without message key
                "bad3": {
                    "parent": "bad2"
                },
                // Node with number instead of object
                "bad4": {
                    "message": 42
                },
                // Valid node
                "good": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Valid"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        assert!(result.is_ok());
        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content, "Valid");
    }

    #[test]
    fn parse_deeply_nested_json_does_not_stack_overflow() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("deep.json");

        // Build deeply nested JSON (200 levels)
        let mut nested = String::new();
        for _ in 0..200 {
            nested.push_str("{\"a\":");
        }
        nested.push('1');
        for _ in 0..200 {
            nested.push('}');
        }
        fs::write(&conv_file, &nested).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        // Should not panic; may error due to recursion limit
        let result = connector.parse_conversation_file(&conv_file, None, false);
        if let Ok(conv) = result {
            assert!(
                conv.is_none(),
                "deep JSON without mapping should return None"
            );
        }
    }

    #[test]
    fn parse_large_message_body_handled() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("large.json");

        let large_content = "x".repeat(1_000_000);
        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": [large_content]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn parse_null_bytes_in_content_handled() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("nullbytes.json");

        let conv_json = json!({
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["before\u{0000}after"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);
        assert!(result.is_ok(), "null bytes should not cause errors");
    }

    #[test]
    fn parse_nonexistent_file_returns_error() {
        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(
            &PathBuf::from("/nonexistent/file.json"),
            None,
            false,
        );
        assert!(result.is_err());
    }

    #[test]
    fn parse_mapping_nodes_without_content_parts_or_text_skipped() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("no_content.json");

        let conv_json = json!({
            "mapping": {
                // Message with content that has neither parts nor text
                "bad": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"type": "unknown"},
                        "create_time": 1700000000.0
                    }
                },
                // Message with parts containing non-string values
                "bad2": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": [42, null, true]},
                        "create_time": 1700000001.0
                    }
                },
                // Valid message
                "good": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Valid"]},
                        "create_time": 1700000002.0
                    }
                }
            }
        });

        fs::write(&conv_file, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);

        let conv = result.unwrap().unwrap();
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content, "Valid");
    }

    #[test]
    fn parse_invalid_utf8_file_returns_error() {
        let dir = TempDir::new().unwrap();
        let conv_file = dir.path().join("bad_utf8.json");
        fs::write(&conv_file, b"\xFF\xFE invalid utf8 bytes").unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let result = connector.parse_conversation_file(&conv_file, None, false);
        assert!(result.is_err(), "invalid UTF-8 should return an error");
    }

    #[test]
    fn scan_mixed_valid_and_invalid_conversation_files() {
        let dir = TempDir::new().unwrap();
        let conv_dir = dir.path().join("conversations-uuid123");
        fs::create_dir_all(&conv_dir).unwrap();

        // Invalid JSON file
        fs::write(conv_dir.join("bad.json"), "not json").unwrap();

        // Valid conversation
        let good_json = json!({
            "id": "good-conv",
            "mapping": {
                "node1": {
                    "message": {
                        "author": {"role": "user"},
                        "content": {"parts": ["Valid conversation"]},
                        "create_time": 1700000000.0
                    }
                }
            }
        });
        fs::write(conv_dir.join("good.json"), good_json.to_string()).unwrap();

        // Empty conversation
        let empty_json = json!({"id": "empty", "mapping": {}});
        fs::write(conv_dir.join("empty.json"), empty_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1, "should extract only the valid conversation");
        assert_eq!(convs[0].messages[0].content, "Valid conversation");
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn parse_conversation_extracts_tool_calls_plugin_and_recipient_invocations() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("conv_tools.json");
        let conv_json = json!({
            "id": "conv-tools",
            "title": "Tool session",
            "mapping": {
                "n1": {
                    "message": {
                        "id": "m1",
                        "author": {"role": "assistant"},
                        "recipient": "python",
                        "content": {"content_type": "code", "text": "print(6 * 7)"},
                        "create_time": 1700000001.0,
                        "metadata": {
                            "model_slug": "gpt-4o",
                            "invoked_plugin": {"namespace": "Wolfram", "plugin_id": "plug_1"},
                            "tool_calls": [
                                {
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "skill",
                                        "arguments": "{\"name\":\"review\"}"
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        fs::write(&file_path, conv_json.to_string()).unwrap();

        let connector = ChatGptConnector {
            encryption_key: None,
        };
        let conv = connector
            .parse_conversation_file(&file_path, None, false)
            .unwrap()
            .expect("conversation parsed");
        assert_eq!(conv.messages.len(), 1);
        let msg = &conv.messages[0];
        assert_eq!(msg.invocations.len(), 3);
        assert_eq!(msg.invocations[0].kind, "skill");
        assert_eq!(msg.invocations[0].name, "review");
        assert_eq!(msg.invocations[0].raw_name.as_deref(), Some("skill"));
        assert_eq!(msg.invocations[1].name, "Wolfram");
        assert_eq!(msg.invocations[1].call_id.as_deref(), Some("plug_1"));
        assert_eq!(msg.invocations[2].name, "python");
        assert_eq!(
            msg.extra
                .pointer("/cass/tool_call_count")
                .and_then(|v| v.as_u64()),
            Some(3)
        );
    }
}
