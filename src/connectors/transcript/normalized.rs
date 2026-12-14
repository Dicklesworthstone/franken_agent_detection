//! Native normalization with exact source provenance and explicit coverage.
//!
//! The supported Claude profiles reuse the connector's content, tool, image,
//! and usage projection. Source identity, workspace and observation authority
//! remain caller-owned. Product versions are preserved as identity labels;
//! [`NORMALIZER_VERSION`] identifies this normalization contract independently.
//! Unknown envelopes or content produce gaps even when their JSON is valid.

mod collect;

use std::cell::Cell;
use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::discovery::DiscoveredTranscriptFile;
use super::selected::{self, FileSelection};

use super::{
    ImportAuthority, ImportedJsonRecord, SelectedTranscriptFile, TranscriptEvent, TranscriptGap,
    TranscriptGapKind, TranscriptIdentity, TranscriptOptions, TranscriptOutcome,
    TranscriptRecordId, TranscriptRejection, TranscriptSource, TranscriptSpan, TranscriptStatus,
};
use crate::connectors::claude_code::import::{ProjectionLimit, Projector};
use crate::types::NormalizedMessage;

pub use collect::{CollectedImportedConversations, ImportedConversation};

/// Incremented when projection semantics or normalized replay keys change.
pub const NORMALIZER_VERSION: u32 = 1;

/// Explicit wire profile. Native project logs and SDK captures have different
/// lifecycle requirements; a product version is not a wire-profile selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeTranscriptFormat {
    ClaudeCodeProject,
    ClaudeCodeStream,
}

/// Read limits apply per selected source. Message limits also bound native
/// fan-out: a JSON row can contain several tool results and a parent message.
#[derive(Debug, Clone, Copy)]
pub struct NormalizedImportOptions {
    pub format: NativeTranscriptFormat,
    pub transcript: TranscriptOptions,
    pub max_messages: u64,
    pub max_messages_per_record: usize,
    pub max_sessions: usize,
}

impl Default for NormalizedImportOptions {
    fn default() -> Self {
        Self {
            format: NativeTranscriptFormat::ClaudeCodeProject,
            transcript: TranscriptOptions::default(),
            max_messages: 1_000_000,
            max_messages_per_record: 4096,
            max_sessions: 1024,
        }
    }
}

impl NormalizedImportOptions {
    fn validate(self) -> Result<()> {
        if i64::try_from(self.max_messages).is_err() {
            bail!("normalized message limit exceeds the message index range");
        }
        if u32::try_from(self.max_messages_per_record).is_err() {
            bail!("per-record message limit exceeds the projection index range");
        }
        Ok(())
    }
}

/// One logical session within one immutable caller-selected source.
/// Missing native IDs use a source-local session, never a display-name join.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImportedConversationId {
    pub source: TranscriptIdentity,
    pub format: NativeTranscriptFormat,
    pub native_session_id: Option<String>,
}

/// Replay identity of one normalized projection of one physical source row.
/// A refusal in an earlier row cannot renumber later message identities.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NormalizedMessageId {
    pub record: TranscriptRecordId,
    pub format: NativeTranscriptFormat,
    pub normalizer_version: u32,
    pub projection_index: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedMessage {
    pub id: NormalizedMessageId,
    pub conversation: ImportedConversationId,
    pub source_ordinal: u64,
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    pub message: NormalizedMessage,
}

