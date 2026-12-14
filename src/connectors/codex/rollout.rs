//! Shared reconstruction for native Codex JSONL rollouts.
//!
//! Readers own snapshot validation, discovery and coverage. This reducer never
//! opens paths or reads environment settings. Canonical messages remain private
//! until usage revisions and native history reconstruction have finished.

use super::{
    CodexConnector, ModelContext, UsageWindow, assistant_replies, completed_items,
    extract_invocations_from_content_blocks, flatten_content, historical, parse_timestamp,
    realtime, response_content, response_items, rollback, thread, unwrap_skill_invocations,
    update_time_bounds, user_prompts,
};
use crate::types::{NormalizedInvocation, NormalizedMessage};
use serde_json::{Value, json};
use std::path::PathBuf;

pub fn is_historical_header(record: &Value) -> bool {
    historical::is_header(record)
}

pub fn excludes_by_header(header: &Value, record: &Value) -> bool {
    let payload = if header["type"] == "session_meta" {
        &header["payload"]
    } else {
        header
    };
    thread::Owner::from_header(payload).is_some_and(|owner| owner.excludes_record(record))
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub compact_message_extra: bool,
    pub skip_subagents: bool,
    pub max_retained_messages: usize,
    pub max_messages_per_record: usize,
    pub max_provenance_links: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            compact_message_extra: false,
            skip_subagents: false,
            max_retained_messages: usize::MAX,
            max_messages_per_record: usize::MAX,
            max_provenance_links: usize::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    RetainedMessages,
    MessagesPerRecord,
    ProvenanceLinks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushResult {
    Accepted,
    SkipSource,
    Limited(Limit),
}

#[derive(Clone, Debug)]
pub struct OriginSet<O> {
    pub primary: Option<O>,
    pub contributors: Vec<O>,
}

impl<O: Eq> OriginSet<O> {
    fn contains(&self, origin: &O) -> bool {
        self.primary.as_ref() == Some(origin) || self.contributors.contains(origin)
    }
    fn supporting_len(&self) -> usize {
        self.contributors.len()
    }
}

pub struct Output<O> {
    pub messages: Vec<NormalizedMessage>,
    /// None avoids per-message tracking allocation for ordinary scanner calls.
    pub origins: Option<Vec<OriginSet<O>>>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub workspace: Option<PathBuf>,
    pub metadata: Value,
    pub limit: Option<Limit>,
}

pub struct Reducer<O> {
    source_path: PathBuf,
    options: Options,
    messages: Vec<NormalizedMessage>,
    origins: Option<Vec<OriginSet<O>>>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    session_cwd: Option<PathBuf>,
    native_thread: Option<thread::Owner>,
    user_prompts: user_prompts::UserPrompts,
    assistant_replies: assistant_replies::Replies,
    usage_window: UsageWindow,
    model_context: ModelContext,
    native_history: completed_items::NativeHistory,
    rollbacks: rollback::Rollbacks,
    mail_metadata: Option<(usize, bool, Option<O>)>,
    first_record: bool,
    historical_records: bool,
    owner_origin: Option<O>,
    header_origin: Option<O>,
    turn_origin: Option<O>,
    model_origin: Option<O>,
    rollback_origins: Vec<O>,
    provenance_links: usize,
    limit: Option<Limit>,
}

impl<O: Clone + Eq> Reducer<O> {
    pub fn new(source_path: PathBuf, options: Options) -> Self {
        Self {
            source_path,
            options,
            messages: Vec::new(),
            origins: None,
            started_at: None,
            ended_at: None,
            session_cwd: None,
            native_thread: None,
            user_prompts: user_prompts::UserPrompts::default(),
            assistant_replies: assistant_replies::Replies::default(),
            usage_window: UsageWindow::default(),
            model_context: ModelContext::default(),
            native_history: completed_items::NativeHistory::default(),
            rollbacks: rollback::Rollbacks::default(),
            mail_metadata: None,
            first_record: true,
            historical_records: false,
            owner_origin: None,
            header_origin: None,
            turn_origin: None,
            model_origin: None,
            rollback_origins: Vec::new(),
            provenance_links: 0,
            limit: None,
        }
    }

    /// Physical lines are zero based; skipped rows must leave gaps in this counter.
    #[allow(clippy::too_many_lines)]
    pub fn push(&mut self, val: Value, line_idx: usize, origin: Option<O>) -> PushResult {
        if let Some(limit) = self.limit {
            return PushResult::Limited(limit);
        }
        if origin.is_some() && self.origins.is_none() {
            self.origins = Some(
                (0..self.messages.len())
                    .map(|_| OriginSet {
                        primary: None,
                        contributors: Vec::new(),
                    })
                    .collect(),
            );
        }
        let first = std::mem::take(&mut self.first_record);
        if first && historical::is_header(&val) {
            self.historical_records = true;
            self.native_thread = thread::Owner::from_header(&val);
            self.owner_origin = origin.clone();
            self.header_origin = origin.clone();
            if self.options.skip_subagents
                && self.native_thread.as_ref().is_some_and(|t| t.is_subagent)
            {
                return PushResult::SkipSource;
            }
            self.session_cwd = val.get("cwd").and_then(Value::as_str).map(PathBuf::from);
            update_time_bounds(
                &mut self.started_at,
                &mut self.ended_at,
                val.get("timestamp").and_then(parse_timestamp),
            );
            return PushResult::Accepted;
        }
        if self.historical_records && historical::is_response(&val) {
            let start = self.messages.len();
            if let Some(message) = historical::message(val, self.options.compact_message_extra) {
                update_time_bounds(&mut self.started_at, &mut self.ended_at, message.created_at);
                self.messages.push(message);
            }
            if !self.admit_new_origins(start, origin, None, false) {
                return self.stopped();
            }
            return PushResult::Accepted;
        }
        // A paginated worker can carry its parent's messages, tools, usage
        // and routing records before its own first ordinal. Keep those
        // out of every projection, including title and accounting.
        if self
            .native_thread
            .as_ref()
            .is_some_and(|owner| owner.excludes_record(&val))
        {
            return PushResult::Accepted;
        }
        let entry_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let created = val.get("timestamp").and_then(parse_timestamp);
        // Mail metadata applies only to the immediately following delivery.
        let mail_trigger = self
            .mail_metadata
            .take()
            .and_then(|(previous, trigger, source)| {
                (line_idx.checked_sub(1) == Some(previous)).then_some((trigger, source))
            });
        let rolled_back = self.rollbacks.observe(&val, self.messages.len());
        if (rolled_back || entry_type == "compacted")
            && let Some(source) = &origin
        {
            // Only accepted global history controls support all annotations.
            // Headers and turn context already accompany their own messages.
            self.rollback_origins.push(source.clone());
        }
        if rolled_back {
            self.native_history.close_rollback_scope();
            self.usage_window.reset(self.messages.len());
            self.model_context.model = None;
            self.turn_origin = None;
            self.model_origin = None;
        }
        // Realtime speech has its own session and observation time. Interleaving
        // speech with agent work does not place it in that model turn.
        if entry_type == "realtime_item" {
            let start = self.messages.len();
            if let Some(speech) =
                realtime::speech(&val["payload"], created, self.native_history.scope().0)
            {
                update_time_bounds(&mut self.started_at, &mut self.ended_at, speech.created_at);
                self.messages.push(speech);
            }
            if !self.admit_new_origins(start, origin, None, false) {
                return self.stopped();
            }
            return PushResult::Accepted;
        }
        let identity = self.native_history.observe(&val);
        let reply_projection = assistant_replies::Projection::from_record(&val);

        let next_message = self.messages.len();
        let previous_prompt_copies = self.user_prompts.event_copies().len();
        let mut revised_message = None;
        let mut extra_origin = None;
        match entry_type {
            "inter_agent_communication_metadata" => {
                self.mail_metadata = val["payload"]["trigger_turn"]
                    .as_bool()
                    .map(|flag| (line_idx, flag, origin.clone()));
            }
            "inter_agent_communication" => {
                if let Some(mail) = response_items::standalone_mail(&val["payload"], created) {
                    update_time_bounds(&mut self.started_at, &mut self.ended_at, created);
                    self.messages.push(mail);
                }
            }
            "session_meta" => {
                if let Some(payload) = val.get("payload") {
                    // Codex writes the owner's header first. Later headers may
                    // be copies from the parent of a fork.
                    if self.native_thread.is_none() {
                        self.native_thread = thread::Owner::from_header(payload);
                        if self.native_thread.is_some() {
                            self.owner_origin = origin.clone();
                        }
                        if self.options.skip_subagents
                            && self.native_thread.as_ref().is_some_and(|t| t.is_subagent)
                        {
                            return PushResult::SkipSource;
                        }
                    }
                    self.model_context.provider = ModelContext::label(payload, "model_provider");
                    self.model_context.model = None;
                    self.header_origin = origin.clone();
                    self.turn_origin = None;
                    self.model_origin = None;
                    // Inherited headers still scope their messages and usage,
                    // but only the owning thread can change its workspace.
                    // ID-less legacy logs retain their existing last-header rule.
                    if self
                        .native_thread
                        .as_ref()
                        .is_none_or(|owner| owner.owns_header(payload))
                    {
                        self.session_cwd = payload
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(PathBuf::from);
                    }
                }
                update_time_bounds(&mut self.started_at, &mut self.ended_at, created);
            }
            "turn_context" => {
                self.turn_origin = origin.clone();
                self.model_origin = origin.clone();
                self.model_context.model = val
                    .get("payload")
                    .and_then(|p| ModelContext::label(p, "model"));
            }
            "token_usage_record" => {
                revised_message = self.native_history.attach_usage(
                    &val,
                    created,
                    self.options.compact_message_extra,
                    &mut self.usage_window,
                    &mut self.messages,
                );
                update_time_bounds(&mut self.started_at, &mut self.ended_at, created);
            }
            "response_item" => {
                if let Some(payload) = val.get("payload") {
                    let payload_type = payload.get("type").and_then(|v| v.as_str());

                    match payload_type {
                        Some(
                            "agent_message"
                            | "web_search_call"
                            | "local_shell_call"
                            | "tool_search_call"
                            | "tool_search_output"
                            | "image_generation_call",
                        ) => {
                            if let Some(mut message) = response_items::parse(
                                &val,
                                created,
                                self.options.compact_message_extra,
                            ) {
                                if payload_type == Some("agent_message")
                                    && let Some((trigger, source)) = mail_trigger
                                {
                                    message.extra["cass"]["response_item"]["trigger_turn"] =
                                        Value::Bool(trigger);
                                    extra_origin = source;
                                }
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    created,
                                );
                                self.messages.push(message);
                            }
                        }
                        Some(
                            "function_call"
                            | "custom_tool_call"
                            | "function_call_output"
                            | "custom_tool_call_output",
                        ) => {
                            if let Some(message) = response_items::function(
                                val,
                                created,
                                self.options.compact_message_extra,
                            ) {
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    created,
                                );
                                self.messages.push(message);
                            }
                        }
                        // Plain messages: assistant `output_text`,
                        // user/developer `input_text`, or legacy
                        // string content. Encrypted `reasoning`
                        // items have no plaintext content and are
                        // intentionally skipped here (plaintext
                        // reasoning arrives via `event_msg`).
                        _ => {
                            let role = payload
                                .get("role")
                                .and_then(|v| v.as_str())
                                .unwrap_or("agent");
                            if role == "user" {
                                self.usage_window.reset(self.messages.len());
                            }

                            let (content_str, media_only) =
                                if matches!(payload_type, None | Some("message"))
                                    && payload.get("role").is_some_and(Value::is_string)
                                {
                                    response_content(&payload["content"])
                                } else {
                                    (flatten_content(&payload["content"]), false)
                                };

                            if content_str.trim().is_empty() {
                                return PushResult::Accepted;
                            }

                            update_time_bounds(&mut self.started_at, &mut self.ended_at, created);
                            if role == "user"
                                && payload
                                    .get("content")
                                    .is_some_and(user_prompts::text_only_content)
                            {
                                self.user_prompts.observe(
                                    user_prompts::Stream::Response,
                                    line_idx,
                                    self.messages.len(),
                                    &content_str,
                                    created,
                                    identity.turn_id.as_deref(),
                                );
                            }
                            let mut invocations = payload
                                .get("content")
                                .map_or_else(Vec::new, extract_invocations_from_content_blocks);
                            unwrap_skill_invocations(&mut invocations);

                            self.messages.push(NormalizedMessage {
                                idx: 0,
                                role: role.to_string(),
                                author: None,
                                created_at: created,
                                content: content_str,
                                extra: if self.options.compact_message_extra || media_only {
                                    CodexConnector::compact_message_extra(&val)
                                } else {
                                    val
                                },
                                invocations,
                                snippets: Vec::new(),
                            });
                        }
                    }
                }
            }
            "event_msg" => {
                if let Some(payload) = val.get("payload") {
                    let event_type = payload.get("type").and_then(|v| v.as_str());

                    match event_type {
                        Some("item_completed") => {
                            // Only native UserMessage text can be
                            // an event-side prompt copy. Media and
                            // unknown parts are not identified by
                            // their rendered text, and user-shell
                            // commands are distinct user activity.
                            let pairable_prompt = payload.get("item").is_some_and(|item| {
                                item.get("type").and_then(Value::as_str) == Some("UserMessage")
                                    && item
                                        .get("content")
                                        .is_some_and(user_prompts::text_only_content)
                            });
                            for message in completed_items::parse(
                                &val,
                                created,
                                self.options.compact_message_extra,
                            ) {
                                if message.role == "user" {
                                    self.usage_window.reset(self.messages.len());
                                    if pairable_prompt {
                                        self.user_prompts.observe(
                                            user_prompts::Stream::Event,
                                            line_idx,
                                            self.messages.len(),
                                            &message.content,
                                            created,
                                            identity.turn_id.as_deref(),
                                        );
                                    }
                                }
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    message.created_at,
                                );
                                self.messages.push(message);
                            }
                        }
                        Some("task_started" | "turn_started") => {
                            self.model_context.model = None;
                            self.turn_origin = origin.clone();
                            self.model_origin = None;
                            self.usage_window.reset(self.messages.len());
                        }
                        Some("user_message") => {
                            self.usage_window.reset(self.messages.len());
                            let text = payload
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !text.is_empty() {
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    created,
                                );
                                self.user_prompts.observe(
                                    user_prompts::Stream::Event,
                                    line_idx,
                                    self.messages.len(),
                                    text,
                                    created,
                                    identity.turn_id.as_deref(),
                                );
                                self.messages.push(NormalizedMessage {
                                    idx: 0,
                                    role: "user".to_string(),
                                    author: None,
                                    created_at: created,
                                    content: text.to_string(),
                                    extra: if self.options.compact_message_extra {
                                        CodexConnector::compact_message_extra(&val)
                                    } else {
                                        val
                                    },
                                    invocations: Vec::new(),
                                    snippets: Vec::new(),
                                });
                            }
                        }
                        Some("agent_message") => {
                            if let Some(reply) = assistant_replies::legacy(&val, created) {
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    created,
                                );
                                self.messages.push(reply);
                            }
                        }
                        Some("agent_reasoning") => {
                            let text = payload.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if !text.is_empty() {
                                update_time_bounds(
                                    &mut self.started_at,
                                    &mut self.ended_at,
                                    created,
                                );
                                self.messages.push(NormalizedMessage {
                                    idx: 0,
                                    role: "assistant".to_string(),
                                    author: Some("reasoning".to_string()),
                                    created_at: created,
                                    content: text.to_string(),
                                    extra: if self.options.compact_message_extra {
                                        CodexConnector::compact_message_extra(&val)
                                    } else {
                                        val
                                    },
                                    invocations: Vec::new(),
                                    snippets: Vec::new(),
                                });
                            }
                        }
                        Some("tool_call") => {
                            // Codex event_msg/tool_call events carry structured
                            // tool data that should produce invocations.
                            let tool_name = payload
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string();
                            let arguments = payload
                                .get("input")
                                .or_else(|| payload.get("arguments"))
                                .cloned();
                            let call_id = payload
                                .get("call_id")
                                .or_else(|| payload.get("id"))
                                .and_then(|v| v.as_str())
                                .map(String::from);

                            let content_text = format!("[Tool: {tool_name}]");
                            update_time_bounds(&mut self.started_at, &mut self.ended_at, created);
                            let mut invocations = vec![NormalizedInvocation {
                                kind: "tool".to_string(),
                                name: tool_name,
                                raw_name: None,
                                call_id,
                                arguments,
                            }];
                            unwrap_skill_invocations(&mut invocations);
                            self.messages.push(NormalizedMessage {
                                idx: 0,
                                role: "assistant".to_string(),
                                author: None,
                                created_at: created,
                                content: content_text,
                                extra: if self.options.compact_message_extra {
                                    CodexConnector::compact_message_extra(&val)
                                } else {
                                    val
                                },
                                invocations,
                                snippets: Vec::new(),
                            });
                        }
                        Some("token_count") => {
                            if let Some(token_usage) =
                                CodexConnector::token_usage_from_payload(payload)
                            {
                                let target = self.usage_window.target(
                                    &self.messages,
                                    self.native_history.duplicates(),
                                    self.native_history.scope(),
                                );
                                revised_message = target.filter(|&index| {
                                    self.messages[index]
                                        .extra
                                        .pointer("/cass/usage_response_id")
                                        .is_none()
                                });
                                CodexConnector::attach_token_usage(
                                    target.and_then(|index| self.messages.get_mut(index)),
                                    token_usage,
                                    &self.source_path,
                                    line_idx + 1,
                                );
                            } else {
                                tracing::debug!(
                                    path = %self.source_path.display(),
                                    line_number = line_idx + 1,
                                    "codex token_count event missing token fields; skipping"
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        for message in &mut self.messages[next_message..] {
            identity.annotate(message);
            let model_in_scope = !matches!(
                (identity.turn_id.as_deref(), self.native_history.scope().1),
                (Some(item_turn), Some(active_turn)) if item_turn != active_turn
            );
            self.model_context.annotate(message, model_in_scope);
        }
        if !self.admit_new_origins(next_message, origin.clone(), extra_origin, true) {
            return self.stopped();
        }
        // Prompt filtering keeps the response-side row. Preserve the paired
        // event as supporting provenance before that row is removed at EOF.
        if self.origins.is_some() {
            let copies = self.user_prompts.event_copies()[previous_prompt_copies..].to_vec();
            for copy in copies {
                let response = if copy < next_message {
                    next_message
                } else {
                    copy - 1
                };
                let removed = self.origins.as_ref().expect("origins are tracked")[copy].clone();
                if !self.merge_origins(response, removed) {
                    return self.stopped();
                }
            }
        }
        if let Some(index) = revised_message
            && !self.support(index, origin)
        {
            return self.stopped();
        }
        let before_reconcile = self.messages.len();
        let observed = self.assistant_replies.reconcile(
            line_idx,
            reply_projection,
            next_message,
            &mut self.messages,
        );
        if self.messages.len() < before_reconcile
            && let Some(origins) = &mut self.origins
        {
            let later = origins.pop().expect("the paired reply was just appended");
            self.provenance_links = self.provenance_links.saturating_sub(later.supporting_len());
            if !self.merge_origins(next_message - 1, later) {
                return self.stopped();
            }
        }
        for (offset, message) in self.messages[observed..].iter().enumerate() {
            self.native_history
                .observe_message(observed + offset, message);
        }
        PushResult::Accepted
    }

    fn stopped(&self) -> PushResult {
        PushResult::Limited(self.limit.expect("a reconstruction limit was reached"))
    }

    fn admit_new_origins(
        &mut self,
        start: usize,
        primary: Option<O>,
        extra: Option<O>,
        turn: bool,
    ) -> bool {
        let count = self.messages.len().saturating_sub(start);
        if count > self.options.max_messages_per_record {
            self.limit = Some(Limit::MessagesPerRecord);
            return false;
        }
        if self.messages.len() > self.options.max_retained_messages {
            self.limit = Some(Limit::RetainedMessages);
            return false;
        }
        let Some(origins) = &mut self.origins else {
            return true;
        };
        let context = [
            self.owner_origin.clone(),
            self.header_origin.clone(),
            if turn { self.turn_origin.clone() } else { None },
            if turn {
                self.model_origin.clone()
            } else {
                None
            },
            extra,
        ];
        for _ in start..self.messages.len() {
            let mut set = OriginSet {
                primary: primary.clone(),
                contributors: Vec::new(),
            };
            for source in context.iter().flatten() {
                if !set.contains(source) {
                    set.contributors.push(source.clone());
                }
            }
            let Some(total) = self
                .provenance_links
                .checked_add(set.supporting_len())
                .filter(|total| *total <= self.options.max_provenance_links)
            else {
                self.limit = Some(Limit::ProvenanceLinks);
                return false;
            };
            self.provenance_links = total;
            origins.push(set);
        }
        true
    }

    fn support(&mut self, index: usize, origin: Option<O>) -> bool {
        let (Some(origins), Some(origin)) = (&mut self.origins, origin) else {
            return true;
        };
        let set = &mut origins[index];
        if set.contains(&origin) {
            return true;
        }
        if self.provenance_links >= self.options.max_provenance_links {
            self.limit = Some(Limit::ProvenanceLinks);
            return false;
        }
        self.provenance_links += 1;
        set.contributors.push(origin);
        true
    }

    fn merge_origins(&mut self, index: usize, other: OriginSet<O>) -> bool {
        self.support(index, other.primary)
            && other
                .contributors
                .into_iter()
                .all(|source| self.support(index, Some(source)))
    }

    /// Open archives and header-only sources need no terminal turn marker.
    /// A limited reconstruction returns no canonical messages.
    pub fn finish(mut self) -> Output<O> {
        let rollback_metadata = std::mem::take(&mut self.rollbacks)
            .annotate(&mut self.messages, self.user_prompts.event_copies());
        let had_rollbacks = rollback_metadata.is_some();
        // An older unidentified header can precede the first accepted native
        // owner. That owner qualifies every message in the source conversation.
        if self.origins.is_some() && self.limit.is_none() {
            for index in 0..self.messages.len() {
                if !self.support(index, self.owner_origin.clone()) {
                    break;
                }
            }
        }
        if had_rollbacks && self.origins.is_some() && self.limit.is_none() {
            let controls = std::mem::take(&mut self.rollback_origins);
            for index in 0..self.messages.len() {
                for source in &controls {
                    if !self.support(index, Some(source.clone())) {
                        break;
                    }
                }
                if self.limit.is_some() {
                    break;
                }
            }
        }
        if self.limit.is_none() {
            if let Some(origins) = &mut self.origins {
                let mut copies = self.user_prompts.event_copies().iter().copied().peekable();
                let mut index = 0;
                origins.retain(|set| {
                    let keep = copies.peek().copied() != Some(index);
                    if !keep {
                        copies.next();
                        self.provenance_links =
                            self.provenance_links.saturating_sub(set.supporting_len());
                    }
                    index += 1;
                    keep
                });
            }
            self.user_prompts.finish(&mut self.messages);
            if let Some(mut inputs) = self.origins.take() {
                let mut output: Vec<OriginSet<O>> = Vec::new();
                let mut links = 0_usize;
                let mut exceeded = false;
                completed_items::coalesce_traced(&mut self.messages, |input, target| {
                    let source = std::mem::replace(
                        &mut inputs[input],
                        OriginSet {
                            primary: None,
                            contributors: Vec::new(),
                        },
                    );
                    if target == output.len() {
                        links = links.saturating_add(source.supporting_len());
                        if links > self.options.max_provenance_links {
                            exceeded = true;
                        }
                        output.push(source);
                    } else {
                        let target = &mut output[target];
                        for source in source.primary.into_iter().chain(source.contributors) {
                            if !target.contains(&source) {
                                links = links.saturating_add(1);
                                if links > self.options.max_provenance_links {
                                    exceeded = true;
                                    break;
                                }
                                target.contributors.push(source);
                            }
                        }
                    }
                });
                if exceeded {
                    self.limit = Some(Limit::ProvenanceLinks);
                }
                self.origins = Some(output);
            } else {
                completed_items::coalesce(&mut self.messages);
            }
            crate::types::reindex_messages(&mut self.messages);
        }
        let mut metadata = json!({});
        if let Some(owner) = self.native_thread {
            owner.annotate(&mut metadata);
        }
        if let Some(rollback) = rollback_metadata {
            metadata["codex"]["rollback"] = rollback;
        }
        if self.limit.is_some() {
            self.messages.clear();
            if let Some(origins) = &mut self.origins {
                origins.clear();
            }
        }
        Output {
            messages: self.messages,
            origins: self.origins,
            started_at: self.started_at,
            ended_at: self.ended_at,
            workspace: self.session_cwd,
            metadata,
            limit: self.limit,
        }
    }
}
