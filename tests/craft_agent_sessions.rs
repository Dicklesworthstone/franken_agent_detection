#![cfg(feature = "connectors")]

use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, Connector, CraftAgentConnector, ScanContext,
    ScanRoot, SourceScanHooks, detect_installed_agents, extract_tokens_for_agent,
};
use serde_json::json;
use std::{fs, path::Path};

const SESSION: &str = include_str!("../fixtures/craft_agent/sessions/demo/session.jsonl");

/// Posted on cass#571: a run of Craft Agents 0.11.4 on macOS, with only the
/// user name, SDK session ID and source slug replaced by its author.
const RECORDED: &str =
    include_str!("../fixtures/craft_agent/sessions/261222-gentle-glass/session.jsonl");

fn write_session(workspace: &Path, id: &str, content: &str) -> std::path::PathBuf {
    let dir = workspace.join("sessions").join(id);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session.jsonl");
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn registered_and_noindex_workspaces_scan_once_without_private_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join(".craft-agent");
    let builtin = config.join("workspaces.noindex/default");
    let outside = tmp.path().join("custom");
    let a = write_session(&builtin, "demo", SESSION);
    let b = write_session(
        &outside,
        "custom",
        &SESSION.replace("/workspace/craft", "/workspace/custom"),
    );
    write_session(
        &outside,
        "foreign",
        "{\"type\":\"user\",\"content\":\"not a header\"}\n",
    );
    fs::write(
        config.join("config.json"),
        json!({"workspaces":[{"rootPath":outside},{"rootPath":builtin}]}).to_string(),
    )
    .unwrap();
    fs::write(config.join("credentials.enc"), "EXCLUDED_CREDENTIAL").unwrap();
    let ctx = ScanContext::with_roots(
        tmp.path().into(),
        vec![ScanRoot::local(config.clone()), ScanRoot::local(builtin)],
        None,
    );
    let detection = detect_installed_agents(&AgentDetectOptions {
        only_connectors: Some(vec!["craft-agents".into()]),
        include_undetected: true,
        root_overrides: vec![AgentDetectRootOverride {
            slug: "craft_agent".into(),
            root: config.clone(),
        }],
    })
    .unwrap();
    assert!(detection.installed_agents[0].detected);
    let outside_store = outside.join("sessions");
    assert_eq!(
        detection.installed_agents[0].root_paths,
        [&config, &outside_store].map(|path| path.display().to_string()),
        "a host must learn where the workspaces outside the configuration are"
    );
    let connector = CraftAgentConnector::new();
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .all(|s| s.source_path == a || s.source_path == b)
    );
    let convs = connector.scan(&ctx).unwrap();
    assert_eq!(convs.len(), 2);
    assert_ne!(convs[0].external_id, convs[1].external_id);
    for conv in convs {
        assert_eq!(conv.messages.len(), 3);
        assert_eq!(conv.workspace.as_deref(), Some(Path::new("/project")));
        assert!(
            conv.messages[0]
                .content
                .contains(conv.source_path.parent().unwrap().to_str().unwrap())
        );
        let tool = &conv.messages[1];
        assert_eq!(tool.role, "tool");
        assert!(tool.content.contains("pub fn parse()"));
        assert_eq!(
            tool.invocations[0].arguments.as_ref().unwrap()["file_path"],
            "src/lib.rs"
        );
        let usage = extract_tokens_for_agent("craft_agent", &tool.extra, &tool.content, &tool.role);
        assert_eq!(usage.tool_call_count, 1);
        assert_eq!(usage.model_name.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(usage.input_tokens, None);
        assert_eq!(conv.metadata["token_usage"]["inputTokens"], 400);
        assert!(!serde_json::to_string(&conv).unwrap().contains("EXCLUDED_"));
    }
}

