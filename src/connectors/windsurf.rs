//! Read Cascade hook transcripts and explicitly selected Download Trajectory exports.
mod markdown;
mod transcript;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::json;

use super::source_read::{SourceFailures, SourceSnapshot};
use super::utils::{dedupe_path_key, excluded_scan_paths_from_env, path_is_excluded};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, file_modified_since, franken_detection_for_connector,
};
use crate::types::{DetectionResult, NormalizedConversation};

const STORE: [&str; 2] = [".windsurf", "transcripts"];

#[derive(Default)]
pub struct WindsurfConnector;

impl WindsurfConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn native_store(path: &Path) -> bool {
    path.ends_with(".windsurf/transcripts")
        && directory(path)
        && path.parent().is_some_and(directory)
}

fn local_selection(path: &Path) -> Option<PathBuf> {
    if markdown::is_export(path) {
        return regular(path).then(|| path.to_owned());
    }
    let store = Path::new(".windsurf/transcripts");
    if path.extension().is_some_and(|ext| ext == "jsonl") && path.parent().is_some_and(native_store)
    {
        return regular(path).then(|| path.to_owned());
    }
    let candidate = if path.ends_with(store) {
        path.to_owned()
    } else if path.ends_with(".windsurf") {
        path.join("transcripts")
    } else {
        path.join(store)
    };
    native_store(&candidate).then_some(candidate)
}

fn select(root: &ScanRoot) -> Option<PathBuf> {
    if root.mirrored_source_path.is_none() {
        return local_selection(&root.path);
    }
    if let Some(file) = root
        .mirrored_file()
        .filter(|file| markdown::is_export(file))
    {
        return Some(file);
    }
    // Cascade has a flat transcript directory. A file or unknown nested path
    // selected on the remote host must never promote the transport to a store.
    if let Some(suffix) = root.mirrored_source_suffix(&STORE)
        && !suffix.is_empty()
    {
        return match suffix.as_slice() {
            [name] if name.ends_with(".jsonl") => root.mirrored_file(),
            _ => None,
        };
    }
    root.mirrored_store(&STORE)
}

fn sources(ctx: &ScanContext) -> Result<Vec<(ScanRoot, DiscoveredSourceFile)>> {
    let excluded = excluded_scan_paths_from_env()?;
    let mut roots = ctx.scan_roots.clone();
    if ctx.use_default_detection() {
        let base = &ctx.data_dir;
        let scoped = (markdown::is_export(base) && !base.is_dir())
            || base.ends_with(".windsurf")
            || base.ends_with(".windsurf/transcripts")
            || base
                .parent()
                .is_some_and(|p| p.ends_with(".windsurf/transcripts"))
            || base.join(".windsurf").is_dir();
        if scoped {
            roots.push(ScanRoot::local(base.clone()));
        } else if let Some(home) = dirs::home_dir() {
            roots.push(ScanRoot::local(home.join(".windsurf")));
        }
    }
    roots.sort_by_cached_key(|root| {
        std::cmp::Reverse((
            root.path.components().count(),
            root.mirrored_source_path
                .as_deref()
                .map_or(0, |p| p.split(['/', '\\']).count()),
        ))
    });
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for root in roots {
        let Some(selected) = select(&root) else {
            continue;
        };
        if path_is_excluded(&selected, &excluded) {
            continue;
        }
        let files = if regular(&selected) {
            vec![selected]
        } else {
            let mut files = Vec::new();
            for entry in fs::read_dir(selected)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && entry.path().extension().is_some_and(|ext| ext == "jsonl")
                {
                    files.push(entry.path());
                }
            }
            files.sort();
            files
        };
        for file in files {
            if !path_is_excluded(&file, &excluded)
                && file_modified_since(&file, ctx.since_ts)
                && seen.insert((root.origin.source_id.clone(), dedupe_path_key(&file)))
            {
                let source = DiscoveredSourceFile::new(
                    "windsurf",
                    &root,
                    file,
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                sources.push((root.clone(), source));
            }
        }
    }
    Ok(sources)
}

impl Connector for WindsurfConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("windsurf").unwrap_or_else(DetectionResult::not_found)
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut confirmed = Vec::new();
        let mut exports = HashSet::new();
        for (root, source) in sources(ctx)? {
            if markdown::admitted(&source)?
                && (!markdown::is_export(&source.source_path)
                    || exports.insert(markdown::external_id(&source.source_path, &root)))
            {
                confirmed.push(source);
            }
        }
        Ok(confirmed)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |c| {
            conversations.push(c);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }
    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        self.scan_with_source_boundaries(ctx, &mut SourceScanHooks::default(), emit)
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = SourceFailures::default();
        let mut exports = HashSet::new();
        for (root, source) in sources(ctx)? {
            let path = &source.source_path;
            let is_export = markdown::is_export(path);
            let snapshot = SourceSnapshot::capture(&source);
            match markdown::admitted(&source) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    failures.record(path, error);
                    continue;
                }
            }
            if is_export && !exports.insert(markdown::external_id(path, &root)) {
                continue;
            }
            if !hooks.should_scan(&source) {
                continue;
            }
            ctx.tick();
            let read = snapshot.and_then(|snapshot| {
                snapshot.check(path)?;
                let messages = if is_export {
                    markdown::read(path, ctx)?
                } else {
                    transcript::read(path, ctx)?
                };
                snapshot.check(path)?;
                Ok((snapshot, messages))
            });
            let (snapshot, messages) = match read {
                Ok(parsed) => parsed,
                Err(e) => {
                    failures.record(path, e);
                    continue;
                }
            };
            if messages.is_empty() {
                continue;
            }
            let title = messages
                .iter()
                .find(|m| m.role == "user")
                .and_then(|m| m.content.lines().find(|line| !line.trim().is_empty()))
                .map(|line| line.trim().chars().take(120).collect());
            let mut conversation = NormalizedConversation {
                agent_slug: "windsurf".into(),
                external_id: if is_export {
                    Some(markdown::external_id(path, &root))
                } else {
                    path.file_stem().and_then(|s| s.to_str()).map(str::to_owned)
                },
                title,
                workspace: None,
                source_path: path.clone(),
                started_at: messages.iter().filter_map(|m| m.created_at).min(),
                ended_at: messages.iter().filter_map(|m| m.created_at).max(),
                metadata: json!({"origin":root.origin, "source": if is_export {"cascade_markdown_export"} else {"cascade_transcript"}}),
                messages,
            };
            root.apply_workspace_rewrite(&mut conversation);
            emit(conversation)?;
            if let Err(e) = snapshot.check(path) {
                failures.record(path, e);
                continue;
            }
            hooks.complete(&SourceCompletion {
                source,
                required_sidecars: Vec::new(),
                conversations_emitted: 1,
            })?;
        }
        failures.finish("windsurf")
    }
}
