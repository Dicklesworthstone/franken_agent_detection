#![cfg(feature = "connectors")]

use std::fs::{self, File, FileTimes, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use franken_agent_detection::{
    Connector, CursorConnector, NormalizedConversation, ScanContext, ScanRoot,
};
use serde_json::json;

const OVERSIZED: u64 = 100 * 1024 * 1024 + 1;

fn transcript(root: &Path, project: &str, id: &str) -> PathBuf {
    let path = root
        .join(".cursor/projects")
        .join(project)
        .join("agent-transcripts")
        .join(format!("{id}.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        json!({"role":"user","message":{"content":"original history"}}).to_string() + "\n",
    )
    .unwrap();
    path
}

fn metadata_path(transcript: &Path) -> PathBuf {
    transcript
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(".workspace-trusted")
}

fn metadata(path: &Path, workspace: &str) {
    fs::write(path, json!({"workspacePath":workspace}).to_string()).unwrap();
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.join("unused-state"),
        vec![ScanRoot::local(root.to_path_buf())],
        None,
    )
}

fn sparse_oversized(path: &Path) {
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(fs::metadata(path).unwrap().len() + OVERSIZED)
        .unwrap();
}

fn collect_stream(ctx: &ScanContext) -> (anyhow::Result<()>, Vec<NormalizedConversation>) {
    let mut conversations = Vec::new();
    let result = CursorConnector::new().scan_with_callback(ctx, &mut |conversation| {
        conversations.push(conversation);
        Ok(())
    });
    (result, conversations)
}

fn replace_preserving_size_and_mtime(path: &Path, replacement: &[u8]) {
    let before = fs::metadata(path).unwrap();
    assert_eq!(replacement.len() as u64, before.len());
    let staged = path.with_extension("replacement");
    fs::write(&staged, replacement).unwrap();
    File::options()
        .write(true)
        .open(&staged)
        .unwrap()
        .set_times(FileTimes::new().set_modified(before.modified().unwrap()))
        .unwrap();
    fs::rename(staged, path).unwrap();
}

#[test]
fn oversized_agent_records_fail_the_scan_but_healthy_siblings_are_delivered() {
    let temp = tempfile::tempdir().unwrap();
    let bad = transcript(temp.path(), "a-project", "oversized");
    let good = transcript(temp.path(), "z-project", "healthy");
    sparse_oversized(&bad);
    let ctx = context(temp.path());

    let (result, conversations) = collect_stream(&ctx);
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains("JSONL line exceeds"));
    assert!(format!("{error:#}").contains(bad.to_str().unwrap()));
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, good);
    assert!(CursorConnector::new().scan(&ctx).is_err());
}

#[test]
fn oversized_workspace_metadata_cannot_silently_erase_project_attribution() {
    let temp = tempfile::tempdir().unwrap();
    let bad = transcript(temp.path(), "a-project", "bad-metadata");
    let good = transcript(temp.path(), "z-project", "healthy");
    let sidecar = metadata_path(&bad);
    metadata(&sidecar, "/old/project");
    sparse_oversized(&sidecar);

    let (result, conversations) = collect_stream(&context(temp.path()));
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("workspace metadata exceeds the scan size cap"));
    assert!(error.contains(sidecar.to_str().unwrap()));
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, good);
}

#[test]
fn a_selected_transcript_disappearing_at_the_progress_tick_requires_retry() {
    let temp = tempfile::tempdir().unwrap();
    let missing = transcript(temp.path(), "a-project", "missing");
    let good = transcript(temp.path(), "z-project", "healthy");
    let once = AtomicBool::new(false);
    let removed = missing.clone();
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if !once.swap(true, Ordering::SeqCst) {
            fs::remove_file(&removed).unwrap();
        }
    }));

    let (result, conversations) = collect_stream(&ctx);
    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains(missing.to_str().unwrap()));
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, good);
}

#[cfg(unix)]
#[test]
fn same_size_same_mtime_replacement_before_read_is_not_accepted_as_the_selected_source() {
    let temp = tempfile::tempdir().unwrap();
    let replaced = transcript(temp.path(), "a-project", "replaced");
    let good = transcript(temp.path(), "z-project", "healthy");
    let new_content = fs::read_to_string(&replaced)
        .unwrap()
        .replace("original", "modified");
    let changed = replaced.clone();
    let once = AtomicBool::new(false);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if !once.swap(true, Ordering::SeqCst) {
            replace_preserving_size_and_mtime(&changed, new_content.as_bytes());
        }
    }));

    let (result, conversations) = collect_stream(&ctx);
    let error = format!("{:#}", result.unwrap_err());
    assert!(error.contains("source changed during scanning"));
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].source_path, good);
}

