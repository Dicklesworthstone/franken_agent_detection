//! Native normalization of append generations without treating poll EOF as final.

use std::cell::Cell;
use std::fmt;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::state::NativeState;
use super::{
    ImportedConversationId, NORMALIZER_VERSION, NativeTranscriptFormat, NormalizedGapKind,
    NormalizedImportOptions, NormalizedTranscriptEvent, Normalizer,
};
use crate::connectors::transcript::journal::{
    self as framing, JournalCursor, JournalEvent, JournalIdentity, JournalOptions, JournalOutcome,
    JournalPoll, JournalRecordId, JournalSource, JournalStatus,
};
use crate::connectors::transcript::{
    ImportAuthority, ImportedJsonRecord, TranscriptGap, TranscriptOptions, TranscriptRecordId,
    TranscriptSource, TranscriptSpan, TranscriptStatus,
};
use crate::types::NormalizedMessage;

/// Serialized native journal state version, independent of message replay IDs.
pub const NORMALIZED_JOURNAL_CURSOR_VERSION: u32 = 1;

/// Cumulative native/framing budgets and a separate physical-line poll budget.
/// Options are bound into the cursor and must stay unchanged within a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedJournalOptions {
    pub import: NormalizedImportOptions,
    pub lines_per_poll: u64,
}

impl Default for NormalizedJournalOptions {
    fn default() -> Self {
        Self {
            import: NormalizedImportOptions {
                transcript: TranscriptOptions {
                    allow_unterminated_final_record: false,
                    ..TranscriptOptions::default()
                },
                ..NormalizedImportOptions::default()
            },
            lines_per_poll: 1024,
        }
    }
}

impl NormalizedJournalOptions {
    const fn framing(self) -> JournalOptions {
        JournalOptions {
            limits: self.import.transcript.limits,
            lines_per_poll: self.lines_per_poll,
            recover_torn_records: self.import.transcript.recover_torn_records,
        }
    }

    fn validate(self, source: &JournalSource) -> Result<TranscriptSource> {
        self.import.validate()?;
        if !matches!(
            self.import.format,
            NativeTranscriptFormat::ClaudeCodeProject
                | NativeTranscriptFormat::ClaudeCodeStream
                | NativeTranscriptFormat::CodexExec
        ) {
            bail!(
                "native archive format requires immutable snapshot normalization, not live journal polling"
            );
        }
        if self.import.transcript.allow_unterminated_final_record {
            bail!("normalized journals require newline-terminated records");
        }
        if self.lines_per_poll == 0 || self.import.transcript.limits.max_sources == 0 {
            bail!("normalized journal requires a positive line budget and one admitted source");
        }
        let source = source.framing_source();
        super::validate_source(&source, self.import.format)?;
        Ok(source)
    }
}

/// One logical native session within one caller-selected append generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NormalizedJournalConversationId {
    pub source: JournalIdentity,
    pub format: NativeTranscriptFormat,
    pub native_session_id: Option<String>,
}

