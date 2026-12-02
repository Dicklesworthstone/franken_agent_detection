//! Human transcript projection for the DeepSeek Harness session log.
//! Format sources at deepseek-ai/deepseek-harness@841f76d3 include
//! core/session/{types,surface,known-event-types}.ts and the historical V1–V3 schemas.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::connectors::token_extraction::{ExtractedTokenUsage, TokenDataSource};
use crate::connectors::utils::unwrap_skill_invocations;
use crate::types::{
    NormalizedConversation, NormalizedInvocation, NormalizedMessage, reindex_messages,
};

fn field<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str().filter(|s| !s.trim().is_empty())
}

pub(super) fn header_version(header: &Value) -> Result<u64> {
    ensure!(
        field(header, "type") == Some("session"),
        "missing DSH session header"
    );
    ensure!(field(header, "id").is_some(), "missing DSH session id");
    ensure!(
        header["createdAt"].as_i64().is_some_and(|n| n >= 0),
        "invalid DSH creation time"
    );
    ensure!(
        header.get("cwd").is_none_or(Value::is_string),
        "invalid DSH workspace"
    );
    let version = header["version"]
        .as_u64()
        .context("missing DSH format version")?;
    ensure!(
        (1..=4).contains(&version),
        "unsupported DSH format version {version}"
    );
    Ok(version)
}

// Persisted v4 vocabulary that does not add authored messages. Never interpret
// extension records based on a type-name prefix. Unknown required records reject
// the whole projection, including when they occur after a valid prefix.
fn known_bookkeeping(kind: &str, version: u64) -> bool {
    matches!(
        kind,
        "action-cards/decision"
            | "agent-preset/selected"
            | "agent/inbox/spliced"
            | "approval/asked"
            | "approval/decided"
            | "approval/policy"
            | "assistant/attempt"
            | "command/done"
            | "command/run"
            | "compaction/end"
            | "compaction/prune"
            | "compaction/start"
            | "compaction/summary"
            | "deliverables/presented"
            | "feedback/message-delete"
            | "feedback/message-put"
            | "feedback/record"
            | "goal/change"
            | "hook/invoked"
            | "hook/result"
            | "image/offload"
            | "job/registered"
            | "job/settled"
            | "llm/retry"
            | "llm/retry-started"
            | "permission/preset"
            | "plan/mode"
            | "request/header"
            | "sandbox/mode"
            | "schedule/change"
            | "session-log-deepseek/delivery-accepted"
            | "session/title-llm-request"
            | "step/start"
            | "step/end"
            | "subagent/catalog"
            | "subagent/descriptor"
            | "subagent/model-selection-policy"
            | "system/message"
            | "developer/message"
            | "team/member"
            | "team/message/delivered"
            | "team/message/queued"
            | "team/mode"
            | "team/task"
            | "todo/write"
            | "tool-workflow/agent-end"
            | "tool-workflow/agent-start"
            | "tool-workflow/run-end"
            | "tool-workflow/run-start"
            | "tool/ptc-dispatch"
            | "tool/ptc-dispatch-start"
            | "turn/end"
            | "turn/start"
            | "web/deepseek-search-llm-request"
            | "working-directory/change"
            | "workspace-root/change"
            | "workspace/changes"
    ) || (version <= 2 && matches!(kind, "tool/code-dispatch" | "tool/code-dispatch-start"))
        || (version == 1
            && matches!(
                kind,
                "assistant/chunk" | "text-chunks" | "reasoning-chunks" | "tool-call-chunks"
            ))
}

pub(super) struct Session {
    conversation: NormalizedConversation,
    version: u64,
    provider: Option<String>,
    model: Option<String>,
    // The dispatch log and the finalized assistant message describe the same
    // calls in either order. Some interrupted logs contain only the dispatch.
    assistant_calls: HashSet<CallKey>,
    dispatches: HashMap<CallKey, usize>,
    inherited_messages: usize,
    legacy_seed_length: u64,
}

type CallKey = (Option<u64>, Option<u64>, String);

fn call_key(data: &Value, id: &str) -> CallKey {
    (data["turn"].as_u64(), data["step"].as_u64(), id.to_owned())
}

fn invocation(block: &Value, id_field: &str) -> Result<NormalizedInvocation> {
    let name = field(block, "name").context("DSH tool call without a name")?;
    let id = field(block, id_field).context("DSH tool call without an id")?;
    let arguments = block
        .get("arguments")
        .and_then(Value::as_str)
        .map(|args| serde_json::from_str(args).unwrap_or_else(|_| Value::String(args.into())));
    Ok(NormalizedInvocation {
        kind: "tool".into(),
        name: name.into(),
        raw_name: None,
        call_id: Some(id.into()),
        arguments,
    })
}

