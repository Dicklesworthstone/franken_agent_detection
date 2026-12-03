//! Saved pi_agent_rust state is independent of file order and the scanning host.
//! Producer: Dicklesworthstone/pi_agent_rust@57c710c7b52e6e395b9ae9198534cfedce45925a,
//! src/session_workdir.rs and src/session.rs (select_v2_active_leaf/reset_leaf).
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, NormalizedConversation, OmpConnector, Origin, PiAgentConnector, Platform,
    ScanContext, ScanRoot, SourceScanHooks,
};
use serde_json::{Value, json};

const ORIGINAL: &str = "/original/repo";
const SESSION: &str = "2026-12-01T10-00-00_saved.jsonl";

fn records() -> Vec<Value> {
    vec![
        json!({"type":"session","version":3,"id":"saved-session",
            "cwd":ORIGINAL,"leafId":"answer","provider":"anthropic",
            "modelId":"initial-model","timestamp":"2026-12-01T10:00:00Z"}),
        json!({"type":"message","id":"user","parentId":null,
            "message":{"role":"user","content":"Original request"}}),
        json!({"type":"model_change","id":"model","parentId":"user",
            "provider":"openai","modelId":"gpt-5.4"}),
        json!({"type":"message","id":"answer","parentId":"model",
            "message":{"role":"assistant","content":"Current branch answer"}}),
        json!({"type":"message","id":"other","parentId":"user",
            "message":{"role":"user","content":"Archived alternative"}}),
    ]
}

fn binding(id: &str, original: &str, previous: &str, cwd: &str) -> Value {
    json!({"type":"custom","customType":"pi.session.workdir.v1",
    "id":id,"parentId":"other","data":{
        "originalCwd":original,"previousCwd":previous,"cwd":cwd
    }})
}

struct Fixture {
    _temp: tempfile::TempDir,
    path: PathBuf,
    context: ScanContext,
}

impl Fixture {
    fn new(provider: &str, rows: &[Value]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let marker = if provider == "omp" { ".omp" } else { ".pi" };
        let path = temp
            .path()
            .join(marker)
            .join("agent/sessions/project")
            .join(SESSION);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        fs::write(&path, text).unwrap();
        let context = ScanContext::with_roots(
            temp.path().join("unused-state"),
            vec![ScanRoot::remote(
                path.clone(),
                Origin::remote("saved-state"),
                Some(Platform::Linux),
            )],
            None,
        );
        Self {
            _temp: temp,
            path,
            context,
        }
    }

    fn scan(&self, provider: &str) -> NormalizedConversation {
        let connector: Box<dyn Connector> = if provider == "omp" {
            Box::new(OmpConnector::new())
        } else {
            Box::new(PiAgentConnector::new())
        };
        let before = fs::read(&self.path).unwrap();
        let sources = connector.discover_source_files(&self.context).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].source_path, self.path);
        let mut conversations = connector.scan(&self.context).unwrap();
        assert_eq!(conversations.len(), 1);
        let mut streamed = Vec::new();
        connector
            .scan_with_callback(&self.context, &mut |conversation| {
                streamed.push(conversation);
                Ok(())
            })
            .unwrap();
        assert_eq!(
            serde_json::to_value(&streamed).unwrap(),
            serde_json::to_value(&conversations).unwrap()
        );
        let mut bounded = Vec::new();
        let mut completed = Vec::new();
        connector
            .scan_with_source_boundaries(
                &self.context,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |completion| {
                        assert_eq!(completion.conversations_emitted, 1);
                        assert!(completion.required_sidecars.is_empty());
                        completed.push(completion.source.clone());
                        Ok(())
                    }),
                },
                &mut |conversation| {
                    bounded.push(conversation);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&bounded).unwrap(),
            serde_json::to_value(&conversations).unwrap()
        );
        if connector.supports_source_boundaries() {
            assert_eq!(completed, sources);
        } else {
            assert!(completed.is_empty());
        }
        assert_eq!(fs::read(&self.path).unwrap(), before);
        conversations.remove(0)
    }
}

