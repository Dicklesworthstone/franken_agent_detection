//! Shared record interface; each wire profile retains its own lifecycle rules.

use serde_json::{Value, json};

use super::{NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions, codex_exec};
use crate::connectors::claude_code::import::{
    ProjectionLimit as ClaudeLimit, Projector as ClaudeProjector,
};
use crate::connectors::transcript::TranscriptRejection;
use crate::types::NormalizedMessage;

pub(super) enum ProjectionLimit {
    Messages,
    Sessions,
    Items,
}

pub(super) struct Projection {
    pub session_id: Option<String>,
    pub messages: Vec<NormalizedMessage>,
    pub metadata: Value,
    pub gaps: Vec<(NormalizedGapKind, String)>,
    pub limit: Option<ProjectionLimit>,
}

impl Projection {
    pub fn new(session_id: Option<String>) -> Self {
        Self {
            session_id,
            messages: Vec::new(),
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

pub(super) enum Projector {
    Claude {
        inner: ClaudeProjector,
        stream: bool,
    },
    Codex(codex_exec::Projector),
}

impl Projector {
    pub fn new(options: NormalizedImportOptions) -> Self {
        match options.format {
            NativeTranscriptFormat::CodexExec => {
                Self::Codex(codex_exec::Projector::new(options.max_sessions))
            }
            NativeTranscriptFormat::ClaudeCodeProject
            | NativeTranscriptFormat::ClaudeCodeStream => {
                let stream = options.format == NativeTranscriptFormat::ClaudeCodeStream;
                Self::Claude {
                    inner: ClaudeProjector::new(stream, options.max_sessions),
                    stream,
                }
            }
        }
    }

    pub fn project(&mut self, raw: &Value, max_messages: usize) -> Projection {
        match self {
            Self::Codex(inner) => inner.project(raw, max_messages),
            Self::Claude { inner, .. } => {
                let result = inner.project(raw, max_messages);
                Projection {
                    session_id: result.session_id,
                    messages: result.messages,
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
                }
            }
        }
    }

    pub fn unfinished_sessions(
        &self,
        records_observed: u64,
    ) -> Vec<(Option<String>, &'static str)> {
        match self {
            Self::Codex(inner) => inner.unfinished_capture(),
            Self::Claude {
                inner,
                stream: true,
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