#[test]
fn a_recorded_session_keeps_its_prompt_tool_call_and_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let file = write_session(tmp.path(), "261222-gentle-glass", RECORDED);
    let ctx = ScanContext::with_roots(
        tmp.path().into(),
        vec![ScanRoot::local(tmp.path().into())],
        None,
    );
    let connector = CraftAgentConnector::new();
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    let mut completed = Vec::new();
    let mut found = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    completed.push(done.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |c| {
                found.push(c);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, [file]);
    assert_eq!(found.len(), 1);
    let conv = &found[0];
    let home = dirs::home_dir().unwrap();
    assert_eq!(
        conv.workspace.as_deref(),
        Some(
            home.join(".craft-agent/workspaces.noindex/my-workspace")
                .as_path()
        ),
        "without a working directory the session belongs to its workspace"
    );
    assert_eq!(
        conv.external_id.as_deref(),
        Some("~/.craft-agent/workspaces.noindex/my-workspace:261222-gentle-glass")
    );
    assert!(
        conv.title
            .as_deref()
            .unwrap()
            .starts_with("Please run a read-only check")
    );
    assert_eq!(conv.started_at, Some(1_797_924_707_727));
    assert_eq!(
        conv.ended_at,
        Some(1_797_924_747_385),
        "the header names the prompt's time, not the answer's"
    );
    assert_eq!(conv.metadata["token_usage"]["inputTokens"], 26_604);
    assert_eq!(conv.metadata["token_usage"]["costUsd"], 0.011_982);
    let roles: Vec<_> = conv.messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, ["user", "tool", "assistant"]);
    let tool = &conv.messages[1];
    assert!(tool.content.starts_with("Running Bash...\ntotal 40\n"));
    assert_eq!(tool.invocations[0].name, "Bash");
    assert_eq!(
        tool.invocations[0].arguments.as_ref().unwrap()["command"],
        "ls -la"
    );
    assert!(
        conv.messages[2]
            .content
            .starts_with("I successfully listed the files")
    );
    assert_eq!(conv.messages[2].created_at, Some(1_797_924_747_385));
}

#[test]
fn malformed_and_replaced_snapshots_never_authorize_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let file = write_session(tmp.path(), "demo", SESSION);
    let ctx = ScanContext::with_roots(tmp.path().into(), vec![ScanRoot::local(file.clone())], None);
    let connector = CraftAgentConnector::new();
    let mut completed = 0;
    let mut done = |_: &franken_agent_detection::SourceCompletion| {
        completed += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut done),
    };
    let mut emitted = 0;
    connector
        .scan_with_source_boundaries(&ctx, &mut hooks, &mut |_| {
            emitted += 1;
            fs::write(&file, format!("{SESSION}{{\"unfinished\""))?;
            Ok(())
        })
        .unwrap_err();
    connector
        .scan_with_source_boundaries(&ctx, &mut hooks, &mut |_| {
            emitted += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(emitted, 1);
    assert_eq!(completed, 0);
}

#[test]
fn attachment_only_turns_and_portable_tool_arguments_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let header = SESSION.lines().next().unwrap();
    let upload = json!({"id":"m1", "type":"user", "content":"", "attachments":[
        {"name":"diagram.png", "thumbnailBase64":"OMITTED_BINARY", "resizedBase64":"OMITTED_BINARY"}
    ]});
    let tool = json!({"id":"m2","type":"tool","content":"","toolName":"Read",
        "toolInput":{"paths":["{{SESSION_PATH}}/plans/next.md"]}});
    let path = write_session(tmp.path(), "demo", &format!("{header}\n{upload}\n{tool}\n"));
    let ctx = ScanContext::with_roots(tmp.path().into(), vec![ScanRoot::local(path.clone())], None);
    let conversations = CraftAgentConnector::new().scan(&ctx).unwrap();
    let messages = &conversations[0].messages;
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].content, "[Attachment: diagram.png]");
    assert!(
        !serde_json::to_string(&conversations)
            .unwrap()
            .contains("OMITTED_BINARY")
    );
    let args = messages[1].invocations[0].arguments.as_ref().unwrap();
    let expected = format!("{}/plans/next.md", path.parent().unwrap().display());
    assert_eq!(args["paths"][0], expected);
}