/// Recognized metadata/control record with its original source location.
/// Native workspace/model/run totals here are observations, not authority or
/// extra billable assistant turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedObservation {
    pub id: TranscriptRecordId,
    pub conversation: ImportedConversationId,
    pub source_ordinal: u64,
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", content = "kind", rename_all = "snake_case")]
pub enum NormalizedGapKind {
    Framing(TranscriptGapKind),
    UnknownRecord,
    UnsupportedVersion,
    InvalidRecord,
    IncompleteCapture,
    MessageLimit,
    SessionLimit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedTranscriptGap {
    pub source: TranscriptIdentity,
    pub span: TranscriptSpan,
    pub line: u64,
    pub kind: NormalizedGapKind,
    /// Bounded to 512 UTF-8 bytes. Rejected raw payloads are not copied here.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedTranscriptOutcome {
    pub source: TranscriptSource,
    pub format: NativeTranscriptFormat,
    pub normalizer_version: u32,
    pub status: TranscriptStatus,
    pub bytes_consumed: u64,
    pub records_observed: u64,
    pub messages_emitted: u64,
    pub observations_emitted: u64,
    pub gaps: u64,
    pub reached_eof: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum NormalizedTranscriptEvent {
    Message(ImportedMessage),
    Observation(ImportedObservation),
    Gap(NormalizedTranscriptGap),
    /// A source outcome, not a promise that an agent's live session is over.
    /// Consumer errors suppress this event and stop sibling delivery.
    End(NormalizedTranscriptOutcome),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectedNormalizedTranscript {
    pub messages: Vec<ImportedMessage>,
    pub observations: Vec<ImportedObservation>,
    pub gaps: Vec<NormalizedTranscriptGap>,
    pub outcome: NormalizedTranscriptOutcome,
}

struct Session {
    next_index: i64,
    span: TranscriptSpan,
    line: u64,
}

struct Normalizer {
    source: TranscriptSource,
    options: NormalizedImportOptions,
    projector: Projector,
    sessions: HashMap<Option<String>, Session>,
    messages: u64,
    observations: u64,
    gaps: u64,
    status: TranscriptStatus,
    last_span: TranscriptSpan,
    last_line: u64,
}

fn validate_source(source: &TranscriptSource) -> Result<()> {
    source.validate()?;
    if source.identity.provider != "claude_code" {
        bail!("the selected native profile requires provider claude_code");
    }
    Ok(())
}

const fn status_rank(status: TranscriptStatus) -> u8 {
    match status {
        TranscriptStatus::Complete => 0,
        TranscriptStatus::Partial => 1,
        TranscriptStatus::Limited => 2,
        TranscriptStatus::Unavailable => 3,
        TranscriptStatus::Changed => 4,
    }
}

impl Normalizer {
    fn new(source: &TranscriptSource, options: NormalizedImportOptions) -> Self {
        Self {
            source: source.clone(),
            options,
            projector: Projector::new(
                options.format == NativeTranscriptFormat::ClaudeCodeStream,
                options.max_sessions,
            ),
            sessions: HashMap::new(),
            messages: 0,
            observations: 0,
            gaps: 0,
            status: TranscriptStatus::Complete,
            last_span: TranscriptSpan { start: 0, end: 0 },
            last_line: 1,
        }
    }

    fn gap(
        &mut self,
        span: TranscriptSpan,
        line: u64,
        kind: NormalizedGapKind,
        mut detail: String,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        if detail.len() > 512 {
            let mut end = 512;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
        }
        let status = match kind {
            NormalizedGapKind::MessageLimit | NormalizedGapKind::SessionLimit => {
                TranscriptStatus::Limited
            }
            _ => TranscriptStatus::Partial,
        };
        if status_rank(status) > status_rank(self.status) {
            self.status = status;
        }
        self.gaps += 1;
        emit(NormalizedTranscriptEvent::Gap(NormalizedTranscriptGap {
            source: self.source.identity.clone(),
            span,
            line,
            kind,
            detail,
        }))
    }

    fn framing_gap(
        &mut self,
        gap: TranscriptGap,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        self.last_span = gap.span;
        self.last_line = gap.line;
        self.gap(
            gap.span,
            gap.line,
            NormalizedGapKind::Framing(gap.kind),
            gap.detail,
            emit,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn record(
        &mut self,
        record: ImportedJsonRecord,
        stop: &Cell<bool>,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        self.last_span = record.id.span;
        self.last_line = record.line;
        let remaining = usize::try_from(self.options.max_messages - self.messages)
            .unwrap_or(usize::MAX)
            .min(self.options.max_messages_per_record);
        let projection = self.projector.project(&record.value, remaining);
        for rejection in projection.rejections {
            let (kind, detail) = match rejection {
                TranscriptRejection::UnknownRecord(detail) => {
                    (NormalizedGapKind::UnknownRecord, detail)
                }
                TranscriptRejection::UnsupportedVersion(detail) => {
                    (NormalizedGapKind::UnsupportedVersion, detail)
                }
                TranscriptRejection::InvalidRecord(detail) => {
                    (NormalizedGapKind::InvalidRecord, detail)
                }
            };
            self.gap(record.id.span, record.line, kind, detail, emit)?;
        }
        if let Some(limit) = projection.limit {
            let (kind, detail) = match limit {
                ProjectionLimit::Messages => (
                    NormalizedGapKind::MessageLimit,
                    "normalized message budget exceeded",
                ),
                ProjectionLimit::Sessions => (
                    NormalizedGapKind::SessionLimit,
                    "native session count budget exceeded",
                ),
            };
            self.gap(record.id.span, record.line, kind, detail.into(), emit)?;
            stop.set(true);
            return Ok(());
        }
        if projection.messages.is_empty()
            && projection
                .metadata
                .as_object()
                .is_none_or(serde_json::Map::is_empty)
        {
            return Ok(());
        }
        if !self.sessions.contains_key(&projection.session_id)
            && self.sessions.len() >= self.options.max_sessions
        {
            self.gap(
                record.id.span,
                record.line,
                NormalizedGapKind::SessionLimit,
                "native session count budget exceeded".into(),
                emit,
            )?;
            stop.set(true);
            return Ok(());
        }
        if projection.messages.len() > remaining {
            self.gap(
                record.id.span,
                record.line,
                NormalizedGapKind::MessageLimit,
                "native projection exceeded its message budget".into(),
                emit,
            )?;
            stop.set(true);
            return Ok(());
        }
        let session = self
            .sessions
            .entry(projection.session_id.clone())
            .or_insert(Session {
                next_index: 0,
                span: record.id.span,
                line: record.line,
            });
        session.span = record.id.span;
        session.line = record.line;
        let conversation = ImportedConversationId {
            source: self.source.identity.clone(),
            format: self.options.format,
            native_session_id: projection.session_id,
        };
        for (projection_index, mut message) in projection.messages.into_iter().enumerate() {
            message.idx = session.next_index;
            emit(NormalizedTranscriptEvent::Message(ImportedMessage {
                id: NormalizedMessageId {
                    record: record.id.clone(),
                    format: self.options.format,
                    normalizer_version: NORMALIZER_VERSION,
                    projection_index: u32::try_from(projection_index)?,
                },
                conversation: conversation.clone(),
                source_ordinal: record.ordinal,
                line: record.line,
                workspace: self.source.workspace.clone(),
                authority: ImportAuthority::ObserveOnly,
                message,
            }))?;
            session.next_index += 1;
            self.messages += 1;
        }
        if projection
            .metadata
            .as_object()
            .is_some_and(|metadata| !metadata.is_empty())
        {
            emit(NormalizedTranscriptEvent::Observation(
                ImportedObservation {
                    id: record.id,
                    conversation,
                    source_ordinal: record.ordinal,
                    line: record.line,
                    workspace: self.source.workspace.clone(),
                    authority: ImportAuthority::ObserveOnly,
                    metadata: projection.metadata,
                },
            ))?;
            self.observations += 1;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        raw: &TranscriptOutcome,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<NormalizedTranscriptOutcome> {
        if raw.reached_eof && self.options.format == NativeTranscriptFormat::ClaudeCodeStream {
            let mut unfinished = self.projector.unfinished_sessions();
            unfinished.sort();
            for id in unfinished {
                let (span, line) = self
                    .sessions
                    .get(&Some(id))
                    .map_or((self.last_span, self.last_line), |session| {
                        (session.span, session.line)
                    });
                self.gap(
                    span,
                    line,
                    NormalizedGapKind::IncompleteCapture,
                    "SDK session has no matching terminal result".into(),
                    emit,
                )?;
            }
            if raw.records_emitted == 0 {
                self.gap(
                    self.last_span,
                    self.last_line,
                    NormalizedGapKind::IncompleteCapture,
                    "SDK capture has no initialization or terminal result".into(),
                    emit,
                )?;
            }
        }
        let status = if status_rank(raw.status) > status_rank(self.status) {
            raw.status
        } else {
            self.status
        };
        let outcome = NormalizedTranscriptOutcome {
            source: self.source.clone(),
            format: self.options.format,
            normalizer_version: NORMALIZER_VERSION,
            status,
            bytes_consumed: raw.bytes_consumed,
            records_observed: raw.records_emitted,
            messages_emitted: self.messages,
            observations_emitted: self.observations,
            gaps: self.gaps,
            reached_eof: raw.reached_eof,
        };
        emit(NormalizedTranscriptEvent::End(outcome.clone()))?;
        Ok(outcome)
    }
}

/// Normalize caller-supplied native bytes without discovery, path traversal,
/// indexing or tool execution. Consumer errors propagate immediately.
///
/// A limit refuses the over-budget row and stops reading this source. A final
/// `Complete` requires both framing and native normalization to be complete;
/// SDK captures additionally need terminal results for every admitted session.
pub fn stream_normalized_jsonl<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: NormalizedImportOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<NormalizedTranscriptOutcome> {
    options.validate()?;
    validate_source(source)?;
    let stop = Cell::new(false);
    let mut normalizer = Normalizer::new(source, options);
    let mut outcome = None;
    super::stream_jsonl_controlled(
        reader,
        source,
        options.transcript,
        None,
        &mut || stop.get(),
        &mut |event| {
            match event {
                TranscriptEvent::Record(record) => normalizer.record(record, &stop, on_event)?,
                TranscriptEvent::Gap(gap) => normalizer.framing_gap(gap, on_event)?,
                TranscriptEvent::End(raw) => outcome = Some(normalizer.finish(&raw, on_event)?),
            }
            Ok(())
        },
    )?;
    outcome.ok_or_else(|| anyhow::anyhow!("native import returned without a source outcome"))
}

/// Collect the same messages, metadata, gaps and outcome as the streaming API.
pub fn collect_normalized_jsonl<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: NormalizedImportOptions,
) -> Result<CollectedNormalizedTranscript> {
    let mut messages = Vec::new();
    let mut observations = Vec::new();
    let mut gaps = Vec::new();
    let outcome = stream_normalized_jsonl(reader, source, options, &mut |event| {
        match event {
            NormalizedTranscriptEvent::Message(message) => messages.push(message),
            NormalizedTranscriptEvent::Observation(observation) => observations.push(observation),
            NormalizedTranscriptEvent::Gap(gap) => gaps.push(gap),
            NormalizedTranscriptEvent::End(_) => {}
        }
        Ok(())
    })?;
    Ok(CollectedNormalizedTranscript {
        messages,
        observations,
        gaps,
        outcome,
    })
}

/// Normalize exact selected files, preserving each file's revision checks and
/// source outcome. Unreadable/partial files do not suppress healthy siblings.
///
/// Selections and identities are validated before any delivery. Normalizer
/// state is reset between sources, including identically named native sessions.
pub fn stream_normalized_jsonl_files(
    selections: &[SelectedTranscriptFile],
    options: NormalizedImportOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<Vec<NormalizedTranscriptOutcome>> {
    selected::validate_count(selections.len(), options.transcript)?;
    let selections: Vec<_> = selections.iter().map(FileSelection::Plain).collect();
    stream_selected_files(&selections, options, on_event)
}

/// Normalize files admitted by bounded directory discovery, preserving their
/// original source identities and guarded directory capabilities.
///
/// The discovery observation is rechecked before reading and around delivery.
/// A changed source cannot be imported as a new revision under its old replay
/// keys. Discovery coverage remains separate: retain its gaps and outcomes even
/// when every admitted file has complete normalization coverage.
pub fn stream_discovered_normalized_jsonl_files(
    selections: &[DiscoveredTranscriptFile],
    options: NormalizedImportOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<Vec<NormalizedTranscriptOutcome>> {
    selected::validate_count(selections.len(), options.transcript)?;
    let selections: Vec<_> = selections.iter().map(FileSelection::Discovered).collect();
    stream_selected_files(&selections, options, on_event)
}

fn stream_selected_files(
    selections: &[FileSelection<'_>],
    options: NormalizedImportOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<Vec<NormalizedTranscriptOutcome>> {
    options.validate()?;
    for selected in selections {
        validate_source(&selected.selection().source)?;
    }
    let stop = Cell::new(false);
    let mut active: Option<Normalizer> = None;
    let mut outcomes = Vec::new();
    selected::stream_files_controlled(
        selections,
        options.transcript,
        None,
        &mut || stop.get(),
        &mut |event| {
            let identity = match &event {
                TranscriptEvent::Record(record) => &record.id.source,
                TranscriptEvent::Gap(gap) => &gap.source,
                TranscriptEvent::End(outcome) => &outcome.source.identity,
            };
            if active.is_none() {
                let source = selections
                    .iter()
                    .find(|selected| &selected.selection().source.identity == identity)
                    .ok_or_else(|| anyhow::anyhow!("framer emitted an unselected source"))?;
                active = Some(Normalizer::new(&source.selection().source, options));
            }
            let normalizer = active
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("missing source normalizer"))?;
            if &normalizer.source.identity != identity {
                bail!("framer changed source before its completion outcome");
            }
            match event {
                TranscriptEvent::Record(record) => normalizer.record(record, &stop, on_event)?,
                TranscriptEvent::Gap(gap) => normalizer.framing_gap(gap, on_event)?,
                TranscriptEvent::End(raw) => {
                    outcomes.push(normalizer.finish(&raw, on_event)?);
                    active = None;
                    stop.set(false);
                }
            }
            Ok(())
        },
    )?;
    Ok(outcomes)
}

/// Collect each selected source independently, including unavailable sources
/// with no messages. Results retain selection order and the streaming outcomes.
pub fn collect_normalized_jsonl_files(
    selections: &[SelectedTranscriptFile],
    options: NormalizedImportOptions,
) -> Result<Vec<CollectedNormalizedTranscript>> {
    selected::validate_count(selections.len(), options.transcript)?;
    let selections: Vec<_> = selections.iter().map(FileSelection::Plain).collect();
    collect_selected_files(&selections, options)
}

/// Collect guarded native imports in the same order as the discovered selection.
/// Gaps, unavailable files and changed files remain explicit per-source results.
pub fn collect_discovered_normalized_jsonl_files(
    selections: &[DiscoveredTranscriptFile],
    options: NormalizedImportOptions,
) -> Result<Vec<CollectedNormalizedTranscript>> {
    selected::validate_count(selections.len(), options.transcript)?;
    let selections: Vec<_> = selections.iter().map(FileSelection::Discovered).collect();
    collect_selected_files(&selections, options)
}

fn collect_selected_files(
    selections: &[FileSelection<'_>],
    options: NormalizedImportOptions,
) -> Result<Vec<CollectedNormalizedTranscript>> {
    let mut results = Vec::new();
    let mut messages = Vec::new();
    let mut observations = Vec::new();
    let mut gaps = Vec::new();
    stream_selected_files(selections, options, &mut |event| {
        match event {
            NormalizedTranscriptEvent::Message(message) => messages.push(message),
            NormalizedTranscriptEvent::Observation(observation) => observations.push(observation),
            NormalizedTranscriptEvent::Gap(gap) => gaps.push(gap),
            NormalizedTranscriptEvent::End(outcome) => {
                results.push(CollectedNormalizedTranscript {
                    messages: std::mem::take(&mut messages),
                    observations: std::mem::take(&mut observations),
                    gaps: std::mem::take(&mut gaps),
                    outcome,
                });
            }
        }
        Ok(())
    })?;
    Ok(results)
}
