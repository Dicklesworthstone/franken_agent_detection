//! Pagination over one caller-owned immutable snapshot.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::read::{self, PageRead, Position};
use super::{
    SelectedTranscriptFile, SourceRevision, TRANSCRIPT_DECODER_VERSION, TranscriptEvent,
    TranscriptOptions, TranscriptOutcome, TranscriptSource,
};

/// Version of the serialized continuation representation.
pub const TRANSCRIPT_CURSOR_VERSION: u32 = 1;

/// Framing bounds for a whole snapshot and a separate physical-line page budget.
///
/// All fields must match when continuing a snapshot. Source byte, line and
/// emitted-record limits in `transcript` remain cumulative across pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptPageOptions {
    pub transcript: TranscriptOptions,
    /// Positive number of physical lines to finish before yielding a page.
    /// Blank and damaged lines count. A recovered line is delivered in full,
    /// including all of its records and gaps, before a continuation is issued.
    pub lines_per_page: u64,
}

impl Default for TranscriptPageOptions {
    fn default() -> Self {
        Self {
            transcript: TranscriptOptions::default(),
            lines_per_page: 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileVersion {
    path: PathBuf,
    platform: String,
    revision: SourceRevision,
}

/// A continuation at an accepted physical-line boundary of an immutable source.
///
/// Persist this value together with the accepted records and outcome after a
/// successful page call. Replaying a saved cursor reproduces the same record
/// keys. Keep cursors in caller-owned storage. Transcript contents cannot supply
/// or modify them. The private fields bind the source, workspace, decoder,
/// options, input length and cumulative position. File cursors also bind the
/// selected path and its observed filesystem revision.
///
/// A generic reader's revision-to-bytes binding remains the caller's
/// responsibility. Its length and boundary are checked without rereading the
/// accepted prefix. File continuations additionally check native metadata.
/// Cursors describe immutable snapshots and cannot continue a growing journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptCursor {
    cursor_version: u32,
    decoder_version: u32,
    source: TranscriptSource,
    options: TranscriptPageOptions,
    snapshot_length: u64,
    position: Position,
    file: Option<FileVersion>,
}

impl TranscriptCursor {
    /// Absolute byte offset at which the next page begins.
    #[must_use]
    pub const fn byte_offset(&self) -> u64 {
        self.position.offset
    }

    /// Number of complete physical lines already accepted.
    #[must_use]
    pub const fn lines_consumed(&self) -> u64 {
        self.position.lines
    }

    /// Cumulative number of records accepted before the next page.
    #[must_use]
    pub const fn records_emitted(&self) -> u64 {
        self.position.records
    }

    /// Cumulative number of gaps accepted before the next page.
    #[must_use]
    pub const fn gaps(&self) -> u64 {
        self.position.gaps
    }

    /// Length of the immutable snapshot to which this continuation belongs.
    #[must_use]
    pub const fn snapshot_length(&self) -> u64 {
        self.snapshot_length
    }
}

/// Accepted page outcome and, when a clean page boundary was reached, its cursor.
///
/// The outcome's byte, record and gap counts cover the prefix across all accepted
/// pages. A nonfinal page has `Limited` status with `reached_eof = false`, without
/// adding a loss gap for the page boundary. Only the final page can report
/// `Complete`. Gaps from earlier pages keep that final outcome `Partial`.
///
/// A missing continuation can also mean a hard read limit, source failure or
/// changed source. Always inspect the outcome before committing full coverage.
#[derive(Debug, Clone)]
pub struct TranscriptPage {
    pub outcome: TranscriptOutcome,
    pub continuation: Option<TranscriptCursor>,
}

fn validate_request(source: &TranscriptSource, options: TranscriptPageOptions) -> Result<()> {
    source.validate()?;
    if options.lines_per_page == 0 {
        bail!("transcript page must accept at least one physical line");
    }
    Ok(())
}

fn resume_position(
    source: &TranscriptSource,
    options: TranscriptPageOptions,
    cursor: Option<&TranscriptCursor>,
    snapshot_length: u64,
    file: Option<&FileVersion>,
) -> Result<Position> {
    let Some(cursor) = cursor else {
        return Ok(Position::default());
    };
    if cursor.cursor_version != TRANSCRIPT_CURSOR_VERSION
        || cursor.decoder_version != TRANSCRIPT_DECODER_VERSION
    {
        bail!("unsupported transcript continuation version");
    }
    if cursor.source != *source || cursor.options != options {
        bail!("transcript continuation source, workspace or options changed");
    }
    if cursor.snapshot_length != snapshot_length || cursor.file.as_ref() != file {
        bail!("transcript continuation snapshot changed; restart the import");
    }
    let position = cursor.position;
    let limits = options.transcript.limits;
    if position.offset == 0
        || position.offset >= snapshot_length
        || position.offset > limits.max_source_bytes
        || position.lines == 0
        || position.lines > position.offset
        || position.lines > limits.max_lines
        || position.records > limits.max_records
        || position.records > position.offset / 2
        || position.gaps > position.lines
    {
        bail!("invalid transcript continuation position");
    }
    Ok(position)
}

fn seek_boundary<R: Read + Seek>(reader: &mut R, position: Position) -> Result<()> {
    if position.offset > 0 {
        reader.seek(SeekFrom::Start(position.offset - 1))?;
        let mut boundary = [0];
        reader.read_exact(&mut boundary)?;
        if boundary != [b'\n'] {
            bail!("transcript continuation is not at a physical-line boundary");
        }
    }
    reader.seek(SeekFrom::Start(position.offset))?;
    Ok(())
}

fn finish_page(
    source: &TranscriptSource,
    options: TranscriptPageOptions,
    snapshot_length: u64,
    file: Option<FileVersion>,
    result: (TranscriptOutcome, Position, bool),
) -> TranscriptPage {
    let (outcome, position, paused) = result;
    let continuation = paused.then(|| TranscriptCursor {
        cursor_version: TRANSCRIPT_CURSOR_VERSION,
        decoder_version: TRANSCRIPT_DECODER_VERSION,
        source: source.clone(),
        options,
        snapshot_length,
        position,
        file,
    });
    TranscriptPage {
        outcome,
        continuation,
    }
}

/// Read the next bounded page from a caller-owned immutable seekable snapshot.
///
/// The first page starts at byte zero regardless of the reader's current
/// position. A continuation seeks to its saved offset, checking only the
/// preceding newline. Record spans, physical line numbers and record ordinals
/// remain absolute and match a single-pass import with the same framing options.
/// The reader may prefetch up to 8 KiB beyond the accepted page.
///
/// Callers must bind `source.identity.revision` to unchanged bytes. This function
/// checks the current length and saved boundary, and does no content hashing or
/// filesystem inspection. Use [`stream_jsonl_file_page`] for selected-file
/// revision checks. These page APIs perform JSON-object framing without a schema
/// validator, so a stateful validator cannot silently restart between pages.
///
/// Invalid continuations fail before any event is emitted. Consumer errors stop
/// immediately, returning no page or usable continuation. Persist a successful
/// page's cursor and accepted events together before requesting the next page.
pub fn stream_jsonl_page<R: Read + Seek>(
    reader: &mut R,
    source: &TranscriptSource,
    options: TranscriptPageOptions,
    cursor: Option<&TranscriptCursor>,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptPage> {
    stream_jsonl_page_controlled(reader, source, options, cursor, &mut || false, on_event)
}

pub(super) fn stream_jsonl_page_controlled<R: Read + Seek>(
    reader: &mut R,
    source: &TranscriptSource,
    options: TranscriptPageOptions,
    cursor: Option<&TranscriptCursor>,
    stop: &mut dyn FnMut() -> bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptPage> {
    validate_request(source, options)?;
    let snapshot_length = reader.seek(SeekFrom::End(0))?;
    let position = resume_position(source, options, cursor, snapshot_length, None)?;
    seek_boundary(reader, position)?;
    let result = read::decode_page(
        reader.take(snapshot_length - position.offset),
        source,
        options.transcript,
        PageRead {
            position,
            lines_per_page: options.lines_per_page,
            snapshot_length,
        },
        &mut || Ok(()),
        stop,
        true,
        on_event,
    )?;
    Ok(finish_page(source, options, snapshot_length, None, result))
}

fn open_file(path: &Path) -> std::io::Result<(File, u64, FileVersion)> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(std::io::Error::other(
            "selected transcript is not a regular file",
        ));
    }
    let length = metadata.len();
    let version = FileVersion {
        path: std::path::absolute(path)?,
        platform: std::env::consts::OS.to_owned(),
        revision: SourceRevision::from_metadata(&metadata)?,
    };
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other(
            "selected transcript is not a regular file",
        ));
    }
    Ok((file, length, version))
}

