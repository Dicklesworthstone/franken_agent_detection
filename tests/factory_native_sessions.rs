//! Native Droid session format. The anonymized disk transcript at
//! https://github.com/kenn-io/agentsview/tree/f861159555fd41dacd182ed058c2ad49e9436ec0/internal/parser/testdata/factory
//! records result blocks, modelId/apiProvider and message visibility.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, FactoryConnector, NormalizedConversation, ScanContext, ScanRoot,
    token_extraction::extract_tokens_for_agent,
};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn transcript(path: &Path, header: Value, rows: &[Value]) {
    let mut lines = vec![header.to_string()];
    for (i, message) in rows.iter().enumerate() {
        lines.push(
            json!({"type":"message","id":format!("m{i}"),"message":message,
            "timestamp":1_700_000_000_000_u64 + u64::try_from(i).unwrap()})
            .to_string(),
        );
    }
    fs::write(path, lines.join("\n")).unwrap();
}

fn scan(path: &Path) -> Vec<NormalizedConversation> {
    FactoryConnector::new()
        .scan(&ScanContext::with_roots(
            PathBuf::new(),
            vec![ScanRoot::local(path.to_owned())],
            None,
        ))
        .unwrap()
}

#[test]
fn native_tool_timeline_keeps_call_output_thinking_and_model_switches() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("one.jsonl");
    transcript(
        &path,
        json!({"type":"session_start","id":"s","cwd":"/repo"}),
        &[
            json!({"role":"user","visibility":"llm_only","content":[{"type":"text","text":"hidden prompt"}]}),
            json!({"role":"user","visibility":"user_only","content":"MCP connected"}),
            json!({"role":"user","content":"Inspect the crate"}),
            json!({"role":"assistant","modelId":"custom-alpha","apiProvider":"hosted","reasoningEffort":"high","content":[
                {"type":"thinking","thinking":"Check manifest","signature":"private-signature"},
                {"type":"tool_use","id":"read","name":"Read","input":{"file_path":"Cargo.toml"}}
            ]}),
            json!({"role":"user","visibility":"user_only","content":[{"type":"tool_result","tool_use_id":"read",
            "is_error":true,"content":[{"type":"text","text":"file missing"},{"type":"image","source":{"data":"encoded-pixels"}}]}]}),
            json!({"role":"assistant","modelId":"custom-beta","apiProvider":"second-host","content":"Finished"}),
        ],
    );
    let session = scan(&path).pop().unwrap();
    assert_eq!(session.title.as_deref(), Some("Inspect the crate"));
    let rows = &session.messages;
    assert_eq!(
        rows.iter().map(|r| r.role.as_str()).collect::<Vec<_>>(),
        ["system", "user", "assistant", "tool", "assistant"]
    );
    assert_eq!(rows[2].author.as_deref(), Some("custom-alpha"));
    assert!(rows[2].content.contains("Check manifest"));
    assert_eq!(rows[2].invocations[0].call_id.as_deref(), Some("read"));
    let usage =
        extract_tokens_for_agent("factory", &rows[2].extra, &rows[2].content, &rows[2].role);
    assert_eq!(usage.model_name.as_deref(), Some("custom-alpha"));
    assert_eq!(usage.provider.as_deref(), Some("hosted"));
    assert_eq!(usage.tool_call_count, 1);
    assert_eq!(rows[3].content, "file missing\n[Image]");
    assert_eq!(rows[3].extra["tool_use_id"], "read");
    assert_eq!(rows[3].extra["is_error"], true);
    assert!(rows[3].invocations.is_empty());
    assert_eq!(rows[4].author.as_deref(), Some("custom-beta"));
    for row in rows {
        let extra = row.extra.to_string();
        assert!(!extra.contains("private-signature") && !extra.contains("encoded-pixels"));
    }
}