#[test]
fn changes_after_delivery_fail_the_scan_without_starving_later_histories() {
    let temp = tempfile::tempdir().unwrap();
    let changed = transcript(temp.path(), "a-project", "changed");
    let good = transcript(temp.path(), "z-project", "healthy");
    let mut delivered = Vec::new();

    let error = CursorConnector::new()
        .scan_with_callback(&context(temp.path()), &mut |conversation| {
            if conversation.source_path == changed {
                fs::remove_file(&changed).unwrap();
            }
            delivered.push(conversation.source_path);
            Ok(())
        })
        .unwrap_err();

    assert!(format!("{error:#}").contains(changed.to_str().unwrap()));
    assert_eq!(delivered, vec![changed, good]);
}

#[test]
fn workspace_creation_removal_and_replacement_during_delivery_require_retry() {
    for change in ["create", "remove", "replace"] {
        let temp = tempfile::tempdir().unwrap();
        let path = transcript(temp.path(), "project", "session");
        let sidecar = metadata_path(&path);
        if change != "create" {
            metadata(&sidecar, "/old/project");
        }
        let mut delivered = 0;
        let result =
            CursorConnector::new().scan_with_callback(&context(temp.path()), &mut |conversation| {
                delivered += 1;
                assert_eq!(
                    conversation.workspace.as_deref(),
                    (change != "create").then(|| Path::new("/old/project"))
                );
                match change {
                    "create" => metadata(&sidecar, "/new/project"),
                    "remove" => fs::remove_file(&sidecar).unwrap(),
                    "replace" => replace_preserving_size_and_mtime(
                        &sidecar,
                        json!({"workspacePath":"/new/project"})
                            .to_string()
                            .as_bytes(),
                    ),
                    _ => unreachable!(),
                }
                Ok(())
            });
        assert_eq!(delivered, 1, "{change}");
        assert!(
            result.is_err(),
            "{change} must keep the transcript eligible for retry"
        );
    }
}

#[test]
fn metadata_changes_before_read_do_not_emit_mixed_snapshot_conversations() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "project", "session");
    let sidecar = metadata_path(&path);
    let once = AtomicBool::new(false);
    let ctx = context(temp.path()).with_progress_tick(Arc::new(move || {
        if !once.swap(true, Ordering::SeqCst) {
            metadata(&sidecar, "/new/project");
        }
    }));

    let (result, conversations) = collect_stream(&ctx);
    assert!(format!("{:#}", result.unwrap_err()).contains("metadata appeared"));
    assert!(conversations.is_empty());
}

#[test]
fn malformed_lines_and_malformed_optional_metadata_remain_tolerable() {
    let temp = tempfile::tempdir().unwrap();
    let path = transcript(temp.path(), "project", "session");
    let mut bytes = fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{not valid json}\n");
    bytes.extend_from_slice(b"{\"role\":\"assistant\",\"content\":\"\xff\"}\n");
    bytes.extend_from_slice(
        json!({"role":"assistant","message":{"content":[
            {"type":"text","text":"healthy answer"},
            {"type":"tool_use","id":"read-1","name":"Read","input":{"path":"src/main.rs"}}
        ]}})
        .to_string()
        .as_bytes(),
    );
    bytes.push(b'\n');
    fs::write(&path, bytes).unwrap();
    fs::write(metadata_path(&path), b"{not valid metadata}\n").unwrap();

    let conversations = CursorConnector::new().scan(&context(temp.path())).unwrap();
    assert_eq!(conversations.len(), 1);
    assert!(conversations[0].workspace.is_none());
    assert_eq!(conversations[0].messages.len(), 2);
    assert_eq!(conversations[0].messages[0].content, "original history");
    assert!(
        conversations[0].messages[1]
            .content
            .contains("healthy answer")
    );
    assert_eq!(conversations[0].messages[1].invocations.len(), 1);
    assert_eq!(
        conversations[0].messages[1].invocations[0]
            .call_id
            .as_deref(),
        Some("read-1")
    );
}

#[test]
fn callback_cancellation_is_immediate_and_preserves_the_consumer_error() {
    let temp = tempfile::tempdir().unwrap();
    let bad = transcript(temp.path(), "a-project", "oversized");
    sparse_oversized(&bad);
    transcript(temp.path(), "b-project", "first-delivery");
    transcript(temp.path(), "c-project", "never-delivered");
    let mut delivered = 0;

    let error = CursorConnector::new()
        .scan_with_callback(&context(temp.path()), &mut |_| {
            delivered += 1;
            Err(anyhow::anyhow!("stop Cursor consumer"))
        })
        .unwrap_err();

    assert_eq!(delivered, 1);
    assert_eq!(error.to_string(), "stop Cursor consumer");
}