/// Read one page from an exact selected regular file, retaining its revision.
///
/// Resuming requires the same source, options, selected path, length and native
/// filesystem revision. Replacement or mutation between pages rejects the cursor
/// before delivery. The open handle and path are checked around record delivery
/// and before the outcome, including after consumer callbacks. An observed change
/// during reading yields `Changed` with no continuation.
/// A change during the terminal callback instead returns an error, withholding
/// the page and its cursor without emitting a second terminal event. Persist
/// events and continuations only after this function returns successfully.
///
/// Metadata checks supplement the caller's immutable revision-to-bytes binding.
/// A missing initial selection produces an `Unavailable` outcome. An unavailable
/// selection with a saved cursor is an error and requires restarting the import.
/// No neighboring sources are discovered, and stateful schema validators are
/// outside this framing-only API. Consumers retain the same transactional cursor
/// and cancellation contract as [`stream_jsonl_page`].
pub fn stream_jsonl_file_page(
    selection: &SelectedTranscriptFile,
    options: TranscriptPageOptions,
    cursor: Option<&TranscriptCursor>,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptPage> {
    stream_jsonl_file_page_controlled(selection, options, cursor, &mut || false, true, on_event)
}

pub(super) fn stream_jsonl_file_page_controlled(
    selection: &SelectedTranscriptFile,
    options: TranscriptPageOptions,
    cursor: Option<&TranscriptCursor>,
    stop: &mut dyn FnMut() -> bool,
    verify_terminal_callback: bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptPage> {
    validate_request(&selection.source, options)?;
    if options.transcript.limits.max_sources == 0 {
        bail!("transcript selection exceeds the source count limit");
    }
    let (file, length, version) = match open_file(&selection.path) {
        Ok(opened) => opened,
        Err(error) => {
            if cursor.is_some() {
                return Err(error).context("transcript continuation source is unavailable");
            }
            return Ok(TranscriptPage {
                outcome: read::unavailable(&selection.source, &error, on_event)?,
                continuation: None,
            });
        }
    };
    let position = resume_position(&selection.source, options, cursor, length, Some(&version))?;
    let mut reader = &file;
    seek_boundary(&mut reader, position)?;
    let mut check = || {
        for metadata in [file.metadata()?, fs::metadata(&version.path)?] {
            if !metadata.is_file()
                || metadata.len() != length
                || SourceRevision::from_metadata(&metadata)? != version.revision
            {
                return Err(std::io::Error::other(
                    "transcript source changed; retry required",
                ));
            }
        }
        Ok(())
    };
    let result = read::decode_page(
        reader.take(length - position.offset),
        &selection.source,
        options.transcript,
        PageRead {
            position,
            lines_per_page: options.lines_per_page,
            snapshot_length: length,
        },
        &mut check,
        stop,
        verify_terminal_callback,
        on_event,
    )?;
    Ok(finish_page(
        &selection.source,
        options,
        length,
        Some(version),
        result,
    ))
}