#[test]
fn latest_workdir_binding_applies_even_when_saved_off_the_active_branch() {
    let mut rows = records();
    rows.push(binding("old-binding", ORIGINAL, ORIGINAL, "/relocated/one"));
    rows.push(binding(
        "latest-binding",
        ORIGINAL,
        "/relocated/one",
        "/relocated/two",
    ));
    let fixture = Fixture::new("pi_agent", &rows);
    let conversation = fixture.scan("pi_agent");
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/relocated/two"))
    );
    let binding = &conversation.metadata["workspace_binding"];
    assert_eq!(binding["status"], "attached");
    assert_eq!(binding["entry_id"], "latest-binding");
    assert_eq!(binding["original_cwd"], ORIGINAL);
    assert_eq!(binding["previous_cwd"], "/relocated/one");
    assert_eq!(binding["source_line"], 7);
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "answer");
    assert_eq!(conversation.metadata["model_id"], "gpt-5.4");
    assert_eq!(conversation.messages.len(), 3);
    assert_eq!(
        conversation.messages[2].extra["cass"]["on_active_branch"],
        false
    );
}

#[test]
fn invalid_latest_binding_never_revives_a_superseded_workspace() {
    let mut missing = binding("bad", ORIGINAL, ORIGINAL, "/relocated/new");
    missing["data"]
        .as_object_mut()
        .unwrap()
        .remove("previousCwd");
    let mut future = binding("bad", ORIGINAL, ORIGINAL, "/relocated/new");
    future["customType"] = "pi.session.workdir.v2".into();
    for (bad, status) in [
        (
            binding("bad", "/wrong/origin", ORIGINAL, "/relocated/new"),
            "invalid",
        ),
        (
            binding("bad", "/original/./repo", ORIGINAL, "/relocated/new"),
            "invalid",
        ),
        (
            binding("bad", ORIGINAL, ORIGINAL, "relative/path"),
            "invalid",
        ),
        (binding("bad", ORIGINAL, ORIGINAL, "/bad\0path"), "invalid"),
        (binding("bad", ORIGINAL, ORIGINAL, "C:relative"), "invalid"),
        (binding("bad", ORIGINAL, ORIGINAL, "\\\\server"), "invalid"),
        (missing, "invalid"),
        (future, "unsupported"),
    ] {
        let mut rows = records();
        rows.push(binding("old-binding", ORIGINAL, ORIGINAL, "/old/binding"));
        rows.push(bad);
        let conversation = Fixture::new("pi_agent", &rows).scan("pi_agent");
        assert_eq!(conversation.workspace, None, "{rows:?}");
        assert_eq!(conversation.metadata["workspace_binding"]["status"], status);
        assert_eq!(
            conversation.metadata["workspace_binding"]["entry_id"],
            "bad"
        );
        assert_eq!(conversation.messages.len(), 3);
    }
}

#[test]
fn unrelated_custom_metadata_does_not_change_workdir_state() {
    let mut rows = records();
    rows.push(binding("binding", ORIGINAL, ORIGINAL, "/attached/repo"));
    rows.push(json!({"type":"custom","id":"unrelated","parentId":"other",
        "customType":"another.extension","data":{"cwd":"/wrong/repo"}}));
    let conversation = Fixture::new("pi_agent", &rows).scan("pi_agent");
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/attached/repo"))
    );
    assert_eq!(
        conversation.metadata["workspace_binding"]["entry_id"],
        "binding"
    );
}

#[test]
fn original_workspace_and_omp_custom_metadata_remain_compatible() {
    let rows = records();
    let original = Fixture::new("pi_agent", &rows).scan("pi_agent");
    assert_eq!(original.workspace.as_deref(), Some(Path::new(ORIGINAL)));
    assert!(original.metadata.get("workspace_binding").is_none());
    let mut omp_rows = rows;
    omp_rows.push(binding("binding", ORIGINAL, ORIGINAL, "/pi-only"));
    let omp = Fixture::new("omp", &omp_rows).scan("omp");
    assert_eq!(omp.workspace.as_deref(), Some(Path::new(ORIGINAL)));
    assert!(omp.metadata.get("workspace_binding").is_none());
}