#[test]
fn interior_damage_recovers_both_sides_without_a_resume_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let header = SESSION.lines().next().unwrap();
    let before = json!({"id":"1", "type":"user","content":"first prompt"});
    let after = json!({"id":"2", "type":"assistant","content":"last answer"});
    let hidden = json!({"id":"3", "type":"auth-request","content":"PRIVATE"});
    let file = write_session(tmp.path(), "damaged", "");
    let mut bytes = format!("{header}\n{before}\n{{broken\n").into_bytes();
    bytes.extend_from_slice(b"\xff\n");
    bytes.extend_from_slice(format!("{hidden}\n{after}\n").as_bytes());
    fs::write(&file, bytes).unwrap();
    let healthy = write_session(tmp.path(), "healthy", SESSION);
    let ctx = ScanContext::with_roots(
        tmp.path().into(),
        vec![ScanRoot::local(tmp.path().into())],
        None,
    );
    let connector = CraftAgentConnector::new();
    let scanned = connector.scan(&ctx).unwrap();
    assert_eq!(scanned.len(), 2);
    let recovered = scanned.iter().find(|c| c.source_path == file).unwrap();
    assert_eq!(
        recovered
            .messages
            .iter()
            .map(|m| (m.idx, m.content.as_str()))
            .collect::<Vec<_>>(),
        [(0, "first prompt"), (1, "last answer")]
    );
    assert_eq!(recovered.metadata["cass"]["skipped_message_rows"], 2);

    let mut completed = Vec::new();
    let mut emitted = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |done| {
                    completed.push(done.source.source_path.clone());
                    Ok(())
                }),
            },
            &mut |c| {
                emitted.push(c.source_path);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(completed, vec![healthy.clone()]);
    assert_eq!(emitted, vec![file, healthy]);
}

/// The index and text of every message a scan of this one session delivers.
fn numbered(workspace: &Path, rows: &[String]) -> Vec<(i64, String)> {
    let header = SESSION.lines().next().unwrap();
    let path = write_session(
        workspace,
        "queued",
        &format!("{header}\n{}\n", rows.join("\n")),
    );
    let ctx = ScanContext::with_roots(workspace.into(), vec![ScanRoot::local(path)], None);
    let conversations = CraftAgentConnector::new().scan(&ctx).unwrap();
    conversations[0]
        .messages
        .iter()
        .map(|m| (m.idx, m.content.clone()))
        .collect()
}

fn row(id: &str, kind: &str, text: &str, at: Option<i64>, queued: Option<bool>) -> String {
    let mut row = json!({"id": id, "type": kind, "content": text});
    if let Some(at) = at {
        row["timestamp"] = json!(at);
    }
    if let Some(queued) = queued {
        row["isQueued"] = json!(queued);
    }
    row.to_string()
}

fn in_order(texts: &[&str]) -> Vec<(i64, String)> {
    (0..)
        .zip(texts.iter().map(|text| (*text).to_owned()))
        .collect()
}

#[test]
fn a_prompt_sent_from_the_queue_follows_the_answer_saved_behind_it() {
    let tmp = tempfile::tempdir().unwrap();
    let save = |rows: &[String]| numbered(tmp.path(), rows);
    let question = row("u1", "user", "question", Some(1_000), None);
    let answer = row("a1", "assistant", "answer", Some(1_500), None);
    let next = row("a2", "assistant", "second answer", Some(3_000), None);
    // Typed while the answer was written. Craft sends it once the answer is
    // done: the same row loses the flag and gets the time of sending.
    let waiting = row("u2", "user", "follow-up", Some(1_200), Some(true));
    let sent = row("u2", "user", "follow-up", Some(2_000), Some(false));

    assert_eq!(
        save(&[question.clone(), waiting, answer.clone()]),
        in_order(&["question", "answer"])
    );
    assert_eq!(
        save(&[question.clone(), sent.clone(), answer.clone()]),
        in_order(&["question", "answer", "follow-up"])
    );
    assert_eq!(
        save(&[question.clone(), sent, answer.clone(), next]),
        in_order(&["question", "answer", "follow-up", "second answer"])
    );

    // Two prompts queued during one answer are sent together, in their order.
    let first = row("u2", "user", "first follow-up", Some(2_000), Some(false));
    let second = row("u3", "user", "second follow-up", Some(2_001), Some(false));
    assert_eq!(
        save(&[question.clone(), first, second, answer.clone()]),
        in_order(&["question", "answer", "first follow-up", "second follow-up"])
    );

    // Nothing else moves: not a later row with an earlier time, and not a
    // prompt without a time.
    let late = row("a3", "assistant", "late note", Some(1_200), None);
    assert_eq!(
        save(&[question.clone(), answer.clone(), late]),
        in_order(&["question", "answer", "late note"])
    );
    let untimed = row("u4", "user", "untimed", None, None);
    assert_eq!(
        save(&[question, untimed, answer]),
        in_order(&["question", "untimed", "answer"])
    );
}
