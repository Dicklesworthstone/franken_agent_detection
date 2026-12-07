//! Connector for Clawdbot session logs.
//!
//! Clawdbot stores JSONL sessions at:
//! - ~/.clawdbot/sessions/*.jsonl
//!
//! Each line is a message object:
//! {"role":"user|assistant|system","content":"...","timestamp":"2025-01-27T03:30:00.000Z", ...}

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;
use walkdir::WalkDir;

use super::jsonl::{JsonlLines, is_jsonl_read_limit_error};
use super::scan::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks,
};
use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{dedupe_path_key, excluded_scan_paths_from_env, path_is_excluded};
use super::{
    Connector, extract_invocations_from_content_blocks, file_modified_since, flatten_content,
    franken_detection_for_connector, parse_timestamp, unwrap_skill_invocations,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

pub struct ClawdbotConnector;

impl Default for ClawdbotConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl ClawdbotConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn sessions_root() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_default()
            .join(".clawdbot")
            .join("sessions")
    }

    fn looks_like_clawdbot_storage(path: &Path) -> bool {
        // A selected file or native subtree stays selected even when it has
        // disappeared between a watcher event and the scan. Never replace it
        // with the live default history.
        path.extension()
            .is_some_and(|extension| extension == "jsonl")
            || path.file_name().is_some_and(|name| name == ".clawdbot")
            || Self::native_session_root(path).is_some()
    }

    fn native_session_root(path: &Path) -> Option<&Path> {
        path.ancestors().find(|ancestor| {
            ancestor.file_name().is_some_and(|name| name == "sessions")
                && ancestor.parent().is_some_and(|parent| {
                    parent.file_name().is_some_and(|name| name == ".clawdbot")
                })
        })
    }

    pub(crate) fn session_files(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if !root.exists() {
            return out;
        }

        for entry in WalkDir::new(root).into_iter().flatten() {
            if !entry.file_type().is_file() {
                continue;
            }
            if entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl") {
                out.push(entry.path().to_path_buf());
            }
        }

        // Keep connector traversal deterministic across filesystems/runs.
        out.sort();
        out
    }

    fn append_explicit_roots(roots: &mut Vec<PathBuf>, base: &Path) {
        if Self::native_session_root(base).is_some()
            || base
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        {
            roots.push(base.to_path_buf());
        } else if base.file_name().is_some_and(|n| n == ".clawdbot") {
            roots.push(base.join("sessions"));
        }
    }

    fn source_roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots: Vec<ScanRoot> = Vec::new();
        if ctx.use_default_detection() {
            if Self::looks_like_clawdbot_storage(&ctx.data_dir) {
                let mut selected = Vec::new();
                Self::append_explicit_roots(&mut selected, &ctx.data_dir);
                roots.extend(selected.into_iter().map(ScanRoot::local));
            } else {
                let root = Self::sessions_root();
                if root.exists() {
                    roots.push(ScanRoot::local(root));
                }
            }
        } else {
            for root in &ctx.scan_roots {
                if let Some(file) = root.mirrored_file_in_store(&[".clawdbot", "sessions"])
                    && file
                        .path
                        .extension()
                        .is_some_and(|extension| extension == "jsonl")
                {
                    roots.push(file);
                    continue;
                }
                if let Some(mirrored) = root.mirrored_store(&[".clawdbot", "sessions"]) {
                    let mut selected = root.with_path(mirrored);
                    selected
                        .mirrored_source_path
                        .clone_from(&root.mirrored_source_path);
                    roots.push(selected);
                    continue;
                }
                // Mirror identity is an explicit selection. An unresolved or
                // invalid copy must not select native-looking sibling stores.
                if root.origin.is_remote() && root.mirrored_source_path.is_some() {
                    continue;
                }
                let candidate = root.path.join(".clawdbot").join("sessions");
                if candidate.exists() {
                    roots.push(root.with_path(candidate));
                }
                let mut explicit = Vec::new();
                Self::append_explicit_roots(&mut explicit, &root.path);
                roots.extend(explicit.into_iter().map(|path| root.with_path(path)));
            }
        }
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        roots.dedup_by(|a, b| a.path == b.path);
        roots
    }

    fn discover_sources(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        // Same cross-root dedupe scan() applies: overlapping or
        // symlink-aliased roots must not produce duplicate discovered
        // sources (double mirroring downstream).
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut out = Vec::new();
        for root in Self::source_roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for file in Self::session_files(&root.path) {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&file)) {
                    continue;
                }
                if !file_modified_since(&file, ctx.since_ts) {
                    continue;
                }
                out.push(
                    DiscoveredSourceFile::new(
                        "clawdbot",
                        &root,
                        file,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                );
            }
        }
        Ok(out)
    }
    fn parse_session_reader(
        root: &Path,
        file: &Path,
        reader: impl std::io::BufRead,
    ) -> Result<Option<NormalizedConversation>> {
        Self::parse_session_lines(root, file, JsonlLines::new(reader))
    }

    #[allow(clippy::too_many_lines)]
    fn parse_session_lines(
        root: &Path,
        file: &Path,
        lines: impl IntoIterator<Item = std::io::Result<String>>,
    ) -> Result<Option<NormalizedConversation>> {
        let source_path = file.to_path_buf();
        let external_id = source_path
            .strip_prefix(root)
            .ok()
            .and_then(|rel| {
                rel.with_extension("")
                    .to_str()
                    .map(std::string::ToString::to_string)
            })
            .or_else(|| {
                source_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(std::string::ToString::to_string)
            });

        let mut messages = Vec::new();
        let mut started_at: Option<i64> = None;
        let mut ended_at: Option<i64> = None;

        for line_res in lines {
            let line = match line_res {
                Ok(line) => line,
                Err(error) if is_jsonl_read_limit_error(&error) => {
                    tracing::debug!(
                        path = %file.display(),
                        error = %error,
                        "clawdbot: skipping session beyond the JSONL line limit"
                    );
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            if line.trim().is_empty() {
                continue;
            }

            let line = line.trim_start_matches('\u{feff}');
            let val: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let role = val
                .get("role")
                .and_then(|v| v.as_str())
                .unwrap_or("assistant");
            let mut invocations = val
                .get("content")
                .map(extract_invocations_from_content_blocks)
                .unwrap_or_default();
            if let Some(tool_calls) = val.get("tool_calls").and_then(Value::as_array) {
                for call in tool_calls {
                    let func = call.get("function");
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .or_else(|| func.and_then(|f| f.get("name")).and_then(Value::as_str))
                        .filter(|n| !n.trim().is_empty());
                    let Some(name) = name else {
                        continue;
                    };
                    let call_id = call
                        .get("id")
                        .or_else(|| call.get("toolCallId"))
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .map(String::from);
                    let raw_args = call
                        .get("arguments")
                        .or_else(|| call.get("input"))
                        .or_else(|| func.and_then(|f| f.get("arguments")));
                    let arguments = raw_args.map(|arg| {
                        arg.as_str()
                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                            .unwrap_or_else(|| arg.clone())
                    });
                    invocations.push(NormalizedInvocation {
                        kind: "tool".to_string(),
                        name: name.to_string(),
                        raw_name: None,
                        call_id,
                        arguments,
                    });
                }
            }
            unwrap_skill_invocations(&mut invocations);

            let mut content = val.get("content").map(flatten_content).unwrap_or_default();
            if content.trim().is_empty() && !invocations.is_empty() {
                content = invocations
                    .iter()
                    .map(|inv| format!("[Tool: {}]", inv.name))
                    .collect::<Vec<_>>()
                    .join("\n");
            }

            if content.trim().is_empty() {
                continue;
            }

            let created = val.get("timestamp").and_then(parse_timestamp);
            started_at = match (started_at, created) {
                (Some(curr), Some(ts)) => Some(curr.min(ts)),
                (None, Some(ts)) => Some(ts),
                (other, None) => other,
            };
            ended_at = match (ended_at, created) {
                (Some(curr), Some(ts)) => Some(curr.max(ts)),
                (None, Some(ts)) => Some(ts),
                (other, None) => other,
            };

            let role = role.to_string();
            let mut extra = val;
            if !invocations.is_empty()
                && let Some(obj) = extra.as_object_mut()
            {
                obj.insert(
                    "cass".to_string(),
                    serde_json::json!({ "tool_call_count": invocations.len() }),
                );
            }

            messages.push(NormalizedMessage {
                idx: i64::try_from(messages.len()).unwrap_or(i64::MAX),
                role,
                author: None,
                created_at: created,
                content,
                extra,
                invocations,
                snippets: Vec::new(),
            });
        }

        if messages.is_empty() {
            return Ok(None);
        }

        let title = messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| {
                m.content
                    .lines()
                    .next()
                    .unwrap_or(&m.content)
                    .chars()
                    .take(100)
                    .collect::<String>()
            })
            .or_else(|| {
                messages
                    .first()
                    .and_then(|m| m.content.lines().next())
                    .map(|s| s.chars().take(100).collect())
            });

        let metadata = serde_json::json!({
            "source": "clawdbot",
        });

        Ok(Some(NormalizedConversation {
            agent_slug: "clawdbot".to_string(),
            external_id,
            title,
            workspace: None,
            source_path,
            started_at,
            ended_at,
            metadata,
            messages,
        }))
    }
}