#[test]
fn remote_rewrites_apply_to_the_saved_binding_and_retain_header_provenance() {
    let mut rows = records();
    rows.push(binding(
        "binding",
        ORIGINAL,
        ORIGINAL,
        "/remote/attached/repo",
    ));
    let mut fixture = Fixture::new("pi_agent", &rows);
    fixture.context.scan_roots = vec![
        ScanRoot::remote(
            fixture.path.clone(),
            Origin::remote("saved-state"),
            Some(Platform::Linux),
        )
        .with_rewrite("/remote", "/mounted"),
    ];
    let conversation = fixture.scan("pi_agent");
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/mounted/attached/repo"))
    );
    assert_eq!(
        conversation.metadata["cass"]["workspace_original"],
        "/remote/attached/repo"
    );
    assert_eq!(
        conversation.metadata["workspace_binding"]["original_cwd"],
        ORIGINAL
    );
    assert_eq!(conversation.external_id.as_deref(), Some(SESSION));
    assert_eq!(conversation.source_path, fixture.path);
}

#[test]
fn windows_origin_bindings_are_interpreted_without_host_filesystem_probes() {
    for cwd in [
        r"C:\Users\alice\repo",
        r"D:/work/repo",
        r"\\server\share\repo",
    ] {
        let mut rows = records();
        rows.push(binding("binding", ORIGINAL, ORIGINAL, cwd));
        let conversation = Fixture::new("pi_agent", &rows).scan("pi_agent");
        assert_eq!(conversation.workspace.as_deref(), Some(Path::new(cwd)));
        assert_eq!(
            conversation.metadata["workspace_binding"]["status"],
            "attached"
        );
    }
}

#[test]
fn explicit_root_selection_keeps_archive_but_has_no_active_context() {
    let mut rows = records();
    rows[0]["leafId"] = "".into();
    rows.push(binding("binding", ORIGINAL, ORIGINAL, "/attached/repo"));
    let conversation = Fixture::new("pi_agent", &rows).scan("pi_agent");
    assert_eq!(conversation.messages.len(), 3);
    for message in &conversation.messages {
        assert_eq!(message.extra["cass"]["on_active_branch"], false);
        assert_eq!(message.extra["cass"]["in_active_context"], false);
    }
    assert_eq!(conversation.metadata["tree"]["active_leaf_id"], Value::Null);
    assert_eq!(
        conversation.metadata["tree"]["active_leaf_source"],
        "header_root"
    );
    assert_eq!(
        conversation.metadata["tree"]["active_branch_entry_count"],
        0
    );
    assert_eq!(conversation.metadata["tree"]["off_branch_message_count"], 3);
    assert_eq!(conversation.metadata["provider"], "anthropic");
    assert_eq!(conversation.metadata["model_id"], "initial-model");
    assert_eq!(
        conversation.workspace.as_deref(),
        Some(Path::new("/attached/repo"))
    );
}

#[test]
fn absent_or_unknown_leaf_keeps_native_last_entry_fallback() {
    for leaf in [None, Some("missing")] {
        let mut rows = records();
        if let Some(leaf) = leaf {
            rows[0]["leafId"] = leaf.into();
        } else {
            rows[0].as_object_mut().unwrap().remove("leafId");
        }
        let conversation = Fixture::new("pi_agent", &rows).scan("pi_agent");
        assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "other");
        assert_eq!(
            conversation.metadata["tree"]["active_leaf_source"],
            "last_entry"
        );
        assert_eq!(
            conversation.messages[2].extra["cass"]["in_active_context"],
            true
        );
    }
    let mut rows = records();
    rows[0]["leafId"] = "".into();
    let omp = Fixture::new("omp", &rows).scan("omp");
    assert_eq!(omp.metadata["tree"]["active_leaf_id"], "other");
}