/// Stable projection identity across polls and retries within one generation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NormalizedJournalMessageId {
    pub record: JournalRecordId,
    pub format: NativeTranscriptFormat,
    pub normalizer_version: u32,
    pub projection_index: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedJournalMessage {
    pub id: NormalizedJournalMessageId,
    pub conversation: NormalizedJournalConversationId,
    pub source_ordinal: u64,
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supporting_records: Vec<JournalRecordId>,
    pub message: NormalizedMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedJournalObservation {
    pub id: JournalRecordId,
    pub conversation: NormalizedJournalConversationId,
    pub source_ordinal: u64,
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedJournalGap {
    pub source: JournalIdentity,
    pub span: TranscriptSpan,
    pub line: u64,
    pub kind: NormalizedGapKind,
    pub detail: String,
}

/// Cumulative coverage of the committed prefix, never final session completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedJournalOutcome {
    pub source: JournalSource,
    pub format: NativeTranscriptFormat,
    pub normalizer_version: u32,
    pub status: JournalStatus,
    pub observed_length: u64,
    pub bytes_consumed: u64,
    pub records_observed: u64,
    pub messages_emitted: u64,
    pub observations_emitted: u64,
    pub gaps: u64,
    pub caught_up: bool,
    pub pending_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum NormalizedJournalEvent {
    Message(NormalizedJournalMessage),
    Observation(NormalizedJournalObservation),
    Gap(NormalizedJournalGap),
    /// End of one poll. Commit accepted output only after successful return.
    PollEnd(NormalizedJournalOutcome),
}

/// Trusted caller-owned continuation. Serialized native state can contain
/// transcript text; protect it like the source. Debug output omits that state.
/// The underlying journal binds the accepted prefix, selected file, generation,
/// workspace and options. Reader and file continuations are not interchangeable.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedJournalCursor {
    cursor_version: u32,
    normalizer_version: u32,
    source: JournalSource,
    options: NormalizedJournalOptions,
    framing: JournalCursor,
    native: NativeState,
}

impl fmt::Debug for NormalizedJournalCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NormalizedJournalCursor")
            .field("cursor_version", &self.cursor_version)
            .field("normalizer_version", &self.normalizer_version)
            .field("byte_offset", &self.byte_offset())
            .field("records_observed", &self.records_observed())
            .field("messages_emitted", &self.messages_emitted())
            .field("gaps", &self.gaps())
            .finish_non_exhaustive()
    }
}

impl NormalizedJournalCursor {
    #[must_use]
    pub const fn byte_offset(&self) -> u64 {
        self.framing.byte_offset()
    }
    #[must_use]
    pub const fn lines_consumed(&self) -> u64 {
        self.framing.lines_consumed()
    }
    #[must_use]
    pub const fn records_observed(&self) -> u64 {
        self.framing.records_emitted()
    }
    #[must_use]
    pub const fn messages_emitted(&self) -> u64 {
        self.native.messages
    }
    #[must_use]
    pub const fn gaps(&self) -> u64 {
        self.native.gaps
    }
}

#[derive(Debug, Clone)]
pub struct NormalizedJournalPoll {
    pub outcome: NormalizedJournalOutcome,
    /// Present at clean line boundaries and observed EOF, including empty
    /// sources and pending tails. Hard limits and source failures withhold it.
    pub continuation: Option<NormalizedJournalCursor>,
}

fn restore(
    source: &JournalSource,
    options: NormalizedJournalOptions,
    cursor: Option<&NormalizedJournalCursor>,
) -> Result<Normalizer> {
    let native_source = options.validate(source)?;
    let Some(cursor) = cursor else {
        return Ok(Normalizer::new(&native_source, options.import, None));
    };
    if cursor.cursor_version != NORMALIZED_JOURNAL_CURSOR_VERSION
        || cursor.normalizer_version != NORMALIZER_VERSION
    {
        bail!("unsupported normalized journal continuation version");
    }
    if cursor.source != *source || cursor.options != options {
        bail!("normalized journal continuation source, generation, workspace or options changed");
    }
    cursor
        .native
        .projector
        .validate_live_resume(options.import)?;
    cursor.native.validate_counts(
        options.import,
        cursor.framing.byte_offset(),
        cursor.framing.gaps(),
    )?;
    if cursor.native.last_line > cursor.framing.lines_consumed().max(1) {
        bail!("normalized journal checkpoint extends beyond its committed lines");
    }
    // Journal verification permits appends. An immutable FileGuard would
    // incorrectly reject a legitimate length/mtime change at every poll.
    Ok(cursor
        .native
        .clone()
        .restore(&native_source, options.import, None))
}

fn record_id(id: TranscriptRecordId, source: &JournalSource) -> JournalRecordId {
    JournalRecordId {
        source: source.identity.clone(),
        decoder_version: id.decoder_version,
        span: id.span,
    }
}

fn conversation_id(
    id: ImportedConversationId,
    source: &JournalSource,
) -> NormalizedJournalConversationId {
    NormalizedJournalConversationId {
        source: source.identity.clone(),
        format: id.format,
        native_session_id: id.native_session_id,
    }
}

