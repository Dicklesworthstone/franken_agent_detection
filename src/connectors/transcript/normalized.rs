//! Native normalization with exact source provenance and explicit coverage.
//!
//! The supported native profiles reuse their scanners' content and tool
//! projection. Source identity, workspace and observation authority
//! remain caller-owned. Product versions are preserved as identity labels;
//! [`NORMALIZER_VERSION`] identifies this normalization contract independently.
//! Unknown envelopes or content produce gaps even when their JSON is valid.

mod codex_exec;
mod codex_rollout;
mod collect;
mod journal;
mod page;
mod pi_archive;
mod project;
mod state;

use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::discovery::DiscoveredTranscriptFile;
use super::selected::{self, FileSelection};

use super::{
    ImportAuthority, ImportedJsonRecord, SelectedTranscriptFile, TranscriptEvent, TranscriptGap,
    TranscriptGapKind, TranscriptIdentity, TranscriptOptions, TranscriptOutcome,
    TranscriptRecordId, TranscriptSource, TranscriptSpan, TranscriptStatus,
};
use crate::connectors::source_read::SourceRevision;
use crate::types::NormalizedMessage;
use project::{Projection, ProjectionLimit, Projector};

pub use collect::{CollectedImportedConversations, ImportedConversation};
pub use journal::{
    NORMALIZED_JOURNAL_CURSOR_VERSION, NormalizedJournalConversationId, NormalizedJournalCursor,
    NormalizedJournalEvent, NormalizedJournalGap, NormalizedJournalMessage,
    NormalizedJournalMessageId, NormalizedJournalObservation, NormalizedJournalOptions,
    NormalizedJournalOutcome, NormalizedJournalPoll, poll_normalized_jsonl_file_journal,
    poll_normalized_jsonl_journal,
};
pub use page::{
    NORMALIZED_CURSOR_VERSION, NormalizedPageOptions, NormalizedTranscriptCursor,
    NormalizedTranscriptPage, stream_normalized_jsonl_file_page, stream_normalized_jsonl_page,
};

/// Incremented when projection semantics or normalized replay keys change.
pub const NORMALIZER_VERSION: u32 = 1;

/// Explicit wire profile. Native project logs and SDK captures have different
/// lifecycle requirements; a product version is not a wire-profile selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeTranscriptFormat {
    ClaudeCodeProject,
    ClaudeCodeStream,
    /// Captured stdout from `codex exec --json`, not a native rollout file.
    /// Completed items retain completion-record order and byte provenance.
    /// By default, at most 16,384 distinct items are tracked in one turn.
    CodexExec,
    /// A selected native Codex rollout snapshot. Canonical messages are reduced
    /// at actual source EOF, retaining reconciliation and accounting origins.
    CodexRollout,
    /// An immutable Pi native JSONL session archive (wire versions 1 through 3).
    /// Preserves archived branches and reconstructs active context at actual EOF.
    PiAgent,
    /// An immutable Oh My Pi native JSONL archive, including selected-leaf
    /// controls and standalone model usage. Provider identity is `omp`.
    OhMyPi,
}

/// Read limits apply per selected source. Message limits also bound native
/// fan-out: a JSON row can contain several tool results and a parent message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedImportOptions {
    pub format: NativeTranscriptFormat,
    pub transcript: TranscriptOptions,
    pub max_messages: u64,
    pub max_messages_per_record: usize,
    pub max_sessions: usize,
    /// Maximum tracked Codex exec item identities within one turn, or accepted
    /// native archive records retained across the entire selected snapshot.
    /// Exec completed IDs remain tracked to suppress repeated completions.
    pub max_native_items: usize,
    /// Maximum retained source bytes. Codex exec retains latest unfinished item
    /// snapshots and releases them at completion; native archives retain all
    /// accepted record spans until EOF because later rows can revise history.
    pub max_native_bytes: usize,
    /// Maximum supporting source-record links retained during native history
    /// reconstruction. This bounds provenance fan-out from rollback, branch,
    /// model and context controls.
    #[serde(default = "default_max_provenance_links")]
    pub max_provenance_links: usize,
}

const fn default_max_provenance_links() -> usize {
    131_072
}

