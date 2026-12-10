//! OpenCode JSON ingestion through the public connector registry.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;

use franken_agent_detection::{ScanContext, ScanRoot, get_connector_factories};
use serde_json::{Value, json};
use tempfile::tempdir;

fn write(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

#[test]
fn base_factory_reads_legacy_session_message_and_part_files() {
    let temp = tempdir().unwrap();
    let storage = temp.path().join("storage");
    let session = storage.join("session/global/ses_one.json");
    write(
        &session,
        json!({"id":"ses_one","projectID":"global","directory":"/work","title":"History"}),
    );
    write(
        &storage.join("message/ses_one/msg_one.json"),
        json!({
            "id":"msg_one","role":"assistant","sessionID":"ses_one","modelID":"test-model",
            "providerID":"test-provider","tokens":{"input":19,"output":4}
        }),
    );
    write(
        &storage.join("part/msg_one/prt_one.json"),
        json!({
            "id":"prt_one","messageID":"msg_one","type":"text","text":"Recovered answer"
        }),
    );

    let ctx = ScanContext::with_roots(
        temp.path().join("state"),
        vec![ScanRoot::local(storage)],
        None,
    );
    let factories = get_connector_factories();
    let connector = factories
        .iter()
        .find(|(slug, _)| *slug == "opencode")
        .unwrap()
        .1();
    let sources = connector.discover_source_files(&ctx).unwrap();
    assert!(sources.iter().any(|file| file.source_path == session));
    let conversations = connector.scan(&ctx).unwrap();
    let conversation = conversations
        .iter()
        .find(|c| c.external_id.as_deref() == Some("ses_one"))
        .unwrap();
    assert_eq!(conversation.source_path, session);
    assert_eq!(conversation.workspace.as_deref(), Some(Path::new("/work")));
    let message = &conversation.messages[0];
    assert_eq!(message.content, "Recovered answer");
    assert_eq!(message.author.as_deref(), Some("test-model"));
    assert_eq!(message.extra["tokens"]["input"], 19);
}

#[test]
fn portable_generations_preserve_order_tools_usage_and_workspace() {
    use franken_agent_detection::{Connector, OpenCodeConnector};

    let dir = tempdir().unwrap();
    let old = dir.path().join("export-1.json");
    write(
        &old,
        json!({
            "info":{"id":"ses_old","projectID":"global","directory":"/old/project","time":{"created":1,"updated":7}},
            "messages":[
                {"info":{"id":"msg_z","role":"user","sessionID":"ses_old"},"parts":[
                    {"messageID":"msg_z","sessionID":"ses_old","type":"text","text":"First prompt"}
                ]},
                {"info":{"id":"msg_a","role":"assistant","sessionID":"ses_old","modelID":"m1","tokens":{"input":7,"output":4}},"parts":[
                    {"messageID":"msg_a","sessionID":"ses_old","type":"tool","tool":"read","callID":"call1","state":{"input":{"path":"lib.rs"},"output":"file contents"}}
                ]}
            ]
        }),
    );
    let latest = dir.path().join("export-2.json");
    write(
        &latest,
        json!({
            "info":{"id":"ses_new","projectID":"global","location":{"directory":"/new/project"},"time":{"created":10,"updated":16}},
            "messages":[
                {"id":"msg_z","type":"user","text":"First prompt","time":{"created":11}},
                {"id":"msg_a","type":"assistant","model":{"id":"m2","providerID":"example"},"time":{"created":12},"tokens":{"input":7,"output":4},
                 "content":[{"type":"text","text":"Answer"},{"type":"tool","id":"call2","name":"read","state":{"input":{"path":"lib.rs"},"content":[{"type":"text","text":"file contents"}]}}]}
            ]
        }),
    );

    let ctx = ScanContext::with_roots(
        dir.path().join("state"),
        vec![
            ScanRoot::local(old.clone()),
            ScanRoot::local(latest.clone()),
        ],
        None,
    );
    let connector = OpenCodeConnector::new();
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(discovered.len(), 2);
    assert!(discovered.iter().all(|s| !s.required_for_reconstruction));
    let conversations = connector.scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 2);
    for (i, conversation) in conversations.iter().enumerate() {
        assert_eq!(
            conversation.external_id.as_deref(),
            Some(["ses_old", "ses_new"][i])
        );
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new(["/old/project", "/new/project"][i]))
        );
        assert_eq!(conversation.title.as_deref(), Some("First prompt"));
        assert_eq!(conversation.messages.len(), 2);
        let reply = &conversation.messages[1];
        assert_eq!(reply.idx, 1);
        assert_eq!(reply.role, "assistant");
        assert!(reply.content.contains("file contents"));
        assert_eq!(
            reply.invocations[0].call_id.as_deref(),
            Some(["call1", "call2"][i])
        );
        assert_eq!(
            reply.invocations[0].arguments.as_ref().unwrap()["path"],
            "lib.rs"
        );
        assert_eq!(reply.extra["tokens"]["input"], 7);
        assert_eq!(reply.author.as_deref(), Some(["m1", "m2"][i]));
    }
}

