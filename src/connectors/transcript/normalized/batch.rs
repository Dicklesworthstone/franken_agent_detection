//! Explicit native profiles over one bounded, caller-selected file manifest.
//!
//! Profile choice never changes the source/principal identity or the selected
//! directory capability. One framing pass preserves selection order and source
//! failure boundaries while native interpreter state starts fresh per source.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::{
    CollectedNormalizedTranscript, NativeTranscriptFormat, NormalizedImportOptions,
    NormalizedTranscriptEvent, NormalizedTranscriptOutcome, Normalizer, validate_source,
};
use crate::connectors::transcript::discovery::DiscoveredTranscriptFile;
use crate::connectors::transcript::selected::{self, FileSelection};
use crate::connectors::transcript::{
    SelectedTranscriptFile, TranscriptEvent, TranscriptOptions, TranscriptSource,
};

/// One explicit native profile and a borrowed exact or discovered selection.
///
/// Both selection kinds can appear in the same manifest. A discovered file
/// retains its original directory capability and revision observation; its
/// display path is never substituted for the caller's admitted read scope.
/// Provider, principal, revision and workspace remain those of the selection.
#[derive(Clone, Copy)]
pub struct NativeTranscriptSelection<'a> {
    selection: FileSelection<'a>,
    format: NativeTranscriptFormat,
}

impl fmt::Debug for NativeTranscriptSelection<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeTranscriptSelection")
            .field("file", self.selection.selection())
            .field("format", &self.format)
            .finish()
    }
}

impl<'a> NativeTranscriptSelection<'a> {
    /// Use one exact file chosen by the caller with an explicit wire profile.
    #[must_use]
    pub const fn selected(
        selection: &'a SelectedTranscriptFile,
        format: NativeTranscriptFormat,
    ) -> Self {
        Self::from_selection(FileSelection::Plain(selection), format)
    }

    /// Retain the guarded root/file observation from bounded discovery.
    #[must_use]
    pub const fn discovered(
        selection: &'a DiscoveredTranscriptFile,
        format: NativeTranscriptFormat,
    ) -> Self {
        Self::from_selection(FileSelection::Discovered(selection), format)
    }

    #[must_use]
    pub fn source(&self) -> &'a TranscriptSource {
        &self.selection.selection().source
    }

    #[must_use]
    pub const fn format(&self) -> NativeTranscriptFormat {
        self.format
    }

    /// Existing homogeneous entry points use this same engine and retain the
    /// exact selection kind instead of reopening a discovered display path.
    pub(super) const fn from_selection(
        selection: FileSelection<'a>,
        format: NativeTranscriptFormat,
    ) -> Self {
        Self { selection, format }
    }
}

/// Common settings for a manifest whose sources select their own wire profile.
///
/// `transcript.limits.max_sources` bounds the entire manifest. All other budgets
/// apply independently to each selected source, with retained native state
/// following that profile's lifecycle. They are not shared message or byte
/// allowances for the batch. No native state or counters pass between sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedBatchOptions {
    /// Common framing policy, per-source framing limits and global source count.
    pub transcript: TranscriptOptions,
    pub max_messages: u64,
    pub max_messages_per_record: usize,
    pub max_sessions: usize,
    /// Tracked exec items per turn, or retained archive records per snapshot.
    pub max_native_items: usize,
    /// Retained native snapshot bytes, as defined by each explicit profile.
    pub max_native_bytes: usize,
    /// Supporting source-record links retained during archive reconstruction.
    #[serde(default = "super::default_max_provenance_links")]
    pub max_provenance_links: usize,
}

impl Default for NormalizedBatchOptions {
    fn default() -> Self {
        NormalizedImportOptions::default().into()
    }
}

impl From<NormalizedImportOptions> for NormalizedBatchOptions {
    /// Preserve every shared setting; the manifest supplies the wire profiles.
    fn from(options: NormalizedImportOptions) -> Self {
        let NormalizedImportOptions {
            format: _,
            transcript,
            max_messages,
            max_messages_per_record,
            max_sessions,
            max_native_items,
            max_native_bytes,
            max_provenance_links,
        } = options;
        Self {
            transcript,
            max_messages,
            max_messages_per_record,
            max_sessions,
            max_native_items,
            max_native_bytes,
            max_provenance_links,
        }
    }
}

