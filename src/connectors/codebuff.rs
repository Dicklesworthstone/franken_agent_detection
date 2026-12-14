//! Shared Codebuff / Freebuff CLI history (CASS GH423, FAD #21).
//!
//! Source contract: CodebuffAI/freebuff commit
//! 0cbff57aed44d5a012b9dbb93912884ba1be0ccc, cli/src/types/chat.ts,
//! cli/src/project-files.ts and cli/src/utils/run-state-storage.ts. Both
//! product names resolve to repository 826515105 and the same Manicode store.
//! No per-chat writer/version marker exists: this connector names the lineage,
//! never the writing binary. The transcript is an unversioned `ChatMessage[]`.

mod mirror;
mod reader;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use walkdir::WalkDir;

use super::source_read::GroupSnapshot;
use super::utils::{
    env_var_nonempty, excluded_scan_paths_from_env, path_is_excluded, read_capped,
    unwrap_skill_invocations,
};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot,
    file_modified_since, franken_detection_for_connector, parse_timestamp,
};
use crate::types::{
    DetectionResult, NormalizedConversation, NormalizedInvocation, NormalizedMessage,
};

const SLUG: &str = "codebuff";
const MESSAGES: &str = "chat-messages.json";
const RUN_STATE: &str = "run-state.json";

#[derive(Default)]
pub struct CodebuffConnector;

struct SelectedSource {
    root: ScanRoot,
    transcript: DiscoveredSourceFile,
    state: Option<DiscoveredSourceFile>,
}

impl CodebuffConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    fn roots(ctx: &ScanContext) -> Vec<ScanRoot> {
        let mut roots = if ctx.use_default_detection() {
            env_var_nonempty("CASS_CODEBUFF_DATA_ROOT")
                .map(|raw| crate::expand_leading_tilde(&raw, dirs::home_dir().as_deref()))
                .or_else(|| crate::codebuff_env_config_dir().map(|dir| dir.join("projects")))
                .or_else(|| dirs::home_dir().map(|home| home.join(".config/manicode/projects")))
                .into_iter()
                .map(ScanRoot::local)
                .collect()
        } else {
            ctx.scan_roots.clone()
        };
        // An exact state event is change evidence even after deletion. Choose
        // it before a broad root can consume the same transcript as unchanged.
        // Canonical parent depth also keeps a shorter directory alias specific.
        roots.sort_by_key(|root| {
            let resolved = root.path.canonicalize().ok().or_else(|| {
                Some(
                    root.path
                        .parent()?
                        .canonicalize()
                        .ok()?
                        .join(root.path.file_name()?),
                )
            });
            std::cmp::Reverse((
                Self::is_state_event(&root.path),
                Self::transcript_event(&root.path).is_some(),
                resolved
                    .as_deref()
                    .unwrap_or(&root.path)
                    .components()
                    .count(),
            ))
        });
        roots
    }

    fn is_state_event(path: &Path) -> bool {
        !path.is_dir() && path.file_name().is_some_and(|name| name == RUN_STATE)
    }

    fn transcript_event(path: &Path) -> Option<PathBuf> {
        if path.is_dir() {
            return None;
        }
        match path.file_name()?.to_str()? {
            MESSAGES => Some(path.to_path_buf()),
            RUN_STATE => Some(path.with_file_name(MESSAGES)),
            _ => None,
        }
    }

    fn native_subtree_depth(path: &Path) -> Option<usize> {
        let canonical = path.canonicalize().ok()?;
        if session_key(&canonical.join(MESSAGES)).is_some() {
            Some(1)
        } else if canonical.file_name().is_some_and(|name| name == "chats")
            && canonical.parent()?.parent()?.file_name()? == "projects"
        {
            Some(2)
        } else if canonical.parent()?.file_name()? == "projects" {
            Some(3)
        } else {
            None
        }
    }

    fn transcript_paths(root: &ScanRoot, excluded_paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
        if let Some(path) = Self::transcript_event(&root.path) {
            return Ok(path.is_file().then_some(path).into_iter().collect());
        }
        if root.path.is_file() {
            return Ok(Vec::new());
        }
        // A qualified transport container must resolve its selected store;
        // rejection must not fall through to another local-looking child.
        let (directory, depth) = if root.origin.is_remote() && root.mirrored_source_path.is_some() {
            let Some(projects) = mirror::projects(root) else {
                return Ok(Vec::new());
            };
            (projects, 4)
        } else if root.path.file_name().is_some_and(|name| name == "projects") {
            (root.path.clone(), 4)
        } else if root.path.join("projects").is_dir() {
            (root.path.join("projects"), 4)
        } else if let Some(depth) = Self::native_subtree_depth(&root.path) {
            (root.path.clone(), depth)
        } else {
            (root.path.join(".config/manicode/projects"), 4)
        };
        if !directory.is_dir() || path_is_excluded(&directory, excluded_paths) {
            return Ok(Vec::new());
        }
        let mut paths = Vec::new();
        for entry in WalkDir::new(directory)
            .min_depth(depth)
            .max_depth(depth)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| !path_is_excluded(entry.path(), excluded_paths))
        {
            let entry = entry.context("cannot enumerate Codebuff / Freebuff history")?;
            if entry.file_type().is_file() && entry.file_name() == MESSAGES {
                paths.push(entry.into_path());
            }
        }
        Ok(paths)
    }

    fn sources(ctx: &ScanContext) -> Result<Vec<SelectedSource>> {
        let excluded_paths = excluded_scan_paths_from_env()?;
        let mut sources = Vec::new();
        let mut seen = HashSet::new();
        for root in Self::roots(ctx) {
            if path_is_excluded(&root.path, &excluded_paths) {
                continue;
            }
            for path in Self::transcript_paths(&root, &excluded_paths)? {
                if path_is_excluded(&path, &excluded_paths) {
                    continue;
                }
                let Some(key) = session_key(&path) else {
                    continue;
                };
                if !seen.insert(key) {
                    continue;
                }
                let state_path = path.with_file_name(RUN_STATE);
                let state_path = (state_path.is_file()
                    && !path_is_excluded(&state_path, &excluded_paths))
                .then_some(state_path);
                let changed = Self::is_state_event(&root.path)
                    || file_modified_since(&path, ctx.since_ts)
                    || state_path
                        .as_deref()
                        .is_some_and(|path| file_modified_since(path, ctx.since_ts));
                if !changed {
                    continue;
                }
                sources.push(SelectedSource {
                    transcript: DiscoveredSourceFile::new(
                        SLUG,
                        &root,
                        path,
                        DiscoveredSourceRole::PrimarySessionLog,
                        true,
                    )
                    .with_fs_metadata(),
                    state: state_path.map(|path| {
                        DiscoveredSourceFile::new(
                            SLUG,
                            &root,
                            path,
                            DiscoveredSourceRole::MetadataSidecar,
                            false,
                        )
                        .with_fs_metadata()
                    }),
                    root: root.clone(),
                });
            }
        }
        sources.sort_by(|a, b| a.transcript.source_path.cmp(&b.transcript.source_path));
        Ok(sources)
    }

    fn discover(ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(Self::sources(ctx)?
            .into_iter()
            .flat_map(|source| std::iter::once(source.transcript).chain(source.state))
            .collect())
    }
}

