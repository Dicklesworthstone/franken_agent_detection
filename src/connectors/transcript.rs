//! Loss-aware JSONL import from caller-selected snapshots.
//!
//! This is the framing/provenance layer, not a replacement for provider-specific
//! [`super::Connector`] projection. It never discovers a home directory, follows
//! a transcript path, executes tool text, or starts an index. JSON objects stay
//! inert observations. A caller can supply a schema validator; otherwise
//! `Complete` means complete JSON-object framing, not complete provider history.
//! For native Claude message projection with normalization-aware coverage, use
//! [`normalized`]. Its replay keys retain these exact source record spans.
//!
//! Record keys include the caller's source, principal, immutable revision and
//! provider version plus the exact JSON byte span. They do not use display names,
//! timestamps or message text as identity. The caller must bind `revision` to its
//! immutable input and persist records and completion transactionally. A partial
//! scan can be replayed with the same keys without inventing new identities.

pub mod normalized;
mod read;
mod resume;

pub use resume::{
    TRANSCRIPT_CURSOR_VERSION, TranscriptCursor, TranscriptPage, TranscriptPageOptions,
    stream_jsonl_file_page, stream_jsonl_page,
};

use std::fs::{self, File};
use std::io::Read;
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::source_read::SourceRevision;

/// Version of this framing and record-key contract, independent of the crate.
pub const TRANSCRIPT_DECODER_VERSION: u32 = 1;

/// Caller-owned identity. Values in the transcript cannot override these fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TranscriptIdentity {
    pub source_id: String,
    pub principal_id: String,
    /// An immutable snapshot/version identifier supplied by the caller.
    pub revision: String,
    pub provider: String,
    /// Native schema version, or an explicit caller label such as `unknown`.
    /// Admission of this version is the schema validator's responsibility.
    pub provider_version: String,
}

/// Import identity and explicit attribution, independent of local file names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSource {
    pub identity: TranscriptIdentity,
    pub workspace: Option<PathBuf>,
}

impl TranscriptSource {
    fn validate(&self) -> Result<()> {
        let fields = [
            &self.identity.source_id,
            &self.identity.principal_id,
            &self.identity.revision,
            &self.identity.provider,
            &self.identity.provider_version,
        ];
        if fields.iter().any(|field| field.trim().is_empty()) {
            bail!("transcript identity fields must be nonblank");
        }
        let size = fields
            .iter()
            .fold(0_usize, |size, field| size.saturating_add(field.len()));
        let size = size.saturating_add(
            self.workspace
                .as_ref()
                .map_or(0, |path| path.as_os_str().len()),
        );
        if size > 64 * 1024 {
            bail!("transcript identity and workspace exceed 64 KiB");
        }
        Ok(())
    }
}

/// Half-open raw byte range. JSON record ranges exclude whitespace/terminators;
/// gap ranges include the bytes which could not be admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TranscriptSpan {
    pub start: u64,
    pub end: u64,
}

/// Stable replay key for one source record. Distinct copies/principals stay
/// distinct even if their display names and contents coincide.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TranscriptRecordId {
    pub source: TranscriptIdentity,
    pub decoder_version: u32,
    pub span: TranscriptSpan,
}

/// Imported tool calls and text confer no authority to perform their contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportAuthority {
    ObserveOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedJsonRecord {
    pub id: TranscriptRecordId,
    /// Zero-based delivery order within this source, not a timestamp sort.
    pub ordinal: u64,
    /// One-based physical source line, including blank and damaged lines.
    pub line: u64,
    pub workspace: Option<PathBuf>,
    pub authority: ImportAuthority,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptGapKind {
    InvalidUtf8,
    MalformedJson,
    RecoveryLimit,
    TruncatedTail,
    NonObjectRecord,
    UnknownRecord,
    UnsupportedVersion,
    InvalidRecord,
    SourceByteLimit,
    RecordByteLimit,
    LineLimit,
    RecordLimit,
    ReadError,
    SourceChanged,
}

/// Schema-specific refusal. The validator sees inert JSON, not executable tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptRejection {
    UnknownRecord(String),
    UnsupportedVersion(String),
    InvalidRecord(String),
}

