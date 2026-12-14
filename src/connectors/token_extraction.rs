//! Per-message token usage extraction from raw connector payloads.

use serde_json::Value;

/// Resolve metadata aliases only after validating each candidate. A null,
/// structured value, or blank string must not hide a usable later alias.
pub(super) fn first_nonblank_string<'a>(value: &'a Value, paths: &[&str]) -> Option<&'a str> {
    paths
        .iter()
        .filter_map(|path| value.pointer(path).and_then(Value::as_str))
        .find(|value| !value.trim().is_empty())
}

/// Quality indicator for extracted token data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TokenDataSource {
    /// Actual token counts from API response usage block.
    Api,
    /// Estimated from content character count (~4 chars per token).
    #[default]
    Estimated,
    /// Deliberately no usage and no estimate (e.g. Shelley fork-copied rows
    /// whose original usage is already counted once, or a Cline request-finish
    /// row whose counts belong to its start row, or an SDK display-only
    /// message). Consumers must exclude
    /// these from both API totals and estimated totals.
    Suppressed,
}

/// A present invalid count must replace an earlier count when legacy Cline
/// request start/finish payloads are combined. Missing fields leave it intact.
#[derive(Clone, Copy, Default)]
enum ClineCount {
    #[default]
    Missing,
    Invalid,
    Count(i64),
}

impl ClineCount {
    const fn value(self) -> Option<i64> {
        match self {
            Self::Count(value) => Some(value),
            Self::Missing | Self::Invalid => None,
        }
    }

    const fn overlay(self, finish: Self) -> Self {
        match finish {
            Self::Missing => self,
            present => present,
        }
    }
}

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClineTokenCounts {
    #[serde(default, deserialize_with = "cline_count")]
    tokens_in: ClineCount,
    #[serde(default, deserialize_with = "cline_count")]
    tokens_out: ClineCount,
    #[serde(default, deserialize_with = "cline_count")]
    cache_writes: ClineCount,
    #[serde(default, deserialize_with = "cline_count")]
    cache_reads: ClineCount,
}

fn cline_count<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<ClineCount, D::Error> {
    let value = <Value as serde::Deserialize>::deserialize(deserializer)?;
    Ok(value
        .as_i64()
        .filter(|count| *count >= 0)
        .map_or(ClineCount::Invalid, ClineCount::Count))
}

impl ClineTokenCounts {
    fn from_message(extra: &Value) -> Option<Self> {
        let text = extra.get("text").and_then(Value::as_str).unwrap_or("");
        let text = if text.is_empty() { "{}" } else { text };
        if !text.trim_start().starts_with('{') {
            return None;
        }
        // Deserialize only the counters. serde skips the often-large request
        // text and other incidental fields without copying their payloads.
        serde_json::from_str(text).ok()
    }

    const fn overlay(&mut self, finish: Self) {
        self.tokens_in = self.tokens_in.overlay(finish.tokens_in);
        self.tokens_out = self.tokens_out.overlay(finish.tokens_out);
        self.cache_writes = self.cache_writes.overlay(finish.cache_writes);
        self.cache_reads = self.cache_reads.overlay(finish.cache_reads);
    }

    fn compact(self) -> Value {
        let mut counts = serde_json::Map::new();
        for (key, value) in [
            ("tokensIn", self.tokens_in),
            ("tokensOut", self.tokens_out),
            ("cacheWrites", self.cache_writes),
            ("cacheReads", self.cache_reads),
        ] {
            if let Some(value) = value.value() {
                counts.insert(key.into(), Value::from(value));
            }
        }
        Value::Object(counts)
    }
}

/// Match Cline's legacy `combineApiRequests` pass in physical message order.
/// Keep every transcript row and attach only the final four scalar counters
/// to each paired start row; finish rows are suppressed by token extraction.
pub(super) fn cline_legacy_usage_attachments(
    messages: &[Value],
) -> std::collections::BTreeMap<usize, Value> {
    let mut attachments = std::collections::BTreeMap::new();
    let mut pending: Option<(usize, ClineTokenCounts)> = None;
    for (index, message) in messages.iter().enumerate() {
        if message.get("type").and_then(Value::as_str) != Some("say") {
            continue;
        }
        match message.get("say").and_then(Value::as_str) {
            Some("api_req_started") if pending.is_none() => {
                pending = ClineTokenCounts::from_message(message).map(|counts| (index, counts));
            }
            Some("api_req_finished") => {
                if let Some((start, mut counts)) = pending.take() {
                    if let Some(finish) = ClineTokenCounts::from_message(message) {
                        counts.overlay(finish);
                    }
                    attachments.insert(start, counts.compact());
                }
            }
            _ => {}
        }
    }
    attachments
}

/// Cline's `getApiMetrics` sums these four independent buckets from usage-
/// carrying UI rows. Ordinary transcript text and context-window estimates
/// are not API usage, nor is a second copy on an `api_req_finished` row.
fn extract_cline_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    if extra.pointer("/cass/cline_sdk").and_then(Value::as_bool) == Some(true) {
        return extract_cline_sdk_tokens(extra, role);
    }
    let model_name = extra
        .pointer("/modelInfo/modelId")
        .or_else(|| extra.get("model"))
        .and_then(Value::as_str)
        .map(String::from);
    let provider = extra
        .pointer("/modelInfo/providerId")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            model_name
                .as_deref()
                .map(|name| normalize_model(name).provider)
        });
    let tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or_else(|| {
            extra
                .get("content")
                .and_then(Value::as_array)
                .map_or(0, |blocks| {
                    u32::try_from(
                        blocks
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("tool_use")
                            })
                            .count(),
                    )
                    .unwrap_or(u32::MAX)
                })
        });
    let mut usage = ExtractedTokenUsage {
        model_name,
        provider,
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        ..Default::default()
    };
    if extra.get("type").and_then(Value::as_str) != Some("say") {
        return usage;
    }
    match extra.get("say").and_then(Value::as_str) {
        Some("api_req_finished") => {
            usage.data_source = TokenDataSource::Suppressed;
            return usage;
        }
        Some("api_req_started" | "deleted_api_reqs" | "subagent_usage") => {}
        _ => return usage,
    }

    // An empty attachment is authoritative too: invalid finish fields
    // must not resurrect stale values from the original start payload.
    let counts = extra.pointer("/cass/token_usage").map_or_else(
        || ClineTokenCounts::from_message(extra),
        |compact| {
            compact
                .as_object()
                .and_then(|_| <ClineTokenCounts as serde::Deserialize>::deserialize(compact).ok())
        },
    );
    if let Some(counts) = counts {
        usage.input_tokens = counts.tokens_in.value();
        usage.output_tokens = counts.tokens_out.value();
        usage.cache_read_tokens = counts.cache_reads.value();
        usage.cache_creation_tokens = counts.cache_writes.value();
        if usage.has_token_data() {
            usage.data_source = TokenDataSource::Api;
        }
    }
    usage
}

/// SDK input counts include both cache buckets, unlike classic Cline UI
/// counters. Preserve the known full input if an impossible cache split would
/// otherwise inflate it. Metrics are stamped on native assistant turns only;
/// manifests and display-only bookkeeping never supply additional usage.
fn extract_cline_sdk_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let model_name = extra
        .pointer("/cass/model")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(String::from);
    let provider = extra
        .pointer("/cass/provider")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(String::from)
        .or_else(|| {
            model_name
                .as_deref()
                .map(|name| normalize_model(name).provider)
        });
    let tool_call_count = u32::try_from(
        extra
            .pointer("/cass/tool_call_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(u32::MAX);
    let mut usage = ExtractedTokenUsage {
        model_name,
        provider,
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        ..Default::default()
    };
    if extra.pointer("/cass/display_only").and_then(Value::as_bool) == Some(true) {
        usage.data_source = TokenDataSource::Suppressed;
        return usage;
    }
    if role != "assistant"
        || extra.pointer("/cass/role").and_then(Value::as_str) != Some("assistant")
    {
        return usage;
    }
    let metrics = extra.pointer("/cass/sdk_metrics");
    let read = |key| {
        metrics
            .and_then(|metrics| metrics.get(key))
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let input = read("inputTokens");
    let cache_read = read("cacheReadTokens");
    let cache_write = read("cacheWriteTokens");
    usage.set_inclusive_input(input, cache_read, cache_write);
    usage.output_tokens = read("outputTokens");
    if usage.has_token_data() {
        usage.data_source = TokenDataSource::Api;
    }
    usage
}

/// Native VS Code response summaries describe a whole turn. Only their output
/// total has consistent semantics across the recorded backends: `inputTokens`
/// can include or exclude the separately reported cache count. The connector
/// retains those source scalars under `cass.model_totals` for richer consumers.
fn extract_copilot_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    if (role == "tool" && extra.pointer("/cass/tool_result") == Some(&Value::Bool(true)))
        || (role == "system" && extra.pointer("/cass/response_error") == Some(&Value::Bool(true)))
    {
        return ExtractedTokenUsage {
            data_source: TokenDataSource::Suppressed,
            ..Default::default()
        };
    }
    if role != "assistant" {
        return ExtractedTokenUsage::default();
    }
    let tool_call_count = u32::try_from(
        extra
            .pointer("/cass/tool_call_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(u32::MAX);
    let mut usage = ExtractedTokenUsage {
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        ..Default::default()
    };
    if extra.pointer("/cass/usage_covered_by_turn") == Some(&Value::Bool(true)) {
        usage.data_source = TokenDataSource::Suppressed;
        return usage;
    }
    if extra
        .pointer("/cass/token_usage_scope")
        .and_then(Value::as_str)
        != Some("turn")
    {
        return usage;
    }
    let model_name = extra
        .pointer("/cass/model_totals")
        .and_then(Value::as_array)
        .and_then(|totals| {
            let first = totals.first()?.get("model")?.as_str()?;
            (!first.trim().is_empty()
                && totals
                    .iter()
                    .all(|total| total.get("model").and_then(Value::as_str) == Some(first)))
            .then(|| first.to_owned())
        });
    let provider = model_name
        .as_deref()
        .map(|name| normalize_model(name).provider);
    let output_tokens = extra
        .pointer("/cass/token_usage/output_tokens")
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    usage.model_name = model_name;
    usage.provider = provider;
    usage.output_tokens = output_tokens;
    if output_tokens.is_some() {
        usage.data_source = TokenDataSource::Api;
    }
    usage
}

/// Amp's native assistant snapshot has four disjoint usage buckets. Its
/// `totalInputTokens` already includes both cache buckets; context limits,
/// debug calls, and thread-wide totals are not additional message usage.
/// The vendor CLI maps these same native counters to its documented streaming
/// usage schema: <https://ampcode.com/docs/cli/streaming-json>.
pub(super) fn extract_amp_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    if role != "assistant" {
        return ExtractedTokenUsage::default();
    }
    let source = extra.get("usage");
    let read = |key: &str| {
        source
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let model_name = source
        .and_then(|usage| usage.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.trim().is_empty())
        .map(String::from);
    let provider = model_name
        .as_deref()
        .map(|model| normalize_model(model).provider);
    let tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or_else(|| {
            extra
                .get("content")
                .and_then(Value::as_array)
                .map_or(0, |blocks| {
                    u32::try_from(
                        blocks
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("tool_use")
                            })
                            .count(),
                    )
                    .unwrap_or(u32::MAX)
                })
        });
    let mut usage = ExtractedTokenUsage {
        model_name,
        provider,
        input_tokens: read("inputTokens"),
        output_tokens: read("outputTokens"),
        cache_read_tokens: read("cacheReadInputTokens"),
        cache_creation_tokens: read("cacheCreationInputTokens"),
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        ..Default::default()
    };
    if usage.has_token_data() {
        usage.data_source = TokenDataSource::Api;
    }
    usage
}

impl TokenDataSource {
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::Estimated => "estimated",
            Self::Suppressed => "suppressed",
        }
    }
}

