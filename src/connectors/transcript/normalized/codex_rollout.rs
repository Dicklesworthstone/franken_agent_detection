//! Bounded staging for retrospective native Codex history at actual EOF.

mod schema;

use super::NormalizedImportOptions;
use super::project::{Projection, ProjectionLimit, ProjectionOrigin};
use crate::connectors::codex::rollout::{self, Limit, Options, PushResult, Reducer};
use crate::connectors::transcript::{
    ImportedJsonRecord, TRANSCRIPT_DECODER_VERSION, TranscriptCursor, TranscriptIdentity,
    TranscriptRecordId, TranscriptSource, TranscriptSpan,
};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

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
    historical: bool,
    owner: Option<usize>,
    poisoned: bool,
}

fn header(value: &Value, first: bool) -> Option<&Value> {
    if first && rollout::is_historical_header(value) {
        Some(value)
    } else if value["type"] == "session_meta" {
        value.get("payload")
    } else {
        None
    }
}

fn identified(value: &Value) -> bool {
    value["id"].as_str().is_some_and(|id| !id.trim().is_empty())
}

fn limit_kind(limit: Limit) -> ProjectionLimit {
    match limit {
        Limit::RetainedMessages => ProjectionLimit::Records,
        Limit::MessagesPerRecord => ProjectionLimit::Messages,
        Limit::ProvenanceLinks => ProjectionLimit::Provenance,
    }
}

