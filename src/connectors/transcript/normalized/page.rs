//! Resumable native projection over one immutable, caller-owned snapshot.

use super::super::resume;
use super::super::{
    SelectedTranscriptFile, TranscriptCursor, TranscriptEvent, TranscriptPage,
    TranscriptPageOptions, TranscriptSource, TranscriptSpan, TranscriptStatus,
};
use super::project::Projector;
use super::{
    FileGuard, FileSelection, NORMALIZER_VERSION, NormalizedImportOptions,
    NormalizedTranscriptEvent, NormalizedTranscriptOutcome, Normalizer, Session,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::cell::Cell;
use std::fmt;
use std::io::{Read, Seek};

/// Version of the serialized native checkpoint, independently of message keys.
pub const NORMALIZED_CURSOR_VERSION: u32 = 1;

/// Native/source-wide budgets and a separate physical-line page budget.
/// All options must remain unchanged when resuming the same snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedPageOptions {
    pub import: NormalizedImportOptions,
    /// Positive number of complete physical lines to accept in one page.
    /// A recovered line and all projections of its records stay together.
    pub lines_per_page: u64,
}

impl Default for NormalizedPageOptions {
    fn default() -> Self {
        Self {
            import: NormalizedImportOptions::default(),
            lines_per_page: 1024,
        }
    }
}

impl NormalizedPageOptions {
    const fn framing(self) -> TranscriptPageOptions {
        TranscriptPageOptions {
            transcript: self.import.transcript,
            lines_per_page: self.lines_per_page,
        }
    }
}

/// Only native interpretation state is persisted, never filesystem handles.
/// A sequence preserves the source-local `None` session in JSON encodings.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeState {
    projector: Projector,
    sessions: Vec<(Option<String>, Session)>,
    messages: u64,
    observations: u64,
    gaps: u64,
    status: TranscriptStatus,
    last_span: TranscriptSpan,
    last_line: u64,
}

impl NativeState {
    fn capture(normalizer: Normalizer) -> Self {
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

    fn restore(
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
}

/// Trusted caller-owned checkpoint for native normalization of an immutable
/// snapshot.
///
/// Persist it transactionally with accepted events after a page call
/// succeeds. Replaying an earlier checkpoint reproduces the same message keys.
///
/// The checkpoint retains native session/model/lifecycle state, completed item
/// identities and bounded unfinished item snapshots. Its serialized form can
/// contain transcript content; protect it like the selected source. It is not
/// an input format for untrusted transcript data. Debug output omits that state.
///
/// The framing checkpoint binds the source, workspace, options, snapshot length
/// and position. File checkpoints additionally bind the selected path and native
/// filesystem revision. Reader-based callers own the immutable revision-to-bytes
/// binding. A checkpoint cannot be moved between reader and file APIs.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NormalizedTranscriptCursor {
    cursor_version: u32,
    normalizer_version: u32,
    source: TranscriptSource,
    options: NormalizedPageOptions,
    framing: TranscriptCursor,
    native: NativeState,
}

impl fmt::Debug for NormalizedTranscriptCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NormalizedTranscriptCursor")
            .field("cursor_version", &self.cursor_version)
            .field("normalizer_version", &self.normalizer_version)
            .field("byte_offset", &self.byte_offset())
            .field("records_observed", &self.records_observed())
            .field("messages_emitted", &self.messages_emitted())
            .field("gaps", &self.gaps())
            .finish_non_exhaustive()
    }
}

impl NormalizedTranscriptCursor {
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
    #[must_use]
    pub const fn snapshot_length(&self) -> u64 {
        self.framing.snapshot_length()
    }
}

/// Cumulative coverage through this page and an optional native checkpoint.
///
/// A clean page boundary reports `Limited` without adding a gap or finalizing
/// native state. Only EOF can report `Complete`; failures retain the one-shot
/// import's partial-coverage semantics. A missing continuation also occurs on
/// hard limits and source failures; always inspect the outcome.
#[derive(Debug, Clone)]
pub struct NormalizedTranscriptPage {
    pub outcome: NormalizedTranscriptOutcome,
    pub continuation: Option<NormalizedTranscriptCursor>,
}

fn restore(
    source: &TranscriptSource,
    options: NormalizedPageOptions,
    cursor: Option<&NormalizedTranscriptCursor>,
    file: Option<FileSelection<'_>>,
) -> Result<Normalizer> {
    options.import.validate()?;
    super::validate_source(source, options.import.format)?;
    if options.lines_per_page == 0 {
        bail!("normalized transcript page must accept at least one physical line");
    }
    let Some(cursor) = cursor else {
        return Ok(Normalizer::new(source, options.import, file));
    };
    if cursor.cursor_version != NORMALIZED_CURSOR_VERSION
        || cursor.normalizer_version != NORMALIZER_VERSION
    {
        bail!("unsupported normalized transcript continuation version");
    }
    if cursor.source != *source || cursor.options != options {
        bail!("normalized transcript continuation source, workspace or options changed");
    }
    let native = &cursor.native;
    native
        .projector
        .validate_resume(options.import, source, &cursor.framing)?;
    if !matches!(
        native.status,
        TranscriptStatus::Complete | TranscriptStatus::Partial
    ) || native.messages > options.import.max_messages
        || native.sessions.len() > options.import.max_sessions
        || native.last_span.start > native.last_span.end
        || native.last_span.end > cursor.framing.byte_offset()
        || native.gaps < cursor.framing.gaps()
    {
        bail!("invalid normalized transcript continuation state");
    }
    let mut message_count = 0_u64;
    let mut previous = None;
    for (id, session) in &native.sessions {
        if session.next_index < 0 || previous.is_some_and(|previous| previous >= id) {
            bail!("invalid normalized transcript session checkpoint");
        }
        previous = Some(id);
        message_count = message_count
            .checked_add(u64::try_from(session.next_index)?)
            .ok_or_else(|| anyhow::anyhow!("normalized transcript message count overflow"))?;
    }
    if message_count != native.messages {
        bail!("normalized transcript checkpoint message counts disagree");
    }
    Ok(native.clone().restore(source, options.import, file))
}

