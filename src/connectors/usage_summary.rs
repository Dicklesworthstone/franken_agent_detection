//! Conversation-level token accounting over normalized messages.
//!
//! Recorded API usage and content estimates are separate populations. Estimates
//! are not missing billable API calls and must never be added to API totals.
//! Claude content blocks can repeat one reply's usage; complete reply/request
//! identities are reconciled before either population is accumulated.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::token_extraction::{
    ExtractedTokenUsage, TokenDataSource, extract_claude_code_tokens, extract_tokens_for_agent,
    first_nonblank_string,
};
use crate::types::NormalizedConversation;

/// Additive token buckets, preserving unknown counts separately from explicit
/// zero. Signed values retain producer ledger adjustments.
///
/// Thinking tokens are a separately reported subset of output, not a fifth
/// additive bucket.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub thinking_tokens: Option<i64>,
}

impl TokenTotals {
    /// Sum the four additive buckets without saturation or double-counting
    /// thinking tokens. Unknown buckets remain unknown in the individual fields;
    /// the returned value is the sum of the known buckets, not a completeness
    /// guarantee. A completely unmeasured total returns `None`.
    pub fn total_tokens(&self) -> Result<Option<i64>, TokenUsageOverflow> {
        let values = [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        ];
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let total: i128 = values.into_iter().flatten().map(i128::from).sum();
        narrow(Some(total), "total", "tokens")
    }

    const fn from_usage(usage: &ExtractedTokenUsage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_creation_tokens: usage.cache_creation_tokens,
            thinking_tokens: usage.thinking_tokens,
        }
    }

    const fn has_counts(self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_creation_tokens.is_some()
            || self.thinking_tokens.is_some()
    }

    /// Missing or malformed later fields cannot erase an earlier observation.
    /// A later explicit zero or downward correction remains authoritative.
    fn overlay(&mut self, newer: Self) {
        for (target, value) in [
            (&mut self.input_tokens, newer.input_tokens),
            (&mut self.output_tokens, newer.output_tokens),
            (&mut self.cache_read_tokens, newer.cache_read_tokens),
            (&mut self.cache_creation_tokens, newer.cache_creation_tokens),
            (&mut self.thinking_tokens, newer.thinking_tokens),
        ] {
            if value.is_some() {
                *target = value;
            }
        }
    }
}

/// Overflow is explicit rather than silently saturating a billable total.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("token usage overflow in {scope}.{field}")]
pub struct TokenUsageOverflow {
    pub scope: &'static str,
    pub field: &'static str,
}

/// Usage recorded on messages in one conversation.
///
/// The five record counts partition the input messages. An identified Claude
/// reply contributes one API record; its remaining content blocks, including
/// blocks without counters, contribute to `duplicate_records`. Unidentified
/// records remain independent. Producer-suppressed records contribute neither
/// API counts nor estimates.
///
/// Session-wide metadata is intentionally outside this message accounting:
/// adding a session snapshot to the messages would count the same calls twice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationTokenUsage {
    pub api: TokenTotals,
    pub estimated: TokenTotals,
    pub api_records: usize,
    pub estimated_records: usize,
    pub suppressed_records: usize,
    pub duplicate_records: usize,
    pub unmeasured_records: usize,
}

/// Accumulate in a wider signed type so cancellation by a later ledger
/// adjustment is independent of message order. Only the final public i64
/// values are range-checked.
#[derive(Default)]
struct Accumulator {
    buckets: [Option<i128>; 5],
}

impl Accumulator {
    fn add(&mut self, counts: TokenTotals) {
        for (sum, value) in self.buckets.iter_mut().zip([
            counts.input_tokens,
            counts.output_tokens,
            counts.cache_read_tokens,
            counts.cache_creation_tokens,
            counts.thinking_tokens,
        ]) {
            if let Some(value) = value {
                *sum = Some(sum.unwrap_or(0) + i128::from(value));
            }
        }
    }

    fn finish(self, scope: &'static str) -> Result<TokenTotals, TokenUsageOverflow> {
        let [input, output, read, creation, thinking] = self.buckets;
        Ok(TokenTotals {
            input_tokens: narrow(input, scope, "input_tokens")?,
            output_tokens: narrow(output, scope, "output_tokens")?,
            cache_read_tokens: narrow(read, scope, "cache_read_tokens")?,
            cache_creation_tokens: narrow(creation, scope, "cache_creation_tokens")?,
            thinking_tokens: narrow(thinking, scope, "thinking_tokens")?,
        })
    }
}