// The directory ID is native, not synthesized from a message timestamp.
// Include the physical store and project: independent config profiles can
// contain the same native project/chat IDs. Like Aider's path-scoped identity,
// relocation is a new namespace; this path is never treated as a workspace.
// Canonicalizing makes the key independent of home/config/projects/file scan
// selectors and of symlink aliases of the same store.
fn session_key(path: &Path) -> Option<String> {
    let canonical_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = canonical_path.as_path();
    if path.file_name()? != MESSAGES {
        return None;
    }
    let chat = path.parent()?;
    let chats = chat.parent()?;
    let project = chats.parent()?;
    if chats.file_name()? != "chats" || project.parent()?.file_name()? != "projects" {
        return None;
    }
    let id = chat.file_name()?.to_str()?;
    let store = project.parent()?.parent()?;
    let project = project.file_name()?.to_str()?;
    serde_json::to_string(&(store, project, id)).ok()
}

// Upstream writes `timestamp` with `formatTimestamp()` (cli/src/utils/helpers.ts):
// a locale time of day ("01:15 PM", "13:15", "13.15") with no date or zone
// (cass GH #511). The instant lives in the message ID, which embeds
// `Date.now()`: `user-<ms>`, `ai-<ms>-<hex>`, `error-<ms>`, `divider-<ms>`,
// `sys-<ms>`; `bash-result-<uuid>` has none. An ISO-8601 timestamp (schema
// fixtures, exports) is used as written, and a corrupt one is an error. A time
// of day is never joined to a guessed date or zone: with no ID instant the
// message time is unknown. The second value names the source of the instant.
fn message_created_at(id: &str, timestamp: &str) -> Result<(Option<i64>, &'static str)> {
    let bytes = timestamp.as_bytes();
    let iso_shaped =
        bytes.len() >= 10 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-';
    if iso_shaped {
        let ms = parse_timestamp(&Value::String(timestamp.into()))
            .context("unparseable ISO-8601 timestamp")?;
        return Ok((Some(ms), "timestamp"));
    }
    Ok(id_epoch_ms(id).map_or((None, "unavailable"), |ms| {
        (Some(ms), "message_id_epoch_ms")
    }))
}

/// The `Date.now()` segment after an ID's first dash: 13 decimal digits
/// between 2020-01-01 and 2100-01-01.
fn id_epoch_ms(id: &str) -> Option<i64> {
    let digits = id.split_once('-')?.1.split('-').next()?;
    if digits.len() != 13 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms = digits.parse::<i64>().ok()?;
    (1_577_836_800_000..4_102_444_800_000)
        .contains(&ms)
        .then_some(ms)
}

