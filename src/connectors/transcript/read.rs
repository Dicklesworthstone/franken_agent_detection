//! Bounded framing and loss reporting, shared by memory and file imports.

use std::io::{self, BufRead, BufReader, Read, Take};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ImportAuthority, ImportedJsonRecord, TRANSCRIPT_DECODER_VERSION, TranscriptEvent,
    TranscriptGap, TranscriptGapKind, TranscriptOptions, TranscriptOutcome, TranscriptRecordId,
    TranscriptSource, TranscriptSpan, TranscriptStatus, TranscriptValidator,
};

/// Position committed only after an entire physical line was delivered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Position {
    pub(super) offset: u64,
    pub(super) lines: u64,
    pub(super) records: u64,
    pub(super) gaps: u64,
}

#[derive(Clone, Copy)]
pub(super) struct PageRead {
    pub(super) position: Position,
    pub(super) lines_per_page: u64,
    pub(super) snapshot_length: u64,
}

struct Frame {
    bytes: Vec<u8>,
    span: TranscriptSpan,
    line: u64,
    terminated: bool,
}

struct Fault {
    span: TranscriptSpan,
    line: u64,
    kind: TranscriptGapKind,
    detail: String,
}

enum Next {
    Eof,
    Frame(Frame),
    Fault(Fault),
}

struct Framer<R: Read> {
    reader: BufReader<Take<R>>,
    options: TranscriptOptions,
    offset: u64,
    lines: u64,
    eof: bool,
}

impl<R: Read> Framer<R> {
    fn new(reader: R, options: TranscriptOptions, position: Position) -> Self {
        Self {
            reader: BufReader::with_capacity(
                8192,
                reader.take(
                    options
                        .limits
                        .max_source_bytes
                        .saturating_sub(position.offset)
                        .saturating_add(1),
                ),
            ),
            options,
            offset: position.offset,
            lines: position.lines,
            eof: false,
        }
    }

    fn fault(&self, start: u64, kind: TranscriptGapKind, detail: &str) -> Next {
        Next::Fault(Fault {
            span: TranscriptSpan {
                start,
                end: self.offset,
            },
            line: self.lines.saturating_add(1),
            kind,
            detail: detail.to_owned(),
        })
    }

    fn next(&mut self) -> Next {
        let start = self.offset;
        let mut bytes = Vec::new();
        loop {
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(error) => {
                    return self.fault(start, TranscriptGapKind::ReadError, &error.to_string());
                }
            };
            if available.is_empty() {
                self.eof = true;
                if bytes.is_empty() {
                    return Next::Eof;
                }
                self.lines += 1;
                return Next::Frame(Frame {
                    bytes,
                    span: TranscriptSpan {
                        start,
                        end: self.offset,
                    },
                    line: self.lines,
                    terminated: false,
                });
            }
            if self.lines >= self.options.limits.max_lines {
                return self.fault(
                    start,
                    TranscriptGapKind::LineLimit,
                    "physical line count limit reached",
                );
            }
            let source_left = self
                .options
                .limits
                .max_source_bytes
                .saturating_sub(self.offset);
            let record_left = self
                .options
                .limits
                .max_record_bytes
                .saturating_sub(bytes.len() as u64);
            let remaining = usize::try_from(source_left.min(record_left)).unwrap_or(usize::MAX);
            let inspected = &available[..available.len().min(remaining.saturating_add(1))];
            let newline = inspected.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(inspected.len(), |index| index + 1);
            if consumed > remaining {
                // Consume only the allowed prefix and one proof byte. Never
                // allocate the oversized record or drain its remaining tail.
                self.reader.consume(consumed);
                self.offset += consumed as u64;
                return if source_left <= record_left {
                    self.fault(
                        start,
                        TranscriptGapKind::SourceByteLimit,
                        "source byte limit exceeded",
                    )
                } else {
                    self.fault(
                        start,
                        TranscriptGapKind::RecordByteLimit,
                        "physical record byte limit exceeded",
                    )
                };
            }
            bytes.extend_from_slice(&inspected[..consumed]);
            self.reader.consume(consumed);
            self.offset += consumed as u64;
            if newline.is_some() {
                self.lines += 1;
                return Next::Frame(Frame {
                    bytes,
                    span: TranscriptSpan {
                        start,
                        end: self.offset,
                    },
                    line: self.lines,
                    terminated: true,
                });
            }
        }
    }
}