impl TranscriptRejection {
    fn into_gap(self) -> (TranscriptGapKind, String) {
        match self {
            Self::UnknownRecord(detail) => (TranscriptGapKind::UnknownRecord, detail),
            Self::UnsupportedVersion(detail) => (TranscriptGapKind::UnsupportedVersion, detail),
            Self::InvalidRecord(detail) => (TranscriptGapKind::InvalidRecord, detail),
        }
    }
}

/// Stateful validation can reject future schema versions or unknown envelopes
/// without losing subsequent independently readable records.
pub type TranscriptValidator<'a> =
    dyn FnMut(&TranscriptSource, &Value) -> std::result::Result<(), TranscriptRejection> + 'a;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptGap {
    pub source: TranscriptIdentity,
    pub span: TranscriptSpan,
    pub line: u64,
    pub kind: TranscriptGapKind,
    /// Bounded to 512 UTF-8 bytes. Raw rejected input is not copied here.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStatus {
    Complete,
    Partial,
    Limited,
    Unavailable,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptOutcome {
    pub source: TranscriptSource,
    pub status: TranscriptStatus,
    /// Bytes consumed by framing, including terminators and an overflow probe.
    /// A buffered reader may have read ahead by at most 8 KiB.
    pub bytes_consumed: u64,
    pub records_emitted: u64,
    pub gaps: u64,
    /// True only after observing EOF, not merely after reaching a byte budget.
    pub reached_eof: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum TranscriptEvent {
    Record(ImportedJsonRecord),
    Gap(TranscriptGap),
    /// The only completion/coverage outcome. Consumer errors suppress this event.
    End(TranscriptOutcome),
}

/// Read bounds apply before allocation/parsing, including corrupt input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptLimits {
    pub max_source_bytes: u64,
    /// Includes a physical record's LF or CRLF terminator.
    pub max_record_bytes: u64,
    /// Includes blank, rejected and damaged physical lines.
    pub max_lines: u64,
    pub max_records: u64,
    pub max_sources: usize,
}

