//! Portable Kiro CLI 1.x saves selected through the public connector.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, KiroConnector, Origin, ScanContext, ScanRoot,
};
use serde_json::{Value, json};

fn saved(id: &str) -> Value {
    json!({
        "conversation_id":id,
        "history":[{
            "user":{"content":{"Prompt":{"prompt":"Explain the build"}},
                "timestamp":"2026-04-04T12:00:00Z",
                "env_context":{"env_state":{"current_working_directory":"/remote/project","environment_variables":["PRIVATE"]}}},
            "assistant":{"Response":{"content":"The build is incremental.","message_id":"m1"}}
        }],
        "valid_history_range":[1,1],
        "context_manager":{"current_profile":"kiro_default","paths":["README.md",".kiro/skills/*/SKILL.md"]},
        "mcp_enabled":true, "mcp_server_versions":{}, "mcp_disabled_due_to_api_failure":false,
        "transcript":["PRIVATE display copy"], "latest_summary":"PRIVATE"
    })
}

fn write(path: &Path, document: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, document.to_string()).unwrap();
}

fn ctx(root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(std::path::PathBuf::new(), vec![root], None)
}

#[test]
fn selected_export_recovers_full_history_and_preserves_remote_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("ticket-review.json");
    write(&file, &saved("original"));
    write(&temp.path().join("neighbor.json"), &saved("decoy"));
    let connector = KiroConnector::new();
    for root in [
        ScanRoot::local(file.clone()),
        ScanRoot::remote(temp.path().into(), Origin::remote("fixture"), None)
            .with_mirrored_source_path("/project/exports/ticket-review.json")
            .with_rewrite("/remote", "/mapped"),
    ] {
        let remote = root.origin.is_remote();
        let origin = root.origin.clone();
        let context = ctx(root);
        let discovered = connector.discover_source_files(&context).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source_path, file);
        assert_eq!(discovered[0].origin, origin);
        assert_eq!(discovered[0].role, DiscoveredSourceRole::PrimarySessionLog);
        let conversations = connector.scan(&context).unwrap();
        assert_eq!(conversations.len(), 1);
        let chat = &conversations[0];
        assert_eq!(chat.external_id.as_deref(), Some("original"));
        assert_eq!(chat.messages.len(), 2);
        assert_eq!(chat.title.as_deref(), Some("Explain the build"));
        assert_eq!(chat.messages[1].content, "The build is incremental.");
        assert_eq!(chat.source_path, file);
        assert_eq!(
            chat.metadata["origin"],
            serde_json::to_value(&origin).unwrap()
        );
        assert_eq!(
            chat.workspace.as_deref(),
            Some(Path::new(if remote {
                "/mapped/project"
            } else {
                "/remote/project"
            }))
        );
        assert!(!serde_json::to_string(chat).unwrap().contains("PRIVATE"));
    }
    let stale = ScanContext::with_roots(
        temp.path().into(),
        vec![ScanRoot::local(file)],
        Some(i64::MAX),
    );
    assert!(connector.discover_source_files(&stale).unwrap().is_empty());
    assert!(
        connector
            .scan(&ctx(ScanRoot::local(temp.path().into())))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn unbranded_predecessors_configuration_and_native_sidecars_are_not_loose_exports() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("save.json");
    let connector = KiroConnector::new();
    let mut unbranded = saved("q");
    unbranded["context_manager"]["current_profile"] = json!("default");
    let mut generic = saved("generic");
    generic["context_manager"]["paths"] = json!(["README.md"]);
    generic
        .as_object_mut()
        .unwrap()
        .remove("mcp_server_versions");
    let mut only_profile = saved("settings");
    only_profile.as_object_mut().unwrap().remove("history");
    for doc in [
        &unbranded,
        &generic,
        &only_profile,
        &json!({"transcript":["display"]}),
    ] {
        write(&file, doc);
        let context = ctx(ScanRoot::local(file.clone()));
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&context).unwrap().is_empty());
    }
    // Both independently recorded Kiro-specific signals are supported.
    for omit in ["paths", "mcp_server_versions"] {
        let mut doc = saved("branded");
        if omit == "paths" {
            doc["context_manager"]
                .as_object_mut()
                .unwrap()
                .remove("paths");
        } else {
            doc.as_object_mut().unwrap().remove(omit);
        }
        write(&file, &doc);
        assert_eq!(
            connector
                .scan(&ctx(ScanRoot::local(file.clone())))
                .unwrap()
                .len(),
            1
        );
    }
    for sidecar in [
        ".kiro/sessions/cli/log.json",
        ".kiro/sessions/bucket/sess_a/session.json",
    ] {
        let metadata = temp.path().join(sidecar);
        write(&metadata, &saved("sidecar"));
        let context = ctx(ScanRoot::local(metadata));
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
        assert!(connector.scan(&context).unwrap().is_empty());
    }
}