/// Extracted token usage from a single message's raw data.
#[derive(Debug, Clone, Default)]
pub struct ExtractedTokenUsage {
    pub model_name: Option<String>,
    pub provider: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub thinking_tokens: Option<i64>,
    pub service_tier: Option<String>,
    pub has_tool_calls: bool,
    pub tool_call_count: u32,
    pub data_source: TokenDataSource,
}

impl ExtractedTokenUsage {
    /// Split a provider's inclusive input total into this API's additive buckets.
    fn set_inclusive_input(
        &mut self,
        input: Option<i64>,
        cache_read: Option<i64>,
        cache_write: Option<i64>,
    ) {
        let cached = cache_read
            .unwrap_or(0)
            .checked_add(cache_write.unwrap_or(0));
        if let Some(cached) = cached.filter(|cached| input.is_none_or(|n| *cached <= n)) {
            self.input_tokens = input.map(|n| n - cached);
            self.cache_read_tokens = cache_read;
            self.cache_creation_tokens = cache_write;
        } else {
            self.input_tokens = input;
            self.cache_read_tokens = None;
            self.cache_creation_tokens = None;
        }
    }

    /// Compute total tokens from all components.
    #[must_use]
    pub fn total_tokens(&self) -> Option<i64> {
        let mut total: i64 = 0;
        let mut has_any = false;
        for v in [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
        ]
        .into_iter()
        .flatten()
        {
            total = total.saturating_add(v);
            has_any = true;
        }
        if has_any { Some(total) } else { None }
    }

    /// Whether this extraction has any meaningful token data.
    #[must_use]
    pub const fn has_token_data(&self) -> bool {
        self.input_tokens.is_some()
            || self.output_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_creation_tokens.is_some()
    }
}

/// Normalized model identification.
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub family: String,
    pub tier: String,
    pub provider: String,
}

/// Normalize raw model strings into (family, tier, provider).
#[must_use]
pub fn normalize_model(raw: &str) -> ModelInfo {
    let lower = raw.to_lowercase();

    if lower.starts_with("claude") {
        let tier = if lower.contains("opus") {
            "opus"
        } else if lower.contains("sonnet") {
            "sonnet"
        } else if lower.contains("haiku") {
            "haiku"
        } else {
            "unknown"
        };
        return ModelInfo {
            family: "claude".into(),
            tier: tier.into(),
            provider: "anthropic".into(),
        };
    }

    if lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4") {
        return ModelInfo {
            family: "gpt".into(),
            tier: lower.split('-').next().unwrap_or(&lower).into(),
            provider: "openai".into(),
        };
    }

    if lower.starts_with("gpt") {
        let tier = lower.strip_prefix("gpt-").unwrap_or(&lower).to_string();
        return ModelInfo {
            family: "gpt".into(),
            tier,
            provider: "openai".into(),
        };
    }

    if lower.starts_with("gemini") {
        let tier = if lower.contains("flash") {
            "flash"
        } else if lower.contains("pro") {
            "pro"
        } else if lower.contains("ultra") {
            "ultra"
        } else {
            "unknown"
        };
        return ModelInfo {
            family: "gemini".into(),
            tier: tier.into(),
            provider: "google".into(),
        };
    }

    if lower.starts_with("mistral")
        || lower.starts_with("codestral")
        || lower.starts_with("devstral")
        || lower.starts_with("pixtral")
        || lower.starts_with("ministral")
    {
        return ModelInfo {
            family: "mistral".into(),
            tier: raw.to_string(),
            provider: "mistral".into(),
        };
    }

    if lower.starts_with("grok") {
        return ModelInfo {
            family: "grok".into(),
            tier: raw.to_string(),
            provider: "xai".into(),
        };
    }

    if lower.starts_with("kimi") || lower.starts_with("moonshot") {
        return ModelInfo {
            family: "kimi".into(),
            tier: raw.to_string(),
            provider: "moonshot".into(),
        };
    }

    if lower.starts_with("deepseek") {
        return ModelInfo {
            family: "deepseek".into(),
            tier: raw.to_string(),
            provider: "deepseek".into(),
        };
    }

    ModelInfo {
        family: "unknown".into(),
        tier: raw.to_string(),
        provider: "unknown".into(),
    }
}

/// Extract token usage from a Claude Code message's raw data.
#[must_use]
pub fn extract_claude_code_tokens(extra: &Value) -> ExtractedTokenUsage {
    let message = extra
        .get("message")
        .filter(|message| message.is_object())
        .unwrap_or(extra);
    let model_name = extra
        .pointer("/cass/model")
        .and_then(|v| v.as_str())
        .map(String::from)
        .or_else(|| {
            message
                .get("model")
                .or_else(|| extra.get("model"))
                .and_then(|v| v.as_str())
                .map(String::from)
        });

    let provider = model_name
        .as_deref()
        .map(|name| normalize_model(name).provider);

    let compact_usage = extra.pointer("/cass/token_usage");
    let usage_block = compact_usage.or_else(|| message.get("usage"));
    let input_tokens = usage_block
        .and_then(|u| u.get("input_tokens"))
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    let output_tokens = usage_block
        .and_then(|u| u.get("output_tokens"))
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    let cache_read_tokens = usage_block
        .and_then(|u| {
            u.get("cache_read_tokens")
                .or_else(|| u.get("cache_read_input_tokens"))
        })
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    let cache_creation_tokens = usage_block
        .and_then(|u| {
            u.get("cache_creation_tokens")
                .or_else(|| u.get("cache_creation_input_tokens"))
        })
        .and_then(Value::as_i64)
        .filter(|count| *count >= 0);
    let service_tier = usage_block
        .and_then(|u| u.get("service_tier"))
        .and_then(|v| v.as_str())
        .map(String::from);

    let has_api_data = input_tokens.is_some()
        || output_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_creation_tokens.is_some()
        || compact_usage
            .and_then(|usage| usage.get("data_source"))
            .and_then(|value| value.as_str())
            == Some("api");

    let compact_tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok());
    let (has_tool_calls, tool_call_count) = compact_tool_call_count.map_or_else(
        || {
            message
                .get("content")
                .and_then(|v| v.as_array())
                .map_or((false, 0), |content_arr| {
                    let count = content_arr
                        .iter()
                        .filter(|item| {
                            item.get("type").and_then(|t| t.as_str()) == Some("tool_use")
                        })
                        .count();
                    let count = u32::try_from(count).unwrap_or(u32::MAX);
                    (count > 0, count)
                })
        },
        |count| (count > 0, count),
    );

    ExtractedTokenUsage {
        model_name,
        provider,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens: None,
        service_tier,
        has_tool_calls,
        tool_call_count,
        data_source: if has_api_data {
            TokenDataSource::Api
        } else {
            TokenDataSource::Estimated
        },
    }
}

/// Codex includes cache reads/writes in input and reasoning in output. Keep the
/// native counters on the attachment and split cache only during extraction.
#[derive(Default)]
pub(super) struct CodexTokenCounts {
    input: Option<i64>,
    output: Option<i64>,
    cached: Option<i64>,
    cache_write: Option<i64>,
    reasoning: Option<i64>,
}

impl CodexTokenCounts {
    pub(super) fn from_block(block: &Value) -> Option<Self> {
        let read = |key: &str| block.get(key).and_then(Value::as_i64).filter(|n| *n >= 0);
        let counts = Self {
            input: read("input_tokens"),
            output: read("output_tokens").or_else(|| read("tokens")),
            cached: read("cached_input_tokens"),
            cache_write: read("cache_write_input_tokens"),
            reasoning: read("reasoning_output_tokens"),
        };
        (counts.input.is_some()
            || counts.output.is_some()
            || counts.cached.is_some()
            || counts.cache_write.is_some()
            || counts.reasoning.is_some())
        .then_some(counts)
    }

    pub(super) fn from_payload(payload: &Value) -> Option<Self> {
        // info.total_token_usage is cumulative and cannot be counted per call.
        payload
            .pointer("/info/last_token_usage")
            .and_then(Self::from_block)
            .or_else(|| Self::from_block(payload))
    }

    pub(super) fn attachment(&self) -> Value {
        let mut usage = serde_json::Map::new();
        for (name, count) in [
            ("input_tokens", self.input),
            ("output_tokens", self.output),
            ("cached_input_tokens", self.cached),
            ("cache_write_input_tokens", self.cache_write),
            ("reasoning_output_tokens", self.reasoning),
        ] {
            if let Some(count) = count {
                usage.insert(name.to_owned(), Value::from(count));
            }
        }
        usage.insert("data_source".to_owned(), Value::from("api"));
        Value::Object(usage)
    }
}

pub(super) fn codex_model(extra: &Value) -> Option<&str> {
    ["/model", "/cass/model", "/response/model"]
        .into_iter()
        .filter_map(|path| extra.pointer(path)?.as_str())
        .find(|model| !model.trim().is_empty())
        .or_else(|| {
            (extra.get("type").and_then(Value::as_str) == Some("token_usage_record"))
                .then(|| extra.pointer("/payload/model").and_then(Value::as_str))
                .flatten()
                .filter(|model| !model.trim().is_empty())
        })
}

/// Number of tool calls on a provider record before large-rollout compaction.
pub(super) fn codex_raw_tool_call_count(extra: &Value) -> u32 {
    let entry_type = extra.get("type").and_then(Value::as_str);
    let payload = extra.get("payload");
    let payload_type = payload.and_then(|p| p.get("type")).and_then(Value::as_str);
    let is_call = |kind| {
        matches!(
            kind,
            Some(
                "function_call"
                    | "custom_tool_call"
                    | "web_search_call"
                    | "image_generation_call"
                    | "local_shell_call"
                    | "tool_search_call"
            )
        )
    };
    if (entry_type == Some("response_item") && is_call(payload_type))
        || (entry_type == Some("event_msg") && payload_type == Some("tool_call"))
        || is_call(entry_type)
    {
        1
    } else {
        payload
            .and_then(|p| p.get("content"))
            .or_else(|| extra.get("content"))
            .and_then(Value::as_array)
            .map_or(0, |blocks| {
                u32::try_from(
                    blocks
                        .iter()
                        .filter(|block| {
                            matches!(
                                block.get("type").and_then(Value::as_str),
                                Some("tool_use" | "function_call" | "tool_call")
                            )
                        })
                        .count(),
                )
                .unwrap_or(u32::MAX)
            })
    }
}

