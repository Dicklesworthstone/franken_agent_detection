//! Native Codex thread IDs correlate forks and spawned workers across rollout files.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    CodexConnector, Connector, ScanContext, ScanRoot, extract_codex_tokens,
};
use serde_json::{Value, json};
use std::fs;

#[test]
fn fork_and_spawn_edges_resolve_to_native_thread_ids() {
    let temp = tempfile::tempdir().unwrap();
    let sessions = temp.path().join("sessions");
    fs::create_dir(&sessions).unwrap();
    let headers = [
        (
            "parent",
            json!({"id":"root","session_id":"root","creator_account_id":"private"}),
        ),
        (
            "fork",
            json!({"id":"branch","forked_from_id":"root","session_id":"branch"}),
        ),
        (
            "worker",
            json!({"id":"worker","session_id":"root","thread_source":"subagent",
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":"root","depth":1}}}}),
        ),
        (
            "nested",
            json!({"id":"leaf","parent_thread_id":"worker","source":{"subagent":{
            "thread_spawn":{"parent_thread_id":"old-parent"}}}}),
        ),
        ("legacy", json!({"cwd":"/tmp/project"})),
    ];
    for (name, payload) in headers {
        let meta = json!({"type":"session_meta","payload":payload});
        let text = json!({"type":"response_item","payload":{"role":"user","content":name}});
        fs::write(
            sessions.join(format!("rollout-{name}.jsonl")),
            format!("{meta}\n{text}\n"),
        )
        .unwrap();
    }
    let ctx = ScanContext::with_roots(
        temp.path().join("cass"),
        vec![ScanRoot::local(temp.path().to_owned())],
        None,
    );
    let conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 5);
    let meta = |name: &str| -> &Value {
        let id = format!("rollout-{name}");
        &conversations
            .iter()
            .find(|c| c.external_id.as_deref() == Some(&id))
            .unwrap()
            .metadata["codex"]
    };
    assert_eq!(
        *meta("parent"),
        json!({"thread_id":"root","session_id":"root"})
    );
    assert_eq!(meta("fork")["forked_from_id"], meta("parent")["thread_id"]);
    assert!(meta("fork").get("parent_thread_id").is_none());
    assert_eq!(
        meta("worker")["parent_thread_id"],
        meta("parent")["thread_id"]
    );
    assert_eq!(meta("worker")["thread_source"], "subagent");
    assert_eq!(
        meta("nested")["parent_thread_id"],
        meta("worker")["thread_id"]
    );
    assert!(meta("legacy").is_null());
}

fn scope(path: &std::path::Path) -> ScanContext {
    ScanContext::with_roots(
        path.join("cass"),
        vec![ScanRoot::local(path.to_path_buf())],
        None,
    )
}

fn write_rows(path: &std::path::Path, rows: &[Value]) {
    fs::write(
        path,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

#[test]
fn only_owner_headers_can_change_an_identified_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let owner = json!({"id":"fork","cwd":"/owner","forked_from_id":"parent"});
    let foreign = json!({"id":"parent","cwd":"/parent"});
    let cases = [
        (
            "foreign_workspace",
            vec![owner.clone(), foreign.clone()],
            Some("/owner"),
            Some("fork"),
        ),
        (
            "foreign_missing_workspace",
            vec![owner.clone(), json!({"id":"parent"})],
            Some("/owner"),
            Some("fork"),
        ),
        (
            "unidentified_workspace",
            vec![owner.clone(), json!({"cwd":"/unidentified"})],
            Some("/owner"),
            Some("fork"),
        ),
        (
            "unidentified_missing_workspace",
            vec![owner.clone(), json!({})],
            Some("/owner"),
            Some("fork"),
        ),
        (
            "blank_identity",
            vec![owner.clone(), json!({"id":" ","cwd":"/unidentified"})],
            Some("/owner"),
            Some("fork"),
        ),
        (
            "same_owner_updated_workspace",
            vec![
                owner.clone(),
                json!({"id":"fork","cwd":"/updated"}),
                foreign.clone(),
            ],
            Some("/updated"),
            Some("fork"),
        ),
        (
            "same_owner_missing_workspace",
            vec![owner, json!({"id":"fork"}), foreign.clone()],
            None,
            Some("fork"),
        ),
        (
            "owner_has_no_workspace",
            vec![json!({"id":"fork"}), foreign.clone()],
            None,
            Some("fork"),
        ),
        (
            "legacy_updated_workspace",
            vec![json!({"cwd":"/legacy"}), json!({"cwd":"/updated"})],
            Some("/updated"),
            None,
        ),
        (
            "legacy_missing_workspace",
            vec![json!({"cwd":"/legacy"}), json!({})],
            None,
            None,
        ),
        (
            "first_identified_owner",
            vec![
                json!({"cwd":"/legacy"}),
                json!({"id":"fork","cwd":"/identified"}),
                foreign.clone(),
            ],
            Some("/identified"),
            Some("fork"),
        ),
        (
            "first_identified_owner_without_workspace",
            vec![json!({"cwd":"/legacy"}), json!({"id":"fork"}), foreign],
            None,
            Some("fork"),
        ),
    ];
    for (name, headers, workspace, owner_id) in cases {
        let file = temp.path().join(format!("rollout-{name}.jsonl"));
        let mut rows: Vec<_> = headers
            .into_iter()
            .map(|payload| json!({"type":"session_meta","payload":payload}))
            .collect();
        rows.push(
            json!({"type":"response_item","payload":{"role":"user","content":"visible history"}}),
        );
        write_rows(&file, &rows);
        let conversations = CodexConnector::new().scan(&scope(&file)).unwrap();
        assert_eq!(conversations.len(), 1, "{name}");
        let conversation = &conversations[0];
        assert_eq!(
            conversation.workspace.as_deref(),
            workspace.map(std::path::Path::new),
            "{name}"
        );
        assert_eq!(
            conversation.metadata["codex"]["thread_id"].as_str(),
            owner_id,
            "{name}"
        );
    }
}

#[test]
fn inherited_headers_keep_message_and_accounting_scope_without_rewriting_owner_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("rollout-fork.jsonl");
    write_rows(
        &file,
        &[
            json!({"type":"session_meta","payload":{"id":"fork","cwd":"/owner/project",
                "model_provider":"fork-provider","forked_from_id":"parent"}}),
            json!({"type":"turn_context","payload":{"turn_id":"fork-turn","model":"fork-default"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"fork answer"}]}}),
            json!({"type":"token_usage_record","payload":{"thread_id":"fork","turn_id":"fork-turn",
                "response_id":"fork-response","model":"fork-sampled",
                "usage":{"input_tokens":4,"output_tokens":3}}}),
            json!({"type":"session_meta","payload":{"id":"parent","cwd":"/parent/project",
                "model_provider":"parent-provider"}}),
            json!({"type":"turn_context","payload":{"turn_id":"parent-turn","model":"parent-default"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"parent answer"}]}}),
            json!({"type":"token_usage_record","payload":{"thread_id":"parent","turn_id":"parent-turn",
                "response_id":"parent-response","model":"parent-sampled",
                "usage":{"input_tokens":7,"output_tokens":5}}}),
        ],
    );
    let ctx = ScanContext::with_roots(
        temp.path().join("cass"),
        vec![ScanRoot::local(file).with_rewrite("/owner", "/mapped")],
        None,
    );
    let conversations = CodexConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    let conversation = &conversations[0];
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(std::path::Path::new("/mapped/project"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "/owner/project"
    );
    assert_eq!(conversation.metadata["codex"]["thread_id"], "fork");
    assert_eq!(conversation.messages.len(), 2);
    for (message, thread, input, output) in [
        (&conversation.messages[0], "fork", 4, 3),
        (&conversation.messages[1], "parent", 7, 5),
    ] {
        assert_eq!(message.content, format!("{thread} answer"));
        assert_eq!(message.extra["cass"]["thread_id"], thread);
        assert_eq!(message.extra["cass"]["turn_id"], format!("{thread}-turn"));
        assert_eq!(message.extra["cass"]["model"], format!("{thread}-sampled"));
        assert_eq!(
            message.extra["cass"]["provider"],
            format!("{thread}-provider")
        );
        let tokens = extract_codex_tokens(&message.extra);
        assert_eq!(tokens.input_tokens, Some(input));
        assert_eq!(tokens.output_tokens, Some(output));
    }
}

