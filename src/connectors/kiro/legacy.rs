//! Kiro CLI 1.x saved `ConversationState`. Its paired history is separate from
//! the active context window, duplicate display transcript and injected context.
//! Wire definitions are in aws/amazon-q-developer-cli @ 15cc8f3c, chat/{message,conversation}.rs.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::utils::unwrap_skill_invocations;
use super::{
    NormalizedConversation, NormalizedInvocation, NormalizedMessage, first_line_capped,
    parse_timestamp,
};

#[derive(Deserialize)]
pub(super) struct Saved {
    conversation_id: String,
    history: Vec<Exchange>,
    next_message: Option<User>,
    model_info: Option<Model>,
}
#[derive(Deserialize)]
struct Model {
    model_id: Option<String>,
}
#[derive(Deserialize)]
struct Exchange {
    user: User,
    assistant: Answer,
    request_metadata: Option<ReplyMetadata>,
}
#[derive(Deserialize)]
struct ReplyMetadata {
    stream_end_timestamp_ms: Option<i64>,
    model_id: Option<String>,
    request_id: Option<String>,
}
#[derive(Deserialize)]
struct User {
    content: UserContent,
    timestamp: Option<Value>,
    env_context: Option<Environment>,
}
#[derive(Deserialize)]
struct Environment {
    env_state: Option<EnvironmentState>,
}
#[derive(Deserialize)]
struct EnvironmentState {
    current_working_directory: Option<PathBuf>,
}
#[derive(Deserialize)]
enum UserContent {
    Prompt {
        prompt: String,
    },
    CancelledToolUses {
        prompt: Option<String>,
        tool_use_results: Vec<ToolResult>,
    },
    ToolUseResults {
        tool_use_results: Vec<ToolResult>,
    },
}
#[derive(Deserialize)]
struct ToolResult {
    tool_use_id: String,
    status: Option<String>,
    content: Vec<ResultBlock>,
}
#[derive(Deserialize)]
enum ResultBlock {
    Text(String),
    Json(Value),
}
#[derive(Deserialize)]
enum Answer {
    Response {
        message_id: Option<String>,
        content: String,
    },
    ToolUse {
        message_id: Option<String>,
        content: String,
        tool_uses: Vec<Call>,
    },
}
#[derive(Deserialize)]
struct Call {
    id: String,
    name: String,
    orig_name: Option<String>,
    args: Option<Value>,
}

#[derive(Default)]
struct Timeline {
    messages: Vec<NormalizedMessage>,
    calls: HashMap<String, String>,
    workspace: Option<PathBuf>,
}

impl Timeline {
    fn push(
        &mut self,
        role: &str,
        content: String,
        time: Option<i64>,
        extra: Value,
        author: Option<String>,
        invocations: Vec<NormalizedInvocation>,
    ) {
        if content.trim().is_empty() && invocations.is_empty() {
            return;
        }
        self.messages.push(NormalizedMessage {
            idx: i64::try_from(self.messages.len()).expect("bounded Kiro history fits i64"),
            role: role.into(),
            content,
            author,
            created_at: time,
            extra,
            invocations,
            snippets: Vec::new(),
        });
    }