fn accept(
    normalizer: &mut Normalizer,
    event: TranscriptEvent,
    stop: &Cell<bool>,
    outcome: &mut Option<NormalizedTranscriptOutcome>,
    emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<()> {
    match event {
        TranscriptEvent::Record(record) => normalizer.record(record, stop, emit),
        TranscriptEvent::Gap(gap) => normalizer.framing_gap(gap, emit),
        TranscriptEvent::End(raw) => {
            *outcome = Some(normalizer.finish(&raw, emit)?);
            Ok(())
        }
    }
}

fn finish(
    normalizer: Normalizer,
    options: NormalizedPageOptions,
    framing: TranscriptPage,
    outcome: Option<NormalizedTranscriptOutcome>,
) -> Result<NormalizedTranscriptPage> {
    let outcome =
        outcome.ok_or_else(|| anyhow::anyhow!("native page returned without a source outcome"))?;
    let continuation = if matches!(
        normalizer.status,
        TranscriptStatus::Complete | TranscriptStatus::Partial
    ) {
        framing
            .continuation
            .map(|framing| NormalizedTranscriptCursor {
                cursor_version: NORMALIZED_CURSOR_VERSION,
                normalizer_version: NORMALIZER_VERSION,
                source: normalizer.source.clone(),
                options,
                framing,
                native: NativeState::capture(normalizer),
            })
    } else {
        None
    };
    Ok(NormalizedTranscriptPage {
        outcome,
        continuation,
    })
}

/// Normalize one physical-line page without reparsing previously accepted input.
///
/// The retained projector keeps Claude SDK initialization/model/result state and
/// Codex item identities/progress across pages. Page boundaries never finalize
/// unfinished captures or emit provisional EOF snapshots. The final page matches
/// a one-shot import's messages, observations, gaps, indices and replay keys.
/// Source-wide message, session and framing budgets remain cumulative.
///
/// Supply the same immutable source, options and saved cursor to resume. Invalid
/// continuations fail before delivery. Callback errors stop immediately, return
/// no page/cursor and leave the supplied checkpoint unchanged. Commit accepted
/// events and the new cursor together only after successful return. Generic
/// readers require the caller to bind the revision to unchanged bytes.
pub fn stream_normalized_jsonl_page<R: Read + Seek>(
    reader: &mut R,
    source: &TranscriptSource,
    options: NormalizedPageOptions,
    cursor: Option<&NormalizedTranscriptCursor>,
    emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<NormalizedTranscriptPage> {
    let mut normalizer = restore(source, options, cursor, None)?;
    let stop = Cell::new(false);
    let mut outcome = None;
    let framing = resume::stream_jsonl_page_controlled(
        reader,
        source,
        options.framing(),
        cursor.map(|cursor| &cursor.framing),
        &mut || stop.get(),
        &mut |event| accept(&mut normalizer, event, &stop, &mut outcome, emit),
    )?;
    finish(normalizer, options, framing, outcome)
}

/// Normalize one page from an exact selected regular file with native revision
/// checks. No sibling paths or live agent stores are discovered.
///
/// Replacement or mutation between pages rejects the saved checkpoint before
/// events are emitted. Changes during delivery yield `Changed` and no cursor;
/// a mutation in the final End callback returns an error. An unavailable initial
/// selection has an explicit outcome, while an unavailable resumed selection is
/// an error. Native state and transactional replay follow the reader-page API.
pub fn stream_normalized_jsonl_file_page(
    selection: &SelectedTranscriptFile,
    options: NormalizedPageOptions,
    cursor: Option<&NormalizedTranscriptCursor>,
    emit: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<NormalizedTranscriptPage> {
    let mut normalizer = restore(
        &selection.source,
        options,
        cursor,
        Some(FileSelection::Plain(selection)),
    )?;
    let stop = Cell::new(false);
    let mut outcome = None;
    let framing = resume::stream_jsonl_file_page_controlled(
        selection,
        options.framing(),
        cursor.map(|cursor| &cursor.framing),
        &mut || stop.get(),
        false, // The native finalizer checks its own deferred delivery and End.
        &mut |event| accept(&mut normalizer, event, &stop, &mut outcome, emit),
    )?;
    finish(normalizer, options, framing, outcome)
}