impl NormalizedBatchOptions {
    pub(super) const fn with_format(
        self,
        format: NativeTranscriptFormat,
    ) -> NormalizedImportOptions {
        NormalizedImportOptions {
            format,
            transcript: self.transcript,
            max_messages: self.max_messages,
            max_messages_per_record: self.max_messages_per_record,
            max_sessions: self.max_sessions,
            max_native_items: self.max_native_items,
            max_native_bytes: self.max_native_bytes,
            max_provenance_links: self.max_provenance_links,
        }
    }
}

/// Normalize an ordered manifest of independently selected native profiles.
///
/// The entire manifest's settings, source identities, provider/profile pairings
/// and duplicate identities are validated before opening files or delivering
/// events. An empty manifest never expands to implicit roots or default files.
///
/// Unavailable, changed, partial and limited sources keep their own outcomes;
/// healthy later sources are still read. Consumer errors stop immediately.
/// Mutation inside a normalized terminal callback returns an error and prevents
/// later delivery. Commit accepted events and outcomes only after successful
/// return. Imported content retains observation-only authority in every profile.
pub fn stream_normalized_jsonl_batch(
    selections: &[NativeTranscriptSelection<'_>],
    options: NormalizedBatchOptions,
    on_event: &mut dyn FnMut(NormalizedTranscriptEvent) -> Result<()>,
) -> Result<Vec<NormalizedTranscriptOutcome>> {
    selected::validate_count(selections.len(), options.transcript)?;
    // Shared budget validation also applies to an empty manifest. The default
    // profile is only used to reuse that validation, never to dispatch input.
    options
        .with_format(NormalizedImportOptions::default().format)
        .validate()?;
    let mut by_identity = HashMap::with_capacity(selections.len());
    let mut files = Vec::with_capacity(selections.len());
    for &selection in selections {
        options.with_format(selection.format).validate()?;
        validate_source(selection.source(), selection.format)?;
        if by_identity
            .insert(&selection.source().identity, selection)
            .is_some()
        {
            bail!("duplicate transcript source identity in native batch");
        }
        files.push(selection.selection);
    }

    let stop = Cell::new(false);
    let mut active: Option<Normalizer> = None;
    let mut outcomes = Vec::with_capacity(selections.len());
    selected::stream_files_controlled(
        &files,
        options.transcript,
        None,
        &mut || stop.get(),
        // Deferred native EOF delivery verifies its own final receipt. A raw
        // Complete status may already have become native Changed while those
        // messages were delivered, so the framer must not certify it again.
        false,
        &mut |event| {
            let identity = match &event {
                TranscriptEvent::Record(record) => &record.id.source,
                TranscriptEvent::Gap(gap) => &gap.source,
                TranscriptEvent::End(outcome) => &outcome.source.identity,
            };
            if active.is_none() {
                let selection = by_identity
                    .get(identity)
                    .ok_or_else(|| anyhow::anyhow!("framer emitted an unselected native source"))?;
                active = Some(Normalizer::new(
                    selection.source(),
                    options.with_format(selection.format),
                    Some(selection.selection),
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
                    // The next manifest entry gets independent session state
                    // and the full per-source budgets, even after a hard limit.
                    active = None;
                    stop.set(false);
                }
            }
            Ok(())
        },
    )?;
    Ok(outcomes)
}

/// Collect heterogeneous native imports with the streaming path's exact scope,
/// order, identities, events and source outcomes. Sources without messages still
/// have a result; discovery coverage remains the caller's separate receipt.
pub fn collect_normalized_jsonl_batch(
    selections: &[NativeTranscriptSelection<'_>],
    options: NormalizedBatchOptions,
) -> Result<Vec<CollectedNormalizedTranscript>> {
    let mut results = Vec::new();
    let mut messages = Vec::new();
    let mut observations = Vec::new();
    let mut gaps = Vec::new();
    stream_normalized_jsonl_batch(selections, options, &mut |event| {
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