impl Connector for ClawdbotConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("clawdbot").unwrap_or_else(DetectionResult::not_found)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut convs = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            convs.push(conversation);
            Ok(())
        })?;
        Ok(convs)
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
        let roots = Self::source_roots(ctx);

        if roots.is_empty() {
            return Ok(());
        }

        // Cross-root guard: overlapping explicit roots (two machine mirrors,
        // nested roots) would otherwise parse and emit the same session
        // file once per covering root.
        let mut seen_files: HashSet<PathBuf> = HashSet::new();
        let mut failures = SourceFailures::default();

        for root in roots {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }

            let files = Self::session_files(&root.path);
            for file in files {
                if path_is_excluded(&file, &excluded_paths) {
                    continue;
                }
                if !seen_files.insert(dedupe_path_key(&file)) {
                    continue;
                }
                if !file_modified_since(&file, ctx.since_ts) {
                    continue;
                }

                let discovered = DiscoveredSourceFile::new(
                    "clawdbot",
                    &root,
                    file.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                let snapshot = SourceSnapshot::capture(&discovered);
                if !hooks.should_scan(&discovered) {
                    continue;
                }
                ctx.tick();

                let snapshot = match snapshot.and_then(|snapshot| {
                    snapshot.check(&file)?;
                    Ok(snapshot)
                }) {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        failures.record(&file, error);
                        continue;
                    }
                };

                let file_handle = match fs::File::open(&file) {
                    Ok(f) => f,
                    Err(error) => {
                        failures.record(&file, error.into());
                        continue;
                    }
                };
                let reader = std::io::BufReader::new(file_handle);
                // Identity is relative to the native sessions store, even
                // when traversal is scoped to one file or nested directory.
                // This does not open or scan the wider identity root.
                let identity_root = Self::native_session_root(&file).unwrap_or_else(|| {
                    if root.path.is_file() {
                        root.path.parent().unwrap_or(&root.path)
                    } else {
                        &root.path
                    }
                });
                let parsed = match Self::parse_session_reader(identity_root, &file, reader) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        failures.record(&file, error);
                        continue;
                    }
                };
                if let Err(error) = snapshot.check(&file) {
                    failures.record(&file, error);
                    continue;
                }
                if let Some(mut conv) = parsed {
                    if let Some(suffix) = root.mirrored_source_suffix(&[".clawdbot", "sessions"])
                        && !suffix.is_empty()
                        && let Ok(relative) = file.strip_prefix(&root.path)
                    {
                        // The remote suffix identifies the copied file or directory.
                        // For directory copies, keep each file's path below it too.
                        let mut original: PathBuf = suffix.iter().collect();
                        if !relative.as_os_str().is_empty() {
                            original.push(relative);
                        }
                        conv.external_id = original.with_extension("").to_str().map(str::to_owned);
                    }
                    root.apply_workspace_rewrite(&mut conv);
                    if let Err(error) = snapshot.check(&file) {
                        failures.record(&file, error);
                        continue;
                    }
                    on_conversation(conv)?;
                    if let Err(error) = snapshot.check(&file) {
                        failures.record(&file, error);
                        continue;
                    }
                    hooks.complete(&SourceCompletion {
                        source: discovered,
                        required_sidecars: Vec::new(),
                        conversations_emitted: 1,
                    })?;
                }
            }
        }

        failures.finish("clawdbot")
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover_sources(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connectors::scan::ScanRoot;
    use tempfile::TempDir;

    fn write_session(root: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let path = root.join(name);
        let content = lines.join("\n");
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn scan_parses_basic_jsonl() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "session.jsonl",
            &[
                r#"{"role":"user","content":"Hello there","timestamp":"2025-01-27T03:30:00.000Z"}"#,
                r#"{"role":"assistant","content":"Hi","timestamp":"2025-01-27T03:30:05.000Z"}"#,
            ],
        );

        let connector = ClawdbotConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].agent_slug, "clawdbot");
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].title, Some("Hello there".to_string()));
        assert!(convs[0].started_at.is_some());
        assert!(convs[0].ended_at.is_some());
        crate::connectors::assert_discovery_covers_scan_sources(&connector, &ctx);
    }

    #[test]
    fn scan_skips_invalid_and_empty_lines() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "bad.jsonl",
            &[
                "",
                "not-json",
                r#"{"role":"user","content":"Line 1","timestamp":"2025-01-27T03:30:00.000Z"}"#,
                r#"{"role":"assistant","content":"","timestamp":"2025-01-27T03:30:05.000Z"}"#,
            ],
        );

        let connector = ClawdbotConnector::new();
        let ctx = ScanContext::local_default(sessions.clone(), None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].role, "user");
    }

    #[test]
    fn scan_skips_invalid_utf8_records_and_keeps_later_messages() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("session.jsonl"),
            b"{\"role\":\"user\",\"content\":\"Before\"}\n\xff\xfe\n{\"role\":\"assistant\",\"content\":\"After\"}\n",
        )
        .unwrap();

        let convs = ClawdbotConnector::new()
            .scan(&ScanContext::local_default(sessions, None))
            .unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "Before");
        assert_eq!(convs[0].messages[1].content, "After");
        assert_eq!(convs[0].messages[1].idx, 1);
    }

    #[test]
    fn scan_with_clawdbot_root_scan_root() {
        let tmp = TempDir::new().unwrap();
        let clawdbot_root = tmp.path().join(".clawdbot");
        let sessions = clawdbot_root.join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        write_session(
            &sessions,
            "root.jsonl",
            &[r#"{"role":"user","content":"From root","timestamp":1700000000000}"#],
        );

        let connector = ClawdbotConnector::new();
        let ctx =
            ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(clawdbot_root)], None);
        let convs = connector.scan(&ctx).unwrap();

        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].messages.len(), 1);
        assert_eq!(convs[0].messages[0].content, "From root");
    }

    #[test]
    fn session_files_returns_sorted_order() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        fs::create_dir_all(sessions.join("nested")).unwrap();

        write_session(
            &sessions,
            "z-last.jsonl",
            &[r#"{"role":"user","content":"z"}"#],
        );
        write_session(
            &sessions,
            "a-first.jsonl",
            &[r#"{"role":"user","content":"a"}"#],
        );
        write_session(
            &sessions.join("nested"),
            "m-middle.jsonl",
            &[r#"{"role":"user","content":"m"}"#],
        );

        let files = ClawdbotConnector::session_files(&sessions);
        let mut sorted = files.clone();
        sorted.sort();
        assert_eq!(files, sorted);
    }

    struct FailingReader {
        prefix: std::io::Cursor<Vec<u8>>,
        kind: std::io::ErrorKind,
        attempts: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl std::io::Read for FailingReader {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            unreachable!("the transcript reader uses BufRead directly")
        }
    }

    impl std::io::BufRead for FailingReader {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            if usize::try_from(self.prefix.position()).unwrap() < self.prefix.get_ref().len() {
                return self.prefix.fill_buf();
            }
            self.attempts.set(self.attempts.get() + 1);
            Err(std::io::Error::new(
                self.kind,
                "injected transcript read failure",
            ))
        }

        fn consume(&mut self, amount: usize) {
            self.prefix.consume(amount);
        }
    }

    #[test]
    fn reader_failure_discards_complete_prefix_without_retrying() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        let file = sessions.join("failing.jsonl");
        let prefix = concat!(
            "{\"role\":\"user\",\"content\":\"complete prefix\"}\n",
            "{\"role\":\"assistant\",\"content\":\"partial",
        );
        let healthy =
            ClawdbotConnector::parse_session_reader(&sessions, &file, std::io::Cursor::new(prefix))
                .unwrap()
                .expect("a clean EOF retains the complete record and ignores malformed JSON");
        assert_eq!(healthy.messages[0].content, "complete prefix");

        for kind in [
            std::io::ErrorKind::Other,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::Interrupted,
        ] {
            let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
            let error = ClawdbotConnector::parse_session_reader(
                &sessions,
                &file,
                FailingReader {
                    prefix: std::io::Cursor::new(prefix.as_bytes().to_vec()),
                    kind,
                    attempts: std::rc::Rc::clone(&attempts),
                },
            )
            .unwrap_err();
            assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), kind);
            assert_eq!(error.to_string(), "injected transcript read failure");
            assert_eq!(attempts.get(), 1, "the failed read must not be retried");
        }
    }

    #[test]
    fn oversized_lines_remain_a_whole_source_admission_skip() {
        let root = Path::new(".clawdbot/sessions");
        let file = root.join("oversized.jsonl");
        let mut bytes = b"{\"role\":\"user\",\"content\":\"complete prefix\"}\n".to_vec();
        bytes.extend_from_slice(&[b'x'; 256]);
        bytes.push(b'\n');
        let lines = JsonlLines::with_line_byte_limit(std::io::Cursor::new(bytes), 128);
        assert!(
            ClawdbotConnector::parse_session_lines(root, &file, lines)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn parse_session_extracts_content_block_and_tool_call_invocations() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".clawdbot/sessions");
        let file = sessions.join("tools.jsonl");
        let data = concat!(
            "{\"role\":\"user\",\"content\":\"Run tests\",\"timestamp\":\"2026-03-01T10:00:00Z\"}\n",
            "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Checking\"},{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"bash\",\"input\":{\"cmd\":\"cargo test\"}},{\"type\":\"tool_use\",\"id\":\"tu_2\",\"name\":\"load_skill\",\"input\":{\"name\":\"rust-testing\"}}],\"timestamp\":\"2026-03-01T10:00:01Z\"}\n",
            "{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"id\":\"tc_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"src/lib.rs\\\"}\"}}],\"timestamp\":\"2026-03-01T10:00:02Z\"}\n"
        );
        let conv =
            ClawdbotConnector::parse_session_reader(&sessions, &file, std::io::Cursor::new(data))
                .unwrap()
                .expect("should parse tool session");
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.messages[1].invocations.len(), 2);
        assert_eq!(conv.messages[1].invocations[0].kind, "tool");
        assert_eq!(conv.messages[1].invocations[0].name, "bash");
        assert_eq!(
            conv.messages[1].invocations[0].call_id.as_deref(),
            Some("tu_1")
        );
        assert_eq!(conv.messages[1].invocations[1].kind, "skill");
        assert_eq!(conv.messages[1].invocations[1].name, "rust-testing");
        assert_eq!(
            conv.messages[1].invocations[1].raw_name.as_deref(),
            Some("load_skill")
        );
        assert_eq!(conv.messages[2].invocations.len(), 1);
        assert_eq!(conv.messages[2].invocations[0].name, "read_file");
        assert_eq!(
            conv.messages[2].invocations[0].call_id.as_deref(),
            Some("tc_1")
        );
        assert_eq!(
            conv.messages[2].invocations[0]
                .arguments
                .as_ref()
                .and_then(|v| v.get("path"))
                .and_then(Value::as_str),
            Some("src/lib.rs")
        );
    }
}