/// The chat directory is `new Date().toISOString()` with `:` replaced by `-`
/// (cli/src/project-files.ts), so it records when the chat started.
fn chat_started_at(path: &Path) -> Option<i64> {
    let id = path.parent()?.file_name()?.to_str()?;
    chrono::NaiveDateTime::parse_from_str(id, "%Y-%m-%dT%H-%M-%S%.fZ")
        .ok()
        .map(|time| time.and_utc().timestamp_millis())
}

fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("unsupported Codebuff / Freebuff record: missing string {key}"))
}

fn render_blocks(blocks: &[Value], invocations: &mut Vec<NormalizedInvocation>) -> Result<String> {
    let mut content = Vec::new();
    for block in blocks {
        match required_string(block, "type")? {
            "text" | "plan" => content.push(required_string(block, "content")?.to_owned()),
            "tool" => {
                let name = required_string(block, "toolName")?;
                let call_id = required_string(block, "toolCallId")?;
                let input = block.get("input").context("tool block has no input")?;
                invocations.push(NormalizedInvocation {
                    kind: "tool".into(),
                    name: name.into(),
                    raw_name: None,
                    call_id: Some(call_id.into()),
                    arguments: Some(input.clone()),
                });
                content.push(format!("{name}: {input}"));
                if let Some(output) = block.get("output") {
                    content.push(
                        output
                            .as_str()
                            .context("tool output must be a string")?
                            .into(),
                    );
                } else if let Some(output) = block.get("outputRaw") {
                    content.push(output.to_string());
                }
            }
            "agent" => {
                content.push(required_string(block, "content")?.to_owned());
                if let Some(blocks) = block.get("blocks") {
                    content.push(render_blocks(
                        blocks.as_array().context("agent blocks must be an array")?,
                        invocations,
                    )?);
                }
            }
            "image" => {
                // Preserve the original block in extra, but do not index base64.
                let media = required_string(block, "mediaType")?;
                content.push(format!("[image: {media}]"));
            }
            "agent-list" | "mode-divider" | "ask-user" | "sponsored-proposal" => {
                content.push(block.to_string());
            }
            // Upstream marks html blocks as nonserializable UI state. Treat
            // persisted html and future block types as unsupported, not empty.
            _ => bail!("unsupported Codebuff / Freebuff content block type"),
        }
    }
    Ok(content.join("\n"))
}

fn parse_session(
    source: &DiscoveredSourceFile,
    state_path: Option<&Path>,
    ctx: &ScanContext,
) -> Result<Option<NormalizedConversation>> {
    let external_id =
        session_key(&source.source_path).context("not a shared CLI transcript path")?;
    let mut messages = Vec::new();
    let mut ids = HashSet::new();
    reader::visit(
        &source.source_path,
        ctx.progress_tick.as_ref(),
        &mut |record, idx| {
            let id = required_string(&record, "id")?.to_owned();
            ensure!(
                !id.trim().is_empty() && ids.insert(id.clone()),
                "missing or duplicate shared CLI message ID at record {idx}"
            );
            let variant = required_string(&record, "variant")?;
            let role = match variant {
                "user" => "user",
                "ai" | "agent" => "assistant",
                "error" => "system",
                _ => bail!("unsupported shared CLI message variant at record {idx}"),
            };
            let base = required_string(&record, "content")?;
            let timestamp = required_string(&record, "timestamp")?;
            let (created_at, created_at_source) = message_created_at(&id, timestamp)
                .with_context(|| format!("invalid shared CLI timestamp at record {idx}"))?;
            let mut invocations = Vec::new();
            let block_text = record
                .get("blocks")
                .map(|blocks| {
                    render_blocks(
                        blocks
                            .as_array()
                            .context("message blocks must be an array")?,
                        &mut invocations,
                    )
                })
                .transpose()?
                .unwrap_or_default();
            unwrap_skill_invocations(&mut invocations);
            let content = if block_text.is_empty() || block_text == base {
                base.to_owned()
            } else if base.is_empty() {
                block_text
            } else {
                format!("{base}\n{block_text}")
            };
            let author = record
                .pointer("/agent/agentName")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // Move each projected record into its normalized message. The reader
            // retains one encoded record, not a second full raw conversation.
            // Preserve chat fields and all original blocks without projecting the
            // embedded SDK execution state (file trees, system prompts, etc.) into
            // the normalized transcript. Credits are never re-labelled as tokens.
            let mut extra = record;
            if let Some(metadata) = extra.get_mut("metadata").and_then(Value::as_object_mut) {
                metadata.remove("runState");
            }
            extra["codebuff_message_id"] = json!(id);
            extra["codebuff_created_at_source"] = json!(created_at_source);
            if !invocations.is_empty() {
                extra["cass"] = json!({"tool_call_count": invocations.len()});
            }
            messages.push(NormalizedMessage {
                idx: i64::try_from(idx).context("too many shared CLI messages")?,
                role: role.into(),
                author,
                created_at,
                content,
                extra,
                snippets: Vec::new(),
                invocations,
            });
            Ok(())
        },
    )?;
    if messages.is_empty() {
        return Ok(None);
    }
    let (workspace, metadata) = session_metadata(source, state_path);
    Ok(Some(NormalizedConversation {
        agent_slug: SLUG.into(),
        external_id: Some(external_id),
        title: messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.content.chars().take(120).collect()),
        workspace,
        source_path: source.source_path.clone(),
        started_at: messages
            .iter()
            .filter_map(|m| m.created_at)
            .min()
            .or_else(|| chat_started_at(&source.source_path)),
        ended_at: messages.iter().filter_map(|m| m.created_at).max(),
        metadata,
        messages,
    }))
}