fn observation(value: &Value, historical_header: bool) -> Value {
    let kind = if historical_header {
        "historical_session"
    } else {
        value["type"].as_str().unwrap_or("historical_state")
    };
    let payload = if historical_header {
        value
    } else {
        &value["payload"]
    };
    let mut metadata = json!({"source_format":"codex_rollout", "record_type":kind});
    if let Some(native_kind) = payload["type"].as_str() {
        metadata["native_kind"] = native_kind.into();
    }
    let keys: &[&str] = match kind {
        "session_meta" | "historical_session" => &[
            "id",
            "cwd",
            "model_provider",
            "history_mode",
            "subagent_history_start_ordinal",
            "forked_from_id",
            "parent_thread_id",
        ],
        "turn_context" => &["turn_id", "model"],
        "token_usage_record" => &["thread_id", "turn_id", "response_id", "model"],
        "event_msg" => &["turn_id", "num_turns"],
        "inter_agent_communication_metadata" => &["trigger_turn"],
        _ => &[],
    };
    for key in keys {
        if let Some(value) = payload.get(*key) {
            metadata[*key] = value.clone();
        }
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
            historical: false,
            owner: None,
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
            || self.records.len() > options.max_native_items
            || self.bytes > options.max_native_bytes
            || self
                .source
                .as_ref()
                .is_some_and(|id| id != &source.identity)
            || self.source.is_some() != !self.records.is_empty()
        {
            bail!("invalid native Codex rollout checkpoint configuration");
        }
        let mut bytes = 0_usize;
        let mut previous: Option<&PendingRecord> = None;
        let mut owner = None;
        for (index, record) in self.records.iter().enumerate() {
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
                bail!("invalid native Codex rollout checkpoint positions");
            }
            bytes = bytes
                .checked_add(usize::try_from(record.span.end - record.span.start)?)
                .ok_or_else(|| anyhow::anyhow!("native Codex rollout checkpoint byte overflow"))?;
            if owner.is_none() && header(&record.value, index == 0).is_some_and(identified) {
                owner = Some(index);
            }
            previous = Some(record);
        }
        let historical = self
            .records
            .first()
            .is_some_and(|record| rollout::is_historical_header(&record.value));
        if bytes != self.bytes || historical != self.historical || owner != self.owner {
            bail!("native Codex rollout checkpoint bookkeeping disagrees");
        }
        Ok(())
    }

    pub fn project(&mut self, record: &ImportedJsonRecord) -> Vec<Projection> {
        let mut out = Projection::new(None);
        if self.owner.is_some_and(|index| {
            rollout::excludes_by_header(&self.records[index].value, &record.value)
        }) {
            // Worker snapshots deliberately contain inherited prefix records.
            // Their owner boundary is part of the supported native wire format.
            return Vec::new();
        }
        let first = self.records.is_empty();
        let historical_header = rollout::is_historical_header(&record.value);
        if historical_header && !first {
            out.unknown("Historical Codex session headers must precede native history");
            self.poisoned = true;
            return vec![out];
        }
        let inspection = schema::inspect(&record.value, self.historical);
        out.gaps = inspection.gaps;
        if !inspection.accepted {
            self.poisoned = true;
        }
        // Rejected native controls must not leave stale thread/model state in
        // apparently canonical messages. Keep coverage, withhold reconstruction.
        if self.poisoned {
            return vec![out];
        }
        if self.records.len() >= self.options.max_native_items {
            out.limit = Some(ProjectionLimit::Records);
            return vec![out];
        }
        let bytes = usize::try_from(record.id.span.end - record.id.span.start)
            .ok()
            .and_then(|bytes| self.bytes.checked_add(bytes));
        let Some(bytes) = bytes.filter(|bytes| *bytes <= self.options.max_native_bytes) else {
            out.limit = Some(ProjectionLimit::Bytes);
            return vec![out];
        };
        if self
            .source
            .as_ref()
            .is_some_and(|id| id != &record.id.source)
        {
            out.invalid("Codex rollout record belongs to another source");
            self.poisoned = true;
            return vec![out];
        }
        if self.owner.is_none() && header(&record.value, first).is_some_and(identified) {
            self.owner = Some(self.records.len());
        }
        if first {
            self.historical = historical_header;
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
        let mut projected: Vec<_> = records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let mut out = Projection::new(None);
                out.origin = Some((*origins[index]).clone());
                out.metadata = observation(&record.value, index == 0 && self.historical);
                out
            })
            .collect();
        let mut reducer = Reducer::<usize>::new(
            PathBuf::new(),
            Options {
                compact_message_extra: false,
                skip_subagents: false,
                max_retained_messages: self.options.max_native_items.saturating_mul(2),
                max_messages_per_record: self.options.max_messages_per_record,
                max_provenance_links: self.options.max_provenance_links,
            },
        );
        for (index, record) in records.into_iter().enumerate() {
            let mut failure = Projection::new(None);
            failure.origin = Some((*origins[index]).clone());
            let Ok(line) = usize::try_from(record.line - 1) else {
                failure.invalid("Codex physical line exceeds the native history index range");
                return vec![failure];
            };
            match reducer.push(record.value, line, Some(index)) {
                PushResult::Accepted => {}
                PushResult::Limited(limit) => {
                    failure.limit = Some(limit_kind(limit));
                    return vec![failure];
                }
                PushResult::SkipSource => {
                    failure.invalid("Selected Codex source was unexpectedly excluded");
                    return vec![failure];
                }
            }
        }
        let result = reducer.finish();
        let failure = |detail: &str| {
            let mut out = Projection::new(None);
            out.origin = origins.last().map(|origin| (**origin).clone());
            out.invalid(detail);
            vec![out]
        };
        if let Some(limit) = result.limit {
            let mut out = Projection::new(None);
            out.origin = origins.last().map(|origin| (**origin).clone());
            out.limit = Some(limit_kind(limit));
            return vec![out];
        }
        let session = result.metadata["codex"]["thread_id"]
            .as_str()
            .map(str::to_owned);
        for out in &mut projected {
            out.session_id.clone_from(&session);
        }
        let Some(message_origins) = result.origins else {
            return if result.messages.is_empty() {
                projected
            } else {
                failure("Codex history omitted original message provenance")
            };
        };
        if message_origins.len() != result.messages.len() {
            return failure("Codex history returned misaligned message provenance");
        }
        let mut previous = 0;
        for (message, origin) in result.messages.into_iter().zip(message_origins) {
            let Some(index) = origin.primary.filter(|index| *index < projected.len()) else {
                return failure("Codex history returned an unknown primary source record");
            };
            if index < previous
                || origin
                    .contributors
                    .iter()
                    .any(|index| *index >= origins.len())
            {
                return failure("Codex history returned unordered or unknown source provenance");
            }
            previous = index;
            projected[index].messages.push(message);
            projected[index].supporting_records.push(
                origin
                    .contributors
                    .into_iter()
                    .filter(|support| *support != index)
                    .map(|support| Arc::clone(&origins[support]))
                    .collect(),
            );
        }
        projected
    }
}