fn narrow(
    value: Option<i128>,
    scope: &'static str,
    field: &'static str,
) -> Result<Option<i64>, TokenUsageOverflow> {
    value
        .map(|value| i64::try_from(value).map_err(|_| TokenUsageOverflow { scope, field }))
        .transpose()
}

/// A tuple avoids collisions from concatenated identifiers. Blank values do
/// not identify a reply; whitespace on otherwise usable IDs is significant.
fn claude_reply_key(extra: &Value) -> Option<(&str, &str)> {
    // Flat JSON snapshots put the reply id on the message itself. When an
    // envelope exists, its top-level id is not a fallback for message.id.
    // This matches Claude's compact-extra projection in both representations.
    let reply_path = if extra.get("message").is_some_and(Value::is_object) {
        "/message/id"
    } else {
        "/id"
    };
    Some((
        first_nonblank_string(extra, &["/cass/message_id", reply_path])?,
        first_nonblank_string(extra, &["/cass/request_id", "/requestId"])?,
    ))
}

#[derive(Default)]
struct ReplyUsage {
    counts: TokenTotals,
    emitted: bool,
}

/// Summarize recorded message usage without changing the conversation.
///
/// Existing provider extraction supplies the accounting semantics, including
/// inclusive-cache normalization and signed ledger adjustments. Suppressed
/// rows are excluded from both totals. API usage and estimates stay separate.
///
/// For Claude aliases, each complete, nonblank (reply ID, request ID) pair is
/// counted once within this conversation. The latest usable value of each
/// bucket in message order wins; a partial later update keeps earlier buckets.
/// A measured reply also covers sibling content blocks without usage. Missing
/// or invalid identity halves never collapse unrelated messages.
///
/// Conversation metadata may hold a run total, a context-window gauge or
/// credits. None is guessed to be additional message usage. Models and service
/// tiers remain on the individual messages; this summary does not infer a
/// single model for a conversation that can contain several.
pub fn summarize_conversation_usage(
    conversation: &NormalizedConversation,
) -> Result<ConversationTokenUsage, TokenUsageOverflow> {
    let is_claude = crate::canonical_connector_slug(&conversation.agent_slug) == Some("claude");
    let mut replies = HashMap::<(&str, &str), ReplyUsage>::new();
    if is_claude {
        // Resolve all measured replies first: a content block without usage
        // may precede the block carrying its complete response counters.
        for message in &conversation.messages {
            if message.role != "assistant" {
                continue;
            }
            let Some(key) = claude_reply_key(&message.extra) else {
                continue;
            };
            let usage = extract_claude_code_tokens(&message.extra);
            let counts = TokenTotals::from_usage(&usage);
            if usage.data_source == TokenDataSource::Api && counts.has_counts() {
                replies.entry(key).or_default().counts.overlay(counts);
            }
        }
    }

    let mut summary = ConversationTokenUsage::default();
    let mut api = Accumulator::default();
    let mut estimated = Accumulator::default();
    for message in &conversation.messages {
        let usage = extract_tokens_for_agent(
            &conversation.agent_slug,
            &message.extra,
            &message.content,
            &message.role,
        );
        if usage.data_source == TokenDataSource::Suppressed {
            summary.suppressed_records += 1;
            continue;
        }
        if is_claude
            && message.role == "assistant"
            && let Some(reply) =
                claude_reply_key(&message.extra).and_then(|key| replies.get_mut(&key))
        {
            if reply.emitted {
                summary.duplicate_records += 1;
            } else {
                api.add(reply.counts);
                summary.api_records += 1;
                reply.emitted = true;
            }
            continue;
        }

        let counts = TokenTotals::from_usage(&usage);
        if !counts.has_counts() {
            summary.unmeasured_records += 1;
        } else if usage.data_source == TokenDataSource::Api {
            api.add(counts);
            summary.api_records += 1;
        } else {
            estimated.add(counts);
            summary.estimated_records += 1;
        }
    }
    summary.api = api.finish("api")?;
    summary.estimated = estimated.finish("estimated")?;
    Ok(summary)
}
