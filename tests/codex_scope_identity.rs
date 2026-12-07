//! A full index and an incremental or mirrored scan must address the same session.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    CodexConnector, Connector, Origin, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use std::{fs, path::Path};

fn write_rollout(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        concat!(
            r#"{"type":"session_meta","payload":{"cwd":"/work/repo"}}"#,
            "\n",
            r#"{"type":"response_item","payload":{"role":"user","content":"hello"}}"#,
            "\n"
        ),
    )
    .unwrap();
}

fn check(ctx: &ScanContext, file: &Path, expected_id: &Path, owner: &ScanRoot) {
    let connector = CodexConnector::new();
    let sources = connector.discover_source_files(ctx).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, file);
    assert_eq!(sources[0].origin, owner.origin);

    let mut receipts = Vec::new();
    let mut complete = |c: &SourceCompletion| {
        receipts.push(c.source.clone());
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        on_source_complete: Some(&mut complete),
        ..Default::default()
    };
    let mut ids = Vec::new();
    connector
        .scan_with_source_boundaries(ctx, &mut hooks, &mut |c| {
            assert_eq!(c.source_path, file);
            assert_eq!(
                c.workspace.unwrap(),
                Path::new(&owner.rewrite_workspace("/work/repo", Some("codex")))
            );
            ids.push(std::path::PathBuf::from(c.external_id.unwrap()));
            Ok(())
        })
        .unwrap();
    assert_eq!(receipts, sources);
    assert_eq!(ids, [expected_id]);
}

#[test]
fn native_watch_roots_keep_live_and_archive_ids_and_exact_source_ownership() {
    let temp = tempfile::tempdir().unwrap();
    for (store, prefix) in [("sessions", ""), ("archived_sessions", "archived_sessions")] {
        let home = temp.path().join(store).join(".codex");
        let day = home.join(store).join("2026/01/17");
        let file = day.join("rollout-a.jsonl");
        write_rollout(&file);
        let expected = Path::new(prefix).join("2026/01/17/rollout-a");
        let broad = ScanRoot::local(home);
        let narrow = ScanRoot::local(day);
        let exact = ScanRoot::remote(file.clone(), Origin::remote("selected"), None)
            .with_rewrite("/work", "/mirror");
        for roots in [
            vec![broad.clone()],
            vec![narrow.clone()],
            vec![exact.clone()],
        ] {
            let owner = roots[0].clone();
            check(
                &ScanContext::with_roots(temp.path().into(), roots, None),
                &file,
                &expected,
                &owner,
            );
        }
        for roots in [
            vec![broad.clone(), narrow.clone(), exact.clone()],
            vec![exact.clone(), narrow, broad],
        ] {
            check(
                &ScanContext::with_roots(temp.path().into(), roots, None),
                &file,
                &expected,
                &exact,
            );
        }
    }
}

#[test]
fn remote_file_and_directory_copies_keep_original_date_and_archive_components() {
    let temp = tempfile::tempdir().unwrap();
    for (store, prefix) in [("sessions", ""), ("archived_sessions", "archived_sessions")] {
        let expected = Path::new(prefix).join("2026/01/17/rollout-a");
        for (idx, (selection, copied)) in [
            (
                format!("~/.codex/{store}/2026/01/17/rollout-a.jsonl"),
                "rollout-a.jsonl",
            ),
            (format!("~/.codex/{store}/2026/01"), "01/17/rollout-a.jsonl"),
            (
                format!("C:\\Users\\me\\.codex\\{store}\\2026\\01\\17\\"),
                "rollout-a.jsonl",
            ),
            (format!("~/.codex/{store}/"), "2026/01/17/rollout-a.jsonl"),
        ]
        .into_iter()
        .enumerate()
        {
            let container = temp.path().join(store).join(format!("copy-{idx}"));
            let file = container.join(copied);
            write_rollout(&file);
            let root = ScanRoot::remote(container, Origin::remote("copy"), None)
                .with_mirrored_source_path(selection);
            check(
                &ScanContext::with_roots(temp.path().into(), vec![root.clone()], None),
                &file,
                &expected,
                &root,
            );
        }
    }
}
