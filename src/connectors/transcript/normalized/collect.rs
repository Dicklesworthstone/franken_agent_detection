//! Conversion to the existing conversation model without discarding provenance.

use std::collections::HashMap;
use std::path::PathBuf;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    CollectedNormalizedTranscript, ImportedConversationId, ImportedMessage, ImportedObservation,
    NormalizedTranscriptGap, NormalizedTranscriptOutcome,
};
use crate::connectors::transcript::ImportAuthority;
use crate::types::NormalizedConversation;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedConversation {
    pub id: ImportedConversationId,
    pub conversation: NormalizedConversation,
}

/// Source coverage remains available even when every source record was rejected
/// and no conversation could be produced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectedImportedConversations {
    pub conversations: Vec<ImportedConversation>,
    pub observations: Vec<ImportedObservation>,
    pub gaps: Vec<NormalizedTranscriptGap>,
    pub outcome: NormalizedTranscriptOutcome,
}

fn external_id(key: &ImportedConversationId) -> String {
    // The explicit tuple and codec version keep this reversible, collision-free
    // identity independent of file names and Rust's process-specific hashing.
    let identity = json!([
        key.source.source_id,
        key.source.principal_id,
        key.source.revision,
        key.source.provider,
        key.source.provider_version,
        key.format,
        key.native_session_id,
    ]);
    format!(
        "fad-import-conversation-v1:{}",
        URL_SAFE_NO_PAD.encode(identity.to_string())
    )
}

impl CollectedNormalizedTranscript {
    /// Group messages by source-qualified native session, in first-seen order.
    ///
    /// `source_path` is a caller-selected display/location label. It is never
    /// opened, discovered, or used as identity. Each message keeps its replay
    /// key, span, ordering and observation authority in `extra.cass.import`.
    /// Conversation metadata carries the source's coverage, including gaps
    /// that cannot safely be attributed to a particular native session.
    #[must_use]
    pub fn into_conversations(
        self,
        source_path: impl Into<PathBuf>,
    ) -> CollectedImportedConversations {
        let source_path = source_path.into();
        let mut positions = HashMap::<ImportedConversationId, usize>::new();
        let mut conversations = Vec::<ImportedConversation>::new();
        for imported in self.messages {
            let ImportedMessage {
                id,
                conversation: key,
                source_ordinal,
                line,
                workspace,
                authority,
                supporting_records,
                mut message,
            } = imported;
            let index = *positions.entry(key.clone()).or_insert_with(|| {
                let index = conversations.len();
                conversations.push(ImportedConversation {
                    id: key.clone(),
                    conversation: NormalizedConversation {
                        agent_slug: self.outcome.source.identity.provider.clone(),
                        external_id: Some(external_id(&key)),
                        title: None,
                        workspace,
                        source_path: source_path.clone(),
                        started_at: None,
                        ended_at: None,
                        metadata: json!({
                            "import": {
                                "identity": key,
                                "authority": ImportAuthority::ObserveOnly,
                                "format": self.outcome.format,
                                "normalizer_version": self.outcome.normalizer_version,
                                "source_coverage": {
                                    "status": self.outcome.status,
                                    "bytes_consumed": self.outcome.bytes_consumed,
                                    "records_observed": self.outcome.records_observed,
                                    "messages_emitted": self.outcome.messages_emitted,
                                    "observations_emitted": self.outcome.observations_emitted,
                                    "gaps": self.outcome.gaps,
                                    "reached_eof": self.outcome.reached_eof,
                                },
                            },
                        }),
                        messages: Vec::new(),
                    },
                });
                index
            });
            if !message.extra.is_object() {
                message.extra = json!({});
            }
            if !message.extra["cass"].is_object() {
                message.extra["cass"] = json!({});
            }
            message.extra["cass"]["import"] = json!({
                "id": id,
                "source_ordinal": source_ordinal,
                "line": line,
                "authority": authority,
            });
            if !supporting_records.is_empty() {
                message.extra["cass"]["import"]["supporting_records"] = json!(supporting_records);
            }
            let conversation = &mut conversations[index].conversation;
            if let Some(timestamp) = message.created_at {
                conversation.started_at = Some(
                    conversation
                        .started_at
                        .map_or(timestamp, |old| old.min(timestamp)),
                );
                conversation.ended_at = Some(
                    conversation
                        .ended_at
                        .map_or(timestamp, |old| old.max(timestamp)),
                );
            }
            if conversation.title.is_none() && message.role == "user" {
                let title = message.content.lines().next().unwrap_or_default().trim();
                if !title.is_empty() {
                    conversation.title = Some(title.chars().take(120).collect());
                }
            }
            conversation.messages.push(message);
        }
        CollectedImportedConversations {
            conversations,
            observations: self.observations,
            gaps: self.gaps,
            outcome: self.outcome,
        }
    }
}
