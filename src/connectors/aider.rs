//! Connector for Aider session logs.
//!
//! Aider stores markdown chat history at:
//! - `<project>/.aider.chat.history.md`
//!
//! User messages are prefixed with `>` (blockquote style); everything else is
//! assistant or system output.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::json;
use walkdir::WalkDir;

use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{
    excluded_scan_paths_from_env, path_is_excluded, read_capped, unwrap_skill_invocations,
};
use super::{Connector, file_modified_since, franken_detection_for_connector};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct AiderConnector;

impl Default for AiderConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl AiderConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Find aider chat history files under the provided roots (limited depth to avoid wide scans).
    fn find_chat_files(roots: &[&Path]) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for root in roots {
            if !root.exists() {
                continue;
            }
            for entry in WalkDir::new(root)
                .max_depth(5)
                .into_iter()
                .filter_entry(|e| {
                    // Warn when the depth cutoff silently prunes a subtree
                    // (the entry itself would have been visited but its
                    // children won't be).
                    if e.depth() == 5 && e.file_type().is_dir() {
                        tracing::debug!(
                            path = %e.path().display(),
                            "aider: depth cutoff at level 5 may skip deeper history files"
                        );
                    }
                    true
                })
                .flatten()
                .filter(|e| e.file_type().is_file())
            {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n == ".aider.chat.history.md")
                {
                    files.push(entry.path().to_path_buf());
                }
            }
        }
        // Keep connector traversal deterministic across filesystems/runs.
        // Dedup is mandatory: default mode adds both cwd and $HOME as roots,
        // which overlap by construction, and explicit nested scan_roots can
        // overlap too — without dedup every history under the shared prefix
        // would be parsed (and emitted) once per covering root.
        files.sort();
        files.dedup();
        files
    }

    fn extract_model_from_line(line: &str) -> Option<String> {
        let trimmed = line.trim_start().trim_start_matches('>').trim_start();
        let rest = trimmed
            .strip_prefix("Main model:")
            .or_else(|| trimmed.strip_prefix("Models:"))?;
        let model = rest
            .trim_start()
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()?
            .trim();
        (!model.is_empty()).then(|| model.to_string())
    }

    fn extract_invocations(role: &str, content: &str) -> Vec<NormalizedInvocation> {
        let mut invocations = Vec::new();
        let mut in_code_block = false;

        for line in content.lines() {
            let trimmed_start = line.trim_start();
            if trimmed_start.starts_with("```") {
                in_code_block = !in_code_block;
                continue;
            }
            if in_code_block {
                continue;
            }
            let trimmed = trimmed_start.trim_end();
            if role == "user" {
                if let Some(cmd) = trimmed
                    .strip_prefix("/run ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "run".to_string(),
                        raw_name: Some("/run".to_string()),
                        call_id: None,
                        arguments: Some(json!({"command": cmd})),
                    });
                } else if let Some(cmd) = trimmed
                    .strip_prefix("/test ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "test".to_string(),
                        raw_name: Some("/test".to_string()),
                        call_id: None,
                        arguments: Some(json!({"command": cmd})),
                    });
                } else if let Some(args) = trimmed
                    .strip_prefix("/git ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "git".to_string(),
                        raw_name: Some("/git".to_string()),
                        call_id: None,
                        arguments: Some(json!({"args": args})),
                    });
                } else if trimmed == "/lint" || trimmed.starts_with("/lint ") {
                    let args = trimmed.strip_prefix("/lint").unwrap_or("").trim();
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "lint".to_string(),
                        raw_name: Some("/lint".to_string()),
                        call_id: None,
                        arguments: (!args.is_empty()).then(|| json!({"args": args})),
                    });
                } else if let Some(url) = trimmed
                    .strip_prefix("/web ")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "web".to_string(),
                        raw_name: Some("/web".to_string()),
                        call_id: None,
                        arguments: Some(json!({"url": url})),
                    });
                } else if let Some(skill) = trimmed
                    .strip_prefix("/skill ")
                    .or_else(|| trimmed.strip_prefix("/load_skill "))
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: "skill".to_string(),
                        raw_name: None,
                        call_id: None,
                        arguments: Some(json!({"name": skill})),
                    });
                }
            } else if let Some(cmd) = trimmed
                .strip_prefix("Running ")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                invocations.push(NormalizedInvocation {
                    kind: "tool".to_string(),
                    name: "run".to_string(),
                    raw_name: None,
                    call_id: None,
                    arguments: Some(json!({"command": cmd})),
                });
            }
        }

        unwrap_skill_invocations(&mut invocations);
        invocations
    }

    fn build_message(
        idx: i64,
        role: &str,
        content: String,
        active_model: Option<&str>,
    ) -> NormalizedMessage {
        let invocations = Self::extract_invocations(role, &content);
        let mut extra = serde_json::Map::new();
        if role == "assistant"
            && let Some(model) = active_model
        {
            extra.insert("model".to_string(), json!(model));
        }
        if !invocations.is_empty() {
            extra.insert(
                "cass".to_string(),
                json!({"tool_call_count": invocations.len()}),
            );
        }
        NormalizedMessage {
            idx,
            role: role.to_string(),
            author: Some(role.to_string()),
            created_at: None,
            content,
            extra: serde_json::Value::Object(extra),
            invocations,
            snippets: Vec::new(),
        }
    }

    #[cfg(test)]
    fn parse_chat_history(&self, path: &Path) -> Result<NormalizedConversation> {
        self.read_chat_history(path)?.ok_or_else(|| {
            anyhow::anyhow!("history has an unsupported encoding or exceeds the scan size cap")
        })
    }

    #[allow(clippy::unused_self)]
    fn read_chat_history(&self, path: &Path) -> Result<Option<NormalizedConversation>> {
        // History files accumulate for years; enforce the project's 100MB
        // scan cap. The BOM strip keeps the first prompt from being
        // misread into the system preamble (U+FEFF is not whitespace).
        let text = match read_capped(path) {
            Ok(Some(text)) => text,
            Ok(None) => {
                tracing::warn!(
                    path = %path.display(),
                    "aider: history exceeds the scan size cap; skipping"
                );
                return Ok(None);
            }
            // `read_capped` identifies decoding errors explicitly. A real
            // reader InvalidData error still needs to be reported for retry.
            Err(error)
                if error
                    .get_ref()
                    .is_some_and(|inner| inner.is::<std::str::Utf8Error>()) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let content = text.trim_start_matches('\u{feff}');
        let mut messages = Vec::new();
        let mut current_role = "system";
        let mut current_content = String::new();
        let mut msg_idx: i64 = 0;
        let mut active_model: Option<String> = None;
        let mut in_code_block = false;

        for line in content.lines() {
            if let Some(model) = Self::extract_model_from_line(line) {
                active_model = Some(model);
            }
            let trimmed_start = line.trim_start();
            let is_quote_user = !in_code_block && line.trim().starts_with('>');
            let is_heading_user = !in_code_block && trimmed_start.starts_with("#### ");

            if is_quote_user || is_heading_user {
                // Only push previous content if switching from non-user role
                if current_role != "user" && !current_content.trim().is_empty() {
                    messages.push(Self::build_message(
                        msg_idx,
                        current_role,
                        current_content.trim().to_string(),
                        active_model.as_deref(),
                    ));
                    msg_idx += 1;
                    current_content.clear();
                }
                current_role = "user";

                // Only strip the prefix "> " / ">" or "#### " but preserve other whitespace
                // to maintain indentation (e.g. for code blocks in prompts).
                let stripped = if is_heading_user {
                    trimmed_start.strip_prefix("#### ").unwrap_or(trimmed_start)
                } else {
                    trimmed_start
                        .strip_prefix("> ")
                        .or_else(|| trimmed_start.strip_prefix('>'))
                        .unwrap_or(trimmed_start)
                };
                current_content.push_str(stripped.trim_end());
            } else {
                if current_role == "user" && !line.trim().is_empty() {
                    if !current_content.trim().is_empty() {
                        messages.push(Self::build_message(
                            msg_idx,
                            "user",
                            current_content.trim().to_string(),
                            active_model.as_deref(),
                        ));
                        msg_idx += 1;
                        current_content.clear();
                    }
                    current_role = "assistant";
                }
                if trimmed_start.starts_with("```") {
                    in_code_block = !in_code_block;
                }
                current_content.push_str(line);
            }
            current_content.push('\n');
        }

        if !current_content.trim().is_empty() {
            messages.push(Self::build_message(
                msg_idx,
                current_role,
                current_content.trim().to_string(),
                active_model.as_deref(),
            ));
        }

        let mtime = fs::metadata(path)?.modified()?;
        let ts = i64::try_from(
            mtime
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);

        let metadata = active_model.map_or_else(|| json!({}), |model| json!({"model": model}));
        let title_dir = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");

        Ok(Some(NormalizedConversation {
            agent_slug: "aider".to_string(),
            external_id: Some(path.to_string_lossy().to_string()),
            title: Some(format!("Aider Chat: {title_dir}")),
            workspace: path.parent().map(std::path::Path::to_path_buf),
            source_path: path.to_path_buf(),
            started_at: Some(ts),
            ended_at: Some(ts),
            metadata,
            messages,
        }))
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();

        let mut add_root = |root: ScanRoot| {
            if !roots.iter().any(|existing| existing.path == root.path) {
                roots.push(root);
            }
        };

        if ctx.use_default_detection() {
            let data_is_history_file = ctx
                .data_dir
                .file_name()
                .is_some_and(|n| n == ".aider.chat.history.md");
            // Guard against ingesting archived/copied aider histories that
            // live inside the cass state dir as phantom live conversations.
            // The agent_search.db marker alone misses fresh/partly-
            // initialised state dirs; also exclude when the data_dir IS
            // (or is under) a directory explicitly named for cass state.
            // Match a complete name token (cass, .cass, cass-state, etc.),
            // not an arbitrary substring in a user or project name such as
            // /home/cassie/projects/cassette-player.
            let is_cass_db_dir = ctx.data_dir.join("agent_search.db").exists()
                || ctx.data_dir.components().any(|component| {
                    component.as_os_str().to_str().is_some_and(|name| {
                        name.split(|ch: char| !ch.is_ascii_alphanumeric())
                            .any(|token| token.eq_ignore_ascii_case("cass"))
                    })
                });

            if let Ok(override_root) = dotenvy::var("CASS_AIDER_DATA_ROOT")
                && !override_root.trim().is_empty()
            {
                add_root(ScanRoot::local(PathBuf::from(override_root.trim())));
            } else if data_is_history_file || (!is_cass_db_dir && ctx.data_dir.is_dir()) {
                // A named history file is an exact scope, including when it
                // is missing. Expanding it to its parent can ingest unrelated
                // projects instead of returning an empty result. An explicit
                // file also takes precedence over the directory-name heuristic.
                add_root(ScanRoot::local(ctx.data_dir.clone()));
            } else {
                if let Ok(cwd) = std::env::current_dir() {
                    add_root(ScanRoot::local(cwd));
                }
                if let Some(home) = dirs::home_dir()
                    && home.join(".aider.chat.history.md").exists()
                {
                    add_root(ScanRoot::local(home));
                }
            }
        } else {
            for root in &ctx.scan_roots {
                add_root(root.clone());
            }
        }

        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let roots: Vec<ScanRoot> = Self::source_roots(ctx)
            .into_iter()
            .filter(|root| !path_is_excluded(&root.path, &excluded_paths))
            .collect();
        let root_refs: Vec<&Path> = roots.iter().map(|root| root.path.as_path()).collect();
        let files = Self::find_chat_files(&root_refs);

        Ok(files
            .into_iter()
            .filter(|path| {
                !path_is_excluded(path, &excluded_paths) && file_modified_since(path, ctx.since_ts)
            })
            .filter_map(|path| {
                roots
                    .iter()
                    .find(|root| path.starts_with(&root.path))
                    .map(|root| {
                        DiscoveredSourceFile::new(
                            "aider",
                            root,
                            path,
                            DiscoveredSourceRole::PrimarySessionLog,
                            true,
                        )
                        .with_fs_metadata()
                    })
            })
            .collect())
    }
}