fn outcome(source: &TranscriptSource) -> TranscriptOutcome {
    TranscriptOutcome {
        source: source.clone(),
        status: TranscriptStatus::Complete,
        bytes_consumed: 0,
        records_emitted: 0,
        gaps: 0,
        reached_eof: false,
    }
}

fn gap(
    outcome: &mut TranscriptOutcome,
    span: TranscriptSpan,
    line: u64,
    kind: TranscriptGapKind,
    mut detail: String,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<()> {
    if detail.len() > 512 {
        let mut end = 512;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
    }
    outcome.gaps += 1;
    outcome.status = match kind {
        TranscriptGapKind::SourceChanged => TranscriptStatus::Changed,
        TranscriptGapKind::SourceByteLimit
        | TranscriptGapKind::RecordByteLimit
        | TranscriptGapKind::LineLimit
        | TranscriptGapKind::RecordLimit => TranscriptStatus::Limited,
        TranscriptGapKind::ReadError if outcome.records_emitted == 0 => {
            TranscriptStatus::Unavailable
        }
        _ => TranscriptStatus::Partial,
    };
    on_event(TranscriptEvent::Gap(TranscriptGap {
        source: outcome.source.identity.clone(),
        span,
        line,
        kind,
        detail,
    }))
}

fn unchanged(
    check: &mut dyn FnMut() -> io::Result<()>,
    outcome: &mut TranscriptOutcome,
    span: TranscriptSpan,
    line: u64,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<bool> {
    if let Err(error) = check() {
        gap(
            outcome,
            span,
            line,
            TranscriptGapKind::SourceChanged,
            error.to_string(),
            on_event,
        )?;
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn unavailable(
    source: &TranscriptSource,
    error: &io::Error,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptOutcome> {
    let mut outcome = outcome(source);
    gap(
        &mut outcome,
        TranscriptSpan { start: 0, end: 0 },
        1,
        TranscriptGapKind::ReadError,
        error.to_string(),
        on_event,
    )?;
    on_event(TranscriptEvent::End(outcome.clone()))?;
    Ok(outcome)
}

/// Extract exact object bounds. `StreamDeserializer::byte_offset` records the
/// end before trailing whitespace, unlike a whole-line location approximation.
fn values(line: &str, base: u64) -> Vec<(Value, TranscriptSpan)> {
    let mut stream = serde_json::Deserializer::from_str(line).into_iter::<Value>();
    let mut values = Vec::new();
    loop {
        let before = stream.byte_offset();
        let start = before + line[before..].len()
            - line[before..]
                .trim_start_matches(|c: char| c.is_ascii_whitespace())
                .len();
        let Some(Ok(value)) = stream.next() else {
            break;
        };
        values.push((
            value,
            TranscriptSpan {
                start: base + start as u64,
                end: base + stream.byte_offset() as u64,
            },
        ));
    }
    values
}

pub(super) fn decode<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
    check: &mut dyn FnMut() -> io::Result<()>,
    stop: &mut dyn FnMut() -> bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptOutcome> {
    decode_inner(
        reader, source, options, validator, check, stop, on_event, None, None,
    )
    .map(|(outcome, _, _)| outcome)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn decode_page<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    page: PageRead,
    check: &mut dyn FnMut() -> io::Result<()>,
    stop: &mut dyn FnMut() -> bool,
    verify_terminal_callback: bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<(TranscriptOutcome, Position, bool)> {
    let result = decode_inner(
        reader,
        source,
        options,
        None,
        check,
        stop,
        on_event,
        Some(page),
        None,
    )?;
    if verify_terminal_callback {
        check_after_end(&result.0, check)?;
    }
    Ok(result)
}

/// A terminal callback is still part of delivery. Returning an error instead
/// of emitting another End keeps the receipt provisional until the call returns.
/// Already failed sources retain their explicit outcome and sibling progress.
pub(super) fn check_after_end(
    outcome: &TranscriptOutcome,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> Result<()> {
    if !matches!(
        outcome.status,
        TranscriptStatus::Changed | TranscriptStatus::Unavailable
    ) {
        check().context("transcript source changed during the end callback")?;
    }
    Ok(())
}

/// Journal mode hashes complete physical records and defers an unfinished tail.
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_journal<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    page: PageRead,
    check: &mut dyn FnMut() -> io::Result<()>,
    stop: &mut dyn FnMut() -> bool,
    committed: &mut dyn FnMut(&[u8]),
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<(TranscriptOutcome, Position, bool)> {
    decode_inner(
        reader,
        source,
        options,
        None,
        check,
        stop,
        on_event,
        Some(page),
        Some(committed),
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn decode_inner<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    mut validator: Option<&mut TranscriptValidator<'_>>,
    check: &mut dyn FnMut() -> io::Result<()>,
    stop: &mut dyn FnMut() -> bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
    page: Option<PageRead>,
    mut committed: Option<&mut dyn FnMut(&[u8])>,
) -> Result<(TranscriptOutcome, Position, bool)> {
    let position = page.map_or_else(Position::default, |page| page.position);
    let mut outcome = outcome(source);
    outcome.records_emitted = position.records;
    outcome.gaps = position.gaps;
    outcome.bytes_consumed = position.offset;
    if position.gaps > 0 {
        outcome.status = TranscriptStatus::Partial;
    }
    let mut framer = Framer::new(reader, options, position);
    let mut last_span = TranscriptSpan {
        start: position.offset,
        end: position.offset,
    };
    let mut last_line = position.lines.saturating_add(1);
    if !unchanged(check, &mut outcome, last_span, last_line, on_event)? {
        on_event(TranscriptEvent::End(outcome.clone()))?;
        return Ok((outcome, position, false));
    }
    let mut paused = false;
    let mut pending_end = None;
    'source: loop {
        if page.is_some_and(|page| {
            framer.lines.saturating_sub(position.lines) >= page.lines_per_page
                && framer.offset < page.snapshot_length
                && framer.lines < options.limits.max_lines
                && framer.offset < options.limits.max_source_bytes
        }) {
            paused = true;
            break;
        }
        let frame = match framer.next() {
            Next::Eof => break,
            Next::Fault(fault) => {
                gap(
                    &mut outcome,
                    fault.span,
                    fault.line,
                    fault.kind,
                    fault.detail,
                    on_event,
                )?;
                break;
            }
            Next::Frame(frame) => frame,
        };
        last_span = frame.span;
        last_line = frame.line;
        if !unchanged(check, &mut outcome, frame.span, frame.line, on_event)? {
            break;
        }
        if !frame.terminated && committed.is_some() {
            // A journal line is committed only by its newline. Keep the entire
            // unfinished byte sequence outside the cursor, even invalid UTF-8.
            pending_end = Some(frame.span.end);
            framer.offset = frame.span.start;
            framer.lines = frame.line - 1;
            break;
        }
        if let Some(accept) = committed.as_mut() {
            accept(&frame.bytes);
        }
        if !frame.terminated && !options.allow_unterminated_final_record {
            gap(
                &mut outcome,
                frame.span,
                frame.line,
                TranscriptGapKind::TruncatedTail,
                "final physical record has no commit newline".into(),
                on_event,
            )?;
            break;
        }
        let mut bytes = frame.bytes.as_slice();
        if bytes.last() == Some(&b'\n') {
            bytes = &bytes[..bytes.len() - 1];
            if bytes.last() == Some(&b'\r') {
                bytes = &bytes[..bytes.len() - 1];
            }
        }
        let line = match std::str::from_utf8(bytes) {
            Ok(line) => line,
            Err(error) => {
                gap(
                    &mut outcome,
                    frame.span,
                    frame.line,
                    TranscriptGapKind::InvalidUtf8,
                    error.to_string(),
                    on_event,
                )?;
                continue;
            }
        };
        let trimmed = line.trim_start_matches('\u{feff}');
        let bom_bytes = line.len() - trimmed.len();
        if trimmed
            .bytes()
            .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            continue;
        }
        let records = match serde_json::from_str::<Value>(trimmed) {
            Ok(_) => values(trimmed, frame.span.start + bom_bytes as u64),
            Err(error) => {
                let recovery = options
                    .recover_torn_records
                    .then(|| super::super::jsonl::recover_jsonl_suffix(line));
                let discarded = recovery.as_ref().map_or(line.len(), |r| r.discarded_bytes);
                let recovered = recovery.as_ref().is_some_and(|r| !r.records.is_empty());
                let kind = if recovery.as_ref().is_some_and(|recovery| recovery.limited) {
                    TranscriptGapKind::RecoveryLimit
                } else if !frame.terminated && error.is_eof() {
                    TranscriptGapKind::TruncatedTail
                } else {
                    TranscriptGapKind::MalformedJson
                };
                gap(
                    &mut outcome,
                    TranscriptSpan {
                        start: frame.span.start,
                        end: if recovered {
                            frame.span.start + discarded as u64
                        } else {
                            frame.span.end
                        },
                    },
                    frame.line,
                    kind,
                    error.to_string(),
                    on_event,
                )?;
                if recovered {
                    values(&line[discarded..], frame.span.start + discarded as u64)
                } else {
                    continue;
                }
            }
        };
        for (value, span) in records {
            if !value.is_object() {
                gap(
                    &mut outcome,
                    span,
                    frame.line,
                    TranscriptGapKind::NonObjectRecord,
                    "transcript record must be a JSON object".into(),
                    on_event,
                )?;
                continue;
            }
            if let Some(validate) = validator.as_mut()
                && let Err(rejection) = validate(source, &value)
            {
                let (kind, detail) = rejection.into_gap();
                gap(&mut outcome, span, frame.line, kind, detail, on_event)?;
                continue;
            }
            if outcome.records_emitted >= options.limits.max_records {
                gap(
                    &mut outcome,
                    span,
                    frame.line,
                    TranscriptGapKind::RecordLimit,
                    "record delivery count limit reached".into(),
                    on_event,
                )?;
                break 'source;
            }
            if !unchanged(check, &mut outcome, span, frame.line, on_event)? {
                break 'source;
            }
            on_event(TranscriptEvent::Record(ImportedJsonRecord {
                id: TranscriptRecordId {
                    source: source.identity.clone(),
                    decoder_version: TRANSCRIPT_DECODER_VERSION,
                    span,
                },
                ordinal: outcome.records_emitted,
                line: frame.line,
                workspace: source.workspace.clone(),
                authority: ImportAuthority::ObserveOnly,
                value,
            }))?;
            outcome.records_emitted += 1;
            if !unchanged(check, &mut outcome, span, frame.line, on_event)? {
                break 'source;
            }
            if stop() {
                // An internal normalizer has emitted its own limit gap. Keep
                // the exact framing position and perform the final revision
                // check without reading or draining the rest of this source.
                outcome.status = TranscriptStatus::Limited;
                break 'source;
            }
        }
    }
    outcome.bytes_consumed = framer.offset;
    outcome.reached_eof = framer.eof;
    if outcome.status != TranscriptStatus::Changed {
        // Includes empty/filtered sources and the final record callback.
        unchanged(check, &mut outcome, last_span, last_line, on_event)?;
    }
    if outcome.status != TranscriptStatus::Changed
        && framer.eof
        && page.is_some_and(|page| pending_end.unwrap_or(framer.offset) != page.snapshot_length)
    {
        gap(
            &mut outcome,
            TranscriptSpan {
                start: framer.offset,
                end: framer.offset,
            },
            framer.lines.saturating_add(1),
            TranscriptGapKind::SourceChanged,
            "transcript ended before its saved snapshot length".into(),
            on_event,
        )?;
    }
    if paused && outcome.status != TranscriptStatus::Changed {
        // A page boundary is unfinished coverage, without discarding input.
        // Prior gaps remain counted and prevent a later Complete outcome.
        outcome.status = TranscriptStatus::Limited;
    }
    let position = Position {
        offset: framer.offset,
        lines: framer.lines,
        records: outcome.records_emitted,
        gaps: outcome.gaps,
    };
    paused &= outcome.status != TranscriptStatus::Changed;
    on_event(TranscriptEvent::End(outcome.clone()))?;
    Ok((outcome, position, paused))
}
