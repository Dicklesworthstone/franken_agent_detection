//! Shared record interface; each wire profile retains its own lifecycle rules.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

use super::{
    NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, codex_exec, codex_rollout,
    pi_archive,
};
use crate::connectors::claude_code::import::{
    ProjectionLimit as ClaudeLimit, Projector as ClaudeProjector,
};
use crate::connectors::transcript::{
    ImportedJsonRecord, TranscriptCursor, TranscriptRecordId, TranscriptRejection, TranscriptSource,
};
use crate::types::NormalizedMessage;

pub(super) enum ProjectionLimit {
    Messages,
    Sessions,
    Items,
    Records,
    Bytes,
    Provenance,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct ProjectionOrigin {
    pub record: TranscriptRecordId,
    pub ordinal: u64,
    pub line: u64,
}

impl From<&ImportedJsonRecord> for ProjectionOrigin {
    fn from(record: &ImportedJsonRecord) -> Self {
        Self {
            record: record.id.clone(),
            ordinal: record.ordinal,
            line: record.line,
        }
    }
}

pub(super) struct Projection {
    /// None means the currently processed input record. Deferred projections
    /// retain the original snapshot's location before they reach delivery.
    pub origin: Option<ProjectionOrigin>,
    pub session_id: Option<String>,
    pub messages: Vec<NormalizedMessage>,
    pub supporting_records: Vec<Vec<Arc<ProjectionOrigin>>>,
    pub metadata: Value,
    pub gaps: Vec<(NormalizedGapKind, String)>,
    pub limit: Option<ProjectionLimit>,
}

impl Projection {
    pub fn new(session_id: Option<String>) -> Self {
        Self {
            origin: None,
            session_id,
            messages: Vec::new(),
            supporting_records: Vec::new(),
            metadata: json!({}),
            gaps: Vec::new(),
            limit: None,
        }
    }

    pub fn gap(&mut self, kind: NormalizedGapKind, detail: &str) {
        // Diagnoses describe the schema, never copy rejected provider payloads.
        if self.gaps.len() < 8
            && !self
                .gaps
                .iter()
                .any(|(old_kind, old_detail)| old_kind == &kind && old_detail == detail)
        {
            self.gaps.push((kind, detail.to_owned()));
        }
    }

    pub fn invalid(&mut self, detail: &str) {
        self.gap(NormalizedGapKind::InvalidRecord, detail);
    }