impl Default for NormalizedImportOptions {
    fn default() -> Self {
        Self {
            format: NativeTranscriptFormat::ClaudeCodeProject,
            transcript: TranscriptOptions::default(),
            max_messages: 1_000_000,
            max_messages_per_record: 4096,
            max_sessions: 1024,
            max_native_items: 16_384,
            max_native_bytes: 16 * 1024 * 1024,
            max_provenance_links: default_max_provenance_links(),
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
    /// Additional original rows used to contextualize, reconcile or revise this
    /// message. Sorted by source position, unique, and excluding `id.record`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supporting_records: Vec<TranscriptRecordId>,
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
    /// The native capture reports an unrecoverable execution failure.
    CaptureFailed,
    MessageLimit,
    SessionLimit,
    /// A native item, retained-record or retained-byte budget is exhausted.
    ItemLimit,
    /// The bounded history reconstruction exhausted its supporting-origin links.
    ProvenanceLimit,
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

enum FileGuard {
    Plain {
        path: PathBuf,
        snapshot: std::result::Result<(u64, SourceRevision), String>,
    },
    Discovered(DiscoveredTranscriptFile),
}

impl FileGuard {
    fn capture(selection: FileSelection<'_>) -> Self {
        match selection {
            FileSelection::Discovered(selection) => Self::Discovered(selection.clone()),
            FileSelection::Plain(selection) => {
                let path =
                    std::path::absolute(&selection.path).unwrap_or_else(|_| selection.path.clone());
                let snapshot = fs::metadata(&path)
                    .and_then(|metadata| {
                        if !metadata.is_file() {
                            return Err(io::Error::other(
                                "native import source is not a regular file",
                            ));
                        }
                        Ok((metadata.len(), SourceRevision::from_metadata(&metadata)?))
                    })
                    .map_err(|error| error.to_string());
                Self::Plain { path, snapshot }
            }
        }
    }

    fn check(&self) -> io::Result<()> {
        match self {
            // Preserve the discovery directory capability through terminal and
            // EOF delivery. Its display path must not become read authority.
            Self::Discovered(selection) => selection.check_metadata(),
            Self::Plain { path, snapshot } => {
                let (length, revision) = snapshot
                    .as_ref()
                    .map_err(|message| io::Error::other(message.clone()))?;
                let metadata = fs::metadata(path)?;
                if !metadata.is_file()
                    || metadata.len() != *length
                    || SourceRevision::from_metadata(&metadata)? != *revision
                {
                    return Err(io::Error::other(
                        "native import source changed during projection",
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    next_index: i64,
    span: TranscriptSpan,
    line: u64,
}

impl Session {
    fn observe(&mut self, span: TranscriptSpan, line: u64) {
        // Deferred item replacement/output order can differ from source order.
        // Completion diagnostics belong to the latest admitted source record.
        if span.end >= self.span.end {
            self.span = span;
            self.line = line;
        }
    }
}

struct Normalizer {
    source: TranscriptSource,
    options: NormalizedImportOptions,
    projector: Projector,
    file_guard: Option<FileGuard>,
    sessions: HashMap<Option<String>, Session>,
    messages: u64,
    observations: u64,
    gaps: u64,
    status: TranscriptStatus,
    last_span: TranscriptSpan,
    last_line: u64,
}

fn validate_source(source: &TranscriptSource, format: NativeTranscriptFormat) -> Result<()> {
    source.validate()?;
    let provider = match format {
        NativeTranscriptFormat::ClaudeCodeProject | NativeTranscriptFormat::ClaudeCodeStream => {
            "claude_code"
        }
        NativeTranscriptFormat::CodexExec | NativeTranscriptFormat::CodexRollout => "codex",
        NativeTranscriptFormat::PiAgent => "pi_agent",
        NativeTranscriptFormat::OhMyPi => "omp",
    };
    if source.identity.provider != provider {
        bail!("the selected native profile requires provider {provider}");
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
    fn new(
        source: &TranscriptSource,
        options: NormalizedImportOptions,
        file: Option<FileSelection<'_>>,
    ) -> Self {
        Self {
            source: source.clone(),
            options,
            projector: Projector::new(options),
            file_guard: file.map(FileGuard::capture),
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
            NormalizedGapKind::MessageLimit
            | NormalizedGapKind::SessionLimit
            | NormalizedGapKind::ItemLimit
            | NormalizedGapKind::ProvenanceLimit => TranscriptStatus::Limited,
            NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged) => {
                TranscriptStatus::Changed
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
        if self.status == TranscriptStatus::Changed && gap.kind == TranscriptGapKind::SourceChanged
        {
            return Ok(());
        }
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

    fn check_source(
        &mut self,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<bool> {
        if self.status == TranscriptStatus::Changed {
            return Ok(false);
        }
        if let Some(Err(error)) = self.file_guard.as_ref().map(FileGuard::check) {
            self.gap(
                self.last_span,
                self.last_line,
                NormalizedGapKind::Framing(TranscriptGapKind::SourceChanged),
                error.to_string(),
                emit,
            )?;
            return Ok(false);
        }
        Ok(true)
    }

    fn record(
        &mut self,
        record: ImportedJsonRecord,
        stop: &Cell<bool>,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        self.last_span = record.id.span;
        self.last_line = record.line;
        let remaining =
            usize::try_from(self.options.max_messages - self.messages).unwrap_or(usize::MAX);
        let projections = self.projector.project(&record, remaining);
        self.emit_projections(projections, stop, emit)
    }

    fn emit_projections(
        &mut self,
        projections: Vec<Projection>,
        stop: &Cell<bool>,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        // Each group belongs to one original record. Completed records retain
        // priority; a later deferred limit cannot discard an accepted group.
        for projection in projections {
            if stop.get() {
                break;
            }
            self.emit_projection(projection, stop, emit)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn emit_projection(
        &mut self,
        projection: Projection,
        stop: &Cell<bool>,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<()> {
        if !self.check_source(emit)? {
            stop.set(true);
            return Ok(());
        }
        let origin = projection.origin.ok_or_else(|| {
            anyhow::anyhow!("native projection omitted its original record provenance")
        })?;
        if origin.record.source != self.source.identity {
            bail!("native projector returned another source's provenance");
        }
        for (kind, detail) in projection.gaps {
            self.gap(origin.record.span, origin.line, kind, detail, emit)?;
            if !self.check_source(emit)? {
                stop.set(true);
                return Ok(());
            }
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
                ProjectionLimit::Items => (
                    NormalizedGapKind::ItemLimit,
                    "Codex per-turn item count budget exceeded",
                ),
                ProjectionLimit::Records => (
                    NormalizedGapKind::ItemLimit,
                    "native archive retained record budget exceeded",
                ),
                ProjectionLimit::Bytes => (
                    NormalizedGapKind::ItemLimit,
                    "native retained snapshot byte budget exceeded",
                ),
                ProjectionLimit::Provenance => (
                    NormalizedGapKind::ProvenanceLimit,
                    "native supporting source-record budget exceeded",
                ),
            };
            self.gap(origin.record.span, origin.line, kind, detail.into(), emit)?;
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
                origin.record.span,
                origin.line,
                NormalizedGapKind::SessionLimit,
                "native session count budget exceeded".into(),
                emit,
            )?;
            stop.set(true);
            return Ok(());
        }
        let remaining = usize::try_from(self.options.max_messages - self.messages)
            .unwrap_or(usize::MAX)
            .min(self.options.max_messages_per_record);
        if projection.messages.len() > remaining {
            self.gap(
                origin.record.span,
                origin.line,
                NormalizedGapKind::MessageLimit,
                "native projection exceeded its message budget".into(),
                emit,
            )?;
            stop.set(true);
            return Ok(());
        }
        self.sessions
            .entry(projection.session_id.clone())
            .or_insert(Session {
                next_index: 0,
                span: origin.record.span,
                line: origin.line,
            });
        let conversation = ImportedConversationId {
            source: self.source.identity.clone(),
            format: self.options.format,
            native_session_id: projection.session_id.clone(),
        };
        if !projection.supporting_records.is_empty()
            && projection.supporting_records.len() != projection.messages.len()
        {
            bail!("native projection returned misaligned supporting provenance");
        }
        let mut supporting = projection.supporting_records.into_iter();
        for (projection_index, mut message) in projection.messages.into_iter().enumerate() {
            if !self.check_source(emit)? {
                stop.set(true);
                return Ok(());
            }
            message.idx = self.sessions[&projection.session_id].next_index;
            let mut supporting_records = Vec::new();
            for support in supporting.next().unwrap_or_default() {
                if support.record.source != self.source.identity {
                    bail!("native projector returned another source's supporting provenance");
                }
                if support.record != origin.record {
                    supporting_records.push(support.record.clone());
                }
            }
            supporting_records.sort_by_key(|record| (record.span.start, record.span.end));
            supporting_records.dedup();
            emit(NormalizedTranscriptEvent::Message(ImportedMessage {
                id: NormalizedMessageId {
                    record: origin.record.clone(),
                    format: self.options.format,
                    normalizer_version: NORMALIZER_VERSION,
                    projection_index: u32::try_from(projection_index)?,
                },
                conversation: conversation.clone(),
                source_ordinal: origin.ordinal,
                line: origin.line,
                workspace: self.source.workspace.clone(),
                authority: ImportAuthority::ObserveOnly,
                supporting_records,
                message,
            }))?;
            let session = self
                .sessions
                .get_mut(&projection.session_id)
                .expect("admitted session");
            session.next_index += 1;
            session.observe(origin.record.span, origin.line);
            self.messages += 1;
            if !self.check_source(emit)? {
                stop.set(true);
                return Ok(());
            }
        }
        if projection
            .metadata
            .as_object()
            .is_some_and(|metadata| !metadata.is_empty())
        {
            if !self.check_source(emit)? {
                stop.set(true);
                return Ok(());
            }
            let span = origin.record.span;
            emit(NormalizedTranscriptEvent::Observation(
                ImportedObservation {
                    id: origin.record,
                    conversation,
                    source_ordinal: origin.ordinal,
                    line: origin.line,
                    workspace: self.source.workspace.clone(),
                    authority: ImportAuthority::ObserveOnly,
                    metadata: projection.metadata,
                },
            ))?;
            self.sessions
                .get_mut(&projection.session_id)
                .expect("admitted session")
                .observe(span, origin.line);
            self.observations += 1;
            if !self.check_source(emit)? {
                stop.set(true);
            }
        }
        Ok(())
    }

    fn finish(
        &mut self,
        raw: &TranscriptOutcome,
        emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
    ) -> Result<NormalizedTranscriptOutcome> {
        if !matches!(
            raw.status,
            TranscriptStatus::Changed | TranscriptStatus::Limited | TranscriptStatus::Unavailable
        ) && !matches!(
            self.status,
            TranscriptStatus::Changed | TranscriptStatus::Limited
        ) {
            let remaining =
                usize::try_from(self.options.max_messages - self.messages).unwrap_or(usize::MAX);
            let projections = self.projector.finish(remaining, raw.reached_eof);
            self.emit_projections(projections, &Cell::new(false), emit)?;
        }
        if raw.reached_eof && self.status != TranscriptStatus::Changed {
            let mut unfinished = self.projector.unfinished_sessions(raw.records_emitted);
            unfinished.sort();
            for (id, detail) in unfinished {
                let (span, line) = self
                    .sessions
                    .get(&id)
                    .map_or((self.last_span, self.last_line), |session| {
                        (session.span, session.line)
                    });
                self.gap(
                    span,
                    line,
                    NormalizedGapKind::IncompleteCapture,
                    detail.into(),
                    emit,
                )?;
            }
        }
        if raw.status != TranscriptStatus::Unavailable && self.status != TranscriptStatus::Changed {
            self.check_source(emit)?;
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
        // Native EOF delivery can emit deferred messages before End. A change
        // observed there already has a Changed outcome; a new change inside
        // End instead rejects the receipt without a second terminal event.
        if !matches!(
            status,
            TranscriptStatus::Changed | TranscriptStatus::Unavailable
        ) && let Some(guard) = &self.file_guard
        {
            guard
                .check()
                .context("native import source changed during completion callback")?;
        }
        Ok(outcome)
    }
}

/// Normalize caller-supplied native bytes without discovery, path traversal,
/// indexing or tool execution. Consumer errors propagate immediately.
///
/// A limit refuses the over-budget row and stops reading this source. A final
/// `Complete` requires both framing and native normalization to be complete;
/// SDK captures need terminal results; Codex exec captures need terminal turns
/// and completed non-plan items. Unfinished snapshots are delivered at a turn
/// boundary or EOF with their original provenance and incomplete-state marker.
/// Todo lists are finalized by a terminal turn even without item.completed.
/// Native Codex, Pi and OMP archives defer canonical messages until the selected
/// snapshot's EOF. They require no terminal-turn marker for an open or
/// header-only archive.
pub fn stream_normalized_jsonl<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: NormalizedImportOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<NormalizedTranscriptOutcome> {
    options.validate()?;
    validate_source(source, options.format)?;
    let stop = Cell::new(false);
    let mut normalizer = Normalizer::new(source, options, None);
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
/// Commit source outcomes only after this call succeeds: a source mutation
/// inside End returns an error and stops later selected files.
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
        validate_source(&selected.selection().source, options.format)?;
    }
    let stop = Cell::new(false);
    let mut active: Option<Normalizer> = None;
    let mut outcomes = Vec::new();
    selected::stream_files_controlled(
        selections,
        options.transcript,
        None,
        &mut || stop.get(),
        // Native EOF projections have their own terminal verification. The
        // framer's pre-callback status cannot reflect changes already reported
        // by deferred native messages before the normalized End event.
        false,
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
                active = Some(Normalizer::new(
                    &source.selection().source,
                    options,
                    Some(*source),
                ));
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
