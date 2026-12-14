//! Checked file admission shared by exact selections and directory discovery.

use std::fmt;
use std::fs::{self, File, Metadata};
use std::io;

use anyhow::{Result, bail};

use super::discovery::DiscoveredTranscriptFile;
use super::{
    CollectedTranscript, SelectedTranscriptFile, SourceRevision, TranscriptEvent, TranscriptGap,
    TranscriptGapKind, TranscriptOptions, TranscriptOutcome, TranscriptSpan, TranscriptStatus,
    TranscriptValidator, read,
};

/// A metadata observation, kept private so a discovered file cannot be rebound
/// to a different revision by changing its public display fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileObservation {
    length: u64,
    revision: SourceRevision,
}

impl FileObservation {
    pub(super) fn capture(metadata: &Metadata) -> io::Result<Self> {
        Ok(Self {
            length: metadata.len(),
            revision: SourceRevision::from_metadata(metadata)?,
        })
    }

    pub(super) const fn length(&self) -> u64 {
        self.length
    }

    pub(super) fn capture_cap(metadata: &cap_std::fs::Metadata) -> io::Result<Self> {
        Ok(Self {
            length: metadata.len(),
            revision: SourceRevision::from_cap_metadata(metadata)?,
        })
    }

    /// File type is checked by the caller. Directory guards use the same
    /// high-resolution identity without pretending a directory is a file.
    pub(super) fn check(&self, metadata: &Metadata) -> io::Result<()> {
        if self.length != metadata.len()
            || self.revision != SourceRevision::from_metadata(metadata)?
        {
            return Err(changed_source());
        }
        Ok(())
    }

    pub(super) fn check_cap(&self, metadata: &cap_std::fs::Metadata) -> io::Result<()> {
        if self.length != metadata.len()
            || self.revision != SourceRevision::from_cap_metadata(metadata)?
        {
            return Err(changed_source());
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ChangedSource;

impl fmt::Display for ChangedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("discovered transcript source changed; discover the snapshot again")
    }
}

impl std::error::Error for ChangedSource {}

pub(super) fn changed_source() -> io::Error {
    io::Error::other(ChangedSource)
}

fn is_changed_source(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<ChangedSource>())
        || matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
        )
}

#[derive(Clone, Copy)]
pub(super) enum FileSelection<'a> {
    Plain(&'a SelectedTranscriptFile),
    Discovered(&'a DiscoveredTranscriptFile),
}

impl<'a> FileSelection<'a> {
    pub(super) fn selection(self) -> &'a SelectedTranscriptFile {
        match self {
            Self::Plain(selection) => selection,
            Self::Discovered(discovered) => discovered.selected_file(),
        }
    }

    fn open(self) -> io::Result<OpenedFile> {
        match self {
            Self::Plain(selection) => {
                let metadata = fs::metadata(&selection.path)?;
                if !metadata.is_file() {
                    return Err(io::Error::other(
                        "selected transcript is not a regular file",
                    ));
                }
                let observation = FileObservation::capture(&metadata)?;
                let mut options = File::options();
                options.read(true);
                // Preserve the exact-file API's path semantics. A raced-in
                // FIFO must not block, and the opened handle is still checked.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
                }
                let file = options.open(&selection.path)?;
                if !file.metadata()?.is_file() {
                    return Err(io::Error::other(
                        "selected transcript is not a regular file",
                    ));
                }
                Ok(OpenedFile {
                    file,
                    observation: Some(observation),
                })
            }
            Self::Discovered(discovered) => Ok(OpenedFile {
                file: discovered.open_checked()?,
                observation: None,
            }),
        }
    }

    fn check(self, opened: &OpenedFile) -> io::Result<()> {
        match self {
            Self::Plain(selection) => {
                let observation = opened
                    .observation
                    .as_ref()
                    .ok_or_else(|| io::Error::other("missing selected file observation"))?;
                for metadata in [opened.file.metadata()?, fs::metadata(&selection.path)?] {
                    if !metadata.is_file() {
                        return Err(changed_source());
                    }
                    observation.check(&metadata)?;
                }
                Ok(())
            }
            Self::Discovered(discovered) => discovered.check(&opened.file),
        }
    }
}

struct OpenedFile {
    file: File,
    observation: Option<FileObservation>,
}

pub(super) fn validate_count(count: usize, options: TranscriptOptions) -> Result<()> {
    if count > options.limits.max_sources {
        bail!("transcript selection exceeds the source count limit");
    }
    Ok(())
}