fn tool_text(call: &NormalizedInvocation) -> String {
    match &call.arguments {
        Some(args) => format!("[Tool: {}] {args}", call.name),
        None => format!("[Tool: {}]", call.name),
    }
}

fn usage_counters(usage: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for key in [
        "inputTokens",
        "outputTokens",
        "cacheReadTokens",
        "cacheWriteTokens",
        "reasoningTokens",
        "totalTokens",
    ] {
        if let Some(count) = usage[key].as_i64().filter(|n| *n >= 0) {
            fields.insert(key.into(), count.into());
        }
    }
    Value::Object(fields)
}

#[derive(Default)]
struct Content {
    lines: Vec<String>,
    calls: Vec<NormalizedInvocation>,
    result_id: Option<String>,
    is_error: bool,
}

impl Content {
    fn push_blocks(&mut self, blocks: &[Value], role: &str, legacy_result: bool) -> Result<()> {
        for block in blocks {
            match field(block, "type") {
                Some("text") => {
                    if let Some(text) = field(block, "text") {
                        self.lines.push(text.into());
                    }
                }
                Some("reasoning") if role == "assistant" => {
                    if let Some(text) = field(block, "text") {
                        self.lines.push(format!("[Thinking] {text}"));
                    }
                }
                Some("file" | "image") => {
                    let name = field(&block["attachment"], "name");
                    let kind = if block["type"] == "image" {
                        "Image"
                    } else {
                        "File"
                    };
                    self.lines.push(
                        name.map_or_else(|| format!("[{kind}]"), |s| format!("[{kind}: {s}]")),
                    );
                }
                Some("tool-call") if role == "assistant" => {
                    let call = invocation(block, "id")?;
                    self.lines.push(tool_text(&call));
                    self.calls.push(call);
                }
                Some("tool-result") if legacy_result => {
                    self.result_id = field(block, "toolCallId").map(str::to_owned);
                    self.is_error = block["isError"] == true;
                    if let Some(inner) = block["content"].as_array() {
                        self.push_blocks(inner, "tool", false)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Session {
    pub(super) fn start(header: Value, path: &Path) -> Result<Self> {
        let version = header_version(&header)?;
        let start = header["createdAt"].as_i64();
        Ok(Self {
            version,
            provider: None,
            model: None,
            assistant_calls: HashSet::new(),
            dispatches: HashMap::new(),
            inherited_messages: 0,
            legacy_seed_length: header["seedLength"].as_u64().unwrap_or(0),
            conversation: NormalizedConversation {
                agent_slug: "dsh".into(),
                external_id: field(&header, "id").map(str::to_owned),
                workspace: field(&header, "cwd").map(PathBuf::from),
                source_path: path.into(),
                title: None,
                started_at: start,
                ended_at: start,
                metadata: json!({"dsh": {
                    "version": version, "parent_session": field(&header,"parentSession"),
                    "origin": field(&header,"origin"), "agent_preset": field(&header,"agentPreset"),
                    "delegation_depth": header["delegationDepth"].as_u64(),
                    "is_seeded": header["isSeeded"].as_bool(),
                }}),
                messages: Vec::new(),
            },
        })
    }

    pub(super) fn record(&mut self, event: Value) -> Result<()> {
        let kind = field(&event, "type").context("DSH event without a type")?;
        let data = &event["data"];
        if let Some(time) = event["time"].as_i64() {
            self.conversation.ended_at = self.conversation.ended_at.max(Some(time));
        }
        match kind {
            "session/title" => {
                if let Some(title) = field(data, "title") {
                    self.conversation.title = Some(title.into());
                }
            }
            "model/selection" | "request/context" => {
                self.provider = field(data, "provider").map(str::to_owned);
                self.model = field(data, "model").map(str::to_owned);
            }
            "session/end-seed" if data["inherited"] == true => {
                self.inherited_messages = self.conversation.messages.len();
            }
            "session/end-seed" => {}
            "tool/call" => self.dispatch(&event)?,
            "user/message" | "assistant/message" | "tool/result" => {
                // A compaction replacement is a model-facing copy. Only an
                // append-origin message belongs in the user-visible transcript.
                if event["surfaceOp"] == "append"
                    || (self.version <= 2 && event.get("surfaceOp").is_none())
                {
                    self.message(&event, kind)?;
                }
            }
            unknown if known_bookkeeping(unknown, self.version) || event["ignorable"] == true => {}
            _ => bail!("unknown required DSH event type {kind:.120}"),
        }
        Ok(())
    }

    fn dispatch(&mut self, event: &Value) -> Result<()> {
        let data = &event["data"];
        let call = invocation(data, "callId")?;
        let key = call_key(data, call.call_id.as_deref().unwrap_or_default());
        if self.assistant_calls.contains(&key) || self.dispatches.contains_key(&key) {
            return Ok(());
        }
        self.dispatches
            .insert(key, self.conversation.messages.len());
        let content = Content {
            lines: vec![tool_text(&call)],
            calls: vec![call],
            ..Content::default()
        };
        self.push(event, &Value::Null, "assistant", content);
        Ok(())
    }

    fn message(&mut self, event: &Value, kind: &str) -> Result<()> {
        let data = &event["data"];
        let (role, msg) = match kind {
            "user/message" if field(&data["source"], "kind") == Some("user") => ("user", data),
            "user/message" => return Ok(()),
            "assistant/message" => ("assistant", &data["message"]),
            _ => ("tool", &data["message"]),
        };
        let blocks = msg["content"]
            .as_array()
            .context("DSH message without content blocks")?;
        let mut content = Content::default();
        content.push_blocks(blocks, role, self.version <= 3 && role == "tool")?;
        if role == "assistant" {
            for call in &content.calls {
                if let Some(id) = &call.call_id {
                    self.assistant_calls.insert(call_key(data, id));
                }
            }
            if content.lines.is_empty()
                && usage_counters(&data["usage"])
                    .as_object()
                    .is_some_and(|u| !u.is_empty())
            {
                content.lines.push("[Assistant usage]".into());
            }
        }
        if role == "tool" {
            if content.result_id.is_none() {
                content.result_id = field(msg, "toolCallId")
                    .or_else(|| field(&msg["source"], "callId"))
                    .map(str::to_owned);
            }
            content.is_error |= msg["isError"] == true;
            if content.lines.is_empty() && content.result_id.is_some() {
                content.lines.push("[Tool result]".into());
            }
        }
        if !content.lines.is_empty() {
            self.push(event, msg, role, content);
        }
        Ok(())
    }

    fn push(&mut self, event: &Value, msg: &Value, role: &str, mut content: Content) {
        let data = &event["data"];
        let messages = &mut self.conversation.messages;
        let seq = event["seq"].as_u64();
        let source = &msg["source"];
        let mut extra = json!({
            "type":event["type"], "event_seq":seq, "turn":data["turn"].as_u64(), "step":data["step"].as_u64(),
            "message_id":field(msg,"id"), "source_kind":field(source,"kind"),
            "tool_call_id":content.result_id, "is_error":content.is_error, "interrupted":data["interrupted"].as_bool(),
            "cass":{"tool_call_count":content.calls.len()}
        });
        if self.version == 1 && seq.is_some_and(|seq| seq < self.legacy_seed_length) {
            extra["cass"]["inherited"] = true.into();
        }
        if role == "assistant" {
            extra["model"] = json!(field(source, "model").or(self.model.as_deref()));
            extra["provider"] = json!(field(source, "provider").or(self.provider.as_deref()));
            extra["usage"] = usage_counters(&data["usage"]);
        }
        unwrap_skill_invocations(&mut content.calls);
        messages.push(NormalizedMessage {
            idx: 0,
            role: role.into(),
            author: None,
            created_at: event["time"].as_i64(),
            content: content.lines.join("\n"),
            extra,
            snippets: Vec::new(),
            invocations: content.calls,
        });
    }

    pub(super) fn finish(mut self) -> Option<NormalizedConversation> {
        if self.conversation.metadata["dsh"]["origin"] == "subagent"
            && std::env::var("CASS_SKIP_SUBAGENTS").is_ok_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            })
        {
            return None;
        }
        // Keep unmatched dispatches in event order but drop the duplicate row
        // when an assistant finalization arrived after its dispatch.
        let redundant: HashSet<usize> = self
            .dispatches
            .into_iter()
            .filter(|(key, _)| self.assistant_calls.contains(key))
            .map(|(_, idx)| idx)
            .collect();
        let mut idx = 0;
        self.conversation.messages.retain_mut(|msg| {
            if idx < self.inherited_messages {
                msg.extra["cass"]["inherited"] = true.into();
            }
            let keep = !redundant.contains(&idx);
            idx += 1;
            keep
        });
        if self.conversation.messages.is_empty() {
            return None;
        }
        reindex_messages(&mut self.conversation.messages);
        if self.conversation.title.is_none() {
            self.conversation.title = self
                .conversation
                .messages
                .iter()
                .find(|m| m.role == "user")
                .map(|m| {
                    m.content
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect()
                });
        }
        Some(self.conversation)
    }
}

pub(crate) fn extract_tokens(extra: &Value) -> ExtractedTokenUsage {
    let usage = &extra["usage"];
    let count = |k: &str| usage[k].as_i64().filter(|n| *n >= 0);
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
    ExtractedTokenUsage {
        model_name: field(extra, "model").map(str::to_owned),
        provider: field(extra, "provider").map(str::to_owned),
        input_tokens,
        output_tokens,
        cache_read_tokens: count("cacheReadTokens"),
        cache_creation_tokens: count("cacheWriteTokens"),
        thinking_tokens: count("reasoningTokens"),
        tool_call_count: calls,
        has_tool_calls: calls > 0,
        data_source: if input_tokens.is_some() || output_tokens.is_some() {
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

    fn header(version: u64) -> Value {
        json!({"type":"session","version":version,"id":"demo","createdAt":10})
    }

    fn session(version: u64) -> Session {
        Session::start(header(version), Path::new("session.jsonl")).unwrap()
    }

    #[test]
    fn finalized_transcript_preserves_actual_route_and_disjoint_usage() {
        let path = "fixtures/dsh/sessions/--project--/session-00000000-0000-4000-8000-000000000001/session.v4.jsonl";
        let mut records = include_str!("../../../fixtures/dsh/sessions/--project--/session-00000000-0000-4000-8000-000000000001/session.v4.jsonl")
            .lines().map(|line| serde_json::from_str(line).unwrap());
        let mut session = Session::start(records.next().unwrap(), Path::new(path)).unwrap();
        for event in records {
            session.record(event).unwrap();
        }
        let conv = session.finish().unwrap();
        assert_eq!(conv.title.as_deref(), Some("Locate parser"));
        assert_eq!(conv.workspace.as_deref(), Some(Path::new("/project")));
        assert_eq!(conv.messages.len(), 4);
        assert_eq!(conv.messages[0].role, "user");
        assert_eq!(
            conv.messages[1].invocations[0].arguments.as_ref().unwrap()["path"],
            "src/lib.rs"
        );
        assert!(conv.messages[1].content.contains("Inspect the file."));
        assert_eq!(conv.messages[2].extra["tool_call_id"], "call-1");
        let usage = extract_tokens(&conv.messages[1].extra);
        assert_eq!(usage.model_name.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(usage.provider.as_deref(), Some("deepseek-official"));
        assert_eq!(usage.total_tokens(), Some(112));
        assert_eq!(usage.tool_call_count, 1);
        assert_eq!(conv.messages[3].extra["model"], "deepseek-reasoner");
        assert!(!serde_json::to_string(&conv).unwrap().contains("OMITTED_"));
    }

    #[test]
    fn standalone_dispatches_survive_and_early_duplicates_are_removed() {
        let mut s = session(4);
        for id in ["emitted", "unsettled"] {
            s.record(json!({"type":"tool/call","data":{"turn":1,"step":1,"callId":id,"name":"read","arguments":"{}"}})).unwrap();
        }
        s.record(json!({"type":"assistant/message","surfaceOp":"append","data":{"turn":1,"step":1,"message":{
            "content":[{"type":"tool-call","id":"emitted","name":"read","arguments":"{}"}]}}})).unwrap();
        let conv = s.finish().unwrap();
        assert_eq!(conv.messages.len(), 2);
        assert_eq!(
            conv.messages[0].invocations[0].call_id.as_deref(),
            Some("unsettled")
        );
        assert_eq!(
            conv.messages[1].invocations[0].call_id.as_deref(),
            Some("emitted")
        );
        assert_eq!(conv.messages[1].idx, 1);
    }

    #[test]
    fn legacy_nested_tool_results_keep_role_text_and_join_id() {
        for version in 1..=3 {
            let mut s = session(version);
            s.record(
                json!({"type":"tool/result","surfaceOp":"append","data":{"message":{
                "role":"user","content":[{"type":"tool-result","toolCallId":"r1","isError":true,
                "content":[{"type":"text","text":"aborted"}]}]}}}),
            )
            .unwrap();
            let conv = s.finish().unwrap();
            assert_eq!(conv.messages[0].role, "tool");
            assert_eq!(conv.messages[0].content, "aborted");
            assert_eq!(conv.messages[0].extra["tool_call_id"], "r1");
            assert_eq!(conv.messages[0].extra["is_error"], true);
        }
    }

    #[test]
    fn unknown_required_records_and_headers_are_refused() {
        assert!(Session::start(header(5), Path::new("log")).is_err());
        let mut s = session(4);
        s.record(json!({"type":"custom/extension","ignorable":true}))
            .unwrap();
        assert!(s.record(json!({"type":"custom/extension"})).is_err());
    }
}