#[test]
fn damaged_saves_yield_healthy_siblings_and_source_changes_require_retry() {
    let temp = tempfile::tempdir().unwrap();
    let bad = temp.path().join("corrupt.json");
    let healthy = temp.path().join("healthy.json");
    let mut doc = saved("bad");
    doc["history"][0]["assistant"] = json!({"UnknownAnswer":{}});
    write(&bad, &doc);
    write(&healthy, &saved("healthy"));
    let roots = vec![
        ScanRoot::local(bad),
        ScanRoot::local(healthy.clone()),
        ScanRoot::local(healthy.clone()),
    ];
    let context = ScanContext::with_roots(temp.path().into(), roots, None);
    let mut ids = Vec::new();
    let connector = KiroConnector::new();
    let error = connector
        .scan_with_callback(&context, &mut |chat| {
            ids.push(chat.external_id.unwrap());
            Ok(())
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("corrupt.json"));
    assert_eq!(ids, ["healthy"]);
    let mutate = healthy.clone();
    let context = ctx(ScanRoot::local(healthy.clone())).with_progress_tick(Arc::new(move || {
        fs::write(&mutate, "{}").unwrap();
    }));
    let mut emitted = false;
    assert!(
        connector
            .scan_with_callback(&context, &mut |_| {
                emitted = true;
                Ok(())
            })
            .is_err()
    );
    assert!(!emitted);
    write(&healthy, &saved("healthy"));
    let context = ctx(ScanRoot::local(healthy.clone()));
    assert!(
        connector
            .scan_with_callback(&context, &mut |_| {
                fs::write(&healthy, "{}").unwrap();
                Ok(())
            })
            .is_err()
    );
}

#[test]
fn exact_json_selection_never_falls_back_to_a_live_v2_or_v3_home() {
    const CHILD: &str = "FAD_KIRO_EXPORT_EXACT_TEST";
    if let Some(dir) = std::env::var_os(CHILD) {
        let dir = Path::new(&dir);
        for name in ["own.json", "foreign.json", "missing.json"] {
            let file = dir.join(name);
            let context = ScanContext::local_default(file.clone(), None);
            let connector = KiroConnector::new();
            let chats = connector.scan(&context).unwrap();
            let sources = connector.discover_source_files(&context).unwrap();
            assert_eq!(chats.len(), usize::from(name == "own.json"));
            assert_eq!(sources.len(), chats.len());
            if let Some(chat) = chats.first() {
                assert_eq!(chat.source_path, file);
            }
        }
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("live-profile");
    let sessions = home.join("sessions");
    let log = sessions.join("cli/live.jsonl");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        r#"{"version":"v1","kind":"Prompt","data":{"content":"unrelated native conversation"}}"#,
    )
    .unwrap();
    let v3 = sessions.join("bucket/sess_live/messages.jsonl");
    fs::create_dir_all(v3.parent().unwrap()).unwrap();
    fs::write(v3, "{}\n").unwrap();
    write(&temp.path().join("own.json"), &saved("own"));
    write(
        &temp.path().join("foreign.json"),
        &json!({"transcript":["other"]}),
    );
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "exact_json_selection_never_falls_back_to_a_live_v2_or_v3_home",
            "--nocapture",
        ])
        .env(CHILD, temp.path())
        .env("KIRO_HOME", &home)
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}",
        String::from_utf8_lossy(&child.stdout)
    );
}

#[test]
fn native_v2_and_v3_roots_can_be_combined_with_individually_selected_exports() {
    let temp = tempfile::tempdir().unwrap();
    let native = temp.path().join(".kiro/sessions");
    let v2 = native.join("cli/older.jsonl");
    let v3 = native.join("bucket/sess_newer/messages.jsonl");
    let portable = temp.path().join("backup.json");
    write(
        &v2,
        &json!({"kind":"Prompt","version":"v1","data":{"content":"v2"}}),
    );
    write(
        &v3,
        &json!({"id":"row","payload":{"type":"user","content":"v3"}}),
    );
    write(&portable, &saved("backup"));
    let context = ScanContext::with_roots(
        temp.path().into(),
        vec![
            ScanRoot::local(native),
            ScanRoot::local(portable.clone()),
            ScanRoot::local(portable.clone()),
        ],
        None,
    );
    let connector = KiroConnector::new();
    let mut found: Vec<_> = connector
        .scan(&context)
        .unwrap()
        .into_iter()
        .map(|chat| chat.source_path)
        .collect();
    found.sort();
    let mut expected = [v2, v3, portable];
    expected.sort();
    assert_eq!(found, expected);
    let mut discovered: Vec<_> = connector
        .discover_source_files(&context)
        .unwrap()
        .into_iter()
        .map(|s| s.source_path)
        .collect();
    discovered.sort();
    assert_eq!(discovered, expected);
}
