//! Serializable native state shared by snapshot pages and live journal polls.

use super::super::{TranscriptSource, TranscriptSpan, TranscriptStatus};
use super::project::Projector;
use super::{FileGuard, FileSelection, NormalizedImportOptions, Normalizer, Session};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// Only native interpretation state is persisted, never filesystem handles.
/// A sequence preserves the source-local `None` session in JSON encodings.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeState {
    pub(super) projector: Projector,
    pub(super) sessions: Vec<(Option<String>, Session)>,
    pub(super) messages: u64,
    pub(super) observations: u64,
    pub(super) gaps: u64,
    pub(super) status: TranscriptStatus,
    pub(super) last_span: TranscriptSpan,
    pub(super) last_line: u64,
}

impl NativeState {
    pub(super) fn capture(normalizer: Normalizer) -> Self {
        let mut sessions: Vec<_> = normalizer.sessions.into_iter().collect();
        sessions.sort_by(|left, right| left.0.cmp(&right.0));
        Self {
            projector: normalizer.projector,
            sessions,
            messages: normalizer.messages,
            observations: normalizer.observations,
            gaps: normalizer.gaps,
            status: normalizer.status,
            last_span: normalizer.last_span,
            last_line: normalizer.last_line,
        }
    }

    pub(super) fn restore(
        self,
        source: &TranscriptSource,
        options: NormalizedImportOptions,
        file: Option<FileSelection<'_>>,
    ) -> Normalizer {
        Normalizer {
            source: source.clone(),
            options,
            projector: self.projector,
            file_guard: file.map(FileGuard::capture),
            sessions: self.sessions.into_iter().collect(),
            messages: self.messages,
            observations: self.observations,
            gaps: self.gaps,
            status: self.status,
            last_span: self.last_span,
            last_line: self.last_line,
        }
    }
    pub(super) fn validate_counts(
        &self,
        options: NormalizedImportOptions,
        offset: u64,
        framing_gaps: u64,
    ) -> Result<()> {
        if !matches!(
            self.status,
            TranscriptStatus::Complete | TranscriptStatus::Partial
        ) || self.messages > options.max_messages
            || self.sessions.len() > options.max_sessions
            || self.last_span.start > self.last_span.end
            || self.last_span.end > offset
            || self.gaps < framing_gaps
        {
            bail!("invalid normalized transcript continuation state");
        }
        let mut message_count = 0_u64;
        let mut previous = None;
        for (id, session) in &self.sessions {
            if session.next_index < 0 || previous.is_some_and(|previous| previous >= id) {
                bail!("invalid normalized transcript session checkpoint");
            }
            previous = Some(id);
            message_count = message_count
                .checked_add(u64::try_from(session.next_index)?)
                .ok_or_else(|| anyhow::anyhow!("normalized transcript message count overflow"))?;
        }
        if message_count != self.messages {
            bail!("normalized transcript checkpoint message counts disagree");
        }
        Ok(())
    }
}