#[test]
fn exact_export_selection_respects_mirror_identity_and_does_not_sweep_neighbors() {
    use franken_agent_detection::{Connector, OpenCodeConnector, Origin};
    let dir = tempdir().unwrap();
    let file = dir.path().join("selected.json");
    let export = json!({"info":{"id":"ses_export","projectID":"global","time":{"created":1}},
        "messages":[{"id":"msg_first","type":"user","text":"Visible"}]});
    write(&file, export.clone());
    write(&dir.path().join("unrelated.json"), export);
    let other = dir.path().join("credentials.json");
    write(
        &other,
        json!({"example":{"type":"api","key":"unrelated-data"}}),
    );
    let remote = ScanRoot::remote(dir.path().to_owned(), Origin::remote("work-machine"), None)
        .with_mirrored_source_path("/remote/Downloads/selected.json");
    let connector = OpenCodeConnector::new();
    let ctx = ScanContext::with_roots(
        dir.path().to_owned(),
        vec![remote, ScanRoot::local(other)],
        None,
    );
    let result = connector.scan(&ctx).unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].source_path, file);
    assert_eq!(result[0].metadata["origin"]["source_id"], "work-machine");
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
    assert!(
        connector
            .scan(&ScanContext {
                since_ts: Some(i64::MAX),
                ..ctx
            })
            .unwrap()
            .is_empty()
    );
    let missing = ScanContext::local_default(dir.path().join("missing.json"), None);
    assert!(connector.scan(&missing).unwrap().is_empty());
}

