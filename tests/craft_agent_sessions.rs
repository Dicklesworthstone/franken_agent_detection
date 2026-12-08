#![cfg(feature = "connectors")]

use franken_agent_detection::{
    AgentDetectOptions, AgentDetectRootOverride, Connector, CraftAgentConnector, ScanContext,
    ScanRoot, SourceScanHooks, detect_installed_agents, extract_tokens_for_agent,
};
use serde_json::json;
use std::{fs, path::Path};

const SESSION: &str = include_str!("../fixtures/craft_agent/sessions/demo/session.jsonl");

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
            root: config,
        }],
    })
    .unwrap();
    assert!(detection.installed_agents[0].detected);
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