#[test]
fn mixed_results_preserve_native_order_and_do_not_enter_the_authored_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mixed.jsonl");
    transcript(
        &path,
        json!({"type":"session_start","id":"mixed"}),
        &[
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"a","content":"first output"},
                {"type":"text","text":"What happened?"},
                {"type":"tool_result","tool_use_id":"b","content":[],"is_error":false},
                {"type":"text","text":"Please explain."}
            ]}),
            json!({"role":"assistant","content":[{"type":"redacted_thinking","data":"hidden"}]}),
        ],
    );
    let session = scan(&path).pop().unwrap();
    assert_eq!(session.title.as_deref(), Some("What happened?"));
    assert_eq!(
        session
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>(),
        [
            "first output",
            "What happened?",
            "[Tool Result]",
            "Please explain."
        ]
    );
    assert_eq!(
        session.messages.iter().map(|m| m.idx).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(
        session.messages[1].extra.pointer("/message/content/0/text"),
        Some(&json!("What happened?"))
    );
    assert_eq!(session.messages[2].extra["tool_use_id"], "b");
    assert!(
        session
            .messages
            .iter()
            .all(|m| m.extra.to_string().find("hidden").is_none())
    );
}

#[test]
fn task_lineage_and_session_accounting_survive_independent_scans() {
    let temp = tempfile::tempdir().unwrap();
    let session = temp.path().join("task.jsonl");
    let settings = session.with_extension("settings.json");
    transcript(
        &session,
        json!({"type":"session_start","id":"child","callingSessionId":"parent","callingToolUseId":"call-17"}),
        &[
            json!({"role":"user","content":"worker input"}),
            json!({"role":"assistant","content":"worker output"}),
        ],
    );
    fs::write(&settings, json!({"model":"worker-model","apiProviderLock":"custom",
        "tokenUsage":{"inputTokens":42,"outputTokens":7,"cacheReadTokens":0,"factoryCredits":0.5,"key":"ignore"},
        "childInclusiveTokenUsageBySessionId":{
            "grandchild":{"outputTokens":15,"cacheCreationTokens":16,"thinkingTokens":2},
            "malformed":{"outputTokens":-1,"thinkingTokens":"oops"}
        }}).to_string()).unwrap();
    let rows = scan(&settings);
    assert_eq!(rows.len(), 1);
    let c = &rows[0];
    assert_eq!(c.external_id.as_deref(), Some("child"));
    assert_eq!(c.metadata["parent_session_id"], "parent");
    assert_eq!(c.metadata["parent_tool_call_id"], "call-17");
    assert_eq!(c.metadata["is_sidechain"], true);
    assert_eq!(c.metadata["provider"], "custom");
    assert_eq!(
        c.metadata["tokenUsage"],
        json!({"inputTokens":42,"outputTokens":7,"cacheReadTokens":0,"factoryCredits":0.5})
    );
    assert_eq!(
        c.metadata["childInclusiveTokenUsageBySessionId"],
        json!({"grandchild":{"outputTokens":15,"cacheCreationTokens":16,"thinkingTokens":2}})
    );
    assert!(
        c.messages
            .iter()
            .all(|m| m.extra.get("tokenUsage").is_none())
    );
}

#[test]
fn subagent_filter_preserves_root_and_resumed_sessions() {
    use std::process::Command;
    let temp = tempfile::tempdir().unwrap();
    for (id, link) in [
        ("worker", json!({"callingSessionId":"main"})),
        ("main", json!({})),
        ("resume", json!({"previousSessionId":"main"})),
        ("broken", json!({"callingSessionId":"broken"})),
    ] {
        let mut start = json!({"type":"session_start","id":id});
        start
            .as_object_mut()
            .unwrap()
            .extend(link.as_object().unwrap().clone());
        transcript(
            &temp.path().join(format!("{id}.jsonl")),
            start,
            &[json!({"role":"user","content":id})],
        );
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "factory_subagent_filter_child"])
        .env("FAD_FACTORY_FILTER_FIXTURE", temp.path())
        .env("CASS_SKIP_SUBAGENTS", " Yes ")
        .env("CASS_EXCLUDE_PATHS", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn factory_subagent_filter_child() {
    let Some(dir) = std::env::var_os("FAD_FACTORY_FILTER_FIXTURE").map(PathBuf::from) else {
        return;
    };
    for id in ["main", "resume", "broken", "worker"] {
        let rows = scan(&dir.join(format!("{id}.jsonl")));
        if id == "worker" {
            assert!(rows.is_empty());
        } else {
            assert_eq!(rows.len(), 1);
            assert!(rows[0].metadata.get("is_sidechain").is_none());
        }
    }
}