#[test]
fn inherited_headers_do_not_reclassify_forks_or_poison_resume_receipts() {
    use franken_agent_detection::SourceScanHooks;
    use std::collections::BTreeSet;
    use std::process::Command;

    const TEST: &str = "inherited_headers_do_not_reclassify_forks_or_poison_resume_receipts";
    const CASE: &str = "FAD_CODEX_THREAD_FILTER_TEST";
    let Ok(mode) = std::env::var(CASE) else {
        for (setting, mode) in [("YeS", "skip"), ("0", "include")] {
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env("CASS_SKIP_SUBAGENTS", setting)
                .env(CASE, mode)
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stdout)
            );
        }
        return;
    };

    let temp = tempfile::tempdir().unwrap();
    let worker = json!({"id":"child","source":{"subagent":{"thread_spawn":{
        "parent_thread_id":"parent", "depth":2, "agent_nickname":"Iris",
        "agent_path":"/root/worker","agent_type":"explorer","private":"suppressed"}}}});
    let fork = json!({"id":"fork","thread_source":"user","forked_from_id":"child"});
    let meta = |p| json!({"type":"session_meta","payload":p});
    let write = |name: &str, headers: Vec<Value>| {
        let file = temp.path().join(format!("rollout-{name}.jsonl"));
        let mut rows: Vec<_> = headers.into_iter().map(|h| meta(h).to_string()).collect();
        rows.push(
            json!({"type":"response_item","payload":{"role":"user","content":name}}).to_string(),
        );
        fs::write(&file, rows.join("\n")).unwrap();
        file
    };
    let fork_file = write("fork", vec![fork.clone(), worker.clone()]);
    let worker_file = write("worker", vec![worker, fork]);
    let feature = write(
        "feature",
        vec![json!({"id":"feature","thread_source":"tui_side_chat","parent_thread_id":"parent"})],
    );
    let review = write(
        "review",
        vec![json!({"id":"review","source":{"subagent":"review"}})],
    );
    let modern = write(
        "modern",
        vec![
            json!({"id":"modern","thread_source":"subagent","parent_thread_id":"worker","agent_role":"tester"}),
        ],
    );
    let connector = CodexConnector::new();
    let expect = if mode == "skip" {
        BTreeSet::from([fork_file.clone(), feature.clone()])
    } else {
        BTreeSet::from([
            fork_file.clone(),
            worker_file.clone(),
            feature.clone(),
            review.clone(),
            modern.clone(),
        ])
    };

    for root in [temp.path(), fork_file.as_path(), worker_file.as_path()] {
        let ctx = scope(root);
        let expected: BTreeSet<_> = expect
            .iter()
            .filter(|p| *p == root || root == temp.path())
            .cloned()
            .collect();
        let mut delivered = BTreeSet::new();
        let mut completed = BTreeSet::new();
        connector.scan_with_source_boundaries(&ctx, &mut SourceScanHooks {
            should_scan_source: None,
            on_source_complete: Some(&mut |event| {
                assert_eq!(event.conversations_emitted, 1);
                completed.insert(event.source.source_path.clone());
                Ok(())
            })
        }, &mut |conv| {
            let metadata = &conv.metadata;
            if conv.source_path == worker_file {
                assert_eq!(metadata["is_sidechain"], true);
                assert_eq!(metadata["parent_session_id"], "parent");
                assert_eq!(metadata["codex"], json!({"thread_id":"child","parent_thread_id":"parent",
                    "subagent_kind":"thread_spawn","depth":2,"agent_nickname":"Iris","agent_path":"/root/worker","agent_role":"explorer"}));
            } else if conv.source_path == review {
                assert_eq!(metadata["is_sidechain"], true);
                assert_eq!(metadata["codex"]["subagent_kind"], "review");
                assert!(metadata.get("parent_session_id").is_none());
            } else if conv.source_path == modern {
                assert_eq!(metadata["parent_session_id"], "worker");
                assert_eq!(metadata["codex"]["agent_role"], "tester");
            } else {
                assert!(metadata.get("is_sidechain").is_none());
                assert!(metadata.get("parent_session_id").is_none());
            }
            delivered.insert(conv.source_path);
            Ok(())
        }).unwrap();
        assert_eq!(delivered, expected);
        assert_eq!(completed, expected);

        let mut streamed = BTreeSet::new();
        connector
            .scan_with_callback(&ctx, &mut |conv| {
                streamed.insert(conv.source_path);
                Ok(())
            })
            .unwrap();
        assert_eq!(streamed, expected);
    }
}
