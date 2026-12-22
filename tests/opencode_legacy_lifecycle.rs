//! Legacy OpenCode conversations require a coherent session/message/part set.
#![cfg(feature = "connectors")]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use franken_agent_detection::{
    Connector, NormalizedConversation, OpenCodeConnector, Origin, ScanContext, ScanRoot,
    SourceScanHooks,
};
use serde_json::{Value, json};

fn write(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

struct Store {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Store {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("storage");
        fs::create_dir_all(root.join("session/global")).unwrap();
        fs::create_dir_all(root.join("message")).unwrap();
        Self { _temp: temp, root }
    }

    fn session(&self, id: &str) -> [PathBuf; 3] {
        let paths = [
            self.root.join(format!("session/global/{id}.json")),
            self.root.join(format!("message/{id}/msg_{id}.json")),
            self.root.join(format!("part/msg_{id}/prt_text.json")),
        ];
        write(
            &paths[0],
            json!({"id":id,"title":id,"directory":"/source/work","projectID":"global"}),
        );
        write(
            &paths[1],
            json!({"id":format!("msg_{id}"),"sessionID":id,"role":"assistant","modelID":"model-1","time":{"created":100}}),
        );
        write(
            &paths[2],
            json!({"id":"prt_text","messageID":format!("msg_{id}"),"type":"text","text":"original"}),
        );
        paths
    }

    fn context(&self) -> ScanContext {
        ScanContext::with_roots(
            PathBuf::new(),
            vec![
                ScanRoot::remote(self.root.clone(), Origin::remote("source-machine"), None)
                    .with_rewrite("/source", "/mapped"),
            ],
            None,
        )
    }
}

fn stream(ctx: &ScanContext) -> (Vec<NormalizedConversation>, anyhow::Result<()>) {
    let mut conversations = Vec::new();
    let result = OpenCodeConnector::new().scan_with_callback(ctx, &mut |conversation| {
        conversations.push(conversation);
        Ok(())
    });
    (conversations, result)
}

#[test]
fn read_failures_in_any_dependency_discard_that_session_and_stream_healthy_siblings() {
    for failed in 0..3 {
        let store = Store::new();
        let bad = store.session("ses_a_bad");
        let good = store.session("ses_b_good");
        fs::write(&bad[failed], [0xff, 0xfe]).unwrap();
        let ctx = store.context();
        let sources = OpenCodeConnector::new()
            .discover_source_files(&ctx)
            .unwrap();
        assert!(sources.iter().any(|file| file.source_path == bad[failed]));
        let (rows, result) = stream(&ctx);
        let error = result.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_path, good[0]);
        assert_eq!(
            rows[0].workspace.as_deref(),
            Some(Path::new("/mapped/work"))
        );
        assert_eq!(rows[0].metadata["origin"]["source_id"], "source-machine");
        assert!(OpenCodeConnector::new().scan(&ctx).is_err());
    }
}

#[test]
fn malformed_candidates_remain_tolerant_and_complete_reads_match_streaming() {
    let store = Store::new();
    let good = store.session("ses_good");
    fs::write(good[1].parent().unwrap().join("malformed.json"), "{broken").unwrap();
    fs::write(good[2].parent().unwrap().join("malformed.json"), "{broken").unwrap();
    fs::write(store.root.join("session/global/malformed.json"), "{broken").unwrap();
    write(
        &good[2].parent().unwrap().join("future.json"),
        json!({"type":"future-part","payload":"unrecognized"}),
    );
    let ctx = store.context();
    let expected = OpenCodeConnector::new().scan(&ctx).unwrap();
    let (actual, result) = stream(&ctx);
    result.unwrap();
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(expected.len(), 1);
    assert_eq!(expected[0].messages.len(), 1);
    assert_eq!(expected[0].messages[0].content, "original");
}

