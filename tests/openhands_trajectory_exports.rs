//! The `OpenHands` V0 CLI can export the controller's trajectory to an arbitrary JSON file.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use franken_agent_detection::{
    Connector, DiscoveredSourceRole, OpenHandsConnector, Origin, ScanContext, ScanRoot,
};
use serde_json::{Value, json};

fn trajectory() -> Value {
    json!([
        {"id":0,"action":"system","source":"agent","args":{"openhands_version":"0.59.0","content":"DO_NOT_INDEX"}},
        {"id":1,"action":"message","source":"user","args":{"content":"Find the failing test"}},
        {"id":3,"action":"run","source":"agent","args":{"command":"cargo test","thought":"Checking"}},
        {"id":4,"observation":"run","source":"agent","cause":3,"content":"one failure","success":false,
            "extras":{"screenshot":"DO_NOT_INDEX","metadata":{"working_dir":"/remote/project"}}},
        {"id":8,"action":"finish","source":"agent","args":{"final_thought":"Found it."}}
    ])
}

fn save(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, value.to_string()).unwrap();
}

fn context(root: ScanRoot) -> ScanContext {
    ScanContext::with_roots(std::path::PathBuf::new(), vec![root], None)
}

#[test]
fn arbitrary_explicit_json_exports_and_exact_mirrors_replay_one_verified_source() {
    let temp = tempfile::tempdir().unwrap();
    let container = temp.path().join("transfer");
    let file = container.join("incident-review.json");
    save(&file, &trajectory());
    let mut older = trajectory();
    older.as_array_mut().unwrap().remove(0);
    older[1]["tool_call_metadata"] = json!({"function_name":"terminal", "tool_call_id":"call-1",
        "model_response":{"choices":[{"message":"DO_NOT_INDEX"}]}, "total_calls_in_response":1});
    save(&container.join("other.json"), &older);
    let connector = OpenHandsConnector::new();
    for root in [
        ScanRoot::local(file.clone()),
        ScanRoot::remote(container.clone(), Origin::remote("work"), None)
            .with_mirrored_source_path("/tmp/incident-review.json")
            .with_rewrite("/remote", "/local"),
    ] {
        let remote = root.origin.is_remote();
        let ctx = context(root);
        let sources = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, file);
        assert_eq!(sources[0].origin.is_remote(), remote);
        assert_eq!(sources[0].role, DiscoveredSourceRole::PrimarySessionLog);
        let chats = connector.scan(&ctx).unwrap();
        assert_eq!(chats.len(), 1);
        let chat = &chats[0];
        assert_eq!(chat.metadata["format"], "openhands-v0-trajectory");
        assert_eq!(chat.source_path, file);
        assert_eq!(chat.external_id, None);
        assert_eq!(chat.title.as_deref(), Some("Find the failing test"));
        assert_eq!(chat.messages.len(), 4);
        assert_eq!(
            chat.messages[1].extra["cass"]["tool_result"],
            json!({"content":"one failure","is_error":true})
        );
        assert_eq!(chat.messages[3].content, "Found it.");
        assert_eq!(
            chat.workspace.as_deref(),
            Some(Path::new(if remote {
                "/local/project"
            } else {
                "/remote/project"
            }))
        );
        assert!(
            !serde_json::to_string(chat)
                .unwrap()
                .contains("DO_NOT_INDEX")
        );
    }
    assert_eq!(
        connector
            .scan(&ScanContext::local_default(file.clone(), None))
            .unwrap()
            .len(),
        1
    );
    let older = connector
        .scan(&context(ScanRoot::local(container.join("other.json"))))
        .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].messages[2].extra["tool_call_id"], "call-1");
    assert!(
        connector
            .scan(&context(ScanRoot::local(container)))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn generic_arrays_damaged_exports_and_native_duplicate_caches_are_never_claimed() {
    let temp = tempfile::tempdir().unwrap();
    let connector = OpenHandsConnector::new();
    let file = temp.path().join("report.json");
    for content in [
        json!([{"id":0,"source":"user","action":"message","args":{"content":"generic chat"}}])
            .to_string(),
        json!({"events": trajectory()}).to_string(),
        {
            let mut items = trajectory();
            items[3]["id"] = json!(1);
            items.to_string()
        },
        {
            let mut items = trajectory();
            items.as_array_mut().unwrap().push(json!({"foreign":true}));
            items.to_string()
        },
        format!("{}garbage", trajectory()),
    ] {
        fs::write(&file, content).unwrap();
        let ctx = context(ScanRoot::local(file.clone()));
        assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
        assert!(connector.scan(&ctx).unwrap().is_empty());
    }
    let cache = temp
        .path()
        .join(".openhands/sessions/a/event_cache/0-25.json");
    save(&cache, &trajectory());
    assert!(
        connector
            .scan(&context(ScanRoot::local(cache)))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_changed_export_requests_retry_without_delivering_a_partial_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("export.json");
    save(&file, &trajectory());
    let mutate = file.clone();
    let ctx = context(ScanRoot::local(file.clone())).with_progress_tick(Arc::new(move || {
        fs::write(&mutate, "[]").unwrap();
    }));
    let connector = OpenHandsConnector::new();
    let mut count = 0;
    assert!(
        connector
            .scan_with_callback(&ctx, &mut |_| {
                count += 1;
                Ok(())
            })
            .is_err()
    );
    assert_eq!(count, 0);

    save(&file, &trajectory());
    let ctx = context(ScanRoot::local(file.clone()));
    assert!(
        connector
            .scan_with_callback(&ctx, &mut |_| {
                count += 1;
                fs::write(&file, "[]").unwrap();
                Ok(())
            })
            .is_err()
    );
    assert_eq!(count, 1);
}