#[test]
fn selected_exports_report_corrupt_associations_after_emitting_healthy_siblings() {
    use franken_agent_detection::{Connector, OpenCodeConnector};
    let dir = tempdir().unwrap();
    let bad = dir.path().join("bad.json");
    write(
        &bad,
        json!({"info":{"id":"ses_bad","projectID":"global","time":{"created":1}},
        "messages":[{"info":{"id":"msg_bad","sessionID":"ses_other","role":"assistant"},"parts":[]}]}),
    );
    let good = dir.path().join("good.json");
    write(
        &good,
        json!({"info":{"id":"ses_good","projectID":"global","time":{"created":1}},
        "messages":[{"id":"msg_good","type":"user","text":"Good"}]}),
    );
    let ctx = ScanContext::with_roots(
        dir.path().to_owned(),
        vec![ScanRoot::local(bad), ScanRoot::local(good)],
        None,
    );
    let mut seen = Vec::new();
    let error = OpenCodeConnector::new()
        .scan_with_callback(&ctx, &mut |conversation| {
            seen.push(conversation.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert_eq!(seen, ["ses_good"]);
    assert!(format!("{error:#}").contains("foreign OpenCode"));
}

#[test]
fn an_unchanged_local_store_owns_its_session_over_a_new_export_copy() {
    use franken_agent_detection::{Connector, OpenCodeConnector};
    use std::time::{Duration, UNIX_EPOCH};
    let dir = tempdir().unwrap();
    let storage = dir.path().join("storage");
    let session = storage.join("session/global/ses_one.json");
    write(
        &session,
        json!({"id":"ses_one","projectID":"global","time":{"created":1}}),
    );
    let msg = storage.join("message/ses_one/msg_one.json");
    write(
        &msg,
        json!({"id":"msg_one","sessionID":"ses_one","role":"user"}),
    );
    let part = storage.join("part/msg_one/prt_one.json");
    write(
        &part,
        json!({"id":"prt_one","messageID":"msg_one","type":"text","text":"current history"}),
    );
    for path in [session, msg, part] {
        fs::File::open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
    }
    let export = dir.path().join("copied.json");
    write(
        &export,
        json!({"info":{"id":"ses_one","projectID":"global","time":{"created":1}},
        "messages":[{"id":"msg_old","type":"user","text":"stale history"}]}),
    );
    let ctx = ScanContext::with_roots(
        dir.path().to_owned(),
        vec![ScanRoot::local(storage), ScanRoot::local(export)],
        Some(5_000),
    );
    assert!(OpenCodeConnector::new().scan(&ctx).unwrap().is_empty());
}

#[test]
fn legacy_parts_and_messages_keep_their_native_parent() {
    use franken_agent_detection::{Connector, OpenCodeConnector};
    let dir = tempdir().unwrap();
    let root = dir.path().join("storage");
    write(
        &root.join("session/global/ses_one.json"),
        json!({"id":"ses_one","projectID":"global"}),
    );
    write(
        &root.join("message/ses_one/msg_one.json"),
        json!({"id":"msg_one","role":"user","sessionID":"ses_one"}),
    );
    write(
        &root.join("part/msg_one/prt_one.json"),
        json!({"id":"prt_one","type":"text","text":"Retained"}),
    );
    write(
        &root.join("part/msg_one/prt_other.json"),
        json!({"id":"prt_other","messageID":"msg_unrelated","type":"text","text":"Other message"}),
    );
    write(
        &root.join("message/ses_one/msg_two.json"),
        json!({"id":"msg_two","role":"user","sessionID":"ses_other"}),
    );
    write(
        &root.join("part/msg_two/prt_two.json"),
        json!({"id":"prt_two","messageID":"msg_two","type":"text","text":"Other session"}),
    );
    let ctx = ScanContext::with_roots(dir.path().to_owned(), vec![ScanRoot::local(root)], None);
    let conversations = OpenCodeConnector::new().scan(&ctx).unwrap();
    let session = conversations
        .iter()
        .find(|c| c.external_id.as_deref() == Some("ses_one"))
        .unwrap();
    assert_eq!(session.messages.len(), 1);
    assert_eq!(session.messages[0].content, "Retained");
}

#[test]
fn native_v1_subtasks_attachments_tool_errors_and_changed_paths_remain_searchable() {
    use franken_agent_detection::{Connector, OpenCodeConnector};

    let temp = tempdir().unwrap();
    let file = temp.path().join("session.json");
    let info = json!({"id":"ses_parts","projectID":"global","time":{"created":1}});
    let storage = temp.path().join("storage");
    write(&storage.join("session/global/ses_parts.json"), info.clone());
    let mut rows = Vec::new();
    for (id, role, parts) in [
        (
            "msg_01",
            "user",
            vec![
                json!({"type":"subtask","agent":"explore","description":"Trace the parser","prompt":"Where is the grammar loaded?"}),
            ],
        ),
        (
            "msg_02",
            "user",
            vec![
                json!({"type":"file","mime":"image/png","url":"data:image/png;base64,PRIVATE_IMAGE_BYTES"}),
            ],
        ),
        (
            "msg_03",
            "assistant",
            vec![
                json!({"type":"tool","tool":"read","callID":"call_read","state":{"status":"error","input":{"path":"missing"},"error":"No such fixture"}}),
                json!({"type":"tool","tool":"render","callID":"call_render","state":{"status":"completed","input":{},"output":"","attachments":[{"type":"file","filename":"preview.png","mime":"image/png","url":"data:image/png;base64,PRIVATE_TOOL_BYTES"}]}}),
                json!({"type":"patch","hash":"native-hash","files":["src/parser.rs","tests/grammar.rs"]}),
            ],
        ),
    ] {
        let message = json!({"id":id,"sessionID":"ses_parts","role":role});
        write(
            &storage.join(format!("message/ses_parts/{id}.json")),
            message.clone(),
        );
        let mut native_parts = Vec::new();
        for (i, mut part) in parts.into_iter().enumerate() {
            part["id"] = json!(format!("prt_{i}"));
            part["messageID"] = json!(id);
            part["sessionID"] = json!("ses_parts");
            write(
                &storage.join(format!("part/{id}/prt_{i}.json")),
                part.clone(),
            );
            native_parts.push(part);
        }
        rows.push(json!({"info":message,"parts":native_parts}));
    }
    write(&file, json!({"info":info,"messages":rows}));
    for path in [&file, &storage] {
        let ctx = ScanContext::with_roots(
            temp.path().to_owned(),
            vec![ScanRoot::local(path.clone())],
            None,
        );
        let conversations = OpenCodeConnector::new().scan(&ctx).unwrap();
        let messages = &conversations
            .iter()
            .find(|c| c.external_id.as_deref() == Some("ses_parts"))
            .unwrap()
            .messages;
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, "user");
        assert!(messages[0].content.contains("Where is the grammar loaded?"));
        assert!(messages[0].content.contains("Trace the parser"));
        assert_eq!(messages[1].content, "[File: image/png]");
        assert_eq!(messages[2].invocations.len(), 2);
        assert_eq!(
            messages[2].invocations[0].call_id.as_deref(),
            Some("call_read")
        );
        assert_eq!(
            messages[2].content,
            "[Tool Error]\nNo such fixture\n\n[File: preview.png]\n\n[Patch]\nsrc/parser.rs\ntests/grammar.rs"
        );
        assert!(
            !serde_json::to_string(messages)
                .unwrap()
                .contains("PRIVATE_")
        );
    }
}