/// Extract token usage from a Codex message's raw data.
#[must_use]
pub fn extract_codex_tokens(extra: &Value) -> ExtractedTokenUsage {
    let attached = extra.pointer("/cass/token_usage");
    let counts = attached.and_then(CodexTokenCounts::from_block).or_else(|| {
        match extra.get("type").and_then(Value::as_str) {
            Some("event_msg")
                if extra.pointer("/payload/type").and_then(Value::as_str)
                    == Some("token_count") =>
            {
                extra
                    .get("payload")
                    .and_then(CodexTokenCounts::from_payload)
            }
            // Only this completed response's usage is additive. The adjacent
            // turn/thread counters and total-only observations are cumulative.
            Some("token_usage_record") => extra
                .pointer("/payload/usage")
                .and_then(CodexTokenCounts::from_block),
            _ => None,
        }
    });
    let data_source = if counts.is_some()
        || attached
            .and_then(|usage| usage.get("data_source"))
            .and_then(Value::as_str)
            == Some("api")
    {
        TokenDataSource::Api
    } else {
        TokenDataSource::Estimated
    };
    let counts = counts.unwrap_or_default();
    let cache_read_tokens = counts
        .cached
        .filter(|cached| counts.input.is_none_or(|total| *cached <= total));
    let cache_creation_tokens = counts.cache_write.filter(|written| {
        counts
            .input
            .is_none_or(|total| *written <= total - cache_read_tokens.unwrap_or(0))
    });
    let input_tokens = counts
        .input
        .map(|total| total - cache_read_tokens.unwrap_or(0) - cache_creation_tokens.unwrap_or(0));
    let thinking_tokens = counts
        .reasoning
        .filter(|reasoning| counts.output.is_none_or(|total| *reasoning <= total));

    let model_name = codex_model(extra).map(String::from);
    let provider = extra
        .pointer("/cass/provider")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .map(String::from)
        .or_else(|| {
            model_name
                .as_deref()
                .map(|name| normalize_model(name).provider)
        });
    let tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or_else(|| codex_raw_tool_call_count(extra));

    ExtractedTokenUsage {
        model_name,
        provider,
        input_tokens,
        output_tokens: counts.output,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens,
        has_tool_calls: tool_call_count > 0,
        tool_call_count,
        data_source,
        ..Default::default()
    }
}

/// Normalize Gemini CLI's per-message `TokensSummary` into disjoint totals.
/// The prompt includes cached input; generated thoughts are additional output.
/// Tool-use prompt tokens are additional input. These semantics are documented
/// at <https://cloud.google.com/vertex-ai/generative-ai/docs/reference/rest/v1/GenerateContentResponse#UsageMetadata>.
fn extract_gemini_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let model_name = extra
        .get("model")
        .or_else(|| extra.pointer("/cass/model"))
        .or_else(|| extra.pointer("/message/model"))
        .or_else(|| extra.pointer("/modelConfig/modelName"))
        .or_else(|| extra.get("modelType"))
        .or_else(|| extra.get("modelID"))
        .and_then(Value::as_str)
        .map(String::from);
    let provider = model_name
        .as_deref()
        .map(|name| normalize_model(name).provider);
    let tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .unwrap_or_else(|| {
            u32::try_from(super::gemini::tool_call_count(extra)).unwrap_or(u32::MAX)
        });
    let mut extracted = ExtractedTokenUsage {
        model_name,
        provider,
        has_tool_calls: tool_call_count > 0,
        tool_call_count,
        ..Default::default()
    };
    if role != "assistant" {
        return extracted;
    }

    // Compaction preserves this same native shape, with numeric scalars only.
    let usage = extra.get("tokens");
    let read = |key| {
        usage
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let prompt = read("input");
    // An impossible cache subset must not inflate the known prompt or produce
    // negative input. Keep the prompt intact and decline that invalid split.
    let cached = read("cached").filter(|cached| prompt.is_none_or(|prompt| *cached <= prompt));
    let uncached = match (prompt, cached) {
        (Some(prompt), Some(cached)) => prompt.checked_sub(cached),
        (prompt, _) => prompt,
    };
    // Missing components remain missing unless another recorded component is
    // available. Never wrap/saturate an overflowing category into an API count.
    let add = |left: Option<i64>, right: Option<i64>| match (left, right) {
        (Some(left), Some(right)) => left.checked_add(right),
        (left, right) => left.or(right),
    };
    extracted.input_tokens = add(uncached, read("tool"));
    extracted.output_tokens = add(read("output"), read("thoughts"));
    extracted.cache_read_tokens = cached;
    // Informational subset of output_tokens; total_tokens() does not add it.
    extracted.thinking_tokens = read("thoughts");
    if extracted.has_token_data() {
        extracted.data_source = TokenDataSource::Api;
    }
    // `total` alone cannot identify input/output categories. Preserve it in
    // metadata, but do not use it to invent a missing split or residual count.
    extracted
}