fn deliver(
    event: NormalizedTranscriptEvent,
    source: &JournalSource,
    emit: &mut dyn FnMut(NormalizedJournalEvent) -> Result<()>,
) -> Result<()> {
    let event = match event {
        NormalizedTranscriptEvent::Message(message) => {
            NormalizedJournalEvent::Message(NormalizedJournalMessage {
                id: NormalizedJournalMessageId {
                    record: record_id(message.id.record, source),
                    format: message.id.format,
                    normalizer_version: message.id.normalizer_version,
                    projection_index: message.id.projection_index,
                },
                conversation: conversation_id(message.conversation, source),
                source_ordinal: message.source_ordinal,
                line: message.line,
                workspace: message.workspace,
                authority: message.authority,
                supporting_records: message
                    .supporting_records
                    .into_iter()
                    .map(|id| record_id(id, source))
                    .collect(),
                message: message.message,
            })
        }
        NormalizedTranscriptEvent::Observation(observation) => {
            NormalizedJournalEvent::Observation(NormalizedJournalObservation {
                id: record_id(observation.id, source),
                conversation: conversation_id(observation.conversation, source),
                source_ordinal: observation.source_ordinal,
                line: observation.line,
                workspace: observation.workspace,
                authority: observation.authority,
                metadata: observation.metadata,
            })
        }
        NormalizedTranscriptEvent::Gap(gap) => NormalizedJournalEvent::Gap(NormalizedJournalGap {
            source: source.identity.clone(),
            span: gap.span,
            line: gap.line,
            kind: gap.kind,
            detail: gap.detail,
        }),
        NormalizedTranscriptEvent::End(_) => {
            bail!("live native journal was unexpectedly finalized as an immutable snapshot");
        }
    };
    emit(event)
}

fn outcome(normalizer: &Normalizer, raw: &JournalOutcome) -> NormalizedJournalOutcome {
    let status = match (raw.status, normalizer.status) {
        (JournalStatus::Changed, _) | (_, TranscriptStatus::Changed) => JournalStatus::Changed,
        (JournalStatus::Unavailable, _) | (_, TranscriptStatus::Unavailable) => {
            JournalStatus::Unavailable
        }
        (JournalStatus::Limited, _) | (_, TranscriptStatus::Limited) => JournalStatus::Limited,
        (JournalStatus::Partial, _) | (_, TranscriptStatus::Partial) => JournalStatus::Partial,
        (JournalStatus::CaughtUp, TranscriptStatus::Complete) => JournalStatus::CaughtUp,
    };
    NormalizedJournalOutcome {
        source: raw.source.clone(),
        format: normalizer.options.format,
        normalizer_version: NORMALIZER_VERSION,
        status,
        observed_length: raw.observed_length,
        bytes_consumed: raw.bytes_consumed,
        records_observed: raw.records_emitted,
        messages_emitted: normalizer.messages,
        observations_emitted: normalizer.observations,
        gaps: normalizer.gaps,
        caught_up: raw.caught_up,
        pending_bytes: raw.pending_bytes,
    }
}

fn accept(
    normalizer: &mut Normalizer,
    source: &JournalSource,
    event: JournalEvent,
    stop: &Cell<bool>,
    emit: &mut dyn FnMut(NormalizedJournalEvent) -> Result<()>,
) -> Result<()> {
    match event {
        JournalEvent::Record(record) => {
            let record = ImportedJsonRecord {
                id: TranscriptRecordId {
                    source: normalizer.source.identity.clone(),
                    decoder_version: record.id.decoder_version,
                    span: record.id.span,
                },
                ordinal: record.ordinal,
                line: record.line,
                workspace: record.workspace,
                authority: record.authority,
                value: record.value,
            };
            normalizer.record(record, stop, &mut |event| deliver(event, source, emit))
        }
        JournalEvent::Gap(gap) => {
            let gap = TranscriptGap {
                source: normalizer.source.identity.clone(),
                span: gap.span,
                line: gap.line,
                kind: gap.kind,
                detail: gap.detail,
            };
            normalizer.framing_gap(gap, &mut |event| deliver(event, source, emit))
        }
        JournalEvent::PollEnd(raw) => {
            // A live producer pause is not an incomplete capture or a turn
            // boundary. Keep SDK lifecycle and unfinished exec items intact.
            emit(NormalizedJournalEvent::PollEnd(outcome(normalizer, &raw)))
        }
    }
}

