//! Poll append-only JSONL journals with stable generation identities.
//!
//! Accepted newline-terminated prefixes are protected by BLAKE3. Each poll
//! verifies its saved prefix and delivered prefix before issuing a cursor.
//! Validation reads prefix bytes in linear time without reparsing accepted JSON.

use super::read::{self, PageRead, Position};
use super::{
    ImportAuthority, TRANSCRIPT_DECODER_VERSION, TranscriptEvent, TranscriptGapKind,
    TranscriptIdentity, TranscriptLimits, TranscriptOptions, TranscriptOutcome, TranscriptSource,
    TranscriptSpan, TranscriptStatus,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const JOURNAL_CURSOR_VERSION: u32 = 1;

/// One caller-owned append generation. Select a new generation after rotation
/// or a rewrite of accepted bytes, even when display names are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JournalIdentity {
    pub source_id: String,
    pub principal_id: String,
    pub generation: String,
    pub provider: String,
    pub provider_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSource {
    pub identity: JournalIdentity,
    pub workspace: Option<PathBuf>,
}

impl JournalSource {
    pub(super) fn framing_source(&self) -> TranscriptSource {
        // Private to framing and native projection. Public journal keys never
        // present a generation as an immutable TranscriptIdentity snapshot.
        TranscriptSource {
            identity: TranscriptIdentity {
                source_id: self.identity.source_id.clone(),
                principal_id: self.identity.principal_id.clone(),
                revision: self.identity.generation.clone(),
                provider: self.identity.provider.clone(),
                provider_version: self.identity.provider_version.clone(),
            },
            workspace: self.workspace.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalOptions {
    /// Source byte, line and record bounds remain cumulative across polls.
    pub limits: TranscriptLimits,
    /// Positive count of physical lines to finish before yielding a poll.
    pub lines_per_poll: u64,
    pub recover_torn_records: bool,
}

impl Default for JournalOptions {
    fn default() -> Self {
        Self {
            limits: TranscriptLimits::default(),
            lines_per_poll: 1024,
            recover_torn_records: true,
        }
    }
}

impl JournalOptions {
    fn framing(self) -> TranscriptOptions {
        TranscriptOptions {
            limits: self.limits,
            allow_unterminated_final_record: false,
            recover_torn_records: self.recover_torn_records,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JournalRecordId {
    pub source: JournalIdentity,
    pub decoder_version: u32,
    pub span: TranscriptSpan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub id: JournalRecordId,
    pub ordinal: u64,
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    pub value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalGap {
    pub source: JournalIdentity,
    pub span: TranscriptSpan,
    pub line: u64,
    pub kind: TranscriptGapKind,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JournalStatus {
    /// All committed lines in the observed extent have been framed. The
    /// producer can append and a final unterminated line can be pending.
    CaughtUp,
    Partial,
    Limited,
    Unavailable,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalOutcome {
    pub source: JournalSource,
    pub status: JournalStatus,
    pub observed_length: u64,
    /// Framing position, excluding a pending tail. A failed limit can include
    /// its proof byte; only a returned cursor commits a safe boundary.
    pub bytes_consumed: u64,
    pub records_emitted: u64,
    pub gaps: u64,
    /// Relative to observed_length, never a promise the producer has ended.
    pub caught_up: bool,
    /// Pending tail size, when the entire observed extent has been examined.
    pub pending_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum JournalEvent {
    Record(JournalRecord),
    Gap(JournalGap),
    /// End of a poll, not completion of a live journal.
    PollEnd(JournalOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileIdentity {
    path: PathBuf,
    platform: String,
    #[cfg(unix)]
    object: (u64, u64),
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn from_metadata(path: &Path, metadata: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(not(unix))]
        let created = Some(metadata.created()?);
        #[cfg(unix)]
        let created = metadata.created().ok();
        Ok(Self {
            path: std::path::absolute(path)?,
            platform: std::env::consts::OS.to_owned(),
            #[cfg(unix)]
            object: (metadata.dev(), metadata.ino()),
            created,
        })
    }
}

/// Persist with accepted events and the outcome. Private fields bind identity,
/// workspace, options, decoder, committed prefix and cumulative counts. File
/// cursors also bind the selected native object and path. Cursors are trusted
/// caller-owned state, never transcript-supplied authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalCursor {
    cursor_version: u32,
    decoder_version: u32,
    source: JournalSource,
    options: JournalOptions,
    position: Position,
    prefix_hash: [u8; 32],
    file: Option<FileIdentity>,
}

impl JournalCursor {
    #[must_use]
    pub const fn byte_offset(&self) -> u64 {
        self.position.offset
    }
    #[must_use]
    pub const fn lines_consumed(&self) -> u64 {
        self.position.lines
    }
    #[must_use]
    pub const fn records_emitted(&self) -> u64 {
        self.position.records
    }
    #[must_use]
    pub const fn gaps(&self) -> u64 {
        self.position.gaps
    }
}

#[derive(Debug, Clone)]
pub struct JournalPoll {
    pub outcome: JournalOutcome,
    /// Also present at EOF, for an empty journal, and before a pending tail.
    /// Hard limits, source failures and source changes withhold it.
    pub continuation: Option<JournalCursor>,
}

fn validate(source: &JournalSource, options: JournalOptions) -> Result<()> {
    source.framing_source().validate()?;
    if options.lines_per_poll == 0 {
        bail!("journal poll must accept at least one physical line");
    }
    if options.limits.max_sources == 0 {
        bail!("journal selection exceeds the source count limit");
    }
    Ok(())
}

fn position(
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    length: u64,
    file: Option<&FileIdentity>,
) -> Result<Position> {
    let Some(cursor) = cursor else {
        return Ok(Position::default());
    };
    if cursor.cursor_version != JOURNAL_CURSOR_VERSION
        || cursor.decoder_version != TRANSCRIPT_DECODER_VERSION
    {
        bail!("unsupported journal continuation version");
    }
    if cursor.source != *source || cursor.options != options || cursor.file.as_ref() != file {
        bail!("journal continuation source, generation, options or selected file changed");
    }
    let p = cursor.position;
    if p.offset > length
        || p.offset > options.limits.max_source_bytes
        || p.lines > options.limits.max_lines
        || p.records > options.limits.max_records
        || p.lines > p.offset
        || p.records > p.offset / 2
        || p.gaps > p.lines
        || (p.offset > 0 && p.lines == 0)
    {
        bail!("journal was truncated or its continuation position is invalid");
    }
    Ok(p)
}

fn hash_prefix<R: Read + Seek>(reader: &mut R, length: u64) -> io::Result<blake3::Hasher> {
    reader.seek(SeekFrom::Start(0))?;
    let mut remaining = length;
    let mut bytes = [0_u8; 64 * 1024];
    let mut hash = blake3::Hasher::new();
    while remaining > 0 {
        let take = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let count = reader.read(&mut bytes[..take])?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "journal prefix disappeared",
            ));
        }
        hash.update(&bytes[..count]);
        remaining -= count as u64;
    }
    Ok(hash)
}

fn changed(
    raw: &mut TranscriptOutcome,
    line: u64,
    detail: String,
    source: &JournalSource,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<()> {
    raw.status = TranscriptStatus::Changed;
    raw.gaps += 1;
    emit(JournalEvent::Gap(JournalGap {
        source: source.identity.clone(),
        span: TranscriptSpan {
            start: raw.bytes_consumed,
            end: raw.bytes_consumed,
        },
        line,
        kind: TranscriptGapKind::SourceChanged,
        detail,
    }))
}

fn convert_outcome(raw: &TranscriptOutcome, source: &JournalSource, length: u64) -> JournalOutcome {
    JournalOutcome {
        source: source.clone(),
        status: match raw.status {
            TranscriptStatus::Complete if raw.reached_eof => JournalStatus::CaughtUp,
            TranscriptStatus::Complete | TranscriptStatus::Limited => JournalStatus::Limited,
            TranscriptStatus::Partial => JournalStatus::Partial,
            TranscriptStatus::Unavailable => JournalStatus::Unavailable,
            TranscriptStatus::Changed => JournalStatus::Changed,
        },
        observed_length: length,
        bytes_consumed: raw.bytes_consumed,
        records_emitted: raw.records_emitted,
        gaps: raw.gaps,
        caught_up: raw.reached_eof && raw.status != TranscriptStatus::Changed,
        pending_bytes: (raw.reached_eof && raw.status != TranscriptStatus::Changed)
            .then(|| length.saturating_sub(raw.bytes_consumed)),
    }
}

fn verify_prefix<R: Read + Seek>(
    reader: &mut R,
    observed_length: u64,
    committed_length: u64,
    prefix_hash: &[u8; 32],
    check: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    check()?;
    if reader.seek(SeekFrom::End(0))? < observed_length {
        return Err(io::Error::other("journal shrank during polling"));
    }
    if hash_prefix(reader, committed_length)?.finalize().as_bytes() != prefix_hash {
        return Err(io::Error::other("journal prefix changed during delivery"));
    }
    check()
}

#[allow(clippy::too_many_arguments)]
fn poll<R: Read + Seek>(
    reader: &mut R,
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    length: u64,
    file: Option<FileIdentity>,
    check: &mut dyn FnMut() -> io::Result<()>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<JournalPoll> {
    let position = position(source, options, cursor, length, file.as_ref())?;
    if position.offset > 0 {
        reader.seek(SeekFrom::Start(position.offset - 1))?;
        let mut newline = [0];
        // A custom reader can keep returning Interrupted. As in framing,
        // report the source error instead of retrying it without a bound.
        if reader.read(&mut newline)? != 1 || newline != [b'\n'] {
            bail!("journal continuation is not at a committed newline");
        }
    }
    let mut hash = hash_prefix(reader, position.offset)?;
    if cursor.is_some_and(|cursor| *hash.finalize().as_bytes() != cursor.prefix_hash) {
        bail!("accepted journal prefix changed; start a new generation");
    }
    check().context("journal source changed before polling")?;
    reader.seek(SeekFrom::Start(position.offset))?;
    let framing = source.framing_source();
    let mut committed_length = position.offset;
    let result = read::decode_journal(
        (&mut *reader).take(length - position.offset),
        &framing,
        options.framing(),
        PageRead {
            position,
            lines_per_page: options.lines_per_poll,
            snapshot_length: length,
        },
        check,
        stop,
        &mut |bytes| {
            hash.update(bytes);
            committed_length += bytes.len() as u64;
        },
        &mut |event| {
            match event {
                TranscriptEvent::Record(record) => emit(JournalEvent::Record(JournalRecord {
                    id: JournalRecordId {
                        source: source.identity.clone(),
                        decoder_version: record.id.decoder_version,
                        span: record.id.span,
                    },
                    ordinal: record.ordinal,
                    line: record.line,
                    workspace: source.workspace.clone(),
                    authority: ImportAuthority::ObserveOnly,
                    value: record.value,
                }))?,
                TranscriptEvent::Gap(gap) => emit(JournalEvent::Gap(JournalGap {
                    source: source.identity.clone(),
                    span: gap.span,
                    line: gap.line,
                    kind: gap.kind,
                    detail: gap.detail,
                }))?,
                TranscriptEvent::End(_) => {}
            }
            Ok(())
        },
    )?;
    let (mut raw, position, paused) = result;
    let mut resume = paused
        || (raw.reached_eof
            && matches!(
                raw.status,
                TranscriptStatus::Complete | TranscriptStatus::Partial
            ));
    let prefix_hash = *hash.finalize().as_bytes();
    // Both native and framing limits can follow accepted events. Verify their
    // receipt even without a cursor, using only bytes covered by the hash: a
    // byte-limit proof can advance the decoder into an uncommitted line.
    // Actual read failures retain their explicit outcome without retrying I/O.
    let mut verify_terminal = (resume || raw.status == TranscriptStatus::Limited)
        && !matches!(
            raw.status,
            TranscriptStatus::Changed | TranscriptStatus::Unavailable
        );
    if verify_terminal {
        let final_check = verify_prefix(reader, length, committed_length, &prefix_hash, check);
        if let Err(error) = final_check {
            changed(
                &mut raw,
                position.lines.saturating_add(1),
                error.to_string(),
                source,
                emit,
            )?;
            resume = false;
            verify_terminal = false;
        }
    }
    let outcome = convert_outcome(&raw, source, length);
    emit(JournalEvent::PollEnd(outcome.clone()))?;
    if verify_terminal {
        // PollEnd is also a consumer callback. A cursor or limited receipt
        // is only usable after this function returns, so an edit made there
        // must not certify stale bytes. Append-only growth still passes.
        verify_prefix(reader, length, committed_length, &prefix_hash, check)
            .context("journal source changed during the poll-end callback")?;
    }
    let continuation = resume.then(|| JournalCursor {
        cursor_version: JOURNAL_CURSOR_VERSION,
        decoder_version: TRANSCRIPT_DECODER_VERSION,
        source: source.clone(),
        options,
        position,
        prefix_hash,
        file,
    });
    Ok(JournalPoll {
        outcome,
        continuation,
    })
}

/// Poll one seekable append generation. Only complete newline-terminated records
/// in the captured extent are parsed. A partial UTF-8/JSON tail stays pending,
/// without a gap, until a later poll observes its newline. Pending bytes are
/// reread, not retained in the cursor. Blank and damaged completed lines advance.
///
/// Prefix validation is O(total accepted bytes), with bounded scratch memory;
/// parsing is O(new input). Rewrites/truncation between polls reject the cursor
/// before delivery. Observed changes during delivery yield Changed and no cursor.
/// Append-only growth beyond this poll's captured extent is left for the next poll.
///
/// Callback errors stop immediately and return no outcome/cursor. A prefix
/// mutation in the PollEnd callback also returns an error without a cursor.
/// Persist the cursor together with accepted events and outcome only after the
/// poll returns successfully. This frames inert objects;
/// it does not certify provider-specific normalization.
pub fn poll_jsonl_journal<R: Read + Seek>(
    reader: &mut R,
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<JournalPoll> {
    poll_jsonl_journal_controlled(reader, source, options, cursor, &mut || false, emit)
}

/// A native projector can stop after reporting a hard limit without draining
/// the source. The limited receipt still verifies the delivered prefix.
pub(super) fn poll_jsonl_journal_controlled<R: Read + Seek>(
    reader: &mut R,
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<JournalPoll> {
    validate(source, options)?;
    let length = reader.seek(SeekFrom::End(0))?;
    poll(
        reader,
        source,
        options,
        cursor,
        length,
        None,
        &mut || Ok(()),
        stop,
        emit,
    )
}

fn open(path: &Path) -> io::Result<(File, u64, FileIdentity)> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other("selected journal is not a regular file"));
    }
    let identity = FileIdentity::from_metadata(path, &metadata)?;
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || FileIdentity::from_metadata(path, &opened)? != identity {
        return Err(io::Error::other(
            "selected journal was replaced while opening",
        ));
    }
    Ok((file, opened.len(), identity))
}

/// Poll one exact regular file without discovering neighbors. Cursors bind the
/// native object and absolute selected path; replacement invalidates a cursor
/// even when copied bytes match. Concurrent appends are permitted, but accepted
/// and delivered prefixes are verified before a cursor can be committed.
///
/// Missing initial files yield Unavailable. A missing/replaced file with a
/// cursor is an error requiring a fresh caller-selected generation.
pub fn poll_jsonl_file_journal(
    path: &Path,
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<JournalPoll> {
    poll_jsonl_file_journal_controlled(path, source, options, cursor, &mut || false, emit)
}

pub(super) fn poll_jsonl_file_journal_controlled(
    path: &Path,
    source: &JournalSource,
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(JournalEvent) -> Result<()>,
) -> Result<JournalPoll> {
    validate(source, options)?;
    let (file, length, identity) = match open(path) {
        Ok(opened) => opened,
        Err(error) => {
            if cursor.is_some() {
                return Err(error).context("journal continuation source unavailable");
            }
            let raw = read::unavailable(&source.framing_source(), &error, &mut |event| {
                if let TranscriptEvent::Gap(gap) = event {
                    emit(JournalEvent::Gap(JournalGap {
                        source: source.identity.clone(),
                        span: gap.span,
                        line: gap.line,
                        kind: gap.kind,
                        detail: gap.detail,
                    }))?;
                }
                Ok(())
            })?;
            let outcome = convert_outcome(&raw, source, 0);
            emit(JournalEvent::PollEnd(outcome.clone()))?;
            return Ok(JournalPoll {
                outcome,
                continuation: None,
            });
        }
    };
    let mut check = || {
        for metadata in [file.metadata()?, fs::metadata(&identity.path)?] {
            if !metadata.is_file()
                || metadata.len() < length
                || FileIdentity::from_metadata(&identity.path, &metadata)? != identity
            {
                return Err(io::Error::other(
                    "journal source replaced or truncated during polling",
                ));
            }
        }
        Ok(())
    };
    poll(
        &mut &file,
        source,
        options,
        cursor,
        length,
        Some(identity.clone()),
        &mut check,
        stop,
        emit,
    )
}
