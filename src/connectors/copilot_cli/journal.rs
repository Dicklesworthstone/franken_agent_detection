//! Native rotated journals are one history rooted at events.jsonl. A numbered
//! archive belongs to that history only while reachable via a predecessor link.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, ErrorKind};

use super::super::source_read::{BudgetReader, changed_source};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{
    CopilotCliConnector, DiscoveredSourceFile, DiscoveredSourceRole, EventProjection, JsonlLines,
    LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES, MAX_SCAN_FILE_BYTES, NormalizedConversation,
    ScanProgressTick, ScanRoot, SourceSnapshot, file_modified_since, path_is_excluded,
};

pub(super) fn is_archive(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name.strip_prefix("events.")
                .and_then(|name| name.strip_suffix(".jsonl"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
}

fn first_event(path: &Path) -> Result<Option<Value>> {
    let reader = BufReader::new(File::open(path)?);
    for line in JsonlLines::with_byte_limit(reader, MAX_SCAN_FILE_BYTES) {
        let line = line?;
        let line = line.trim_start_matches('\u{feff}').trim();
        if !line.is_empty() {
            // Unrotated logs retain their tolerant parser. A referenced
            // archive, on the other hand, must identify its owner below.
            return Ok(serde_json::from_str(line).ok());
        }
    }
    Ok(None)
}

enum ChainEnd {
    Complete,
    Missing(PathBuf),
    OutsideSelectedRoot,
}

pub(super) struct Journal {
    // Head first, followed by reachable predecessors.
    segments: Vec<(DiscoveredSourceFile, SourceSnapshot)>,
    session_id: Option<String>,
    end: ChainEnd,
}

impl Journal {
    pub(super) fn resolve(
        primary: &DiscoveredSourceFile,
        root: &ScanRoot,
        exclusions: &[PathBuf],
    ) -> Result<Option<Self>> {
        let head = &primary.source_path;
        let mut journal = Self {
            segments: vec![(primary.clone(), SourceSnapshot::capture(primary)?)],
            session_id: None,
            end: ChainEnd::Complete,
        };
        if head.file_name().is_none_or(|name| name != "events.jsonl") {
            return Ok(Some(journal));
        }

        let mut path = head.clone();
        let mut visited = HashSet::new();
        loop {
            let event = first_event(&path)?.unwrap_or(Value::Null);
            let kind = event.get("type").and_then(Value::as_str);
            let session = event.pointer("/data/sessionId").and_then(Value::as_str);
            if let Some(owner) = journal.session_id.as_deref() {
                ensure!(
                    matches!(kind, Some("session.start" | "session.journal_link"))
                        && session == Some(owner),
                    "journal predecessor {} belongs to a different or unknown session",
                    path.display()
                );
            }
            if kind != Some("session.journal_link") {
                break;
            }
            let owner = session
                .filter(|s| !s.trim().is_empty())
                .context("missing journal sessionId")?;
            journal.session_id.get_or_insert_with(|| owner.to_owned());
            let name = event
                .pointer("/data/previousFile")
                .and_then(Value::as_str)
                .context("missing journal previousFile")?;
            let basename = Path::new(name);
            ensure!(
                basename.to_str() == basename.file_name().and_then(|s| s.to_str())
                    && is_archive(basename)
                    && event
                        .pointer("/data/version")
                        .and_then(Value::as_i64)
                        .is_some_and(|v| v > 0),
                "invalid journal link in {}",
                path.display()
            );
            if root.mirrored_file_parent_name().is_some() || head.is_symlink() {
                // The selected basename does not authorize reads of its siblings.
                journal.end = ChainEnd::OutsideSelectedRoot;
                break;
            }
            path = head.with_file_name(name);
            if path_is_excluded(&path, exclusions) {
                return Ok(None);
            }
            ensure!(
                visited.insert(path.clone()),
                "cyclic journal link in {}",
                path.display()
            );
            match fs::symlink_metadata(&path) {
                Ok(metadata) => ensure!(
                    metadata.file_type().is_file(),
                    "invalid journal predecessor {}",
                    path.display()
                ),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    journal.end = ChainEnd::Missing(path);
                    break;
                }
                Err(error) => return Err(error.into()),
            }
            let archive = DiscoveredSourceFile::new(
                "copilot_cli",
                root,
                path.clone(),
                DiscoveredSourceRole::MetadataSidecar,
                true,
            )
            .with_fs_metadata();
            let snapshot = SourceSnapshot::capture(&archive)?;
            journal.segments.push((archive, snapshot));
        }
        journal.check()?;
        Ok(Some(journal))
    }

    pub(super) fn selected(&self, root: &ScanRoot, since: Option<i64>) -> bool {
        let watched = !is_archive(&root.path)
            || self
                .segments
                .iter()
                .any(|(s, _)| s.source_path == root.path);
        if matches!(&self.end, ChainEnd::Missing(path) if *path == root.path) {
            return true;
        }
        watched
            && self
                .segments
                .iter()
                .any(|(s, _)| file_modified_since(&s.source_path, since))
    }

    pub(super) fn check(&self) -> Result<()> {
        for (source, snapshot) in &self.segments {
            snapshot.check(&source.source_path)?;
        }
        if let ChainEnd::Missing(path) = &self.end {
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => {
                    return Err(changed_source(
                        "journal predecessor appeared during scan; retry required",
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn can_complete(&self) -> bool {
        matches!(self.end, ChainEnd::Complete)
    }

    pub(super) fn sidecars(&self) -> Vec<DiscoveredSourceFile> {
        self.segments
            .iter()
            .skip(1)
            .map(|(source, _)| source.clone())
            .collect()
    }

    pub(super) fn parse(
        &self,
        connector: &CopilotCliConnector,
        head: &Path,
        mirror_parent: Option<&str>,
        progress_tick: Option<&ScanProgressTick>,
    ) -> Result<Vec<NormalizedConversation>> {
        let Some(owner) = self.session_id.as_ref() else {
            return connector.parse_event_log(head, mirror_parent, progress_tick);
        };
        let mut projection = EventProjection {
            session_id: Some(owner.clone()),
            compact_extra: self.segments.iter().fold(0_u64, |size, (source, _)| {
                size.saturating_add(source.size_bytes.unwrap_or(0))
            }) >= LARGE_SESSION_EXTRA_COMPACT_THRESHOLD_BYTES,
            ..EventProjection::default()
        };
        for (source, _) in self.segments.iter().rev() {
            let file = File::open(&source.source_path)?;
            let length = file.metadata()?.len();
            let reader =
                BufReader::new(BudgetReader::new(file, length).with_progress_tick(progress_tick));
            for line in JsonlLines::new(reader).reject_invalid_utf8() {
                let line = line?;
                let line = line.trim_start_matches('\u{feff}').trim();
                if line.is_empty() {
                    continue;
                }
                let event: Value = serde_json::from_str(line).with_context(|| {
                    format!("invalid journal record in {}", source.source_path.display())
                })?;
                if event.get("type").and_then(Value::as_str) == Some("session.journal_link") {
                    continue;
                }
                if event.get("type").and_then(Value::as_str) == Some("session.start")
                    && event.get("agentId").and_then(Value::as_str).is_none()
                {
                    ensure!(
                        event.pointer("/data/sessionId").and_then(Value::as_str)
                            == Some(owner.as_str()),
                        "inconsistent journal session identity in {}",
                        source.source_path.display()
                    );
                }
                projection.push(event);
            }
        }
        Ok(CopilotCliConnector::finish_event_projection(
            projection,
            head,
            mirror_parent,
        ))
    }
}