fn session_metadata(
    source: &DiscoveredSourceFile,
    state_path: Option<&Path>,
) -> (Option<PathBuf>, Value) {
    let mut metadata = json!({
        "display_name": "Codebuff / Freebuff",
        "shared_lineage": true,
        "storage_format": "manicode-chat-messages-array",
        "origin": source.origin,
    });
    let mut workspace = None;
    if let Some(state_path) = state_path {
        if let Some(state) = read_capped(state_path)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        {
            workspace = state
                .pointer("/sessionState/fileContext/projectRoot")
                .and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from);
            if let Some(tokens) = state
                .pointer("/sessionState/mainAgentState/contextTokenCount")
                .and_then(Value::as_u64)
            {
                metadata["context_token_estimate"] = json!({
                    "tokens": tokens,
                    "source": "run-state.sessionState.mainAgentState.contextTokenCount",
                    "method": "upstream_local_gpt4o_bpe",
                    "is_provider_usage": false,
                });
            }
        } else {
            metadata["run_state_status"] = json!("unreadable_or_oversized");
            tracing::warn!(path = %state_path.display(), "shared CLI run state unreadable; retaining transcript without inferred workspace");
        }
    }
    (workspace, metadata)
}

impl Connector for CodebuffConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector(SLUG).unwrap_or_else(DetectionResult::not_found)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Self::discover(ctx)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    // run-state.json may first appear after a transcript-only scan. A receipt
    // for the transcript cannot certify its absence, so retain the streaming
    // fallback and never consult or emit incomplete source-boundary hooks.
    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        // One transcript that does not parse (upstream's /history lists chats
        // truncated by a crash mid-write as unreadable) must not hide every
        // other chat (cass GH #511): emit each chat that parses, then fail the
        // scan with the first bad transcript's path and cause. Hosts often
        // show only the top message, so it carries both; the original error
        // stays in the chain, so an I/O cause is still an I/O cause. The
        // count says "failed", not "unparseable": a read can fail too.
        let mut first_failure: Option<(PathBuf, anyhow::Error)> = None;
        let mut failures = 0_usize;
        for selected in Self::sources(ctx)? {
            let source = &selected.transcript;
            // Keep the selected transcript and admitted state consistent even
            // when a large chat takes several progress callbacks to parse.
            // A sidecar absent at selection remains outside this scan, as it
            // does in discovery; no durable receipt certifies its absence.
            let snapshot = GroupSnapshot::capture(
                std::iter::once(source.clone())
                    .chain(selected.state.iter().cloned())
                    .collect(),
            );
            ctx.tick();
            let parsed = snapshot.and_then(|snapshot| {
                snapshot.check()?;
                let conversation = parse_session(
                    source,
                    selected
                        .state
                        .as_ref()
                        .map(|state| state.source_path.as_path()),
                    ctx,
                )?;
                snapshot.check()?;
                Ok((conversation, snapshot))
            });
            match parsed {
                Ok((Some(mut conversation), snapshot)) => {
                    selected.root.apply_workspace_rewrite(&mut conversation);
                    emit(conversation)?;
                    if let Err(error) = snapshot.check() {
                        failures += 1;
                        first_failure.get_or_insert_with(|| (source.source_path.clone(), error));
                    }
                }
                Ok((None, _)) => {}
                Err(error) => {
                    failures += 1;
                    first_failure.get_or_insert_with(|| (source.source_path.clone(), error));
                }
            }
        }
        match first_failure {
            None => Ok(()),
            Some((path, error)) => {
                let others = match failures - 1 {
                    0 => String::new(),
                    more => format!(" (and {more} more transcripts failed)"),
                };
                let summary = format!("{}: {error:#}{others}", path.display());
                Err(error.context(summary))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Origin;
    use std::fs;

    // Generated from the public TypeScript persistence schema at the exact
    // commit in this module's header. These are source-schema fixtures, not
    // captured native app history and not evidence of which binary wrote it.
    fn records() -> Value {
        json!([
            {"id":"user-native-1", "variant":"user", "content":"Find the needle 雪",
             "timestamp":"2026-09-01T12:00:00.000Z"},
            {"id":"ai-native-2", "variant":"ai", "content":"",
             "timestamp":"2026-09-01T12:00:00.000Z", "credits":1.25,
             "blocks":[
                 {"type":"text", "content":"Looking first", "textType":"reasoning"},
                 {"type":"tool", "toolCallId":"call-native-1", "toolName":"read_files",
                  "input":{"paths":["src/main.rs"]}, "output":"needle is on line 7"},
                 {"type":"agent", "agentId":"helper-1", "agentName":"Reviewer",
                  "agentType":"reviewer", "content":"Nested assessment", "status":"complete",
                  "blocks":[{"type":"plan","content":"Preserve the original"}]},
                 {"type":"text", "content":"Found the needle"}
             ], "metadata":{"runState":{"unrelated_private_context":"not transcript"}}},
            {"id":"agent-native-3", "variant":"agent", "content":"Review done",
             "parentId":"ai-native-2", "timestamp":"2026-09-01T12:00:01.000Z",
             "agent":{"agentName":"Reviewer", "agentType":"reviewer", "responseCount":1}},
            {"id":"error-native-4", "variant":"error", "content":"Optional tool unavailable",
             "timestamp":"2026-09-01T12:00:02.000Z"}
        ])
    }

    fn fixture(root: &Path, project: &str, records: &Value) -> PathBuf {
        let directory = root
            .join(".config/manicode/projects")
            .join(project)
            .join("chats/2026-09-01T12-00-00.000Z");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join(MESSAGES);
        fs::write(&path, serde_json::to_vec(records).unwrap()).unwrap();
        fs::write(directory.join(RUN_STATE), serde_json::to_vec(&json!({
            "traceSessionId":"trace-native-1",
            "output":{"type":"structuredOutput","value":{}},
            "sessionState":{
                "fileContext":{"projectRoot":"/work/actual full project 雪","cwd":"/work/actual full project 雪"},
                "mainAgentState":{"contextTokenCount":321,"creditsUsed":1.25}
            }
        })).unwrap()).unwrap();
        path
    }

    fn context(root: &Path) -> ScanContext {
        ScanContext::with_roots(
            root.join("cass-state"),
            vec![ScanRoot::local(root.into())],
            None,
        )
    }

    #[test]
    fn gh423_shared_schema_preserves_chronology_ids_workspace_tools_and_token_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), "ambiguous-basename", &records());
        let before = fs::read(&path).unwrap();
        let state_before = fs::read(path.with_file_name(RUN_STATE)).unwrap();
        let connector = CodebuffConnector::new();
        let ctx = context(dir.path());
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 2);
        assert!(
            discovered
                .iter()
                .any(|s| s.source_path == path && s.required_for_reconstruction)
        );
        let conversations = connector.scan(&ctx).unwrap();
        assert_eq!(conversations.len(), 1);
        let conv = &conversations[0];
        assert_eq!(conv.agent_slug, "codebuff");
        assert_eq!(
            conv.external_id,
            Some(
                serde_json::to_string(&json!([
                    dir.path().join(".config/manicode").canonicalize().unwrap(),
                    "ambiguous-basename",
                    "2026-09-01T12-00-00.000Z"
                ]))
                .unwrap()
            )
        );
        assert_eq!(
            conv.workspace,
            Some(PathBuf::from("/work/actual full project 雪"))
        );
        assert_eq!(conv.source_path, path);
        assert_eq!(
            conv.messages
                .iter()
                .map(|m| (m.idx, m.role.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (0, "user"),
                (1, "assistant"),
                (2, "assistant"),
                (3, "system")
            ]
        );
        assert_eq!(conv.messages[0].created_at, Some(1_788_264_000_000));
        assert_eq!(conv.messages[1].created_at, conv.messages[0].created_at);
        assert_eq!(
            conv.messages[1].content,
            "Looking first\nread_files: {\"paths\":[\"src/main.rs\"]}\nneedle is on line 7\nNested assessment\nPreserve the original\nFound the needle"
        );
        assert_eq!(conv.messages[1].extra["codebuff_message_id"], "ai-native-2");
        assert_eq!(conv.messages[1].extra["credits"], 1.25);
        assert_eq!(conv.messages[1].extra["blocks"], records()[1]["blocks"]);
        assert!(conv.messages[1].extra["metadata"].get("runState").is_none());
        assert_eq!(conv.messages[1].invocations.len(), 1);
        assert_eq!(conv.messages[1].invocations[0].name, "read_files");
        assert_eq!(
            conv.messages[1].invocations[0].call_id.as_deref(),
            Some("call-native-1")
        );
        assert_eq!(conv.messages[2].author.as_deref(), Some("Reviewer"));
        assert_eq!(conv.messages[2].extra["parentId"], "ai-native-2");
        assert_eq!(conv.metadata["shared_lineage"], true);
        assert_eq!(conv.metadata["display_name"], "Codebuff / Freebuff");
        assert!(conv.metadata.get("writer_product").is_none());
        assert_eq!(conv.metadata["context_token_estimate"]["tokens"], 321);
        assert_eq!(
            conv.metadata["context_token_estimate"]["is_provider_usage"],
            false
        );
        assert!(
            conv.messages
                .iter()
                .all(|m| m.extra.get("input_tokens").is_none())
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            fs::read(path.with_file_name(RUN_STATE)).unwrap(),
            state_before
        );
    }

    #[test]
    fn gh423_append_replay_overlap_project_identity_and_remote_origin() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), "one", &records());
        let connector = CodebuffConnector::new();
        let mut ctx = context(dir.path());
        ctx.scan_roots.push(ScanRoot::local(path.clone()));
        let first = connector.scan(&ctx).unwrap();
        assert_eq!(
            first.len(),
            1,
            "overlapping roots must not duplicate the file"
        );
        let mut appended = records();
        appended.as_array_mut().unwrap().push(json!({
            "id":"new-native-5","variant":"user","content":"next turn",
            "timestamp":"2026-09-01T12:00:03.000Z"
        }));
        fs::write(&path, serde_json::to_vec(&appended).unwrap()).unwrap();
        let second = connector.scan(&ctx).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].external_id, first[0].external_id);
        assert_eq!(second[0].messages.len(), 5);
        assert_eq!(
            serde_json::to_value(&second[0].messages[..4]).unwrap(),
            serde_json::to_value(&first[0].messages).unwrap()
        );
        assert_eq!(
            serde_json::to_value(connector.scan(&ctx).unwrap()).unwrap(),
            serde_json::to_value(&second).unwrap()
        );
        fixture(dir.path(), "two", &records());
        let separate = connector.scan(&ctx).unwrap();
        assert_eq!(separate.len(), 2);
        assert_ne!(separate[0].external_id, separate[1].external_id);
        let origin = Origin::remote_with_host("source-machine", "host-label");
        let remote_ctx = ScanContext::with_roots(
            dir.path().join("cass"),
            vec![ScanRoot::remote(path, origin.clone(), None)],
            None,
        );
        let remote = connector.scan(&remote_ctx).unwrap();
        assert_eq!(remote.len(), 1);
        assert_eq!(
            remote[0].metadata["origin"],
            serde_json::to_value(origin).unwrap()
        );
    }

    #[test]
    fn gh423_malformed_partial_unknown_and_duplicate_records_fail_then_recover() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), "one", &records());
        let ctx = context(dir.path());
        let connector = CodebuffConnector::new();
        for malformed in ["[", "{}", "[null]", "[{\"variant\":\"user\"}]"] {
            fs::write(&path, malformed).unwrap();
            assert!(
                connector.scan(&ctx).is_err(),
                "malformed source must not become a successful empty scan"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), malformed);
        }
        for (field, bad) in [
            ("variant", json!("future-role")),
            // A time of day is native display text (GH #511), but an ISO
            // timestamp that does not parse is corrupt.
            ("timestamp", json!("2026-13-45T99:00:00Z")),
            ("timestamp", json!(17)),
            ("id", json!("")),
            ("blocks", json!([{"type":"future-block"}])),
        ] {
            let mut invalid = records();
            invalid[1][field] = bad;
            fs::write(&path, serde_json::to_vec(&invalid).unwrap()).unwrap();
            assert!(connector.scan(&ctx).is_err());
        }
        let mut duplicate = records();
        duplicate[1]["id"] = duplicate[0]["id"].clone();
        fs::write(&path, serde_json::to_vec(&duplicate).unwrap()).unwrap();
        assert!(connector.scan(&ctx).is_err());
        fs::write(&path, b"[]").unwrap();
        assert!(connector.scan(&ctx).unwrap().is_empty());
        fs::write(&path, serde_json::to_vec(&records()).unwrap()).unwrap();
        assert_eq!(connector.scan(&ctx).unwrap()[0].messages.len(), 4);
        fs::write(path.with_file_name(RUN_STATE), b"{").unwrap();
        let recovered = connector.scan(&ctx).unwrap();
        assert_eq!(recovered[0].messages.len(), 4);
        assert!(
            recovered[0].workspace.is_none(),
            "never infer a full workspace from a basename"
        );
        assert_eq!(
            recovered[0].metadata["run_state_status"],
            "unreadable_or_oversized"
        );
    }

    /// cass GH #511: native CLIs write `formatTimestamp()`, a locale time of
    /// day, so every native transcript failed with "invalid shared CLI
    /// timestamp". The instant comes from the `Date.now()` in the message ID
    /// and is never synthesized from the time of day.
    #[test]
    fn gh511_native_time_of_day_takes_the_instant_from_the_message_id() {
        let dir = tempfile::tempdir().unwrap();
        let native = json!([
            {"id":"user-1774113351457", "variant":"user", "content":"Synthetic probe question",
             "timestamp":"01:15 PM"},
            // Current AI IDs append a random suffix; "13.16" is a time of day
            // that a numeric parse would read as 13 seconds after 1970.
            {"id":"ai-1774113411457-3f9a2c", "variant":"ai", "content":"Synthetic probe answer",
             "timestamp":"13.16"},
            {"id":"bash-result-6f1c3a52-9e0b-4f7d-8a21-0c5d4e3b2a19", "variant":"ai",
             "content":"ls output", "timestamp":"01:17 PM"},
            {"id":"user-123", "variant":"user", "content":"short id", "timestamp":"1:18 pm"},
            {"id":"sys-9999999999999", "variant":"user", "content":"year 2286",
             "timestamp":"01:19 PM"},
            {"id":"error-1774113351457", "variant":"error", "content":"absolute wins",
             "timestamp":"2026-09-01T12:00:00.000Z"}
        ]);
        let path = fixture(dir.path(), "probe", &native);
        let connector = CodebuffConnector::new();
        let conversations = connector.scan(&context(dir.path())).unwrap();
        assert_eq!(conversations.len(), 1);
        let conv = &conversations[0];
        let times: Vec<_> = conv
            .messages
            .iter()
            .map(|m| {
                (
                    m.created_at,
                    m.extra["codebuff_created_at_source"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            times,
            [
                (Some(1_774_113_351_457), "message_id_epoch_ms"),
                (Some(1_774_113_411_457), "message_id_epoch_ms"),
                (None, "unavailable"),
                (None, "unavailable"),
                (None, "unavailable"),
                (Some(1_788_264_000_000), "timestamp"),
            ]
        );
        assert_eq!(conv.messages[0].extra["timestamp"], "01:15 PM");
        assert_eq!(conv.started_at, Some(1_774_113_351_457));
        assert_eq!(conv.ended_at, Some(1_788_264_000_000));

        // No message instant: the chat directory still dates the session.
        fs::write(
            &path,
            serde_json::to_vec(&json!([
                {"id":"bash-result-1", "variant":"ai", "content":"only output",
                 "timestamp":"01:17 PM"}
            ]))
            .unwrap(),
        )
        .unwrap();
        let undated = connector.scan(&context(dir.path())).unwrap();
        assert_eq!(undated[0].messages[0].created_at, None);
        assert_eq!(undated[0].started_at, Some(1_788_264_000_000));
        assert_eq!(undated[0].ended_at, None);
    }

    /// cass GH #511: one transcript that does not parse (here truncated
    /// mid-write) aborted the scan before the store's other chats. Every chat
    /// that parses is now emitted, and the scan then fails naming the first
    /// bad transcript and its cause.
    #[test]
    fn gh511_one_unparseable_transcript_does_not_hide_the_other_chats() {
        let dir = tempfile::tempdir().unwrap();
        // Discovery is path-ordered: the good chat sorts after both bad ones,
        // so the old early return emitted nothing.
        fixture(dir.path(), "z-good", &records());
        let truncated = fixture(dir.path(), "truncated", &records());
        fs::write(&truncated, br#"[{"id":"user-1774113351457""#).unwrap();
        let wrong_shape = fixture(dir.path(), "wrong-shape", &records());
        fs::write(&wrong_shape, b"{}").unwrap();
        let connector = CodebuffConnector::new();
        let mut emitted = Vec::new();
        let error = connector
            .scan_with_callback(&context(dir.path()), &mut |conversation| {
                emitted.push(conversation);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].messages.len(), 4);
        assert!(
            emitted[0]
                .source_path
                .ends_with("z-good/chats/2026-09-01T12-00-00.000Z/chat-messages.json")
        );
        let message = error.to_string();
        assert!(
            message.starts_with(&format!("{}: ", truncated.display())),
            "{message}"
        );
        assert!(
            message.contains("invalid Codebuff / Freebuff transcript JSON"),
            "{message}"
        );
        assert!(
            message.ends_with("(and 1 more transcripts failed)"),
            "{message}"
        );
        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some())
        );
        // The collecting scan still refuses to report a partial store as whole.
        assert!(connector.scan(&context(dir.path())).is_err());
    }

    #[test]
    fn gh423_modified_since_includes_sidecar_and_sibling_product_is_not_claimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), "one", &records());
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(10);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let mut ctx = context(dir.path());
        ctx.since_ts = Some(20_000);
        let connector = CodebuffConnector::new();
        assert_eq!(
            connector.scan(&ctx).unwrap().len(),
            1,
            "fresh run-state can supply a newly persisted workspace"
        );
        fs::File::options()
            .write(true)
            .open(path.with_file_name(RUN_STATE))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(connector.scan(&ctx).unwrap().is_empty());
        let sibling = dir
            .path()
            .join(".config/unrelated/projects/one/chats/2026-09-01T12-00-00.000Z");
        fs::create_dir_all(&sibling).unwrap();
        fs::write(
            sibling.join(MESSAGES),
            serde_json::to_vec(&records()).unwrap(),
        )
        .unwrap();
        assert!(connector.scan(&ctx).unwrap().is_empty());
        // An explicitly named file still needs the actual lineage schema.
        fs::write(
            sibling.join(MESSAGES),
            r#"[{"role":"user","content":"unrelated"}]"#,
        )
        .unwrap();
        let explicit = context(&sibling.join(MESSAGES));
        assert!(connector.scan(&explicit).is_err());
    }

    #[test]
    fn gh423_distinct_stores_keep_same_native_ids_separate_and_aliases_stable() {
        let dir = tempfile::tempdir().unwrap();
        let home_a = dir.path().join("profile-a");
        let home_b = dir.path().join("profile-b");
        let first_path = fixture(&home_a, "same-project", &records());
        let mut other_records = records();
        other_records[0]["content"] = json!("Different profile's transcript");
        let second_path = fixture(&home_b, "same-project", &other_records);
        let ctx = ScanContext::with_roots(
            dir.path().join("cass"),
            vec![
                ScanRoot::local(home_a.clone()),
                ScanRoot::local(home_b.clone()),
                ScanRoot::local(first_path.clone()),
            ],
            None,
        );
        let connector = CodebuffConnector::new();
        let both = connector.scan(&ctx).unwrap();
        assert_eq!(
            both.len(),
            2,
            "same native IDs in distinct stores are independent"
        );
        assert_ne!(both[0].external_id, both[1].external_id);
        assert_eq!(
            both[0].messages[0].extra["codebuff_message_id"],
            both[1].messages[0].extra["codebuff_message_id"]
        );
        assert_ne!(both[0].messages[0].content, both[1].messages[0].content);
        assert!(
            both.iter()
                .all(|conv| conv.metadata["origin"]["source_id"] == "local")
        );
        let direct = ScanContext::with_roots(
            dir.path().join("cass"),
            vec![ScanRoot::local(second_path), ScanRoot::local(first_path)],
            None,
        );
        assert_eq!(
            serde_json::to_value(&both).unwrap(),
            serde_json::to_value(connector.scan(&direct).unwrap()).unwrap()
        );
        #[cfg(unix)]
        {
            let alias = dir.path().join("alias-store");
            std::os::unix::fs::symlink(home_a.join(".config/manicode"), &alias).unwrap();
            let mut alias_ctx = ctx.clone();
            alias_ctx.scan_roots.push(ScanRoot::local(alias));
            assert_eq!(
                serde_json::to_value(connector.scan(&alias_ctx).unwrap()).unwrap(),
                serde_json::to_value(&both).unwrap()
            );
        }
    }

    #[test]
    fn gh423_same_id_inflight_blocks_are_emitted_as_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let mut in_flight = records();
        in_flight[1]["isComplete"] = json!(false);
        in_flight[1]["blocks"][0]["status"] = json!("running");
        in_flight[1]["blocks"][1]["output"] = json!("partial tool result");
        let path = fixture(dir.path(), "one", &in_flight);
        let ctx = context(dir.path());
        let connector = CodebuffConnector::new();
        let before = connector.scan(&ctx).unwrap().remove(0);
        let mut finished = in_flight;
        finished[1]["isComplete"] = json!(true);
        finished[1]["blocks"][0]["status"] = json!("complete");
        finished[1]["blocks"][1]["output"] = json!("complete tool result with the needle");
        finished[1]["blocks"].as_array_mut().unwrap().push(json!({
            "type":"text", "content":"Final response appended to the same native message"
        }));
        fs::write(&path, serde_json::to_vec(&finished).unwrap()).unwrap();
        let after = connector.scan(&ctx).unwrap().remove(0);
        assert_eq!(after.external_id, before.external_id);
        assert_eq!(after.messages.len(), before.messages.len());
        let old = &before.messages[1];
        let revised = &after.messages[1];
        assert_eq!(revised.idx, old.idx);
        assert_eq!(revised.created_at, old.created_at);
        assert_eq!(
            revised.extra["codebuff_message_id"],
            old.extra["codebuff_message_id"]
        );
        assert_eq!(revised.invocations, old.invocations);
        assert_ne!(revised.content, old.content);
        assert_eq!(
            revised.content,
            "Looking first\nread_files: {\"paths\":[\"src/main.rs\"]}\ncomplete tool result with the needle\nNested assessment\nPreserve the original\nFound the needle\nFinal response appended to the same native message"
        );
        assert_eq!(revised.extra["blocks"], finished[1]["blocks"]);
        assert_eq!(revised.extra["isComplete"], true);
        for idx in [0, 2, 3] {
            assert_eq!(
                serde_json::to_value(&after.messages[idx]).unwrap(),
                serde_json::to_value(&before.messages[idx]).unwrap()
            );
        }
    }
}
