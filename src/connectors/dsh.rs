//! DeepSeek Harness project histories in plaintext or concatenated Zstandard JSONL.
mod discovery;
mod reader;
mod records;
mod v0;

use anyhow::Result;

pub(crate) use discovery::detect_paths;
use discovery::{Candidate, Source, sources};
use records::Session;

use super::source_read::{SourceFailures, SourceSnapshot};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, SourceCompletion,
    SourceScanHooks, file_modified_since, franken_detection_for_connector,
};
use crate::types::{DetectionResult, NormalizedConversation};

#[derive(Default)]
pub struct DshConnector;

impl DshConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

fn admitted(candidate: &Candidate) -> bool {
    admit(candidate).is_ok()
}

fn admit(candidate: &Candidate) -> Result<()> {
    reader::header(&candidate.path).and_then(|header| candidate.check_header(&header))
}

fn check_source(snapshot: &SourceSnapshot, source: &Source) -> Result<()> {
    snapshot.check(&source.candidate.path)?;
    if !source.candidate.still_current() {
        return Err(std::io::Error::other(
            "DeepSeek session generation changed during scanning; retry required",
        )
        .into());
    }
    Ok(())
}

impl Connector for DshConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("dsh").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut discovered = Vec::new();
        let mut failures = SourceFailures::default();
        for source in sources(ctx)? {
            match admit(&source.candidate) {
                Ok(()) => discovered.push(source.file),
                Err(error) if reader::is_source_failure(&error) => {
                    failures.record(&source.candidate.path, error);
                }
                Err(_) => {}
            }
        }
        failures.finish("dsh")?;
        Ok(discovered)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |c| {
            conversations.push(c);
            Ok(())
        })?;
        Ok(conversations)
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
        for source in sources(ctx)? {
            let snapshot = SourceSnapshot::capture(&source.file);
            if !hooks.should_scan(&source.file) {
                continue;
            }
            ctx.tick();
            let path = &source.candidate.path;
            let snapshot = match snapshot.and_then(|snapshot| {
                check_source(&snapshot, &source)?;
                Ok(snapshot)
            }) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    failures.record(path, error);
                    continue;
                }
            };
            let mut session: Option<Session> = None;
            let read = reader::visit(path, |row| {
                if let Some(session) = &mut session {
                    session.record(row)?;
                } else {
                    source.candidate.check_header(&row)?;
                    session = Some(Session::start(row, path)?);
                }
                Ok(())
            });
            let status = match read {
                Ok(status) => status,
                Err(error) => {
                    if reader::is_source_failure(&error) {
                        failures.record(path, error);
                    } else if let Err(changed) = check_source(&snapshot, &source) {
                        failures.record(path, changed);
                    } else {
                        tracing::warn!(path = %path.display(), %error, "skipped incompatible DeepSeek session");
                    }
                    continue;
                }
            };
            if !status.complete {
                tracing::warn!(path = %path.display(), "DeepSeek session has an incomplete trailing append");
            }
            if let Err(error) = check_source(&snapshot, &source) {
                failures.record(path, error);
                continue;
            }
            let Some(session) = session else { continue };
            let conversation = session.finish();
            let count = usize::from(conversation.is_some());
            if let Some(mut conversation) = conversation {
                conversation.metadata["origin"] = serde_json::to_value(&source.root.origin)?;
                source.root.apply_workspace_rewrite(&mut conversation);
                emit(conversation)?;
            }
            if let Err(error) = check_source(&snapshot, &source) {
                failures.record(path, error);
                continue;
            }
            if status.complete {
                hooks.complete(&SourceCompletion {
                    source: source.file,
                    required_sidecars: Vec::new(),
                    conversations_emitted: count,
                })?;
            }
        }
        failures.finish("dsh")
    }
}
