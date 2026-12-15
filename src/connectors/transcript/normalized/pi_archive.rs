//! Bounded reconstruction of a selected immutable Pi or OMP session archive.
//!
//! Native trees can refer forward and later records can change the selected
//! branch, context and model attribution. Keep accepted source positions until
//! actual EOF and let the scanner's shared parser reconstruct the archive.

mod schema;

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::project::{Projection, ProjectionLimit, ProjectionOrigin};
use super::{NativeTranscriptFormat, NormalizedGapKind, NormalizedImportOptions};
use crate::connectors::pi_wire::import::{self, Limit, LocatedRecord};
use crate::connectors::transcript::{
    ImportedJsonRecord, TRANSCRIPT_DECODER_VERSION, TranscriptCursor, TranscriptIdentity,
    TranscriptRecordId, TranscriptSource, TranscriptSpan,
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    value: Value,
    span: TranscriptSpan,
    ordinal: u64,
    line: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Projector {
    options: NormalizedImportOptions,
    source: Option<TranscriptIdentity>,
    records: Vec<PendingRecord>,
    bytes: usize,
    has_header: bool,
    identified_session: Option<String>,
    poisoned: bool,
}

fn session_id(value: &Value) -> Option<&str> {
    (value["type"] == "session")
        .then(|| value["id"].as_str())
        .flatten()
        .filter(|id| !id.is_empty())
}

fn observation(value: &Value, omp: bool) -> Value {
    let kind = value["type"].as_str().unwrap_or("unknown");
    let mut metadata = json!({
        "source_format": if omp { "oh_my_pi" } else { "pi_agent" },
        "record_type": kind,
    });
    // Preserve native control observations without copying message bodies,
    // tool arguments, opaque extension payloads or attachment data into them.
    for key in ["id", "parentId", "timestamp", "activeLeafId"] {
        if let Some(value) = value.get(key) {
            metadata[key] = value.clone();
        }
    }
    let keys: &[&str] = match kind {
        "session" => &[
            "version",
            "cwd",
            "provider",
            "modelId",
            "leafId",
            "parentSession",
            "branchedFrom",
            "title",
        ],
        "model_change" => &["provider", "modelId", "model"],
        "thinking_level_change" => &["thinkingLevel", "level"],
        "session_info" => &["name"],
        "title" => &["title"],
        "label" => &["targetId", "label"],
        "custom" | "custom_message" => &["customType"],
        "compaction" => &["firstKeptEntryId", "firstKeptEntryIndex", "tokensBefore"],
        "context_edit" => &["targetId", "action"],
        "usage" | "model_usage" => &["provider", "model", "modelId", "kind", "purpose"],
        _ => &[],
    };
    for key in keys {
        if let Some(value) = value.get(*key) {
            metadata[*key] = value.clone();
        }
    }
    if kind == "context_edit" {
        metadata["context_effect"] = if value.get("replacement").is_none_or(Value::is_null) {
            "omitted"
        } else {
            "replaced"
        }
        .into();
    }
    if !omp && kind == "custom" && value["customType"] == "pi.session.workdir.v1" {
        metadata["native_workspace_binding"] = json!({
            "original_cwd": value["data"]["originalCwd"],
            "previous_cwd": value["data"]["previousCwd"],
            "cwd": value["data"]["cwd"],
        });
    }
    metadata
}

impl Projector {
    pub fn new(options: NormalizedImportOptions) -> Self {
        Self {
            options,
            source: None,
            records: Vec::new(),
            bytes: 0,
            has_header: false,
            identified_session: None,
            poisoned: false,
        }
    }

    pub fn validate_resume(
        &self,
        options: NormalizedImportOptions,
        source: &TranscriptSource,
        framing: &TranscriptCursor,
    ) -> Result<()> {
        if self.options != options
            || !matches!(
                options.format,
                NativeTranscriptFormat::PiAgent | NativeTranscriptFormat::OhMyPi
            )
            || self.records.len() > options.max_native_items
            || self.bytes > options.max_native_bytes
            || self
                .source
                .as_ref()
                .is_some_and(|id| id != &source.identity)
            || self.source.is_some() != !self.records.is_empty()
        {
            bail!("invalid native Pi archive checkpoint configuration");
        }
        let mut bytes = 0_usize;
        let mut previous: Option<&PendingRecord> = None;
        let mut has_header = false;
        let mut identified_session = None;
        for record in &self.records {
            if !record.value.is_object()
                || record.span.start >= record.span.end
                || record.line == 0
                || record.span.end > framing.byte_offset()
                || record.line > framing.lines_consumed()
                || record.ordinal >= framing.records_emitted()
                || previous.is_some_and(|old| {
                    old.span.end > record.span.start
                        || old.ordinal >= record.ordinal
                        || old.line > record.line
                })
            {
                bail!("invalid native Pi archive checkpoint positions");
            }
            bytes = bytes
                .checked_add(usize::try_from(record.span.end - record.span.start)?)
                .ok_or_else(|| anyhow::anyhow!("native Pi archive checkpoint byte overflow"))?;
            has_header |= record.value["type"] == "session";
            if let Some(id) = session_id(&record.value) {
                if identified_session.is_some_and(|previous| previous != id) {
                    bail!("native Pi archive checkpoint contains conflicting session headers");
                }
                identified_session = Some(id);
            }
            previous = Some(record);
        }
        if bytes != self.bytes
            || has_header != self.has_header
            || identified_session != self.identified_session.as_deref()
        {
            bail!("native Pi archive checkpoint bookkeeping disagrees");
        }
        Ok(())
    }

    pub fn project(&mut self, record: &ImportedJsonRecord) -> Vec<Projection> {
        let mut out = Projection::new(None);
        let omp = self.options.format == NativeTranscriptFormat::OhMyPi;
        let inspection = schema::inspect(&record.value, omp);
        out.gaps = inspection.gaps;
        if !inspection.accepted {
            self.poisoned = true;
        }
        // Unknown or damaged structural controls could change every earlier
        // branch/model attribution. Do not expose a stale canonical history.
        if self.poisoned {
            return vec![out];
        }
        if self.records.len() >= self.options.max_native_items {
            out.limit = Some(ProjectionLimit::Records);
            return vec![out];
        }
        let bytes = record
            .id
            .span
            .end
            .checked_sub(record.id.span.start)
            .and_then(|length| usize::try_from(length).ok())
            .and_then(|length| self.bytes.checked_add(length));
        let Some(bytes) = bytes.filter(|bytes| *bytes <= self.options.max_native_bytes) else {
            out.limit = Some(ProjectionLimit::Bytes);
            return vec![out];
        };
        if self
            .source
            .as_ref()
            .is_some_and(|id| id != &record.id.source)
        {
            out.invalid("Pi archive record belongs to another selected source");
            self.poisoned = true;
            return vec![out];
        }
        if let Some(id) = session_id(&record.value) {
            if self
                .identified_session
                .as_deref()
                .is_some_and(|previous| previous != id)
            {
                out.invalid("Pi archive contains conflicting native session headers");
                self.poisoned = true;
                return vec![out];
            }
            self.identified_session = Some(id.to_owned());
        }
        self.has_header |= record.value["type"] == "session";
        if self.source.is_none() {
            self.source = Some(record.id.source.clone());
        }
        self.records.push(PendingRecord {
            value: record.value.clone(),
            span: record.id.span,
            ordinal: record.ordinal,
            line: record.line,
        });
        self.bytes = bytes;
        vec![out]
    }

    pub fn finish(&mut self, _remaining: usize) -> Vec<Projection> {
        if self.poisoned {
            return Vec::new();
        }
        let Some(source) = self.source.take() else {
            return Vec::new();
        };
        let omp = self.options.format == NativeTranscriptFormat::OhMyPi;
        let records = std::mem::take(&mut self.records);
        let origins: Vec<_> = records
            .iter()
            .map(|record| {
                Arc::new(ProjectionOrigin {
                    record: TranscriptRecordId {
                        source: source.clone(),
                        decoder_version: TRANSCRIPT_DECODER_VERSION,
                        span: record.span,
                    },
                    ordinal: record.ordinal,
                    line: record.line,
                })
            })
            .collect();
        let by_ordinal: HashMap<_, _> = records
            .iter()
            .enumerate()
            .map(|(index, record)| (record.ordinal, index))
            .collect();
        let binding = records.iter().rposition(|record| {
            record.value["type"] == "custom"
                && record.value["customType"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("pi.session.workdir."))
        });
        let mut projected: Vec<_> = records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let mut out = Projection::new(None);
                out.origin = Some((*origins[index]).clone());
                out.metadata = observation(&record.value, omp);
                out
            })
            .collect();
        let failure = |detail: &str| {
            let mut out = Projection::new(None);
            out.origin = origins.last().map(|origin| (**origin).clone());
            out.invalid(detail);
            vec![out]
        };
        let mut located = Vec::with_capacity(records.len());
        for record in records {
            let (Ok(line), Ok(ordinal)) = (
                usize::try_from(record.line),
                usize::try_from(record.ordinal),
            ) else {
                return failure("Pi archive source positions exceed the native index range");
            };
            located.push(LocatedRecord {
                value: record.value,
                line,
                ordinal,
            });
        }
        let result = match import::parse(
            located,
            if omp { "omp" } else { "pi_agent" },
            self.options.max_provenance_links,
        ) {
            Ok(result) => result,
            Err(Limit::ProvenanceLinks) => {
                let mut out = Projection::new(None);
                out.origin = origins.last().map(|origin| (**origin).clone());
                out.limit = Some(ProjectionLimit::Provenance);
                return vec![out];
            }
            Err(Limit::InvalidLocation | Limit::InvalidRecord) => {
                return failure(
                    "Pi archive reconstruction rejected its records or source positions",
                );
            }
        };
        let session = result.conversation.metadata["session_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        for out in &mut projected {
            out.session_id.clone_from(&session);
        }
        if !self.has_header {
            projected[0].gap(
                NormalizedGapKind::IncompleteCapture,
                "Pi archive has no native session header; session ownership remains source-local",
            );
        }
        if matches!(
            result.conversation.metadata["tree"]["integrity"].as_str(),
            Some("missing_parent" | "cycle")
        ) {
            let Some(index) = result
                .integrity_source
                .and_then(|ordinal| u64::try_from(ordinal).ok())
                .and_then(|ordinal| by_ordinal.get(&ordinal).copied())
            else {
                return failure("Pi archive omitted its damaged-tree source record");
            };
            projected[index].invalid(
                "Pi archive has damaged parent links; native history uses a linear fallback",
            );
        }
        if let Some(index) = binding {
            match result.conversation.metadata["workspace_binding"]["status"].as_str() {
                Some("invalid") => projected[index]
                    .invalid("Pi saved workspace binding is invalid for the native session header"),
                Some("unsupported") => projected[index].gap(
                    NormalizedGapKind::UnsupportedVersion,
                    "Pi saved workspace binding version is unsupported",
                ),
                _ => {}
            }
        }
        if result.origins.len() != result.conversation.messages.len() {
            return failure("Pi archive returned misaligned message provenance");
        }
        let mut previous = 0;
        for (message, origin) in result.conversation.messages.into_iter().zip(result.origins) {
            let Some(index) = u64::try_from(origin.primary)
                .ok()
                .and_then(|ordinal| by_ordinal.get(&ordinal).copied())
            else {
                return failure("Pi archive returned an unknown primary source record");
            };
            if index < previous {
                return failure("Pi archive returned unordered message provenance");
            }
            previous = index;
            let mut supporting = Vec::with_capacity(origin.supporting.len());
            for ordinal in origin.supporting {
                let Some(support) = u64::try_from(ordinal)
                    .ok()
                    .and_then(|ordinal| by_ordinal.get(&ordinal).copied())
                else {
                    return failure("Pi archive returned an unknown supporting source record");
                };
                if support != index {
                    supporting.push(Arc::clone(&origins[support]));
                }
            }
            projected[index].messages.push(message);
            projected[index].supporting_records.push(supporting);
        }
        projected
    }
}