fn changed_before_read(
    selection: &SelectedTranscriptFile,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<TranscriptOutcome> {
    let outcome = TranscriptOutcome {
        source: selection.source.clone(),
        status: TranscriptStatus::Changed,
        bytes_consumed: 0,
        records_emitted: 0,
        gaps: 1,
        reached_eof: false,
    };
    on_event(TranscriptEvent::Gap(TranscriptGap {
        source: selection.source.identity.clone(),
        span: TranscriptSpan { start: 0, end: 0 },
        line: 1,
        kind: TranscriptGapKind::SourceChanged,
        detail: ChangedSource.to_string(),
    }))?;
    on_event(TranscriptEvent::End(outcome.clone()))?;
    Ok(outcome)
}

pub(super) fn stream_files_controlled(
    selections: &[FileSelection<'_>],
    options: TranscriptOptions,
    mut validator: Option<&mut TranscriptValidator<'_>>,
    stop: &mut dyn FnMut() -> bool,
    verify_terminal_callback: bool,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<Vec<TranscriptOutcome>> {
    validate_count(selections.len(), options)?;
    let mut identities = std::collections::HashSet::new();
    for selected in selections {
        let selection = selected.selection();
        selection.source.validate()?;
        if !identities.insert(&selection.source.identity) {
            bail!("duplicate transcript source identity in selection");
        }
    }
    let mut outcomes = Vec::with_capacity(selections.len());
    for &selected in selections {
        let selection = selected.selection();
        let opened = match selected.open() {
            Ok(opened) => opened,
            Err(error) => {
                let outcome = if matches!(selected, FileSelection::Discovered(_))
                    && is_changed_source(&error)
                {
                    changed_before_read(selection, on_event)?
                } else {
                    read::unavailable(&selection.source, &error, on_event)?
                };
                outcomes.push(outcome);
                continue;
            }
        };
        let mut check = || selected.check(&opened);
        let outcome = if let Some(ref mut validate) = validator {
            read::decode(
                &opened.file,
                &selection.source,
                options,
                Some(&mut **validate),
                &mut check,
                stop,
                on_event,
            )?
        } else {
            read::decode(
                &opened.file,
                &selection.source,
                options,
                None,
                &mut check,
                stop,
                on_event,
            )?
        };
        if verify_terminal_callback {
            // Native normalization verifies its own terminal event: deferred
            // projections may already have converted raw Complete to Changed.
            read::check_after_end(&outcome, &mut check)?;
        }
        outcomes.push(outcome);
    }
    Ok(outcomes)
}

/// Import the exact files admitted by bounded directory discovery.
///
/// Each selection retains its opened directory capability and native metadata
/// observation. A replaced or changed source is refused before record delivery;
/// checks around callbacks suppress stale complete outcomes. No new directory
/// enumeration occurs here, and the display path cannot redirect the read.
/// Healthy sibling files are still imported after a source failure. Consumer
/// errors stop immediately and suppress that source's final outcome.
/// A change during End returns an error without a second terminal event or
/// later sibling delivery. Commit accepted events only after a successful call.
///
/// Filesystem observations supplement the caller's immutable revision-to-bytes
/// binding; they are not content hashes. Discovery's own gaps and outcomes must
/// also be retained: importing every admitted file does not fill a discovery gap.
pub fn stream_discovered_jsonl_files(
    selections: &[DiscoveredTranscriptFile],
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
    on_event: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<Vec<TranscriptOutcome>> {
    validate_count(selections.len(), options)?;
    let selections: Vec<_> = selections.iter().map(FileSelection::Discovered).collect();
    stream_files_controlled(
        &selections,
        options,
        validator,
        &mut || false,
        true,
        on_event,
    )
}

/// Collect the same guarded records, gaps and outcomes, in selection order.
/// Unavailable and changed selections have their own result even with no records.
pub fn collect_discovered_jsonl_files(
    selections: &[DiscoveredTranscriptFile],
    options: TranscriptOptions,
    validator: Option<&mut TranscriptValidator<'_>>,
) -> Result<Vec<CollectedTranscript>> {
    let mut results = Vec::new();
    let mut records = Vec::new();
    let mut gaps = Vec::new();
    stream_discovered_jsonl_files(selections, options, validator, &mut |event| {
        match event {
            TranscriptEvent::Record(record) => records.push(record),
            TranscriptEvent::Gap(gap) => gaps.push(gap),
            TranscriptEvent::End(outcome) => results.push(CollectedTranscript {
                records: std::mem::take(&mut records),
                gaps: std::mem::take(&mut gaps),
                outcome,
            }),
        }
        Ok(())
    })?;
    Ok(results)
}