impl Default for TranscriptLimits {
    fn default() -> Self {
        Self {
            max_source_bytes: 100 * 1024 * 1024,
            max_record_bytes: 8 * 1024 * 1024,
            max_lines: 1_000_000,
            max_records: 1_000_000,
            max_sources: 64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptOptions {
    pub limits: TranscriptLimits,
    /// Conservative by default: an unterminated final line is an explicit gap.
    /// Enable only when the producer commits complete final JSON without LF.
    pub allow_unterminated_final_record: bool,
    /// Uses the shared bounded known-envelope suffix recovery. Every discarded
    /// prefix still produces a gap, so recovery can never certify completeness.
    pub recover_torn_records: bool,
}

impl Default for TranscriptOptions {
    fn default() -> Self {
        Self {
            limits: TranscriptLimits::default(),
            allow_unterminated_final_record: false,
            recover_torn_records: true,
        }
    }
}

/// Decode a caller-provided stream without filesystem discovery or indexing.
///
/// Reader errors and rejected input yield gaps and an explicit final outcome.
/// Errors returned by the consumer stop immediately and are returned unchanged;
/// no successful completion is emitted. Reads consume at most the byte budget
/// plus one overflow probe. Keys and spans are independent of reader chunking.
pub fn stream_jsonl<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptOutcome> {
    stream_jsonl_controlled(reader, source, options, validator, &mut || false, on_event)
}

fn stream_jsonl_controlled<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
    stop: &mut dyn FnMut() -> bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptOutcome> {
    source.validate()?;
    read::decode(
        reader,
        source,
        options,
        validator,
        &mut || Ok(()),
        stop,
        on_event,
    )
}

/// Collecting reads preserve the same explicit partial-coverage result as
/// streaming. Consumers must inspect `outcome.status` before committing a source.
#[derive(Debug, Clone)]
pub struct CollectedTranscript {
    pub records: Vec<ImportedJsonRecord>,
    pub gaps: Vec<TranscriptGap>,
    pub outcome: TranscriptOutcome,
}

pub fn collect_jsonl<R: Read>(
    reader: R,
    source: &TranscriptSource,
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
) -> Result<CollectedTranscript> {
    let mut records = Vec::new();
    let mut gaps = Vec::new();
    let outcome = stream_jsonl(reader, source, options, validator, &mut |event| {
        match event {
            TranscriptEvent::Record(record) => records.push(record),
            TranscriptEvent::Gap(gap) => gaps.push(gap),
            TranscriptEvent::End(_) => {}
        }
        Ok(())
    })?;
    Ok(CollectedTranscript {
        records,
        gaps,
        outcome,
    })
}

/// An exact local file selected by the caller. Relative paths remain relative
/// to the process, and files named in imported JSON are never followed.
#[derive(Debug, Clone)]
pub struct SelectedTranscriptFile {
    pub path: PathBuf,
    pub source: TranscriptSource,
}

/// Read only explicitly selected files, continuing healthy siblings after a
/// source failure.
///
/// Empty selections do nothing; directories are refused.
/// Duplicate identities are rejected before opening any file.
///
/// The opened file and its path are checked around record delivery and before
/// the final outcome. Replacement, removal or mutation produces
/// `Changed`, never `Complete`. These are filesystem observations, not content
/// hashes: the caller still owns the immutable revision/byte binding.
pub fn stream_jsonl_files(
    selections: &[SelectedTranscriptFile],
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<Vec<TranscriptOutcome>> {
    stream_jsonl_files_controlled(selections, options, validator, &mut || false, on_event)
}

fn stream_jsonl_files_controlled(
    selections: &[SelectedTranscriptFile],
    options: TranscriptOptions,
    mut validator: Option<&mut TranscriptValidator<'_>>,
    stop: &mut dyn FnMut() -> bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<Vec<TranscriptOutcome>> {
    if selections.len() > options.limits.max_sources {
        bail!("transcript selection exceeds the source count limit");
    }
    let mut identities = std::collections::HashSet::new();
    for selection in selections {
        selection.source.validate()?;
        if !identities.insert(&selection.source.identity) {
            bail!("duplicate transcript source identity in selection");
        }
    }
    let mut outcomes = Vec::with_capacity(selections.len());
    for selection in selections {
        let opened = fs::metadata(&selection.path).and_then(|metadata| {
            if !metadata.is_file() {
                return Err(std::io::Error::other(
                    "selected transcript is not a regular file",
                ));
            }
            let length = metadata.len();
            let revision = SourceRevision::from_metadata(&metadata)?;
            let mut options = File::options();
            options.read(true);
            // A regular file can be replaced by a FIFO between metadata and
            // open. Nonblocking admission prevents that race from hanging the
            // importer; the opened handle must still be a regular file.
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
            }
            let file = options.open(&selection.path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(std::io::Error::other(
                    "selected transcript is not a regular file",
                ));
            }
            Ok((file, length, revision))
        });
        let (file, length, revision) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                outcomes.push(read::unavailable(&selection.source, &error, on_event)?);
                continue;
            }
        };
        let mut check = || {
            for metadata in [file.metadata()?, fs::metadata(&selection.path)?] {
                if !metadata.is_file()
                    || metadata.len() != length
                    || SourceRevision::from_metadata(&metadata)? != revision
                {
                    return Err(std::io::Error::other(
                        "transcript source changed; retry required",
                    ));
                }
            }
            Ok(())
        };
        let outcome = if let Some(ref mut validate) = validator {
            read::decode(
                &file,
                &selection.source,
                options,
                Some(&mut **validate),
                &mut check,
                stop,
                on_event,
            )?
        } else {
            read::decode(
                &file,
                &selection.source,
                options,
                None,
                &mut check,
                stop,
                on_event,
            )?
        };
        outcomes.push(outcome);
    }
    Ok(outcomes)
}
