//! Pi and Oh My Pi use the same wire format. Native store paths own their
//! contents even when search hands both connectors the same selected roots.
#![cfg(feature = "connectors")]

use franken_agent_detection::{Connector, OmpConnector, PiAgentConnector, ScanContext, ScanRoot};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn transcript(root: &Path, store: &str, project: &str, label: &str) -> PathBuf {
    let dir = root.join(store).join(project);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("2026-11-29T10-00-00_session.jsonl");
    let header = serde_json::json!({"type":"session","version":3,"id":label,"cwd":"/work"});
    let entry =
        serde_json::json!({"type":"message","id":"u","message":{"role":"user","content":label}});
    std::fs::write(&file, format!("{header}\n{entry}\n")).unwrap();
    file
}

fn assert_paths(connector: &dyn Connector, selected: &Path, expected: &[&Path]) {
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(selected.into())], None);
    let discovered = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(
        discovered
            .iter()
            .map(|f| f.source_path.as_path())
            .collect::<Vec<_>>(),
        expected,
        "discovery at {}",
        selected.display()
    );
    let scanned = connector.scan(&ctx).unwrap();
    assert_eq!(
        scanned
            .iter()
            .map(|c| c.source_path.as_path())
            .collect::<Vec<_>>(),
        expected,
        "scan at {}",
        selected.display()
    );
}

#[test]
fn native_store_and_watch_selections_have_one_owner() {
    let tmp = TempDir::new().unwrap();
    let pi = PiAgentConnector::new();
    let omp = OmpConnector::new();
    for (store, is_pi) in [
        (".pi/agent/sessions", true),
        (".omp/agent/sessions", false),
        (".omp/profiles/work/agent/sessions", false),
        (".local/share/omp/sessions", false),
        (".local/share/omp/profiles/work/sessions", false),
    ] {
        let file = transcript(tmp.path(), store, "project", "native");
        let sessions = tmp.path().join(store);
        let (owner, other): (&dyn Connector, &dyn Connector) =
            if is_pi { (&pi, &omp) } else { (&omp, &pi) };
        for selected in [
            &file,
            file.parent().unwrap(),
            &sessions,
            sessions.parent().unwrap(),
        ] {
            assert_paths(owner, selected, &[&file]);
            assert_paths(other, selected, &[]);
        }
    }
}

#[test]
fn shared_archive_names_and_nested_project_names_do_not_change_ownership() {
    let tmp = TempDir::new().unwrap();
    // Both legacy root-name heuristics match this arbitrary backup directory.
    let backup = tmp.path().join("pi.omp-backup");
    let pi = transcript(
        &backup,
        ".pi/agent/sessions",
        "project/.omp/agent/sessions",
        "pi",
    );
    let omp = transcript(
        &backup,
        ".omp/agent/sessions",
        "project/.pi/agent/sessions",
        "omp",
    );
    for (connector, file) in [
        (&PiAgentConnector::new() as &dyn Connector, pi),
        (&OmpConnector::new(), omp),
    ] {
        assert_paths(connector, &backup, &[&file]);
        assert_paths(connector, &file, &[&file]);
    }
}

#[cfg(unix)]
#[test]
fn a_directory_alias_still_names_the_target_store() {
    let tmp = TempDir::new().unwrap();
    let file = transcript(tmp.path(), ".pi/agent/sessions", "work", "pi");
    let alias = tmp.path().join("backups/sessions");
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(tmp.path().join(".pi/agent/sessions"), &alias).unwrap();
    let selected = alias.join("work").join(file.file_name().unwrap());
    assert_paths(&PiAgentConnector::new(), &alias, &[&selected]);
    assert_paths(&OmpConnector::new(), &alias, &[]);
}
