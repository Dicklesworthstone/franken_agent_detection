//! DeepSeek Harness project histories in plaintext or concatenated Zstandard JSONL.
mod discovery;
mod reader;
mod records;
mod v0;

use std::path::Path;

use anyhow::{Context, Result};

pub(crate) use discovery::detect_paths;
use discovery::{Candidate, sources};
use records::Session;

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

/// Deliver healthy sessions first, then report the first unreadable one.
#[derive(Default)]
struct Failures {
    count: usize,
    first: Option<anyhow::Error>,
}

impl Failures {
    fn record(&mut self, path: &Path, error: anyhow::Error) {
        tracing::warn!(path = %path.display(), %error, "DeepSeek session needs a retry");
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(error.context(format!("session source {}", path.display())));
        }
    }

    fn finish(self) -> Result<()> {
        self.first.map_or(Ok(()), |error| {
            Err(error).with_context(|| {
                format!("dsh: {} source(s) could not be read completely", self.count)
            })
        })
    }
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
        // An unreadable session must not hide the readable ones from a host
        // that copies sources before parsing. The scan reports the failure.
        Ok(sources(ctx)?
            .into_iter()
            .filter(|source| match admit(&source.candidate) {
                Ok(()) => true,
                Err(error) => {
                    if reader::is_source_failure(&error) {
                        tracing::warn!(path = %source.candidate.path.display(), %error, "unreadable DeepSeek session");
                    }
                    false
                }
            })
            .map(|source| source.file)
            .collect())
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

    /// A session in use grows while it is read. The reader stops at the length
    /// it found on opening, so what it returns is whole; only the receipt is
    /// withheld, and the next scan reads the session again. This is what the
    /// other connectors of this release line do. An error is reserved for a
    /// session that could not be read.
    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        let mut failures = Failures::default();
        for source in sources(ctx)? {
            if !hooks.should_scan(&source.file) {
                continue;
            }
            if let Some(tick) = &ctx.progress_tick {
                tick();
            }
            let path = &source.candidate.path;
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
                Err(error) if reader::is_source_failure(&error) => {
                    failures.record(path, error);
                    continue;
                }
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "skipped incompatible DeepSeek session");
                    continue;
                }
            };
            if !status.complete {
                tracing::warn!(path = %path.display(), "DeepSeek session has an incomplete trailing append");
            }
            // A newer generation replaces this file; it holds the same session.
            if !source.candidate.still_current() {
                continue;
            }
            let conversation = session.and_then(Session::finish);
            let count = usize::from(conversation.is_some());
            if let Some(conversation) = conversation {
                emit(conversation)?;
            }
            if status.complete
                && !source.file.fs_metadata_changed()
                && source.candidate.still_current()
            {
                hooks.complete(&SourceCompletion {
                    source: source.file,
                    required_sidecars: Vec::new(),
                    conversations_emitted: count,
                })?;
            }
        }
        failures.finish()
    }
}