impl Connector for AiderConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("aider").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conv| {
            conversations.push(conv);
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
        let mut failures = SourceFailures::default();
        for discovered in Self::discover_sources(ctx)? {
            let snapshot = SourceSnapshot::capture(&discovered);
            if !hooks.should_scan(&discovered) {
                continue;
            }
            ctx.tick();
            let snapshot = match snapshot.and_then(|snapshot| {
                snapshot.check(&discovered.source_path)?;
                Ok(snapshot)
            }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    failures.record(&discovered.source_path, error);
                    continue;
                }
            };
            let parsed = match self.read_chat_history(&discovered.source_path) {
                Ok(conversation) => conversation,
                Err(error) => {
                    failures.record(&discovered.source_path, error);
                    continue;
                }
            };
            if let Err(error) = snapshot.check(&discovered.source_path) {
                failures.record(&discovered.source_path, error);
                continue;
            }
            if let Some(mut conv) = parsed {
                ctx.apply_workspace_rewrite_for_path(&discovered.scan_root, &mut conv);
                on_conversation(conv)?;
                if let Err(error) = snapshot.check(&discovered.source_path) {
                    failures.record(&discovered.source_path, error);
                } else {
                    hooks.complete(&SourceCompletion {
                        source: discovered,
                        required_sidecars: Vec::new(),
                        conversations_emitted: 1,
                    })?;
                }
            }
        }
        failures.finish("aider")
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    // =====================================================
    // Constructor Tests
    // =====================================================

    #[test]
    fn new_creates_connector() {
        let connector = AiderConnector::new();
        let _ = connector;
    }

    #[test]
    fn default_creates_connector() {
        let connector = AiderConnector;
        let _ = connector;
    }

    // =====================================================
    // find_chat_files() Tests
    // =====================================================

    #[test]
    fn find_chat_files_finds_aider_history() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "# Chat\n> Hello").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()]);
        assert_eq!(files.len(), 1);
        assert!(
            files[0]
                .to_str()
                .unwrap()
                .contains(".aider.chat.history.md")
        );
    }

    #[test]
    fn find_chat_files_finds_nested_history() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("project").join("subdir");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join(".aider.chat.history.md"), "# Chat").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()]);
        assert_eq!(files.len(), 1);
    }

    #[test]
    fn find_chat_files_ignores_other_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join(".aider.conf.yml"), "config").unwrap();
        fs::write(dir.path().join("chat.md"), "# Chat").unwrap();
        fs::write(dir.path().join("README.md"), "# README").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()]);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_respects_max_depth() {
        let dir = TempDir::new().unwrap();
        // Create deeply nested structure (6 levels deep - beyond max_depth=5)
        let deep = dir
            .path()
            .join("a")
            .join("b")
            .join("c")
            .join("d")
            .join("e")
            .join("f");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join(".aider.chat.history.md"), "# Deep").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()]);
        // Should not find file beyond max_depth=5
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_returns_empty_for_nonexistent_root() {
        let nonexistent = PathBuf::from("/nonexistent/path/to/aider");
        let files = AiderConnector::find_chat_files(&[&nonexistent]);
        assert_eq!(files.len(), 0);
    }

    #[test]
    fn find_chat_files_searches_multiple_roots() {
        let dir1 = TempDir::new().unwrap();
        let dir2 = TempDir::new().unwrap();

        fs::write(dir1.path().join(".aider.chat.history.md"), "# Chat 1").unwrap();
        fs::write(dir2.path().join(".aider.chat.history.md"), "# Chat 2").unwrap();

        let files = AiderConnector::find_chat_files(&[dir1.path(), dir2.path()]);
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn find_chat_files_returns_sorted_order() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("project");
        fs::create_dir_all(project.join("z")).unwrap();
        fs::create_dir_all(project.join("a")).unwrap();
        fs::write(project.join("z").join(".aider.chat.history.md"), "# z").unwrap();
        fs::write(project.join("a").join(".aider.chat.history.md"), "# a").unwrap();

        let files = AiderConnector::find_chat_files(&[dir.path()]);
        assert_eq!(files.len(), 2);

        let parents: Vec<_> = files
            .iter()
            .map(|p| {
                p.parent()
                    .and_then(|x| x.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        assert_eq!(parents, vec!["a", "z"]);
    }

    // =====================================================
    // parse_chat_history() Tests
    // =====================================================

    #[test]
    fn parse_chat_history_parses_user_messages() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello, Aider!\n> How are you?").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
        assert!(conv.messages[0].content.contains("Hello, Aider!"));
        assert!(conv.messages[0].content.contains("How are you?"));
    }

    #[test]
    fn parse_chat_history_parses_assistant_messages() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> User message\nAssistant response here.\nMore response.";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 2);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
        assert!(conv.messages[1].content.contains("Assistant response"));
    }

    #[test]
    fn parse_chat_history_handles_conversation_flow() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> First user message\nFirst assistant response\n\n> Second user message\nSecond assistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 4);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(conv.messages[1].role, "assistant");
        assert_eq!(conv.messages[2].role, "user");
        assert_eq!(conv.messages[3].role, "assistant");
    }

    #[test]
    fn parse_chat_history_sets_agent_slug() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.agent_slug, "aider");
    }

    #[test]
    fn parse_chat_history_sets_workspace_to_parent() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().join("my-project");
        fs::create_dir_all(&project).unwrap();
        let history_file = project.join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.workspace, Some(project));
    }

    #[test]
    fn parse_chat_history_sets_title() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.title.is_some());
        assert!(conv.title.unwrap().contains("Aider Chat"));
    }

    #[test]
    fn parse_chat_history_sets_external_id() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(
            conv.external_id,
            Some(history_file.to_string_lossy().to_string())
        );
    }

    #[test]
    fn parse_chat_history_assigns_sequential_indices() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> First\nResponse 1\n> Second\nResponse 2";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].idx, 0);
        assert_eq!(conv.messages[1].idx, 1);
        assert_eq!(conv.messages[2].idx, 2);
        assert_eq!(conv.messages[3].idx, 3);
    }

    #[test]
    fn parse_chat_history_sets_author_to_role() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> User says\nAssistant says";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].author, Some("user".to_string()));
        assert_eq!(conv.messages[1].author, Some("assistant".to_string()));
    }

    #[test]
    fn parse_chat_history_handles_empty_file() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 0);
    }

    #[test]
    fn parse_chat_history_handles_only_whitespace() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "   \n\n   \n").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // Should handle gracefully (system message with whitespace may be produced)
        // The important thing is it doesn't crash
        assert!(conv.messages.is_empty() || conv.messages[0].content.trim().is_empty());
    }

    #[test]
    fn parse_chat_history_strips_quote_prefix() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello world").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages[0].content.trim(), "Hello world");
        assert!(!conv.messages[0].content.contains("> "));
    }

    #[test]
    fn parse_chat_history_uses_file_mtime_for_timestamp() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.started_at.is_some());
        assert!(conv.ended_at.is_some());
        // Timestamp should be recent (within last minute)
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        assert!(conv.started_at.unwrap() > now - 60000);
    }

    // =====================================================
    // scan() Tests
    // =====================================================

    #[test]
    fn scan_finds_and_parses_history_files() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello Aider\nHello! How can I help?").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "aider");
        assert_eq!(convs[0].messages.len(), 2);
    }

    #[test]
    fn scan_handles_empty_directory() {
        let dir = TempDir::new().unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 0);
    }

    #[test]
    fn scan_finds_multiple_history_files() {
        let dir = TempDir::new().unwrap();
        let proj1 = dir.path().join("project1");
        let proj2 = dir.path().join("project2");
        fs::create_dir_all(&proj1).unwrap();
        fs::create_dir_all(&proj2).unwrap();

        fs::write(proj1.join(".aider.chat.history.md"), "> Hello 1").unwrap();
        fs::write(proj2.join(".aider.chat.history.md"), "> Hello 2").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 2);
    }

    #[test]
    fn scan_sets_source_path() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        fs::write(&history_file, "> Hello").unwrap();

        let connector = AiderConnector::new();
        let ctx = ScanContext::local_default(dir.path().to_path_buf(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs[0].source_path, history_file);
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    // =====================================================
    // Edge Cases
    // =====================================================

    #[test]
    fn parse_chat_history_handles_multiline_user_message() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> Line 1\n> Line 2\n> Line 3\nAssistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // User message should contain all three lines
        assert!(conv.messages[0].content.contains("Line 1"));
        assert!(conv.messages[0].content.contains("Line 2"));
        assert!(conv.messages[0].content.contains("Line 3"));
    }

    #[test]
    fn parse_chat_history_handles_code_blocks() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> Add a function\nHere's the code:\n```python\ndef hello():\n    print(\"Hello\")\n```\nDone!";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 2);
        assert!(conv.messages[1].content.contains("```python"));
        assert!(conv.messages[1].content.contains("def hello"));
    }

    #[test]
    fn parse_chat_history_handles_special_characters() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> What does `foo()` do?\nThe function `foo()` returns \"bar\".";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(conv.messages[0].content.contains("`foo()`"));
        assert!(conv.messages[1].content.contains("\"bar\""));
    }

    // =====================================================
    // Edge case tests — malformed input robustness (br-2w98)
    // =====================================================

    #[test]
    fn parse_chat_history_invalid_utf8_returns_error() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Write invalid UTF-8 bytes
        fs::write(&history_file, b"\xFF\xFE invalid utf8 bytes here").unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        // fs::read_to_string will fail on invalid UTF-8
        assert!(result.is_err(), "invalid UTF-8 file should return an error");
    }

    #[test]
    fn parse_chat_history_large_file_handled() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Create a 1MB file with repeated user/assistant exchanges
        let mut content = String::new();
        for i in 0..1000 {
            let _ = writeln!(content, "> User message number {i}");
            let _ = writeln!(content, "Assistant response number {i}\n");
        }
        fs::write(&history_file, &content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert!(
            conv.messages.len() >= 2000,
            "large file should produce many messages"
        );
    }

    #[test]
    fn parse_chat_history_bare_quote_marker_only() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Lines with just ">" and no content
        let content = ">\n>\n>\nAssistant response";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "bare quote markers should not cause errors");
    }

    #[test]
    fn parse_chat_history_only_user_messages_no_assistant() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> First user message\n> Second user message\n> Third user message";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // All user messages should be in a single user message
        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].role, "user");
    }

    #[test]
    fn parse_chat_history_only_assistant_no_user() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // No ">" prefix = not a user message; starts as system role
        let content = "Just some text without any quote markers\nMore text here";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        // Should produce a system message
        assert!(!conv.messages.is_empty());
        assert_eq!(conv.messages[0].role, "system");
    }

    #[test]
    fn parse_chat_history_very_long_single_line() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let long_line = format!("> {}", "x".repeat(1_000_000));
        fs::write(&history_file, &long_line).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.messages.len(), 1);
        assert_eq!(conv.messages[0].content.len(), 1_000_000);
    }

    #[test]
    fn parse_chat_history_null_bytes_in_content() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "> Hello\0World\nResponse\0here";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "null bytes should not cause errors");
    }

    #[test]
    fn parse_chat_history_bom_marker_at_start() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // UTF-8 BOM followed by valid content
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\xEF\xBB\xBF> Hello after BOM\n");
        bytes.extend_from_slice(b"Assistant response\n");
        fs::write(&history_file, &bytes).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "BOM marker should not cause errors");
        let conv = result.unwrap();
        // BOM may affect first line parsing but shouldn't crash
        assert!(!conv.messages.is_empty());
    }

    #[test]
    fn parse_chat_history_nonexistent_file_returns_error() {
        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(Path::new("/nonexistent/file.md"));
        assert!(result.is_err(), "nonexistent file should return error");
    }

    #[test]
    fn parse_chat_history_mixed_line_endings() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        // Mix of \r\n (Windows) and \n (Unix) line endings
        let content = "> Hello\r\n> World\r\nAssistant response\nMore response\r\n";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let result = connector.parse_chat_history(&history_file);
        assert!(result.is_ok(), "mixed line endings should not cause errors");
        let conv = result.unwrap();
        assert!(
            conv.messages.len() >= 2,
            "should extract user and assistant messages"
        );
    }

    #[test]
    fn parse_chat_history_extracts_model_headings_and_slash_invocations() {
        let dir = TempDir::new().unwrap();
        let history_file = dir.path().join(".aider.chat.history.md");
        let content = "\
# aider chat started at 2025-02-01 10:15:30
Main model: claude-3-7-sonnet-20250219 with diff edit format
#### /run cargo test --lib
#### /skill github-prs
Running cargo test --lib
All tests passed!
";
        fs::write(&history_file, content).unwrap();

        let connector = AiderConnector::new();
        let conv = connector.parse_chat_history(&history_file).unwrap();

        assert_eq!(conv.metadata["model"], "claude-3-7-sonnet-20250219");
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[0].role, "system");

        let user_msg = &conv.messages[1];
        assert_eq!(user_msg.role, "user");
        assert_eq!(user_msg.invocations.len(), 2);
        assert_eq!(user_msg.invocations[0].kind, "tool");
        assert_eq!(user_msg.invocations[0].name, "run");
        assert_eq!(user_msg.invocations[0].raw_name.as_deref(), Some("/run"));
        assert_eq!(
            user_msg.invocations[0].arguments,
            Some(json!({"command": "cargo test --lib"}))
        );
        assert_eq!(user_msg.invocations[1].kind, "skill");
        assert_eq!(user_msg.invocations[1].name, "github-prs");
        assert_eq!(user_msg.invocations[1].raw_name.as_deref(), Some("skill"));
        assert_eq!(user_msg.extra["cass"]["tool_call_count"], 2);

        let asst_msg = &conv.messages[2];
        assert_eq!(asst_msg.role, "assistant");
        assert_eq!(asst_msg.extra["model"], "claude-3-7-sonnet-20250219");
        assert_eq!(asst_msg.invocations.len(), 1);
        assert_eq!(asst_msg.invocations[0].name, "run");
        assert_eq!(asst_msg.extra["cass"]["tool_call_count"], 1);

        let usage = crate::connectors::extract_tokens_for_agent(
            "aider",
            &asst_msg.extra,
            &asst_msg.content,
            &asst_msg.role,
        );
        assert_eq!(usage.tool_call_count, 1);
        assert!(usage.has_tool_calls);
        assert_eq!(
            usage.model_name.as_deref(),
            Some("claude-3-7-sonnet-20250219")
        );
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
    }
}