#[cfg(unix)]
#[test]
fn same_length_replacement_with_preserved_mtime_is_rejected_before_delivery() {
    for replaced in 0..3 {
        let store = Store::new();
        let selected = store.session("ses_a_bad");
        let good = store.session("ses_b_good");
        let path = selected[replaced].clone();
        let original = fs::read(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let once = AtomicBool::new(false);
        let ctx = store.context().with_progress_tick(Arc::new(move || {
            if once.swap(true, Ordering::SeqCst) {
                return;
            }
            let replacement = path.with_extension("replacement");
            fs::write(&replacement, &original).unwrap();
            File::open(&replacement)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            fs::rename(replacement, &path).unwrap();
        }));
        let (rows, result) = stream(&ctx);
        assert!(result.is_err(), "dependency {replaced}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source_path, good[0]);
    }
}

#[test]
fn dependency_changes_during_the_last_callback_require_retry() {
    for change in [
        "replace",
        "part_added",
        "part_removed",
        "message_added",
        "message_removed",
    ] {
        let store = Store::new();
        let selected = store.session("ses_selected");
        let mut delivered = 0;
        let mut hooks = SourceScanHooks {
            should_scan_source: Some(&mut |_| panic!("legacy store cannot skip by one file")),
            on_source_complete: Some(&mut |_| panic!("legacy store cannot certify one file")),
        };
        let result = OpenCodeConnector::new().scan_with_source_boundaries(
            &store.context(),
            &mut hooks,
            &mut |row| {
                delivered += 1;
                assert_eq!(row.messages[0].content, "original");
                match change {
                    "replace" => write(&selected[2], json!({"type":"text","text":"corrected"})),
                    "part_added" => write(
                        &selected[2].parent().unwrap().join("prt_new.json"),
                        json!({"type":"text","text":"new"}),
                    ),
                    "part_removed" => fs::remove_file(&selected[2]).unwrap(),
                    "message_added" => write(
                        &selected[1].parent().unwrap().join("msg_new.json"),
                        json!({"id":"msg_new","role":"user"}),
                    ),
                    "message_removed" => fs::remove_file(&selected[1]).unwrap(),
                    _ => unreachable!(),
                }
                Ok(())
            },
        );
        assert!(result.is_err(), "{change}");
        assert_eq!(delivered, 1);
    }
}

#[test]
fn new_part_directory_is_checked_even_when_the_projection_was_empty() {
    let store = Store::new();
    let selected = store.session("ses_empty");
    fs::remove_file(&selected[2]).unwrap();
    fs::remove_dir(selected[2].parent().unwrap()).unwrap();
    let path = selected[2].clone();
    let ctx = store.context().with_progress_tick(Arc::new(move || {
        write(
            &path,
            json!({"type":"text","text":"appeared while scanning"}),
        );
    }));
    let (rows, result) = stream(&ctx);
    assert!(result.is_err());
    assert!(rows.is_empty());
}

#[test]
fn cancellation_wins_over_an_earlier_source_failure() {
    #[derive(Debug, thiserror::Error)]
    #[error("stop import")]
    struct Stop;
    let store = Store::new();
    let bad = store.session("ses_a_bad");
    store.session("ses_b_cancel");
    store.session("ses_c_unvisited");
    fs::write(&bad[2], [0xff]).unwrap();
    let mut delivered = Vec::new();
    let error = OpenCodeConnector::new()
        .scan_with_callback(&store.context(), &mut |row| {
            delivered.push(row.external_id.unwrap());
            Err(Stop.into())
        })
        .unwrap_err();
    assert!(error.downcast_ref::<Stop>().is_some());
    assert_eq!(delivered, ["ses_b_cancel"]);
}

#[test]
fn an_oversized_required_part_does_not_yield_a_successful_partial_session() {
    let store = Store::new();
    let bad = store.session("ses_a_bad");
    store.session("ses_b_good");
    let extra = bad[2].parent().unwrap().join("prt_oversized.json");
    File::create(extra)
        .unwrap()
        .set_len(101 * 1024 * 1024)
        .unwrap();
    let (rows, result) = stream(&store.context());
    assert!(result.is_err());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].external_id.as_deref(), Some("ses_b_good"));
}

#[test]
fn excluded_dependencies_are_not_read_and_do_not_make_a_session_fresh() {
    let store = Store::new();
    let selected = store.session("ses_selected");
    for file in &selected {
        File::open(file)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
    }
    let excluded = selected[2].parent().unwrap().join("prt_excluded.json");
    fs::write(&excluded, [0xff]).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "opencode_legacy_exclusion_child", "--nocapture"])
        .env("FAD_OPENCODE_LEGACY_EXCLUSION_ROOT", &store.root)
        .env("CASS_EXCLUDE_PATHS", excluded)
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
fn opencode_legacy_exclusion_child() {
    let Some(root) = std::env::var_os("FAD_OPENCODE_LEGACY_EXCLUSION_ROOT").map(PathBuf::from)
    else {
        return;
    };
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(root)], None);
    let connector = OpenCodeConnector::new();
    let rows = connector.scan(&ctx).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].messages[0].content, "original");
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 3);
    let fresh = ScanContext {
        since_ts: Some(5_000),
        ..ctx
    };
    assert!(connector.scan(&fresh).unwrap().is_empty());
    assert!(connector.discover_source_files(&fresh).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn unreadable_message_directories_are_reported_by_discovery_and_scanning() {
    use std::os::unix::fs::PermissionsExt;
    let store = Store::new();
    let bad = store.session("ses_a_bad");
    store.session("ses_b_good");
    let directory = bad[1].parent().unwrap();
    let old_permissions = fs::metadata(directory).unwrap().permissions();
    fs::set_permissions(directory, fs::Permissions::from_mode(0o0)).unwrap();
    if fs::read_dir(directory).is_ok() {
        // Elevated test users can bypass ordinary Unix read permissions.
        fs::set_permissions(directory, old_permissions).unwrap();
        return;
    }
    let ctx = store.context();
    let discovered = OpenCodeConnector::new().discover_source_files(&ctx);
    let (rows, result) = stream(&ctx);
    fs::set_permissions(directory, old_permissions).unwrap();
    assert!(discovered.is_err());
    assert!(result.is_err());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].external_id.as_deref(), Some("ses_b_good"));
}

#[test]
fn a_failed_legacy_session_retains_ownership_over_a_stale_portable_export() {
    let store = Store::new();
    let bad = store.session("ses_a_bad");
    store.session("ses_b_good");
    fs::write(&bad[2], [0xff]).unwrap();
    let export = store.root.parent().unwrap().join("copied.json");
    write(
        &export,
        json!({
            "info":{"id":"ses_a_bad","projectID":"global","time":{"created":100}},
            "messages":[{"id":"msg_copy","type":"user","text":"stale exported history"}]
        }),
    );
    let ctx = ScanContext::with_roots(
        PathBuf::new(),
        vec![ScanRoot::local(store.root.clone()), ScanRoot::local(export)],
        None,
    );
    let (rows, result) = stream(&ctx);
    assert!(result.is_err());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].external_id.as_deref(), Some("ses_b_good"));
}