fn qwen_tool_call_count(extra: &Value) -> u32 {
    if let Some(count) = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
    {
        return u32::try_from(count).unwrap_or(u32::MAX);
    }
    let count = extra
        .pointer("/message/parts")
        .and_then(Value::as_array)
        .map_or(0, |parts| {
            parts
                .iter()
                .filter(|part| {
                    part.pointer("/functionCall/name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.trim().is_empty())
                })
                .count()
        });
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// V0's transcript reader assigns a native response to exactly one action.
/// The stored buckets are already disjoint; display siblings keep their model
/// and invocations while contributing neither API tokens nor an estimate.
fn apply_openhands_usage(extracted: &mut ExtractedTokenUsage, extra: &Value) {
    let Some(usage) = extra
        .pointer("/cass/openhands_usage")
        .filter(|usage| usage["source"] == "openhands_v0_model_response")
    else {
        return;
    };
    if usage["data_source"] == "suppressed" {
        extracted.data_source = TokenDataSource::Suppressed;
        return;
    }
    if usage["data_source"] != "api" {
        return;
    }
    let read = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let (Some(input), Some(output)) = (read("input_tokens"), read("output_tokens")) else {
        return;
    };
    extracted.input_tokens = Some(input);
    extracted.output_tokens = Some(output);
    extracted.cache_read_tokens = read("cache_read_tokens");
    extracted.cache_creation_tokens = read("cache_creation_tokens");
    extracted.thinking_tokens = read("thinking_tokens");
    extracted.data_source = TokenDataSource::Api;
}

/// Qwen uses Google's usage shape for several providers, including `OpenAI`.
/// Those conversions preserve reasoning inside candidates and can estimate
/// `thoughtsTokenCount`, so thoughts cannot be added unconditionally.
fn extract_qwen_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let model_name = extra
        .get("model")
        .or_else(|| extra.pointer("/cass/model"))
        .or_else(|| extra.pointer("/message/model"))
        .or_else(|| extra.pointer("/modelConfig/modelName"))
        .or_else(|| extra.get("modelType"))
        .or_else(|| extra.get("modelID"))
        .and_then(Value::as_str)
        .map(String::from);
    let provider = model_name
        .as_deref()
        .map(|name| normalize_model(name).provider);
    let tool_call_count = qwen_tool_call_count(extra);
    let mut extracted = ExtractedTokenUsage {
        model_name,
        provider,
        has_tool_calls: tool_call_count > 0,
        tool_call_count,
        ..Default::default()
    };
    if role != "assistant" {
        return extracted;
    }

    let native = extra
        .get("usageMetadata")
        .or_else(|| extra.pointer("/cass/usage"));
    let usage = native.or_else(|| extra.get("tokens"));
    let value = |native_key, legacy_key| {
        usage.and_then(|usage| {
            usage.get(if native.is_some() {
                native_key
            } else {
                legacy_key
            })
        })
    };
    let read = |native_key, legacy_key| {
        value(native_key, legacy_key)
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let prompt = read("promptTokenCount", "input");
    let candidates = read("candidatesTokenCount", "output");
    let has_primary_counts = prompt.is_some() || candidates.is_some();
    // OpenAI's total-only conversion materializes auxiliary zeroes despite
    // omitting input/output. Those zeroes do not establish a usable breakdown.
    let cached = read("cachedContentTokenCount", "cached")
        .filter(|cached| has_primary_counts || *cached > 0)
        .filter(|cached| prompt.is_none_or(|prompt| *cached <= prompt));
    let tool =
        read("toolUsePromptTokenCount", "tool").filter(|tool| has_primary_counts || *tool > 0);
    let uncached = match (prompt, cached) {
        (Some(prompt), Some(cached)) => prompt.checked_sub(cached),
        (prompt, _) => prompt,
    };
    extracted.input_tokens = match (uncached, tool) {
        (Some(input), Some(tool)) => input.checked_add(tool),
        (input, tool) => input.or(tool),
    };
    extracted.cache_read_tokens = cached;
    extracted.output_tokens = candidates;

    // Only a complete, consistent recorded total can establish that thoughts
    // are separate. Never infer a residual or guess overlap from model names.
    let tool_for_total = if value("toolUsePromptTokenCount", "tool").is_none() {
        Some(0)
    } else {
        tool
    };
    let base_total = prompt
        .zip(candidates)
        .and_then(|(prompt, candidates)| prompt.checked_add(candidates))
        .zip(tool_for_total)
        .and_then(|(base, tool)| base.checked_add(tool));
    if let (Some(base), Some(thoughts), Some(total)) = (
        base_total,
        read("thoughtsTokenCount", "thoughts"),
        read("totalTokenCount", "total"),
    ) && base != total
        && base.checked_add(thoughts) == Some(total)
    {
        extracted.output_tokens = candidates.and_then(|output| output.checked_add(thoughts));
    }
    // The serialized record lacks provenance for locally estimated thoughts.
    // Leave thinking_tokens unset even when total reconciliation is possible.
    if extracted.has_token_data() {
        extracted.data_source = TokenDataSource::Api;
    }
    extracted
}

/// The connector and raw-data extractor must agree on valid call identities.
/// Empty or malformed aliases do not mask a later valid spelling.
pub(super) fn antigravity_tool_name(call: &Value) -> Option<&str> {
    ["/name", "/tool_name", "/function/name"]
        .into_iter()
        .find_map(|path| {
            call.pointer(path)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
        })
}

pub(super) fn antigravity_tool_call_id(call: &Value) -> Option<&str> {
    ["/id", "/call_id", "/tool_call_id"]
        .into_iter()
        .find_map(|path| {
            call.pointer(path)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
        })
}

fn antigravity_tool_call_count(extra: &Value) -> u32 {
    if let Some(count) = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
    {
        return u32::try_from(count).unwrap_or(u32::MAX);
    }
    if extra.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call") {
        return 1;
    }
    let mut seen_ids = std::collections::HashSet::new();
    let count = extra
        .get("tool_calls")
        .and_then(Value::as_array)
        .map_or(0, |calls| {
            calls
                .iter()
                .filter(|call| {
                    antigravity_tool_name(call).is_some()
                        && antigravity_tool_call_id(call).is_none_or(|id| seen_ids.insert(id))
                })
                .count()
        });
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Extract token usage from an Antigravity message's raw or normalized `extra` data.
///
/// Antigravity's `input_tokens` are uncached input, independent of cache reads
/// (which can exceed input). Preserve missing buckets and reported zeroes; do
/// not infer an input/output split or add reasoning to the reported output.
#[must_use]
pub fn extract_antigravity_tokens(extra: &Value) -> ExtractedTokenUsage {
    let read_text = |paths: &[&str]| {
        paths.iter().find_map(|path| {
            extra
                .pointer(path)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(String::from)
        })
    };
    // Keep the metadata fallbacks formerly provided by the generic extractor.
    let model_name = read_text(&[
        "/model",
        "/cass/model",
        "/message/model",
        "/modelConfig/modelName",
        "/modelInfo/modelName",
        "/modelType",
        "/modelID",
        "/model_name",
        "/_meta/modelId",
        "/metadata/model_slug",
        "/data/model",
        "/payload/model",
        "/session_state/model_info/model_id",
    ]);
    let provider = read_text(&[
        "/provider",
        "/provider_name",
        "/message/provider",
        "/modelInfo/provider",
        "/cass/provider",
    ])
    .or_else(|| {
        model_name
            .as_deref()
            .map(|name| normalize_model(name).provider)
    });
    let usage = extra
        .get("usage")
        .filter(|value| value.is_object())
        .unwrap_or(extra);
    let read = |key| {
        usage
            .get(key)
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let input_tokens = read("input_tokens");
    let output_tokens = read("output_tokens");
    let cache_read_tokens = read("cache_read_tokens");
    let cache_creation_tokens =
        read("cache_write_tokens").or_else(|| read("cache_creation_tokens"));
    let thinking_tokens = read("reasoning_tokens").or_else(|| read("thinking_tokens"));
    let has_api_data = input_tokens.is_some()
        || output_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_creation_tokens.is_some()
        || thinking_tokens.is_some();

    let tool_call_count = antigravity_tool_call_count(extra);
    ExtractedTokenUsage {
        model_name,
        provider,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens,
        has_tool_calls: tool_call_count > 0,
        tool_call_count,
        data_source: if has_api_data {
            TokenDataSource::Api
        } else {
            TokenDataSource::Estimated
        },
        ..Default::default()
    }
}

/// Estimate tokens from content length for agents that do not provide token data.
#[must_use]
pub fn estimate_tokens_from_content(content: &str, role: &str) -> ExtractedTokenUsage {
    let char_count = i64::try_from(content.len()).unwrap_or(i64::MAX);
    let estimated = char_count / 4;

    let mut usage = ExtractedTokenUsage {
        data_source: TokenDataSource::Estimated,
        ..Default::default()
    };

    if role == "user" {
        usage.input_tokens = Some(estimated);
    } else {
        usage.output_tokens = Some(estimated);
    }

    usage
}

fn extract_opencode_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let model_name = first_nonblank_string(
        extra,
        &[
            "/modelID",
            "/model",
            "/model/id",
            "/model/modelID",
            "/cass/model",
        ],
    )
    .map(str::trim)
    .map(String::from);
    let provider = first_nonblank_string(
        extra,
        &[
            "/providerID",
            "/provider",
            "/model/providerID",
            "/model/provider",
            "/cass/provider",
        ],
    )
    .map(str::trim)
    .map(String::from)
    .or_else(|| {
        model_name
            .as_deref()
            .map(|name| normalize_model(name).provider)
    });
    let tool_call_count = u32::try_from(
        extra
            .pointer("/cass/tool_call_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(u32::MAX);
    let mut extracted = ExtractedTokenUsage {
        model_name,
        provider,
        has_tool_calls: tool_call_count > 0,
        tool_call_count,
        ..Default::default()
    };
    if !matches!(role, "assistant" | "agent") {
        return extracted;
    }

    if let Some(tokens) = extra
        .get("tokens")
        .filter(|v| v.is_object())
        .or_else(|| extra.get("usage").filter(|v| v.is_object()))
    {
        let read_nonneg = |ptr: &str| {
            tokens
                .pointer(ptr)
                .and_then(Value::as_i64)
                .filter(|v| *v >= 0)
        };
        let input = read_nonneg("/input").or_else(|| read_nonneg("/input_tokens"));
        let output = read_nonneg("/output").or_else(|| read_nonneg("/output_tokens"));
        let reasoning = read_nonneg("/reasoning").or_else(|| read_nonneg("/reasoning_tokens"));
        let cache_read = read_nonneg("/cache/read")
            .or_else(|| read_nonneg("/cacheRead"))
            .or_else(|| read_nonneg("/cache_read_tokens"));
        let cache_write = read_nonneg("/cache/write")
            .or_else(|| read_nonneg("/cacheWrite"))
            .or_else(|| read_nonneg("/cache_creation_tokens"));

        // OpenCode zero-initializes `tokens` on message creation and populates
        // real counts when the step completes; require at least one positive
        // count so unpopulated zero-initialized structs still fall back to
        // content estimation.
        let has_positive_api_count = [input, output, reasoning, cache_read, cache_write]
            .into_iter()
            .flatten()
            .any(|v| v > 0);
        if has_positive_api_count {
            extracted.input_tokens = input;
            extracted.output_tokens = output;
            extracted.thinking_tokens = reasoning;
            extracted.cache_read_tokens = cache_read;
            extracted.cache_creation_tokens = cache_write;
            extracted.data_source = TokenDataSource::Api;
        }
    }
    extracted
}

/// `ZCode` records model-call counters on assistant messages. A turn's summary
/// is attached by the connector only when that turn has no direct counters.
/// User/tool rows and covered intermediate replies never add token estimates
/// to those model-call totals. Reasoning is retained as a subset of output.
fn extract_zcode_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let tokens = extra
        .pointer("/cass/token_usage")
        .or_else(|| extra.get("tokens"));
    let read = |path: &str| {
        tokens
            .and_then(|tokens| tokens.pointer(path))
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    let model_name = extra
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let provider = extra
        .get("providerId")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            model_name
                .as_deref()
                .map(|model| normalize_model(model).provider)
        });
    let tool_call_count = u32::try_from(
        extra
            .pointer("/cass/tool_call_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
    .unwrap_or(u32::MAX);
    let mut usage = ExtractedTokenUsage {
        model_name,
        provider,
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        ..Default::default()
    };
    if !matches!(role, "assistant" | "agent") {
        usage.data_source = TokenDataSource::Suppressed;
        return usage;
    }
    usage.input_tokens = read("/input");
    usage.output_tokens = read("/output");
    usage.thinking_tokens = read("/reasoning");
    usage.cache_read_tokens = read("/cache/read");
    usage.cache_creation_tokens = read("/cache/write");
    if usage.has_token_data() {
        usage.data_source = TokenDataSource::Api;
    } else if extra
        .pointer("/cass/usage_covered_by_turn")
        .and_then(Value::as_bool)
        == Some(true)
    {
        usage.data_source = TokenDataSource::Suppressed;
    }
    usage
}

/// Goose persists per-reply usage under message metadata. Its input count
/// includes both cache buckets; this API exposes disjoint additive buckets.
/// The pinned native contract is recorded in tests/goose_token_usage.rs.
fn extract_goose_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    let first_string = |paths: &[&str]| {
        paths
            .iter()
            .filter_map(|path| extra.pointer(path).and_then(Value::as_str))
            .find(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };
    let model_name = first_string(&[
        "/metadata/inference/resolvedModel",
        "/metadata/inference/requestedModel",
        "/model",
        "/cass/model",
        "/message/model",
        "/modelConfig/modelName",
        "/modelInfo/modelName",
        "/modelType",
        "/modelID",
        "/model_name",
        "/_meta/modelId",
        "/metadata/model_slug",
        "/data/model",
        "/payload/model",
        "/session_state/model_info/model_id",
    ]);
    let provider = first_string(&[
        "/metadata/inference/provider",
        "/provider",
        "/provider_name",
        "/message/provider",
        "/modelInfo/provider",
        "/cass/provider",
    ])
    .or_else(|| {
        model_name
            .as_deref()
            .map(|model| normalize_model(model).provider)
    });
    let mut extracted = ExtractedTokenUsage {
        model_name,
        provider,
        ..Default::default()
    };
    // The producer attaches usage to the last assistant reply, never a user
    // prompt or tool response. Session/compaction ledger totals are separate.
    if role != "assistant" {
        return extracted;
    }
    extracted.tool_call_count = goose_tool_call_count(extra);
    extracted.has_tool_calls = extracted.tool_call_count > 0;
    let usage = extra.pointer("/metadata/usage");
    let count = |key: &str| {
        usage
            .and_then(|value| value.get(key))
            .and_then(Value::as_i64)
            .filter(|count| *count >= 0)
    };
    extracted.input_tokens = count("inputTokens");
    extracted.output_tokens = count("outputTokens");
    extracted.cache_read_tokens = count("cacheReadTokens");
    extracted.cache_creation_tokens = count("cacheWriteTokens");
    if let Some(inclusive_input) = extracted.input_tokens {
        let uncached = extracted
            .cache_read_tokens
            .unwrap_or(0)
            .checked_add(extracted.cache_creation_tokens.unwrap_or(0))
            .and_then(|cached| inclusive_input.checked_sub(cached))
            .filter(|uncached| *uncached >= 0);
        if let Some(uncached) = uncached {
            extracted.input_tokens = Some(uncached);
        } else {
            // An impossible breakdown cannot manufacture tokens above the
            // recorded total. Retain the inclusive input without subdivision.
            extracted.cache_read_tokens = None;
            extracted.cache_creation_tokens = None;
        }
    }
    if extracted.has_token_data() {
        extracted.data_source = TokenDataSource::Api;
    }
    extracted
}

fn goose_tool_call_count(extra: &Value) -> u32 {
    if let Some(count) = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
    {
        return count;
    }
    let native = extra
        .get("content")
        .and_then(Value::as_array)
        .map_or(0, |blocks| {
            blocks
                .iter()
                .filter(|block| {
                    if block.get("type").and_then(Value::as_str) != Some("toolRequest") {
                        return false;
                    }
                    block.get("toolCall").is_some_and(|call| {
                        call.get("status").and_then(Value::as_str) != Some("error")
                            && call
                                .get("value")
                                .unwrap_or(call)
                                .get("name")
                                .and_then(Value::as_str)
                                .is_some_and(|name| !name.trim().is_empty())
                    })
                })
                .count()
        });
    let count = if native == 0 {
        extra
            .get("tool_calls")
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    } else {
        native
    };
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Extract token usage from a message, dispatching by agent type.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn extract_tokens_for_agent(
    agent_slug: &str,
    extra: &Value,
    content: &str,
    role: &str,
) -> ExtractedTokenUsage {
    let resolved_slug = crate::canonical_connector_slug(agent_slug).unwrap_or(agent_slug);
    let extracted = match resolved_slug {
        "claude_code" | "claude" => extract_claude_code_tokens(extra),
        "windsurf" => {
            let invoked = role == "assistant"
                && extra
                    .pointer("/cass/tool_call_count")
                    .and_then(Value::as_u64)
                    == Some(1);
            ExtractedTokenUsage {
                has_tool_calls: invoked,
                tool_call_count: u32::from(invoked),
                ..Default::default()
            }
        }
        "codex" => extract_codex_tokens(extra),
        "dsh" => extract_dsh_tokens(extra),
        "maka" => extract_maka_tokens(extra),
        "alma" => extract_alma_tokens(extra, role),
        "zcode" => extract_zcode_tokens(extra, role),
        "gemini" => extract_gemini_tokens(extra, role),
        "qwen" => extract_qwen_tokens(extra, role),
        "cline" => extract_cline_tokens(extra, role),
        "continue" => super::continue_dev::extract_tokens(extra, role),
        "copilot" | "github-copilot" | "copilot_vscode" => extract_copilot_tokens(extra, role),
        "amp" => extract_amp_tokens(extra, role),
        "opencode" => extract_opencode_tokens(extra, role),
        "goose" => extract_goose_tokens(extra, role),
        // Python Kimi records child events both in the child's native wire
        // file and as searchable relays in its parent. Relayed copies retain
        // scoped informational reports, never additive tokens or calls.
        "kimi" if extra.pointer("/cass/subagent/relayed") == Some(&Value::Bool(true)) => {
            ExtractedTokenUsage {
                data_source: TokenDataSource::Suppressed,
                ..Default::default()
            }
        }
        // Both Kimi runtimes attach one step report to its owning assistant.
        // Older records expose ambiguous cache fields using different names.
        "kimi" => {
            let usage = extra.pointer("/cass/token_usage");
            let model_name = first_nonblank_string(
                extra,
                &[
                    "/model",
                    "/cass/model",
                    "/cass/token_usage/model",
                    "/message/model",
                    "/message/payload/model",
                    "/event/model",
                ],
            )
            .map(String::from);
            let provider = first_nonblank_string(
                extra,
                &[
                    "/provider",
                    "/cass/provider",
                    "/cass/token_usage/provider",
                    "/message/provider",
                ],
            )
            .map(String::from)
            .or_else(|| {
                model_name
                    .as_deref()
                    .map(|name| normalize_model(name).provider)
            });
            let read = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_i64);
            let input_tokens = read("input_other").or_else(|| read("input_tokens"));
            let output_tokens = read("output_tokens");
            let tool_call_count = extra
                .pointer("/cass/tool_call_count")
                .and_then(Value::as_u64)
                .and_then(|count| u32::try_from(count).ok())
                .unwrap_or_else(|| {
                    let is_tool_call = extra.pointer("/message/type").and_then(Value::as_str)
                        == Some("ToolCall")
                        || extra.pointer("/event/type").and_then(Value::as_str)
                            == Some("tool.call");
                    u32::from(is_tool_call)
                });
            ExtractedTokenUsage {
                model_name,
                provider,
                input_tokens,
                output_tokens,
                cache_read_tokens: read("input_cache_read"),
                cache_creation_tokens: read("input_cache_creation"),
                has_tool_calls: tool_call_count > 0,
                tool_call_count,
                data_source: if input_tokens.is_some() || output_tokens.is_some() {
                    TokenDataSource::Api
                } else {
                    TokenDataSource::Estimated
                },
                ..Default::default()
            }
        }
        "antigravity" => {
            let mut usage = extract_antigravity_tokens(extra);
            // Older normalized tool messages may only carry the step type.
            // An explicit count, including zero, remains authoritative.
            if usage.tool_call_count == 0
                && extra
                    .pointer("/cass/tool_call_count")
                    .and_then(Value::as_u64)
                    .is_none()
                && role == "tool"
                && extra.get("agy_type").is_some()
            {
                usage.tool_call_count = 1;
                usage.has_tool_calls = true;
            }
            // A reasoning-only record is reported API usage even without an
            // additive input/output breakdown. Do not replace it with an estimate.
            if usage.data_source == TokenDataSource::Api {
                return usage;
            }
            usage
        }
        // Prime Agent assistant messages and auxiliary billed calls carry a usage block
        // (`input`/`output`/`cacheRead`/`cacheWrite`), which the connector
        // preserves under `extra.usage`. Child-usage attribution entries are
        // deliberately NOT summed here: Prime folds them into the parent
        // assistant aggregate on reload, so counting them again would double
        // count.
        "prime_agent" => {
            let model_name = extra
                .get("model")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(String::from);
            let provider = extra
                .get("provider")
                .and_then(|v| v.as_str())
                .filter(|value| !value.trim().is_empty())
                .map(String::from)
                .or_else(|| {
                    model_name
                        .as_deref()
                        .map(|name| normalize_model(name).provider)
                });
            let usage = extra.get("usage");
            let read = |key: &str| {
                usage
                    .and_then(|u| u.get(key))
                    .and_then(Value::as_i64)
                    .filter(|count| *count >= 0)
            };
            let input_tokens = read("input");
            let output_tokens = read("output");
            let cache_read_tokens = read("cacheRead");
            let cache_creation_tokens = read("cacheWrite");
            let tool_call_count = extra
                .pointer("/cass/tool_call_count")
                .and_then(Value::as_u64)
                .and_then(|count| u32::try_from(count).ok())
                .unwrap_or_else(|| {
                    extra
                        .get("content")
                        .and_then(Value::as_array)
                        .map_or(0, |blocks| {
                            u32::try_from(
                                blocks
                                    .iter()
                                    .filter(|b| {
                                        b.get("type").and_then(Value::as_str) == Some("toolCall")
                                    })
                                    .count(),
                            )
                            .unwrap_or(u32::MAX)
                        })
                });
            let has_api_data = input_tokens.is_some()
                || output_tokens.is_some()
                || cache_read_tokens.is_some()
                || cache_creation_tokens.is_some();
            ExtractedTokenUsage {
                model_name,
                provider,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                has_tool_calls: tool_call_count > 0,
                tool_call_count,
                data_source: if has_api_data {
                    TokenDataSource::Api
                } else {
                    TokenDataSource::Estimated
                },
                ..Default::default()
            }
        }
        // Pi-family (pi-mono and Oh My Pi) assistant messages carry pi's
        // exact `usage` block (`input`/`output`/`cacheRead`/`cacheWrite`,
        // with `reasoning` already folded into `output`) inside the raw
        // entry at `extra.message.usage`. Compaction and branch-summary
        // entries and standalone operation-usage records carry their separate
        // reported consumption at `extra.usage`; pi counts each once.
        //
        // Pi durable (`pi_durable`) and OpenClaw (`openclaw` and qualified
        // `openclaw/<agent>` slugs) keep the same pi-ai assistant message
        // under `extra.message`.
        slug if matches!(
            slug,
            "pi_agent" | "omp" | "pi_durable" | "bonsai" | "openclaw" | "mcode"
        ) || slug.starts_with("openclaw/") =>
        {
            let entry_type = extra.get("type").and_then(Value::as_str);
            let usage_scope = extra
                .pointer("/cass/token_usage_scope")
                .and_then(Value::as_str);
            let display_only = slug == "bonsai" && usage_scope == Some("bonsai_v4_display");
            let ledger_adjustment = slug == "bonsai"
                && usage_scope == Some("bonsai_v4_ledger")
                && extra.get("adjustment").and_then(Value::as_bool) == Some(true);
            let is_assistant =
                extra.pointer("/message/role").and_then(Value::as_str) == Some("assistant");
            let usage = match (display_only, entry_type) {
                (true, _) => None,
                (false, Some("compaction" | "branch_summary" | "usage" | "model_usage")) => {
                    extra.get("usage")
                }
                _ if is_assistant => extra.pointer("/message/usage"),
                _ => None,
            };
            let model_name =
                first_nonblank_string(extra, &["/message/model", "/cass/model", "/model"])
                    .map(String::from);
            let provider =
                first_nonblank_string(extra, &["/message/provider", "/cass/provider", "/provider"])
                    .map(String::from)
                    .or_else(|| {
                        model_name
                            .as_deref()
                            .map(|name| normalize_model(name).provider)
                    });
            let read = |key: &str| {
                usage
                    .and_then(|u| u.get(key))
                    .and_then(Value::as_i64)
                    .filter(|count| *count >= 0 || ledger_adjustment)
            };
            let input_tokens = read("input");
            let output_tokens = read("output");
            let tool_call_count = extra
                .pointer("/cass/tool_call_count")
                .and_then(Value::as_u64)
                .and_then(|count| u32::try_from(count).ok())
                .unwrap_or_else(|| {
                    u32::try_from(
                        extra
                            .pointer("/message/content")
                            .and_then(Value::as_array)
                            .map_or(0, |blocks| {
                                blocks
                                    .iter()
                                    .filter(|b| {
                                        b.get("type").and_then(Value::as_str) == Some("toolCall")
                                    })
                                    .count()
                            }),
                    )
                    .unwrap_or(u32::MAX)
                });
            let cache_read_tokens = read("cacheRead");
            let cache_creation_tokens = read("cacheWrite");
            let has_api_data = input_tokens.is_some()
                || output_tokens.is_some()
                || cache_read_tokens.is_some()
                || cache_creation_tokens.is_some();
            ExtractedTokenUsage {
                model_name,
                provider,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                has_tool_calls: tool_call_count > 0,
                tool_call_count,
                data_source: if display_only {
                    TokenDataSource::Suppressed
                } else if has_api_data {
                    TokenDataSource::Api
                } else {
                    TokenDataSource::Estimated
                },
                ..Default::default()
            }
        }
        // Shelley: the connector preserves direct llm.Usage under
        // `extra.usage` (snake_case fields) and marks fork-copied rows with
        // `extra.fork_copied` so their already-counted usage is neither
        // re-counted nor re-estimated. Indirect `other_usage` entries are
        // deliberately NOT summed here: they are heterogeneous purposed calls
        // preserved as metadata only.
        "shelley" => {
            if extra
                .get("fork_copied")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                ExtractedTokenUsage {
                    data_source: TokenDataSource::Suppressed,
                    ..Default::default()
                }
            } else {
                let usage = extra.get("usage");
                let read = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_i64);
                let model_name = extra
                    .get("model_name")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| {
                        usage
                            .and_then(|u| u.get("model"))
                            .and_then(Value::as_str)
                            .map(String::from)
                    });
                let provider = model_name
                    .as_deref()
                    .map(|name| normalize_model(name).provider);
                let input_tokens = read("input_tokens");
                let output_tokens = read("output_tokens");
                let cache_read_tokens = read("cache_read_input_tokens");
                let cache_creation_tokens = read("cache_creation_input_tokens");
                let tool_call_count = u32::try_from(
                    extra
                        .pointer("/cass/tool_call_count")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                )
                .unwrap_or(u32::MAX);
                let has_api = input_tokens.is_some() || output_tokens.is_some();
                ExtractedTokenUsage {
                    model_name,
                    provider,
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_creation_tokens,
                    has_tool_calls: tool_call_count > 0,
                    tool_call_count,
                    data_source: if has_api {
                        TokenDataSource::Api
                    } else {
                        TokenDataSource::Estimated
                    },
                    ..Default::default()
                }
            }
        }
        "cursor" | "factory" | "grok" | "vibe" | "clawdbot" | "codebuff" | "copilot_cli"
        | "hermes" | "devin" | "chatgpt" | "kiro" | "muse" | "openhands" | "aider" | "grok_bot"
        | "craft_agent" | "t3code" => {
            let model_name = first_nonblank_string(
                extra,
                &[
                    "/model",
                    "/cass/model",
                    "/message/model",
                    "/modelConfig/modelName",
                    "/modelInfo/modelName",
                    "/modelType",
                    "/modelID",
                    "/model_name",
                    "/_meta/modelId",
                    "/metadata/model_slug",
                    "/data/model",
                    "/payload/model",
                    "/session_state/model_info/model_id",
                ],
            )
            .map(String::from);
            let provider = first_nonblank_string(
                extra,
                &[
                    "/provider",
                    "/provider_name",
                    "/message/provider",
                    "/modelInfo/provider",
                    "/cass/provider",
                ],
            )
            .map(String::from)
            .or_else(|| {
                model_name
                    .as_deref()
                    .map(|name| normalize_model(name).provider)
            });
            let tool_call_count = extra
                .pointer("/cass/tool_call_count")
                .and_then(Value::as_u64)
                .and_then(|count| u32::try_from(count).ok())
                .unwrap_or_else(|| {
                    if extra.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call")
                        || (role == "tool" && extra.get("agy_type").is_some())
                    {
                        1
                    } else if extra.get("role").and_then(Value::as_str) == Some("assistant") {
                        extra
                            .get("tool_calls")
                            .and_then(Value::as_array)
                            .map_or(0, |calls| {
                                u32::try_from(
                                    calls
                                        .iter()
                                        .filter(|call| {
                                            call.as_object().is_some_and(|obj| {
                                                matches!(obj.get("type"), None | Some(Value::Null))
                                                    || obj.get("type").and_then(Value::as_str)
                                                        == Some("function")
                                            }) && call
                                                .pointer("/function/name")
                                                .and_then(Value::as_str)
                                                .is_some_and(|name| !name.trim().is_empty())
                                        })
                                        .count(),
                                )
                                .unwrap_or(u32::MAX)
                            })
                    } else {
                        0
                    }
                });
            let mut extracted = ExtractedTokenUsage {
                model_name,
                provider,
                has_tool_calls: tool_call_count > 0,
                tool_call_count,
                ..Default::default()
            };
            if resolved_slug == "openhands" {
                apply_openhands_usage(&mut extracted, extra);
            }
            extracted
        }
        // Crush and Muse record API token counters only at the session level
        // (`conversation.metadata.prompt_tokens`/`completion_tokens` for Crush;
        // `conversation.metadata.usage` for Muse, because Muse's
        // `model_completed` events have no message correlation ID). Per-message
        // extraction therefore preserves Crush's recorded model/provider and
        // falls back to content estimation rather than double-counting session
        // totals across every assistant turn.
        "crush" => {
            let model_name = extra
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(String::from);
            let provider = extra
                .get("provider")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .or_else(|| {
                    model_name
                        .as_deref()
                        .map(|name| normalize_model(name).provider)
                });
            let tool_call_count = u32::try_from(
                extra
                    .pointer("/cass/tool_call_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            )
            .unwrap_or(u32::MAX);
            ExtractedTokenUsage {
                model_name,
                provider,
                has_tool_calls: tool_call_count > 0,
                tool_call_count,
                ..Default::default()
            }
        }
        _ => ExtractedTokenUsage::default(),
    };

    if matches!(extracted.data_source, TokenDataSource::Suppressed) {
        // Explicit suppressed state: no API data AND no content-based
        // estimation fallback.
        return extracted;
    }

    if !extracted.has_token_data() && extracted.thinking_tokens.is_none() && !content.is_empty() {
        let mut estimated = estimate_tokens_from_content(content, role);
        estimated.model_name = extracted.model_name;
        estimated.provider = extracted.provider;
        estimated.has_tool_calls = extracted.has_tool_calls;
        estimated.tool_call_count = extracted.tool_call_count;
        estimated.service_tier = extracted.service_tier;
        return estimated;
    }

    extracted
}

/// Alma stores Vercel AI SDK usage on individual assistant messages. Cache
/// reads and writes are subsets of input, and reasoning is a subset of output.
fn extract_alma_tokens(extra: &Value, role: &str) -> ExtractedTokenUsage {
    if role != "assistant" {
        return ExtractedTokenUsage::default();
    }
    let model_name = extra["model"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let tool_call_count = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
    let count = |path| {
        extra["usage"]
            .pointer(path)
            .and_then(Value::as_i64)
            .filter(|n| *n >= 0)
    };
    let mut usage = ExtractedTokenUsage {
        provider: model_name
            .as_deref()
            .map(|model| normalize_model(model).provider),
        model_name,
        tool_call_count,
        has_tool_calls: tool_call_count > 0,
        output_tokens: count("/outputTokens").or_else(|| count("/completionTokens")),
        thinking_tokens: count("/outputTokenDetails/reasoningTokens")
            .or_else(|| count("/reasoningTokens")),
        ..Default::default()
    };
    let cache_read =
        count("/inputTokenDetails/cacheReadTokens").or_else(|| count("/cachedInputTokens"));
    let cache_write = count("/inputTokenDetails/cacheWriteTokens");
    if let Some(input) = count("/inputTokens").or_else(|| count("/promptTokens")) {
        usage.set_inclusive_input(Some(input), cache_read, cache_write);
    } else {
        usage.input_tokens = count("/inputTokenDetails/noCacheTokens");
        usage.cache_read_tokens = cache_read;
        usage.cache_creation_tokens = cache_write;
    }
    if usage.has_token_data() || usage.thinking_tokens.is_some() {
        usage.data_source = TokenDataSource::Api;
    }
    usage
}

fn extract_maka_tokens(extra: &Value) -> ExtractedTokenUsage {
    let read = |key: &str| extra.get("usage")?.get(key)?.as_i64().filter(|n| *n >= 0);
    let input = read("input");
    let cache_read = read("cacheHitInput").or_else(|| read("cacheRead"));
    let cache_write = read("cacheWriteInput").or_else(|| read("cacheCreation"));
    let cached = cache_read
        .unwrap_or(0)
        .checked_add(cache_write.unwrap_or(0));
    // Maka includes cached tokens in input. Only split out credible subsets
    // so total_tokens() can sum the disjoint components.
    let split = cached.filter(|n| input.is_none_or(|total| *n <= total));
    let model_name = extra
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let calls = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    ExtractedTokenUsage {
        provider: model_name
            .as_deref()
            .map(|name| normalize_model(name).provider),
        model_name,
        input_tokens: input.map(|n| n - split.unwrap_or(0)),
        cache_read_tokens: cache_read.filter(|_| split.is_some()),
        cache_creation_tokens: cache_write.filter(|_| split.is_some()),
        output_tokens: read("output"),
        thinking_tokens: read("reasoning"),
        data_source: if input.is_some() || read("output").is_some() {
            TokenDataSource::Api
        } else {
            TokenDataSource::Estimated
        },
        has_tool_calls: calls > 0,
        tool_call_count: u32::try_from(calls).unwrap_or(u32::MAX),
        ..Default::default()
    }
}

fn extract_dsh_tokens(extra: &Value) -> ExtractedTokenUsage {
    let usage = &extra["usage"];
    let count = |k: &str| usage[k].as_i64().filter(|n| *n >= 0);
    let string = |key: &str| {
        extra[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
    };
    let calls = extra
        .pointer("/cass/tool_call_count")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    if extra.pointer("/cass/inherited").and_then(Value::as_bool) == Some(true) {
        return ExtractedTokenUsage {
            data_source: TokenDataSource::Suppressed,
            ..Default::default()
        };
    }
    let input_tokens = count("inputTokens");
    let output_tokens = count("outputTokens");
    let cache_read_tokens = count("cacheReadTokens");
    let cache_creation_tokens = count("cacheWriteTokens");
    let thinking_tokens = count("reasoningTokens");
    let has_usage = [
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens,
    ]
    .iter()
    .any(Option::is_some);
    ExtractedTokenUsage {
        model_name: string("model"),
        provider: string("provider"),
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens,
        tool_call_count: calls,
        has_tool_calls: calls > 0,
        data_source: if has_usage {
            TokenDataSource::Api
        } else {
            TokenDataSource::Estimated
        },
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_dsh_usage_and_seed_suppression_survive_without_the_file_reader() {
        let mut extra = serde_json::json!({
            "provider": "deepseek-official", "model": "deepseek-v4-flash",
            "usage": {"cacheReadTokens": 100, "cacheWriteTokens": 12, "reasoningTokens": 3},
            "cass": {"tool_call_count": 1}
        });
        let usage = extract_tokens_for_agent("deepseek-harness", &extra, "tool call", "assistant");
        assert_eq!(usage.total_tokens(), Some(112));
        assert_eq!(usage.thinking_tokens, Some(3));
        assert_eq!(usage.provider.as_deref(), Some("deepseek-official"));
        assert_eq!(usage.model_name.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(usage.tool_call_count, 1);
        assert_eq!(usage.data_source, TokenDataSource::Api);
        extra["cass"]["inherited"] = true.into();
        let copied = extract_tokens_for_agent("dsh", &extra, "inherited response", "assistant");
        assert_eq!(copied.data_source, TokenDataSource::Suppressed);
        assert_eq!(copied.total_tokens(), None);
    }

    #[test]
    fn zcode_tokens_accept_provider_and_canonical_agent_roles_without_double_counting() {
        for extra in [
            serde_json::json!({
                "modelId": "example-model", "providerId": "personal:example",
                "tokens": {"input": 10, "output": 3, "reasoning": 1, "cache": {"read": 2, "write": 4}}
            }),
            serde_json::json!({
                "modelId": "example-model", "providerId": "personal:example",
                "cass": {"token_usage": {"input": 10, "output": 3, "reasoning": 1,
                    "cache": {"read": 2, "write": 4}}, "usage_covered_by_turn": true}
            }),
        ] {
            for role in ["assistant", "agent"] {
                let usage = extract_tokens_for_agent("zcode", &extra, "visible answer", role);
                assert_eq!(usage.input_tokens, Some(10), "{role}");
                assert_eq!(usage.output_tokens, Some(3), "{role}");
                assert_eq!(usage.thinking_tokens, Some(1), "{role}");
                assert_eq!(usage.cache_read_tokens, Some(2), "{role}");
                assert_eq!(usage.cache_creation_tokens, Some(4), "{role}");
                assert_eq!(usage.model_name.as_deref(), Some("example-model"));
                assert_eq!(usage.provider.as_deref(), Some("personal:example"));
                assert!(matches!(usage.data_source, TokenDataSource::Api));
            }
            for role in ["user", "tool"] {
                let usage = extract_tokens_for_agent("zcode", &extra, "user prompt", role);
                assert!(!usage.has_token_data());
                assert!(matches!(usage.data_source, TokenDataSource::Suppressed));
            }
        }
        for role in ["assistant", "agent"] {
            let covered = serde_json::json!({"cass": {"usage_covered_by_turn": true}});
            let usage = extract_tokens_for_agent("zcode", &covered, "intermediate answer", role);
            assert!(!usage.has_token_data());
            assert!(matches!(usage.data_source, TokenDataSource::Suppressed));
        }
    }

    #[test]
    fn normalize_model_claude_opus() {
        let info = normalize_model("claude-opus-4-6");
        assert_eq!(info.family, "claude");
        assert_eq!(info.tier, "opus");
        assert_eq!(info.provider, "anthropic");
    }

    #[test]
    fn normalize_model_claude_sonnet() {
        let info = normalize_model("claude-sonnet-4-5-20250929");
        assert_eq!(info.family, "claude");
        assert_eq!(info.tier, "sonnet");
        assert_eq!(info.provider, "anthropic");
    }

    #[test]
    fn normalize_model_gpt4o() {
        let info = normalize_model("gpt-4o");
        assert_eq!(info.family, "gpt");
        assert_eq!(info.tier, "4o");
        assert_eq!(info.provider, "openai");
    }

    #[test]
    fn normalize_model_o3() {
        let info = normalize_model("o3");
        assert_eq!(info.family, "gpt");
        assert_eq!(info.tier, "o3");
        assert_eq!(info.provider, "openai");
    }

    #[test]
    fn normalize_model_gemini_flash() {
        let info = normalize_model("gemini-2.0-flash");
        assert_eq!(info.family, "gemini");
        assert_eq!(info.tier, "flash");
        assert_eq!(info.provider, "google");
    }

    #[test]
    fn normalize_model_unknown() {
        let info = normalize_model("llama-3-70b");
        assert_eq!(info.family, "unknown");
        assert_eq!(info.provider, "unknown");
    }

    #[test]
    fn extract_claude_code_tokens_full() {
        let raw: Value = serde_json::json!({
            "message": {
                "model": "claude-opus-4-6",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 500,
                    "cache_read_input_tokens": 20000,
                    "cache_creation_input_tokens": 5000,
                    "service_tier": "standard"
                },
                "content": [
                    {"type": "text", "text": "Hello"},
                    {"type": "tool_use", "name": "Read", "input": {"file_path": "/foo"}}
                ]
            }
        });

        let usage = extract_claude_code_tokens(&raw);
        assert_eq!(usage.model_name.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(500));
        assert_eq!(usage.cache_read_tokens, Some(20000));
        assert_eq!(usage.cache_creation_tokens, Some(5000));
        assert_eq!(usage.service_tier.as_deref(), Some("standard"));
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert!(usage.has_tool_calls);
        assert_eq!(usage.tool_call_count, 1);
        assert_eq!(usage.total_tokens(), Some(25600));
    }

    #[test]
    fn extract_claude_code_tokens_no_usage() {
        let raw: Value = serde_json::json!({
            "type": "user",
            "content": "Hello"
        });
        let usage = extract_claude_code_tokens(&raw);
        assert!(!usage.has_token_data());
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
    }

    #[test]
    fn extract_codex_tokens_from_attached_token_usage() {
        let raw: Value = serde_json::json!({
            "type": "response_item",
            "payload": {
                "role": "assistant",
                "content": "answer"
            },
            "cass": {
                "token_usage": {
                    "input_tokens": 111,
                    "output_tokens": 222,
                    "data_source": "api"
                }
            }
        });

        let usage = extract_codex_tokens(&raw);
        assert_eq!(usage.input_tokens, Some(111));
        assert_eq!(usage.output_tokens, Some(222));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }

    #[test]
    fn extract_codex_tokens_from_legacy_event_msg_payload() {
        let raw: Value = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "input_tokens": 10,
                "output_tokens": 20
            }
        });

        let usage = extract_codex_tokens(&raw);
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }

    #[test]
    fn kimi_attached_usage_is_exact_without_guessing_cache_semantics() {
        let raw = serde_json::json!({
            "cass": {
                "token_usage": {
                    "input_tokens": 100,
                    "output_tokens": 30,
                    "cached_input_tokens": 80,
                    "cache_read_tokens": 90,
                    "total_tokens": 999,
                    "data_source": "api"
                }
            }
        });
        let usage = extract_tokens_for_agent("kimi", &raw, "Looking now.", "assistant");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.total_tokens(), Some(130));
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_creation_tokens, None);
        assert_eq!(usage.model_name, None);
        assert_eq!(usage.provider, None);
    }

    #[test]
    fn kimi_partial_and_zero_usage_remain_api_counts() {
        for (attached, expected_input, expected_output) in [
            (serde_json::json!({"input_tokens": 0}), Some(0), None),
            (serde_json::json!({"output_tokens": 17}), None, Some(17)),
            (
                serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
                Some(0),
                Some(0),
            ),
        ] {
            let extra = serde_json::json!({"cass": {"token_usage": attached}});
            let usage = extract_tokens_for_agent("kimi", &extra, "Some answer", "assistant");
            assert_eq!(usage.input_tokens, expected_input);
            assert_eq!(usage.output_tokens, expected_output);
            assert_eq!(usage.data_source, TokenDataSource::Api);
        }
    }

    #[test]
    fn kimi_unrecognized_usage_keeps_estimation_fallback() {
        for extra in [
            Value::Null,
            serde_json::json!({"usage": {"input_tokens": 100, "output_tokens": 30}}),
            serde_json::json!({"cass": {"token_usage": {"data_source": "api"}}}),
            serde_json::json!({"cass": {"token_usage": {"cache_read_tokens": 90}}}),
            serde_json::json!({"cass": {"token_usage": {"total_tokens": 999}}}),
            serde_json::json!({"cass": {"token_usage": {
                "input_tokens": "100", "output_tokens": null
            }}}),
        ] {
            let usage = extract_tokens_for_agent("kimi", &extra, "Looking now.", "assistant");
            assert_eq!(usage.input_tokens, None);
            assert_eq!(usage.output_tokens, Some(3));
            assert_eq!(usage.data_source, TokenDataSource::Estimated);
        }
    }

    #[test]
    fn extract_claude_code_tokens_from_compact_cass_payload() {
        let raw: Value = serde_json::json!({
            "cass": {
                "model": "claude-opus-4-6",
                "tool_call_count": 2,
                "token_usage": {
                    "input_tokens": 100,
                    "output_tokens": 500,
                    "cache_read_tokens": 20000,
                    "cache_creation_tokens": 5000,
                    "service_tier": "standard",
                    "data_source": "api"
                }
            }
        });

        let usage = extract_claude_code_tokens(&raw);
        assert_eq!(usage.model_name.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(500));
        assert_eq!(usage.cache_read_tokens, Some(20000));
        assert_eq!(usage.cache_creation_tokens, Some(5000));
        assert_eq!(usage.service_tier.as_deref(), Some("standard"));
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert!(usage.has_tool_calls);
        assert_eq!(usage.tool_call_count, 2);
    }

    #[test]
    fn extract_codex_tokens_model_from_compact_cass_payload() {
        let raw: Value = serde_json::json!({
            "cass": {
                "model": "gpt-5-codex",
                "token_usage": {
                    "input_tokens": 11,
                    "output_tokens": 22,
                    "data_source": "api"
                }
            }
        });

        let usage = extract_codex_tokens(&raw);
        assert_eq!(usage.model_name.as_deref(), Some("gpt-5-codex"));
        assert_eq!(usage.provider.as_deref(), Some("openai"));
        assert_eq!(usage.input_tokens, Some(11));
        assert_eq!(usage.output_tokens, Some(22));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }

    #[test]
    fn extract_codex_tokens_legacy_tokens_fallback() {
        let raw: Value = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "tokens": 77
            }
        });

        let usage = extract_codex_tokens(&raw);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, Some(77));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }

    #[test]
    fn estimate_tokens_user_message() {
        let usage = estimate_tokens_from_content("Hello, this is a test message!", "user");
        assert!(usage.input_tokens.unwrap() > 0);
        assert!(usage.output_tokens.is_none());
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
    }

    #[test]
    fn estimate_tokens_assistant_message() {
        let usage =
            estimate_tokens_from_content("Here is my response to your question.", "assistant");
        assert!(usage.input_tokens.is_none());
        assert!(usage.output_tokens.unwrap() > 0);
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
    }

    #[test]
    fn extract_tokens_for_agent_claude_with_data() {
        let raw: Value = serde_json::json!({
            "message": {
                "model": "claude-sonnet-4-5-20250929",
                "usage": {
                    "input_tokens": 50,
                    "output_tokens": 200
                },
                "content": [{"type": "text", "text": "Response"}]
            }
        });
        let usage = extract_tokens_for_agent("claude_code", &raw, "Response", "assistant");
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(200));
    }

    #[test]
    fn extract_tokens_for_agent_unknown_falls_back() {
        let raw = Value::Null;
        let usage = extract_tokens_for_agent("aider", &raw, "Some content here", "assistant");
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert!(usage.output_tokens.unwrap() > 0);
    }

    #[test]
    fn extract_tokens_for_agent_crush_preserves_model_and_provider_with_estimated_tokens() {
        let raw = serde_json::json!({
            "model": "claude-sonnet-4-5-20250929",
            "provider": "anthropic"
        });
        let usage = extract_tokens_for_agent("crush", &raw, "Some content here", "assistant");
        assert_eq!(usage.data_source, TokenDataSource::Estimated);
        assert_eq!(
            usage.model_name.as_deref(),
            Some("claude-sonnet-4-5-20250929")
        );
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert!(usage.output_tokens.unwrap() > 0);
    }

    #[test]
    fn extract_tokens_for_agent_openclaw_extracts_pi_format_api_usage_and_tool_calls() {
        let raw = serde_json::json!({
            "type": "message",
            "id": "m2",
            "message": {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-opus-4-5",
                "content": [
                    {"type": "text", "text": "Hi there!"},
                    {"type": "toolCall", "id": "tc1", "name": "exec", "arguments": {}}
                ],
                "usage": {
                    "input": 120,
                    "output": 45,
                    "cacheRead": 30,
                    "cacheWrite": 15
                }
            }
        });
        let usage = extract_tokens_for_agent("openclaw", &raw, "Hi there!", "assistant");
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.model_name.as_deref(), Some("claude-opus-4-5"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.output_tokens, Some(45));
        assert_eq!(usage.cache_read_tokens, Some(30));
        assert_eq!(usage.cache_creation_tokens, Some(15));
        assert!(usage.has_tool_calls);
        assert_eq!(usage.tool_call_count, 1);
    }

    #[test]
    fn extract_tokens_for_agent_grok_and_goose_preserve_model_and_provider() {
        let grok_raw = serde_json::json!({
            "_meta": {
                "modelId": "claude-sonnet-4-5"
            }
        });
        let grok_usage = extract_tokens_for_agent("grok", &grok_raw, "Grok answer", "assistant");
        assert_eq!(grok_usage.data_source, TokenDataSource::Estimated);
        assert_eq!(grok_usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(grok_usage.provider.as_deref(), Some("anthropic"));

        let goose_raw = serde_json::json!({
            "model": "gpt-4o",
            "session_id": "sess-1"
        });
        let goose_usage =
            extract_tokens_for_agent("goose", &goose_raw, "Goose answer", "assistant");
        assert_eq!(goose_usage.data_source, TokenDataSource::Estimated);
        assert_eq!(goose_usage.model_name.as_deref(), Some("gpt-4o"));
        assert_eq!(goose_usage.provider.as_deref(), Some("openai"));
    }

    #[test]
    fn extract_tokens_for_agent_opencode_extracts_api_tokens_and_zero_fallback() {
        let raw_api = serde_json::json!({
            "message_id": "msg_1",
            "session_id": "ses_1",
            "modelID": "claude-sonnet-4-5",
            "providerID": "anthropic",
            "tokens": {
                "input": 420,
                "output": 135,
                "reasoning": 25,
                "cache": {
                    "read": 90,
                    "write": 15
                }
            },
            "cass": {
                "tool_call_count": 2
            }
        });
        let usage = extract_tokens_for_agent("opencode", &raw_api, "Done!", "assistant");
        let canonical_usage = extract_tokens_for_agent("opencode", &raw_api, "Done!", "agent");
        assert_eq!(canonical_usage.data_source, TokenDataSource::Api);
        assert_eq!(canonical_usage.input_tokens, usage.input_tokens);
        assert_eq!(canonical_usage.output_tokens, usage.output_tokens);
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(usage.provider.as_deref(), Some("anthropic"));
        assert_eq!(usage.input_tokens, Some(420));
        assert_eq!(usage.output_tokens, Some(135));
        assert_eq!(usage.thinking_tokens, Some(25));
        assert_eq!(usage.cache_read_tokens, Some(90));
        assert_eq!(usage.cache_creation_tokens, Some(15));
        assert!(usage.has_tool_calls);
        assert_eq!(usage.tool_call_count, 2);

        let raw_zero = serde_json::json!({
            "message_id": "msg_2",
            "session_id": "ses_1",
            "modelID": "gpt-5",
            "providerID": "openai",
            "tokens": {
                "input": 0,
                "output": 0,
                "reasoning": 0,
                "cache": {
                    "read": 0,
                    "write": 0
                }
            }
        });
        let zero_usage = extract_tokens_for_agent(
            "opencode",
            &raw_zero,
            "Estimated fallback text",
            "assistant",
        );
        assert_eq!(zero_usage.data_source, TokenDataSource::Estimated);
        assert_eq!(zero_usage.model_name.as_deref(), Some("gpt-5"));
        assert_eq!(zero_usage.provider.as_deref(), Some("openai"));
        assert!(zero_usage.output_tokens.unwrap() > 0);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn extract_tokens_for_agent_attributes_models_and_tool_calls_across_connectors() {
        for (slug, extra, expected_model, expected_provider, expected_tools) in [
            (
                "kiro",
                serde_json::json!({"model": "claude-opus-4-6", "cass": {"tool_call_count": 1}}),
                "claude-opus-4-6",
                "anthropic",
                1_u32,
            ),
            (
                "muse",
                serde_json::json!({"model": "claude-sonnet-4-5", "cass": {"tool_call_count": 2}}),
                "claude-sonnet-4-5",
                "anthropic",
                2_u32,
            ),
            (
                "openhands",
                serde_json::json!({"model": "gpt-4o", "cass": {"tool_call_count": 1}}),
                "gpt-4o",
                "openai",
                1_u32,
            ),
            (
                "chatgpt",
                serde_json::json!({"metadata": {"model_slug": "gpt-4o"}, "cass": {"tool_call_count": 1}}),
                "gpt-4o",
                "openai",
                1_u32,
            ),
            (
                "copilot_cli",
                serde_json::json!({"data": {"model": "claude-sonnet-4-5"}, "cass": {"tool_call_count": 3}}),
                "claude-sonnet-4-5",
                "anthropic",
                3_u32,
            ),
            (
                "crush",
                serde_json::json!({"model": "gemini-2.5-pro", "provider": "google", "cass": {"tool_call_count": 1}}),
                "gemini-2.5-pro",
                "google",
                1_u32,
            ),
            (
                "antigravity",
                serde_json::json!({"model": "gemini-2.5-pro", "cass": {"tool_call_count": 1}}),
                "gemini-2.5-pro",
                "google",
                1_u32,
            ),
            (
                "grok",
                serde_json::json!({"_meta": {"modelId": "claude-sonnet-4-5"}, "cass": {"tool_call_count": 2}}),
                "claude-sonnet-4-5",
                "anthropic",
                2_u32,
            ),
            (
                "vibe",
                serde_json::json!({"role": "assistant", "model": "mistral-large-latest", "tool_calls": [{"function": {"name": "bash"}}, {"function": {"name": "read_file"}}]}),
                "mistral-large-latest",
                "mistral",
                2_u32,
            ),
            (
                "clawdbot",
                serde_json::json!({"model": "claude-sonnet-4-5", "cass": {"tool_call_count": 1}}),
                "claude-sonnet-4-5",
                "anthropic",
                1_u32,
            ),
            (
                "factory",
                serde_json::json!({"model": "claude-opus-4-6", "cass": {"tool_call_count": 2}}),
                "claude-opus-4-6",
                "anthropic",
                2_u32,
            ),
            (
                "codebuff",
                serde_json::json!({"model": "claude-sonnet-4-5", "cass": {"tool_call_count": 1}}),
                "claude-sonnet-4-5",
                "anthropic",
                1_u32,
            ),
            (
                "aider",
                serde_json::json!({"model": "claude-sonnet-4-5", "cass": {"tool_call_count": 1}}),
                "claude-sonnet-4-5",
                "anthropic",
                1_u32,
            ),
            (
                "grok_bot",
                serde_json::json!({"model": "grok-3", "cass": {"tool_call_count": 1}}),
                "grok-3",
                "xai",
                1_u32,
            ),
        ] {
            let usage = extract_tokens_for_agent(slug, &extra, "Assistant reply", "assistant");
            assert_eq!(usage.model_name.as_deref(), Some(expected_model), "{slug}");
            assert_eq!(usage.provider.as_deref(), Some(expected_provider), "{slug}");
            assert!(usage.has_tool_calls, "{slug}");
            assert_eq!(usage.tool_call_count, expected_tools, "{slug}");
        }
    }

    #[test]
    fn extract_tokens_for_agent_counts_tool_calls_for_codex_gemini_kimi_and_prime_agent() {
        let codex_raw = serde_json::json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "shell",
                "arguments": "{\"cmd\":[\"ls\"]}"
            },
            "cass": {
                "token_usage": {
                    "input_tokens": 100,
                    "output_tokens": 25,
                    "data_source": "api"
                }
            }
        });
        let codex_usage =
            extract_tokens_for_agent("codex", &codex_raw, "[Tool: shell]", "assistant");
        assert_eq!(codex_usage.data_source, TokenDataSource::Api);
        assert_eq!(codex_usage.input_tokens, Some(100));
        assert_eq!(codex_usage.output_tokens, Some(25));
        assert!(codex_usage.has_tool_calls);
        assert_eq!(codex_usage.tool_call_count, 1);

        let gemini_raw = serde_json::json!({
            "model": "gemini-2.5-pro",
            "tokens": {
                "input": 200,
                "output": 80
            },
            "toolCalls": [
                {"name": "read_file", "args": {"path": "src/lib.rs"}},
                {"name": "run_shell_command", "args": {"command": "cargo test"}}
            ]
        });
        let gemini_usage =
            extract_tokens_for_agent("gemini", &gemini_raw, "Running checks", "assistant");
        assert_eq!(gemini_usage.data_source, TokenDataSource::Api);
        assert_eq!(gemini_usage.model_name.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(gemini_usage.provider.as_deref(), Some("google"));
        assert!(gemini_usage.has_tool_calls);
        assert_eq!(gemini_usage.tool_call_count, 2);

        let kimi_raw = serde_json::json!({
            "event": {
                "type": "tool.call"
            },
            "cass": {
                "token_usage": {
                    "input_tokens": 150,
                    "output_tokens": 60,
                    "data_source": "api"
                }
            }
        });
        let kimi_usage = extract_tokens_for_agent("kimi", &kimi_raw, "Read file", "assistant");
        assert_eq!(kimi_usage.data_source, TokenDataSource::Api);
        assert_eq!(kimi_usage.input_tokens, Some(150));
        assert_eq!(kimi_usage.output_tokens, Some(60));
        assert!(kimi_usage.has_tool_calls);
        assert_eq!(kimi_usage.tool_call_count, 1);

        let prime_raw = serde_json::json!({
            "model": "claude-sonnet-4-5",
            "usage": {
                "input": 90,
                "output": 30
            },
            "content": [
                {"type": "text", "text": "Checking"},
                {"type": "toolCall", "name": "bash", "arguments": {"cmd": "pwd"}}
            ]
        });
        let prime_usage =
            extract_tokens_for_agent("prime_agent", &prime_raw, "Checking", "assistant");
        assert_eq!(prime_usage.data_source, TokenDataSource::Api);
        assert_eq!(prime_usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(prime_usage.provider.as_deref(), Some("anthropic"));
        assert!(prime_usage.has_tool_calls);
        assert_eq!(prime_usage.tool_call_count, 1);
    }

    #[test]
    fn extract_tokens_for_agent_supports_qualified_openclaw_agent_slugs_and_kimi_models() {
        let openclaw_raw = serde_json::json!({
            "type": "message",
            "id": "m2",
            "message": {
                "role": "assistant",
                "provider": "anthropic",
                "model": "claude-opus-4-6",
                "content": [
                    {"type": "text", "text": "Hi from openclaw/main!"},
                    {"type": "toolCall", "id": "tc1", "name": "exec", "arguments": {"cmd": "ls"}}
                ],
                "usage": {
                    "input": 210,
                    "output": 75,
                    "cacheRead": 40,
                    "cacheWrite": 10
                }
            }
        });
        for slug in ["openclaw", "openclaw/main", "openclaw/coder"] {
            let usage = extract_tokens_for_agent(
                slug,
                &openclaw_raw,
                "Hi from openclaw/main!",
                "assistant",
            );
            assert_eq!(usage.data_source, TokenDataSource::Api, "{slug}");
            assert_eq!(
                usage.model_name.as_deref(),
                Some("claude-opus-4-6"),
                "{slug}"
            );
            assert_eq!(usage.provider.as_deref(), Some("anthropic"), "{slug}");
            assert_eq!(usage.input_tokens, Some(210), "{slug}");
            assert_eq!(usage.output_tokens, Some(75), "{slug}");
            assert_eq!(usage.cache_read_tokens, Some(40), "{slug}");
            assert_eq!(usage.cache_creation_tokens, Some(10), "{slug}");
            assert!(usage.has_tool_calls, "{slug}");
            assert_eq!(usage.tool_call_count, 1, "{slug}");
        }

        let kimi_model = normalize_model("kimi-k2-0711-preview");
        assert_eq!(kimi_model.family, "kimi");
        assert_eq!(kimi_model.provider, "moonshot");

        let deepseek_model = normalize_model("deepseek-reasoner");
        assert_eq!(deepseek_model.family, "deepseek");
        assert_eq!(deepseek_model.provider, "deepseek");

        let kimi_raw = serde_json::json!({
            "cass": {
                "model": "kimi-k2-0711-preview",
                "tool_call_count": 1,
                "token_usage": {
                    "input_tokens": 120,
                    "output_tokens": 45,
                    "model": "kimi-k2-0711-preview",
                    "data_source": "api"
                }
            }
        });
        let kimi_usage = extract_tokens_for_agent("kimi", &kimi_raw, "Running tool", "assistant");
        assert_eq!(kimi_usage.data_source, TokenDataSource::Api);
        assert_eq!(
            kimi_usage.model_name.as_deref(),
            Some("kimi-k2-0711-preview")
        );
        assert_eq!(kimi_usage.provider.as_deref(), Some("moonshot"));
        assert_eq!(kimi_usage.input_tokens, Some(120));
        assert_eq!(kimi_usage.output_tokens, Some(45));
        assert!(kimi_usage.has_tool_calls);
        assert_eq!(kimi_usage.tool_call_count, 1);
    }

    #[test]
    fn extract_antigravity_tokens_from_normalized_extra() {
        let extra: Value = serde_json::json!({
            "model": "gemini-4-neon-high",
            "usage": {
                "input_tokens": 2517,
                "cache_read_tokens": 12725,
                "output_tokens": 717
            }
        });
        let usage = extract_tokens_for_agent("antigravity", &extra, "", "assistant");
        assert_eq!(usage.model_name.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(usage.provider.as_deref(), Some("google"));
        assert_eq!(usage.input_tokens, Some(2517));
        assert_eq!(usage.cache_read_tokens, Some(12725));
        assert_eq!(usage.output_tokens, Some(717));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }

    #[test]
    fn extract_antigravity_tokens_from_raw_checkpoint_record() {
        let raw: Value = serde_json::json!({
            "type": "CHECKPOINT",
            "input_tokens": 6982,
            "cache_read_tokens": 508_361,
            "output_tokens": 5673
        });
        let usage = extract_antigravity_tokens(&raw);
        assert_eq!(usage.model_name, None);
        assert_eq!(usage.input_tokens, Some(6982));
        assert_eq!(usage.cache_read_tokens, Some(508_361));
        assert_eq!(usage.output_tokens, Some(5673));
        assert_eq!(usage.data_source, TokenDataSource::Api);
    }
}
