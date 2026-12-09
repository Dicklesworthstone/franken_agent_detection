//! Aider's InputOutput.__init__ opens an append-only chat history and writes
//! a local wall-clock launch header before user_input/tool_output/ai_output.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use chrono::{Local, NaiveDateTime, TimeZone};
use franken_agent_detection::{
    AiderConnector, Connector, Origin, ScanContext, ScanRoot, SourceScanHooks,
};

const FIRST: &str = "\u{feff}\n# aider chat started at 2024-01-09 12:30:00\r\n\r\n\
> Aider v0.86.1  \r\n> Model: gpt-4o with diff edit format  \r\n\r\n\
#### Explain the transcript  \r\n\r\n\
Here is an example:\r\n````markdown\r\n# aider chat started at 2011-02-03 04:05:06\r\n\
#### /run example\r\n````\r\n# aider chat started at an unknown date\r\n";
const SECOND: &str = "\n# aider chat started at 2024-01-09 12:30:00\n\n\
> Aider v0.86.1  \n\n#### Independent task  \n\nAnother reply.\n";

#[test]
fn launches_remain_distinct_when_appended_in_the_same_second() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".aider.chat.history.md");
    fs::write(&path, FIRST).unwrap();
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path.clone())], None);
    let connector = AiderConnector::new();
    let before = connector.scan(&ctx).unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].external_id.as_deref(), path.to_str());
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(SECOND.as_bytes())
        .unwrap();
    let mut counts = Vec::new();
    let mut runs = Vec::new();
    connector
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |receipt| {
                    assert_eq!(receipt.source.source_path, path);
                    counts.push(receipt.conversations_emitted);
                    Ok(())
                }),
            },
            &mut |run| {
                runs.push(run);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(counts, [2]);
    assert_eq!(runs.len(), 2);
    assert_eq!(before[0].external_id, runs[0].external_id);
    assert_ne!(runs[0].external_id, runs[1].external_id);
    assert_eq!(runs[0].title.as_deref(), Some("Explain the transcript"));
    assert_eq!(runs[1].title.as_deref(), Some("Independent task"));
    let local = NaiveDateTime::parse_from_str("2024-01-09 12:30:00", "%Y-%m-%d %H:%M:%S").unwrap();
    let start = Local
        .from_local_datetime(&local)
        .single()
        .map(|t| t.timestamp_millis());
    for run in &runs {
        assert_eq!(run.source_path, path);
        assert_eq!(run.started_at, start);
        assert_eq!(run.ended_at, None);
        assert_eq!(run.metadata["started_at_local"], "2024-01-09 12:30:00");
        assert_eq!(
            run.messages.iter().map(|m| m.idx).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }
    assert!(runs[0].messages[2].content.contains("#### /run example"));
    assert!(
        runs[0].messages[2]
            .content
            .contains("# aider chat started at an unknown date")
    );
    assert_eq!(runs[0].messages[2].extra["model"], "gpt-4o");
    assert!(runs[1].messages[2].extra.get("model").is_none());
    assert_eq!(runs[1].messages[2].content, "Another reply.");
    assert_eq!(connector.discover_source_files(&ctx).unwrap().len(), 1);
}

#[test]
fn remote_launches_preserve_local_clock_and_older_headerless_turns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".aider.chat.history.md");
    fs::write(
        &path,
        format!("#### Earlier prompt\nEarlier reply\n{SECOND}"),
    )
    .unwrap();
    let root = ScanRoot::remote(path.clone(), Origin::remote("laptop"), None);
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let runs = AiderConnector::new().scan(&ctx).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].external_id.as_deref(), path.to_str());
    assert_eq!(runs[0].messages[1].content, "Earlier reply");
    assert!(runs[0].started_at.is_some());
    assert!(runs[0].metadata.get("started_at_local").is_none());
    assert_eq!(runs[1].metadata["started_at_local"], "2024-01-09 12:30:00");
    assert_eq!(runs[1].started_at, None);
}