fn finish(
    normalizer: Normalizer,
    source: &JournalSource,
    options: NormalizedJournalOptions,
    raw: JournalPoll,
) -> NormalizedJournalPoll {
    let outcome = outcome(&normalizer, &raw.outcome);
    let continuation = if matches!(
        normalizer.status,
        TranscriptStatus::Complete | TranscriptStatus::Partial
    ) {
        raw.continuation.map(|framing| NormalizedJournalCursor {
            cursor_version: NORMALIZED_JOURNAL_CURSOR_VERSION,
            normalizer_version: NORMALIZER_VERSION,
            source: source.clone(),
            options,
            framing,
            native: NativeState::capture(normalizer),
        })
    } else {
        None
    };
    NormalizedJournalPoll {
        outcome,
        continuation,
    }
}

/// Poll committed lines from one append generation with native session state.
///
/// Supported profiles are Claude project logs, Claude SDK captures and Codex
/// exec stdout. Retrospective native archives require immutable snapshot import.
/// Temporary EOF never finalizes SDK sessions or unfinished exec items; native
/// terminal records still do. Incomplete JSON/UTF-8 tails remain pending until
/// their newline arrives. Source/native budgets remain cumulative across polls.
///
/// Persist accepted events and the continuation transactionally after this
/// function returns successfully. Cancellation returns no new cursor, leaving
/// the supplied cursor unchanged for replay. Rewriting an accepted prefix or
/// changing its identity requires a new caller-selected generation.
pub fn poll_normalized_jsonl_journal<R: Read + Seek>(
    reader: &mut R,
    source: &JournalSource,
    options: NormalizedJournalOptions,
    cursor: Option<&NormalizedJournalCursor>,
    emit: &mut dyn FnMut(NormalizedJournalEvent) -> Result<()>,
) -> Result<NormalizedJournalPoll> {
    let mut normalizer = restore(source, options, cursor)?;
    let stop = Cell::new(false);
    let raw = framing::poll_jsonl_journal_controlled(
        reader,
        source,
        options.framing(),
        cursor.map(|cursor| &cursor.framing),
        &mut || stop.get(),
        &mut |event| accept(&mut normalizer, source, event, &stop, emit),
    )?;
    Ok(finish(normalizer, source, options, raw))
}

/// Poll one exact regular file while permitting append-only growth.
///
/// No sibling discovery occurs. Continuations bind the selected path, native
/// object and committed prefix. Replacement, truncation or rewritten accepted
/// bytes invalidate a cursor; appends during a callback wait for the next poll.
/// All native delivery, including PollEnd and hard-limit outcomes, remains
/// inside journal verification. A PollEnd mutation returns an error and no
/// continuation; earlier detected changes yield Changed without continuation.
pub fn poll_normalized_jsonl_file_journal(
    path: &Path,
    source: &JournalSource,
    options: NormalizedJournalOptions,
    cursor: Option<&NormalizedJournalCursor>,
    emit: &mut dyn FnMut(NormalizedJournalEvent) -> Result<()>,
) -> Result<NormalizedJournalPoll> {
    let mut normalizer = restore(source, options, cursor)?;
    let stop = Cell::new(false);
    let raw = framing::poll_jsonl_file_journal_controlled(
        path,
        source,
        options.framing(),
        cursor.map(|cursor| &cursor.framing),
        &mut || stop.get(),
        &mut |event| accept(&mut normalizer, source, event, &stop, emit),
    )?;
    Ok(finish(normalizer, source, options, raw))
}
