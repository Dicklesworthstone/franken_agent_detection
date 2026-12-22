//! Traversal failures must not make a partial Amp history look complete.
#![cfg(feature = "connectors")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use franken_agent_detection::{AmpConnector, Connector, ScanContext, ScanRoot};
use serde_json::json;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    removed: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("amp");
        let removed = root.join("m-directory");
        write_thread(&root, "a");
        write_thread(&removed, "m");
        write_thread(&root, "z");
        Self {
            _temp: temp,
            root,
            removed,
        }
    }

    fn context(&self) -> ScanContext {
        context(&self.root)
    }
}

fn write_thread(directory: &Path, id: &str) {
    fs::create_dir_all(directory).unwrap();
    fs::write(
        directory.join(format!("{id}-thread.json")),
        serde_json::to_vec(&json!({
            "id":format!("T-{id}"),
            "messages":[{"role":"user","content":format!("Question in {id}")}]
        }))
        .unwrap(),
    )
    .unwrap();
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.join("unused-state"),
        vec![ScanRoot::local(root.to_path_buf())],
        None,
    )
}

#[test]
fn disappearing_subtree_reports_failure_after_streaming_healthy_siblings() {
    let fixture = Fixture::new();
    let mut emitted = Vec::new();
    let error = AmpConnector::new()
        .scan_with_callback(&fixture.context(), &mut |conversation| {
            let id = conversation.external_id.unwrap();
            if id == "T-a" {
                // Sorting caches the root entries before the first delivery.
                // The child directory is opened only when the walker reaches
                // it, so removal here deterministically fails that descent.
                fs::remove_dir_all(&fixture.removed)?;
            }
            emitted.push(id);
            Ok(())
        })
        .unwrap_err();

    assert_eq!(emitted, ["T-a", "T-z"]);
    assert!(format!("{error:#}").contains(fixture.removed.to_str().unwrap()));
    let traversal = error.downcast_ref::<walkdir::Error>().unwrap();
    assert_eq!(
        traversal.io_error().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn consumer_cancellation_wins_over_an_earlier_traversal_failure() {
    let fixture = Fixture::new();
    write_thread(&fixture.root, "zz");
    let mut emitted = Vec::new();
    let error = AmpConnector::new()
        .scan_with_callback(&fixture.context(), &mut |conversation| {
            let id = conversation.external_id.unwrap();
            if id == "T-a" {
                fs::remove_dir_all(&fixture.removed)?;
            }
            let cancel = id == "T-z";
            emitted.push(id);
            if cancel {
                anyhow::bail!("consumer cancelled after traversal failure");
            }
            Ok(())
        })
        .unwrap_err();

    assert_eq!(emitted, ["T-a", "T-z"]);
    assert_eq!(
        error.to_string(),
        "consumer cancelled after traversal failure"
    );
}

#[cfg(unix)]
#[test]
fn discovery_rejects_an_unreadable_subtree() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let permissions = fs::metadata(&fixture.removed).unwrap().permissions();
    fs::set_permissions(&fixture.removed, fs::Permissions::from_mode(0o0)).unwrap();
    // Root and hosts with privilege overrides may still read mode-000 paths.
    // Only assert PermissionDenied when the filesystem actually enforces it.
    let denied = fs::read_dir(&fixture.removed).is_err();
    let result = AmpConnector::new().discover_source_files(&fixture.context());
    fs::set_permissions(&fixture.removed, permissions).unwrap();
    if !denied {
        return;
    }

    let error = result.unwrap_err();
    assert!(format!("{error:#}").contains(fixture.removed.to_str().unwrap()));
    let traversal = error.downcast_ref::<walkdir::Error>().unwrap();
    assert_eq!(
        traversal.io_error().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
    );
}

const EXCLUSION_CHILD: &str = "FAD_AMP_TRAVERSAL_EXCLUSION_CHILD";

#[test]
fn excluded_subtrees_are_pruned_in_discovery_and_streaming() {
    let fixture = Fixture::new();
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "amp_traversal_exclusion_child", "--nocapture"])
        .env(EXCLUSION_CHILD, &fixture.root)
        .env("CASS_EXCLUDE_PATHS", &fixture.removed)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn amp_traversal_exclusion_child() {
    let Some(root) = std::env::var_os(EXCLUSION_CHILD).map(PathBuf::from) else {
        return;
    };
    let removed = root.join("m-directory");
    let connector = AmpConnector::new();

    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::metadata(&removed).unwrap().permissions();
        fs::set_permissions(&removed, fs::Permissions::from_mode(0o0)).unwrap();
        permissions
    };
    let sources = connector.discover_source_files(&context(&root));
    #[cfg(unix)]
    fs::set_permissions(&removed, permissions).unwrap();
    let paths: Vec<_> = sources
        .unwrap()
        .into_iter()
        .map(|source| source.source_path)
        .collect();
    assert_eq!(
        paths,
        [root.join("a-thread.json"), root.join("z-thread.json")]
    );

    let mut emitted = Vec::new();
    connector
        .scan_with_callback(&context(&root), &mut |conversation| {
            let id = conversation.external_id.unwrap();
            if id == "T-a" {
                // An excluded cached directory must be pruned even when it
                // disappears before descent; its pending read error is out
                // of scope and must not fail an otherwise complete scan.
                fs::remove_dir_all(&removed)?;
            }
            emitted.push(id);
            Ok(())
        })
        .unwrap();
    assert_eq!(emitted, ["T-a", "T-z"]);
}