    pub fn unknown(&mut self, detail: &str) {
        self.gap(NormalizedGapKind::UnknownRecord, detail);
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Projector {
    Claude {
        inner: ClaudeProjector,
        stream: bool,
        per_record: usize,
    },
    Codex(codex_exec::Projector),
    CodexRollout(codex_rollout::Projector),
    PiArchive(pi_archive::Projector),
}

impl Projector {
    pub fn new(options: NormalizedImportOptions) -> Self {
        match options.format {
            NativeTranscriptFormat::PiAgent | NativeTranscriptFormat::OhMyPi => {
                Self::PiArchive(pi_archive::Projector::new(options))
            }
            NativeTranscriptFormat::CodexRollout => {
                Self::CodexRollout(codex_rollout::Projector::new(options))
            }
            NativeTranscriptFormat::CodexExec => Self::Codex(codex_exec::Projector::new(
                options.max_sessions,
                options.max_native_items,
                options.max_native_bytes,
                options.max_messages_per_record,
            )),
            NativeTranscriptFormat::ClaudeCodeProject
            | NativeTranscriptFormat::ClaudeCodeStream => {
                let stream = options.format == NativeTranscriptFormat::ClaudeCodeStream;
                Self::Claude {
                    inner: ClaudeProjector::new(stream, options.max_sessions),
                    stream,
                    per_record: options.max_messages_per_record,
                }
            }
        }
    }

    /// Serialized native state must keep the caller's selected wire profile
    /// and budgets. In particular, SDK state cannot disable terminal checks.
    pub(super) fn validate_resume(
        &self,
        options: NormalizedImportOptions,
        source: &TranscriptSource,
        framing: &TranscriptCursor,
    ) -> Result<()> {
        match (self, options.format) {
            (Self::CodexRollout(inner), NativeTranscriptFormat::CodexRollout) => {
                inner.validate_resume(options, source, framing)
            }
            (
                Self::PiArchive(inner),
                NativeTranscriptFormat::PiAgent | NativeTranscriptFormat::OhMyPi,
            ) => inner.validate_resume(options, source, framing),
            _ => self.validate_live_resume(options),
        }
    }

    /// Forward-only profiles can retain native state across an append poll.
    /// Retrospective archive formats require a separately sealed snapshot.
    pub(super) fn validate_live_resume(&self, options: NormalizedImportOptions) -> Result<()> {
        match (self, options.format) {
            (
                Self::Claude {
                    inner,
                    stream,
                    per_record,
                },
                format @ (NativeTranscriptFormat::ClaudeCodeProject
                | NativeTranscriptFormat::ClaudeCodeStream),
            ) => {
                let sdk = format == NativeTranscriptFormat::ClaudeCodeStream;
                if *stream != sdk || *per_record != options.max_messages_per_record {
                    bail!("normalized transcript continuation Claude profile or limits changed");
                }
                inner.validate_resume(sdk, options.max_sessions)
            }
            (Self::Codex(inner), NativeTranscriptFormat::CodexExec) => inner.validate_resume(
                options.max_sessions,
                options.max_native_items,
                options.max_native_bytes,
                options.max_messages_per_record,
            ),
            _ => bail!("normalized transcript continuation projector does not match its format"),
        }
    }

    pub fn project(&mut self, record: &ImportedJsonRecord, max_messages: usize) -> Vec<Projection> {
        let mut projections = match self {
            Self::Codex(inner) => inner.project(record, max_messages),
            Self::CodexRollout(inner) => inner.project(record),
            Self::PiArchive(inner) => inner.project(record),
            Self::Claude {
                inner, per_record, ..
            } => {
                let result = inner.project(&record.value, max_messages.min(*per_record));
                vec![Projection {
                    origin: None,
                    session_id: result.session_id,
                    messages: result.messages,
                    supporting_records: Vec::new(),
                    metadata: result.metadata,
                    gaps: result
                        .rejections
                        .into_iter()
                        .map(|rejection| match rejection {
                            TranscriptRejection::UnknownRecord(detail) => {
                                (NormalizedGapKind::UnknownRecord, detail)
                            }
                            TranscriptRejection::UnsupportedVersion(detail) => {
                                (NormalizedGapKind::UnsupportedVersion, detail)
                            }
                            TranscriptRejection::InvalidRecord(detail) => {
                                (NormalizedGapKind::InvalidRecord, detail)
                            }
                        })
                        .collect(),
                    limit: result.limit.map(|limit| match limit {
                        ClaudeLimit::Messages => ProjectionLimit::Messages,
                        ClaudeLimit::Sessions => ProjectionLimit::Sessions,
                    }),
                }]
            }
        };
        for projection in &mut projections {
            if projection.origin.is_none() {
                projection.origin = Some(record.into());
            }
        }
        projections
    }

    pub fn finish(&mut self, max_messages: usize, reached_eof: bool) -> Vec<Projection> {
        match self {
            Self::Claude { .. } => Vec::new(),
            Self::Codex(inner) => inner.finish(max_messages),
            Self::CodexRollout(inner) if reached_eof => inner.finish(max_messages),
            Self::PiArchive(inner) if reached_eof => inner.finish(max_messages),
            Self::CodexRollout(_) | Self::PiArchive(_) => Vec::new(),
        }
    }

    pub fn unfinished_sessions(
        &self,
        records_observed: u64,
    ) -> Vec<(Option<String>, &'static str)> {
        match self {
            Self::Codex(inner) => inner.unfinished_capture(),
            Self::CodexRollout(_) | Self::PiArchive(_) => Vec::new(),
            Self::Claude {
                inner,
                stream: true,
                ..
            } => {
                let mut result: Vec<_> = inner
                    .unfinished_sessions()
                    .into_iter()
                    .map(|id| (Some(id), "SDK session has no matching terminal result"))
                    .collect();
                if records_observed == 0 {
                    result.push((None, "SDK capture has no initialization or terminal result"));
                }
                result
            }
            Self::Claude { stream: false, .. } => Vec::new(),
        }
    }
}
