//! Exact-file discovery for portable Kiro CLI 1.x conversation saves.
//! The paired history schema is shared with Amazon Q. The Kiro profile and
//! corroborating provider fields distinguish saves copied outside a native store.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::super::source_read::changed_source;
use super::super::utils::{read_capped_bytes, source_file_modified_since};
use super::legacy::Saved;
use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, GroupSnapshot, KiroConnector,
    NormalizedConversation, ScanContext, ScanRoot, SourceFailures, SourceGroupHooks,
    path_is_excluded, v3,
};

#[derive(Deserialize)]
struct Profile {
    current_profile: String,
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Deserialize)]
struct Identity {
    conversation_id: String,
    #[serde(rename = "history")]
    _history: Vec<IgnoredAny>,
    context_manager: Profile,
    mcp_disabled_due_to_api_failure: Option<bool>,
    mcp_server_versions: Option<VersionMap>,
}

/// Attribution checks the shape of the MCP version object and skips every
/// server name and value.
struct VersionMap;

impl<'de> Visitor<'de> for VersionMap {
    type Value = Self;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a Kiro MCP server version object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(self)
    }
}

impl<'de> Deserialize<'de> for VersionMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_map(Self)
    }
}

impl Identity {
    fn is_kiro(&self) -> bool {
        !self.conversation_id.trim().is_empty()
            && self.context_manager.current_profile == "kiro_default"
            && ((self.mcp_disabled_due_to_api_failure.is_some()
                && self.mcp_server_versions.is_some())
                || self.context_manager.paths.iter().any(|path| {
                    matches!(
                        path.replace('\\', "/").as_str(),
                        ".kiro/skills/*/SKILL.md" | "~/.kiro/skills/*/SKILL.md"
                    )
                }))
    }
}

/// A selected JSON file, including one that just disappeared, owns its scope.
/// Native metadata watcher paths continue to reconstruct their paired transcript.
pub(in super::super) fn loose_path(path: &Path) -> bool {
    loose_name(path)
        && !path.is_dir()
        && !(KiroConnector::looks_like_kiro_storage(path) && path.with_extension("jsonl").is_file())
}

fn loose_name(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        && !path.ancestors().any(KiroConnector::is_cli_sessions_dir)
        && !v3::belongs_to_v3(path)
}

struct Source {
    root: ScanRoot,
    descriptor: DiscoveredSourceFile,
}

fn selections(ctx: &ScanContext, excluded: &[PathBuf]) -> Vec<Source> {
    let roots = if ctx.use_default_detection() {
        vec![ScanRoot::local(ctx.data_dir.clone())]
    } else {
        ctx.scan_roots.clone()
    };
    let mut selected = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let path = if let Some(logical) = &root.mirrored_source_path {
            // Only inspect the explicitly copied file. Native sidecars and
            // session trees keep their ownership even in a flat transport.
            let logical = logical.replace('\\', "/");
            if !loose_name(Path::new(&logical)) {
                continue;
            }
            let Some(path) = root.mirrored_file() else {
                continue;
            };
            path
        } else {
            if !loose_path(&root.path) {
                continue;
            }
            root.path.clone()
        };
        if !path.is_file()
            || path_is_excluded(&root.path, excluded)
            || path_is_excluded(&path, excluded)
            || !source_file_modified_since(&path, ctx.since_ts, &root.origin)
            || !seen.insert(KiroConnector::source_identity(&path))
        {
            continue;
        }
        let descriptor = DiscoveredSourceFile::new(
            "kiro",
            &root,
            path,
            DiscoveredSourceRole::PrimarySessionLog,
            true,
        )
        .with_fs_metadata();
        selected.push(Source { root, descriptor });
    }
    selected
}

impl Source {
    fn check(&self, snapshot: &GroupSnapshot) -> Result<()> {
        let path = &self.descriptor.source_path;
        if self.root.mirrored_source_path.is_some()
            && self.root.mirrored_file().as_ref() != Some(path)
        {
            return Err(changed_source(
                "Kiro export mirror changed during scanning; retry required",
            ));
        }
        snapshot.check()
    }

    fn read_if_kiro<T>(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceGroupHooks<'_>,
        decode: impl FnOnce(&[u8]) -> Result<Option<T>>,
    ) -> Result<Option<(T, GroupSnapshot)>> {
        let path = &self.descriptor.source_path;
        let snapshot = GroupSnapshot::capture(vec![self.descriptor.clone()])?;
        if !hooks.should_scan(&snapshot.group) {
            self.check(&snapshot)?;
            return Ok(None);
        }
        ctx.tick();
        self.check(&snapshot)?;
        let bytes = read_capped_bytes(path)?;
        self.check(&snapshot)?;
        let Some(bytes) = bytes else { return Ok(None) };
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        // Both passes observe the same bounded bytes. Serde skips the display
        // transcript, environment and injected context without materializing them.
        if !serde_json::from_slice::<Identity>(bytes).is_ok_and(|id| id.is_kiro()) {
            return Ok(None);
        }
        let decoded = decode(bytes)?;
        self.check(&snapshot)?;
        Ok(decoded.map(|value| (value, snapshot)))
    }

    fn parse(&self, bytes: &[u8]) -> Result<Option<NormalizedConversation>> {
        let path = &self.descriptor.source_path;
        let saved: Saved = serde_json::from_slice(bytes)
            .with_context(|| format!("invalid Kiro saved conversation {}", path.display()))?;
        let Some(mut conversation) = saved.project(path)? else {
            return Ok(None);
        };
        conversation.metadata["origin"] = serde_json::json!(self.root.origin);
        self.root.apply_workspace_rewrite(&mut conversation);
        Ok(Some(conversation))
    }
}

pub(super) fn scan(
    ctx: &ScanContext,
    excluded: &[PathBuf],
    failures: &mut SourceFailures,
    hooks: &mut SourceGroupHooks<'_>,
    emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    for source in selections(ctx, excluded) {
        let path = &source.descriptor.source_path;
        match source.read_if_kiro(ctx, hooks, |bytes| source.parse(bytes)) {
            Ok(Some((conversation, snapshot))) => {
                emit(conversation)?;
                if let Err(error) = source.check(&snapshot) {
                    failures.record(path, error);
                } else {
                    hooks.complete(&snapshot.group, 1)?;
                }
            }
            Ok(None) => {}
            Err(error) => failures.record(path, error),
        }
    }
    Ok(())
}

pub(super) fn discover(
    ctx: &ScanContext,
    excluded: &[PathBuf],
    out: &mut Vec<DiscoveredSourceFile>,
) -> Result<()> {
    for source in selections(ctx, excluded) {
        if source
            .read_if_kiro(ctx, &mut SourceGroupHooks::default(), |_| Ok(Some(())))?
            .is_some()
        {
            out.push(source.descriptor);
        }
    }
    Ok(())
}