#[test]
fn failed_delivery_leaves_the_whole_source_available_for_replay() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".aider.chat.history.md");
    fs::write(&path, format!("{FIRST}{SECOND}{SECOND}")).unwrap();
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path)], None);
    let mut deliveries = 0;
    let mut completed = false;
    let error = AiderConnector::new()
        .scan_with_source_boundaries(
            &ctx,
            &mut SourceScanHooks {
                should_scan_source: None,
                on_source_complete: Some(&mut |_| {
                    completed = true;
                    Ok(())
                }),
            },
            &mut |_| {
                deliveries += 1;
                anyhow::ensure!(deliveries < 2, "failed second delivery");
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("failed second delivery"));
    assert_eq!(deliveries, 2);
    assert!(!completed);
    assert_eq!(AiderConnector::new().scan(&ctx).unwrap().len(), 3);
}

#[test]
fn one_mounted_history_keeps_each_selected_hosts_runs_and_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".aider.chat.history.md");
    fs::write(&path, format!("{FIRST}{SECOND}")).unwrap();
    let root = |host: &str, workspace: &str| {
        ScanRoot::remote(
            path.clone(),
            Origin::remote_with_host(host, format!("{host}.example")),
            None,
        )
        .with_rewrite(dir.path().to_str().unwrap(), workspace)
    };
    let east = root("east", "/east/work");
    let west = root("west", "/west/work");
    let broad = ScanRoot::local(dir.path().to_path_buf());
    for roots in [
        vec![broad.clone(), west.clone(), east.clone(), west.clone()],
        vec![east.clone(), west.clone(), broad],
    ] {
        let ctx = ScanContext::with_roots(PathBuf::new(), roots, None);
        let connector = AiderConnector::new();
        let discovered = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].origin, east.origin);
        assert_eq!(discovered[1].origin, west.origin);
        let mut receipts = Vec::new();
        let mut runs = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: None,
                    on_source_complete: Some(&mut |receipt| {
                        receipts
                            .push((receipt.source.origin.clone(), receipt.conversations_emitted));
                        Ok(())
                    }),
                },
                &mut |run| {
                    runs.push(run);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(
            receipts,
            [(east.origin.clone(), 2), (west.origin.clone(), 2)]
        );
        assert_eq!(runs.len(), 4);
        for (pair, owner, workspace) in [
            (&runs[..2], &east, "/east/work"),
            (&runs[2..], &west, "/west/work"),
        ] {
            for run in pair {
                assert_eq!(run.metadata["origin"], serde_json::json!(owner.origin));
                assert_eq!(
                    run.workspace.as_deref(),
                    Some(std::path::Path::new(workspace))
                );
                assert_eq!(run.source_path, path);
            }
        }
        assert_eq!(runs[0].external_id, runs[2].external_id);
        assert_eq!(runs[1].external_id, runs[3].external_id);

        let mut retained = Vec::new();
        connector
            .scan_with_source_boundaries(
                &ctx,
                &mut SourceScanHooks {
                    should_scan_source: Some(&mut |source| source.origin == west.origin),
                    on_source_complete: None,
                },
                &mut |run| {
                    retained.push(run);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(retained.len(), 2);
        assert!(
            retained
                .iter()
                .all(|run| run.metadata["origin"] == serde_json::json!(west.origin))
        );
    }
}

#[cfg(unix)]
#[test]
fn a_named_local_source_indexes_newly_restored_runs_with_old_mtimes() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".aider.chat.history.md");
    let since = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    fs::write(&path, format!("{FIRST}{SECOND}")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    let mut root = ScanRoot::local(path);
    root.origin.source_id = "backups".to_string();
    let ctx = ScanContext::with_roots(PathBuf::new(), vec![root.clone()], Some(since));
    let connector = AiderConnector::new();
    let files = connector.discover_source_files(&ctx).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].modified_at_ms, Some(1_600_000_000_000));
    let runs = connector.scan(&ctx).unwrap();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .all(|run| run.metadata["origin"] == serde_json::json!(root.origin))
    );
}