    fn user(&mut self, user: User, pending: bool) {
        if self.workspace.is_none() {
            self.workspace = user
                .env_context
                .and_then(|v| v.env_state)
                .and_then(|v| v.current_working_directory)
                .filter(|path| !path.as_os_str().is_empty());
        }
        let time = user.timestamp.as_ref().and_then(parse_timestamp);
        let (prompt, results) = match user.content {
            UserContent::Prompt { prompt } => (Some(prompt), Vec::new()),
            UserContent::CancelledToolUses {
                prompt,
                tool_use_results,
            } => (prompt, tool_use_results),
            UserContent::ToolUseResults { tool_use_results } => (None, tool_use_results),
        };
        for result in results {
            let name = self.calls.get(&result.tool_use_id).cloned();
            let mut text = result
                .content
                .into_iter()
                .map(|block| match block {
                    ResultBlock::Text(text) => text,
                    ResultBlock::Json(value) => value.to_string(),
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.trim().is_empty() {
                text = name
                    .as_deref()
                    .map_or_else(|| "[Tool result]".into(), |n| format!("[Tool result: {n}]"));
            }
            let mut extra = json!({"tool_use_id": result.tool_use_id});
            if let Some(status) = result.status {
                extra["status"] = status.into();
            }
            if pending {
                extra["pending"] = true.into();
            }
            self.push("tool", text, time, extra, name, Vec::new());
        }
        if let Some(text) = prompt {
            let extra = if pending {
                json!({"pending":true})
            } else {
                json!({})
            };
            self.push("user", text, time, extra, None, Vec::new());
        }
    }

    fn answer(&mut self, answer: Answer, request: Option<ReplyMetadata>) {
        let (id, mut text, tools) = match answer {
            Answer::Response {
                message_id,
                content,
            } => (message_id, content, Vec::new()),
            Answer::ToolUse {
                message_id,
                content,
                tool_uses,
            } => (message_id, content, tool_uses),
        };
        let mut invocations = Vec::with_capacity(tools.len());
        for call in tools {
            self.calls.insert(call.id.clone(), call.name.clone());
            invocations.push(NormalizedInvocation {
                kind: "tool".into(),
                raw_name: call
                    .orig_name
                    .filter(|name| !name.is_empty() && name != &call.name),
                name: call.name,
                call_id: Some(call.id),
                arguments: call.args,
            });
        }
        if text.trim().is_empty() && !invocations.is_empty() {
            text = invocations
                .iter()
                .map(|i| format!("[Tool: {}]", i.name))
                .collect::<Vec<_>>()
                .join("\n");
        }
        unwrap_skill_invocations(&mut invocations);
        let mut extra = json!({});
        if let Some(id) = id {
            extra["message_id"] = id.into();
        }
        if !invocations.is_empty() {
            extra["cass"]["tool_call_count"] = invocations.len().into();
        }
        let time = request
            .as_ref()
            .and_then(|r| r.stream_end_timestamp_ms)
            .filter(|t| *t > 0);
        let model = request.and_then(|r| {
            if let Some(id) = r.request_id {
                extra["request_id"] = id.into();
            }
            r.model_id
        });
        self.push("assistant", text, time, extra, model, invocations);
    }
}

impl Saved {
    pub(super) fn project(self, path: &Path) -> Result<Option<NormalizedConversation>> {
        anyhow::ensure!(
            !self.conversation_id.trim().is_empty(),
            "Kiro saved conversation is missing its ID"
        );
        let mut timeline = Timeline::default();
        for entry in self.history {
            timeline.user(entry.user, false);
            timeline.answer(entry.assistant, entry.request_metadata);
        }
        if let Some(user) = self.next_message {
            timeline.user(user, true);
        }
        if timeline.messages.is_empty() {
            return Ok(None);
        }
        let times = timeline.messages.iter().filter_map(|m| m.created_at);
        let title = timeline
            .messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| first_line_capped(&m.content));
        let mut metadata = json!({"source":"kiro_legacy"});
        if let Some(model) = self.model_info.and_then(|info| info.model_id) {
            metadata["selected_model"] = model.into();
        }
        Ok(Some(NormalizedConversation {
            agent_slug: "kiro".into(),
            external_id: Some(self.conversation_id),
            source_path: path.to_owned(),
            title,
            started_at: times.clone().min(),
            ended_at: times.max(),
            workspace: timeline.workspace,
            metadata,
            messages: timeline.messages,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_history_survives_model_compaction_and_keeps_tool_and_pending_turns() {
        let state = json!({
            "conversation_id": "paired-session", "valid_history_range": [1, 2],
            "model_info": {"model_id":"auto"}, "transcript":["duplicate transcript"],
            "history":[
                {
                    "user":{"content":{"Prompt":{"prompt":"Find the record"}},"additional_context":"injected",
                        "timestamp":"2026-04-04T12:00:00Z","env_context":{"env_state":{
                            "current_working_directory":"/work/project","environment_variables":["unrelated"]}}},
                    "assistant":{"ToolUse":{"message_id":"a","content":"","tool_uses":[
                        {"id":"call-1","name":"fs_read","args":{"path":"a"},"orig_args":{"extra":"omit"}}]}},
                    "request_metadata":{"model_id":"model-a","request_id":"r","stream_end_timestamp_ms":1_775_304_001_000_i64}
                },
                {
                    "user":{"content":{"ToolUseResults":{"tool_use_results":[
                        {"tool_use_id":"call-1","status":"Success","content":[{"Text":"record"},{"Json":{"count":1}}]}]}}},
                    "assistant":{"Response":{"message_id":"b","content":"Found it."}}
                }
            ],
            "next_message":{"content":{"CancelledToolUses":{"prompt":"Try another query","tool_use_results":[]}}}
        });
        let conversation = Saved::deserialize(state)
            .unwrap()
            .project(Path::new("store"))
            .unwrap()
            .unwrap();
        let messages = conversation.messages;
        assert_eq!(
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>(),
            ["user", "assistant", "tool", "assistant", "user"]
        );
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/work/project"))
        );
        assert_eq!(conversation.title.as_deref(), Some("Find the record"));
        assert_eq!(conversation.metadata["selected_model"], "auto");
        assert_eq!(messages[1].author.as_deref(), Some("model-a"));
        assert_eq!(messages[1].extra["request_id"], "r");
        assert_eq!(
            messages[1].invocations[0].arguments,
            Some(json!({"path":"a"}))
        );
        assert_eq!(messages[2].author.as_deref(), Some("fs_read"));
        assert_eq!(messages[2].extra["tool_use_id"], "call-1");
        assert_eq!(messages[2].content, "record\n{\"count\":1}");
        assert_eq!(messages[4].extra["pending"], true);
        assert_eq!(messages[0].idx, 0);
        assert_eq!(conversation.ended_at, Some(1_775_304_001_000_i64));
        let indexed = serde_json::to_string(&messages).unwrap();
        for excluded in ["duplicate transcript", "injected", "unrelated", "orig_args"] {
            assert!(!indexed.contains(excluded));
        }
    }
}
