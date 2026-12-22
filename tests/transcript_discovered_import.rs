//! Discovery observations remain bound to the files eventually imported.
#![cfg(feature = "connectors")]

use std::fs::{self, FileTimes};
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryOptions,
    collect_transcript_directories,
};
use franken_agent_detection::transcript::{
    ImportAuthority, TranscriptEvent, TranscriptGapKind, TranscriptIdentity, TranscriptOptions,
    TranscriptRejection, TranscriptSource, TranscriptStatus, collect_discovered_jsonl_files,
    stream_discovered_jsonl_files, stream_jsonl_files,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn root(path: &Path, id: &str) -> SelectedTranscriptDirectory {
    SelectedTranscriptDirectory {
        path: path.to_owned(),
        source: TranscriptSource {
            identity: TranscriptIdentity {
                source_id: id.into(),
                principal_id: "caller-principal".into(),
                revision: "immutable-snapshot-1".into(),
                provider: "fixture".into(),
                provider_version: "1".into(),
            },
            workspace: Some("/caller/workspace".into()),
        },
    }
}

fn discover(roots: &[SelectedTranscriptDirectory]) -> Vec<DiscoveredTranscriptFile> {
    collect_transcript_directories(roots, TranscriptDiscoveryOptions::default())
        .unwrap()
        .files
}

fn known(_: &TranscriptSource, value: &Value) -> Result<(), TranscriptRejection> {
    if value["kind"] == "known" {
        Ok(())
    } else {
        Err(TranscriptRejection::UnknownRecord(
            "unrecognized fixture envelope".into(),
        ))
    }
}

#[test]
fn guarded_streaming_and_collecting_keep_partial_coverage_and_exact_replay_keys() {
    let complete = TempDir::new().unwrap();
    let damaged = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let sentinel = outside.path().join("must-not-be-created");
    let bytes = format!(
        "{}\n{}\n",
        json!({"kind":"known","content":"雪🙂","path":sentinel,"tool":"write_file"}),
        json!({"kind":"known","content":"second"}),
    );
    fs::write(complete.path().join("same.jsonl"), &bytes).unwrap();
    fs::write(
        damaged.path().join("same.jsonl"),
        b"{\"kind\":\"future\"}\n{\"kind\":\"known\"}\n{\"torn\":",
    )
    .unwrap();
    let files = discover(&[
        root(complete.path(), "complete-root"),
        root(damaged.path(), "damaged-root"),
    ]);
    assert_eq!(files.len(), 2);
    let options = TranscriptOptions::default();
    let expected = collect_discovered_jsonl_files(&files, options, Some(&mut known)).unwrap();
    assert_eq!(expected[0].outcome.status, TranscriptStatus::Complete);
    assert_eq!(expected[1].outcome.status, TranscriptStatus::Partial);
    assert_eq!(expected[0].records.len(), 2);
    assert_eq!(expected[1].records.len(), 1);
    assert_eq!(
        expected[1]
            .gaps
            .iter()
            .map(|gap| gap.kind)
            .collect::<Vec<_>>(),
        [
            TranscriptGapKind::UnknownRecord,
            TranscriptGapKind::TruncatedTail
        ]
    );
    let mut events = Vec::new();
    let outcomes = stream_discovered_jsonl_files(&files, options, Some(&mut known), &mut |event| {
        events.push(event);
        Ok(())
    })
    .unwrap();
    let mut expected_events = Vec::new();
    // The first source is complete; the second emits its unknown gap before its
    // healthy record and its truncated-tail gap after that record.
    expected_events.extend(
        expected[0]
            .records
            .iter()
            .cloned()
            .map(TranscriptEvent::Record),
    );
    expected_events.push(TranscriptEvent::End(expected[0].outcome.clone()));
    expected_events.push(TranscriptEvent::Gap(expected[1].gaps[0].clone()));
    expected_events.push(TranscriptEvent::Record(expected[1].records[0].clone()));
    expected_events.push(TranscriptEvent::Gap(expected[1].gaps[1].clone()));
    expected_events.push(TranscriptEvent::End(expected[1].outcome.clone()));
    assert_eq!(events, expected_events);
    assert_eq!(
        outcomes,
        expected
            .iter()
            .map(|result| result.outcome.clone())
            .collect::<Vec<_>>()
    );
    for record in &expected[0].records {
        let start = usize::try_from(record.id.span.start).unwrap();
        let end = usize::try_from(record.id.span.end).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes.as_bytes()[start..end]).unwrap(),
            record.value
        );
        assert_eq!(record.authority, ImportAuthority::ObserveOnly);
        assert_eq!(
            record.workspace.as_deref(),
            Some(Path::new("/caller/workspace"))
        );
        assert_eq!(record.id.source, files[0].selected_file().source.identity);
    }
    assert_ne!(
        expected[0].outcome.source.identity,
        expected[1].outcome.source.identity
    );
    assert!(!sentinel.exists());

    let selected = files
        .iter()
        .map(|file| file.selected_file().clone())
        .collect::<Vec<_>>();
    let mut plain_events = Vec::new();
    stream_jsonl_files(&selected, options, Some(&mut known), &mut |event| {
        plain_events.push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(plain_events, events);
}

#[test]
fn a_replaced_discovery_snapshot_is_refused_before_any_new_bytes_are_emitted() {
    let directory = TempDir::new().unwrap();
    let replacement = TempDir::new().unwrap();
    let path = directory.path().join("history.jsonl");
    let replacement_path = replacement.path().join("replacement.jsonl");
    fs::write(&path, b"{\"value\":\"old\"}\n").unwrap();
    let original_modified = fs::metadata(&path).unwrap().modified().unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    fs::write(&replacement_path, b"{\"value\":\"new\"}\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&replacement_path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(original_modified))
        .unwrap();
    fs::rename(&replacement_path, &path).unwrap();
    let result =
        collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
    assert_eq!(result.len(), 1);
    assert!(result[0].records.is_empty());
    assert_eq!(result[0].outcome.status, TranscriptStatus::Changed);
    assert_eq!(result[0].outcome.bytes_consumed, 0);
    assert!(!result[0].outcome.reached_eof);
    assert_eq!(result[0].gaps[0].kind, TranscriptGapKind::SourceChanged);
}

#[test]
fn a_mutation_during_delivery_suppresses_remaining_records_and_stale_completion() {
    let directory = TempDir::new().unwrap();
    let first = directory.path().join("a.jsonl");
    let second = directory.path().join("b.jsonl");
    fs::write(&first, b"{\"row\":1}\n{\"row\":2}\n").unwrap();
    fs::write(&second, b"{\"healthy\":true}\n").unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    assert_eq!(files.len(), 2);
    let first_id = files[0].selected_file().source.identity.clone();
    let mut records = Vec::new();
    let mut ends = Vec::new();
    let mut gaps = Vec::new();
    let outcomes =
        stream_discovered_jsonl_files(&files, TranscriptOptions::default(), None, &mut |event| {
            match event {
                TranscriptEvent::Record(record) => {
                    if record.id.source == first_id {
                        fs::write(&first, b"{\"row\":9}\n").unwrap();
                    }
                    records.push(record);
                }
                TranscriptEvent::Gap(gap) => gaps.push(gap),
                TranscriptEvent::End(outcome) => ends.push(outcome),
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(outcomes, ends);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].value, json!({"row":1}));
    assert_eq!(records[1].value, json!({"healthy":true}));
    assert_eq!(outcomes[0].records_emitted, 1);
    assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
    assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
    assert_eq!(gaps[0].kind, TranscriptGapKind::SourceChanged);
}

#[test]
fn consumer_cancellation_stops_siblings_and_retry_keeps_record_identities() {
    let directory = TempDir::new().unwrap();
    fs::write(directory.path().join("a.jsonl"), b"{}\n{}\n").unwrap();
    fs::write(directory.path().join("b.jsonl"), b"{}\n").unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    let expected =
        collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
    let mut delivered = Vec::new();
    let error =
        stream_discovered_jsonl_files(&files, TranscriptOptions::default(), None, &mut |event| {
            let TranscriptEvent::Record(record) = event else {
                panic!("cancellation must suppress gaps, completion and siblings");
            };
            delivered.push(record);
            Err(io::Error::new(io::ErrorKind::Interrupted, "cancel guarded import").into())
        })
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(delivered, [expected[0].records[0].clone()]);
    let retry = collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
    for (expected, retry) in expected.iter().zip(&retry) {
        assert_eq!(retry.records, expected.records);
        assert_eq!(retry.gaps, expected.gaps);
        assert_eq!(retry.outcome, expected.outcome);
    }
}

#[test]
fn a_missing_observed_source_does_not_hide_a_healthy_independent_root() {
    let removed = TempDir::new().unwrap();
    let healthy = TempDir::new().unwrap();
    let removed_path = removed.path().join("history.jsonl");
    fs::write(&removed_path, b"{}\n").unwrap();
    fs::write(
        healthy.path().join("history.jsonl"),
        b"{\"healthy\":true}\n",
    )
    .unwrap();
    let files = discover(&[
        root(removed.path(), "removed"),
        root(healthy.path(), "healthy"),
    ]);
    fs::remove_file(&removed_path).unwrap();
    let result =
        collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
    assert_eq!(result.len(), 2);
    assert!(result[0].records.is_empty());
    assert_eq!(result[0].outcome.status, TranscriptStatus::Changed);
    assert_eq!(result[1].outcome.status, TranscriptStatus::Complete);
    assert_eq!(result[1].records[0].value, json!({"healthy":true}));
}

#[test]
fn duplicate_ids_and_excess_source_count_are_rejected_before_delivery() {
    let directory = TempDir::new().unwrap();
    fs::write(directory.path().join("history.jsonl"), b"{}\n").unwrap();
    let files = discover(&[root(directory.path(), "archive")]);
    let duplicate = vec![files[0].clone(), files[0].clone()];
    let mut calls = 0;
    let mut callback = |_: TranscriptEvent| {
        calls += 1;
        Ok(())
    };
    assert!(
        stream_discovered_jsonl_files(
            &duplicate,
            TranscriptOptions::default(),
            None,
            &mut callback
        )
        .is_err()
    );
    let mut options = TranscriptOptions::default();
    options.limits.max_sources = 0;
    assert!(stream_discovered_jsonl_files(&files, options, None, &mut callback).is_err());
    assert!(
        stream_discovered_jsonl_files(&[], options, None, &mut callback)
            .unwrap()
            .is_empty()
    );
    assert_eq!(calls, 0);
}

#[cfg(unix)]
#[test]
fn an_unreadable_file_retains_unavailable_coverage_without_hiding_siblings() {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().unwrap();
    let unreadable = directory.path().join("a.jsonl");
    fs::write(&unreadable, b"{}\n").unwrap();
    fs::write(directory.path().join("b.jsonl"), b"{\"healthy\":true}\n").unwrap();
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o0)).unwrap();
    // This fixture needs normal filesystem permission enforcement. Privileged
    // test runners can read mode-000 files, so exercise removal there instead.
    let privileged = fs::File::open(&unreadable).is_ok();
    let files = discover(&[root(directory.path(), "archive")]);
    assert_eq!(files.len(), 2);
    if privileged {
        fs::remove_file(&unreadable).unwrap();
    }
    let result =
        collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
    if privileged {
        // Removal changes directory membership and therefore its retained guard.
        assert_eq!(result[0].outcome.status, TranscriptStatus::Changed);
    } else {
        assert_eq!(result[0].outcome.status, TranscriptStatus::Unavailable);
        assert_eq!(result[0].gaps[0].kind, TranscriptGapKind::ReadError);
        assert_eq!(result[1].outcome.status, TranscriptStatus::Complete);
        assert_eq!(result[1].records[0].value, json!({"healthy":true}));
    }
    assert!(result[0].records.is_empty());
}

#[cfg(unix)]
#[test]
fn replacing_a_leaf_or_parent_with_a_symlink_never_redirects_a_discovered_read() {
    use std::os::unix::fs::symlink;

    for replace_parent in [false, true] {
        let selected = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let nested = selected.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let path = nested.join("history.jsonl");
        fs::write(&path, b"{\"selected\":true}\n").unwrap();
        fs::write(
            outside.path().join("history.jsonl"),
            b"{\"outside\":true}\n",
        )
        .unwrap();
        let files = discover(&[root(selected.path(), "archive")]);
        assert_eq!(files.len(), 1);
        if replace_parent {
            fs::rename(&nested, selected.path().join("old-nested")).unwrap();
            symlink(outside.path(), &nested).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
            symlink(outside.path().join("history.jsonl"), &path).unwrap();
        }
        let result =
            collect_discovered_jsonl_files(&files, TranscriptOptions::default(), None).unwrap();
        assert!(result[0].records.is_empty());
        assert_eq!(result[0].outcome.status, TranscriptStatus::Changed);
        assert_eq!(result[0].outcome.bytes_consumed, 0);
        assert_eq!(result[0].gaps[0].kind, TranscriptGapKind::SourceChanged);
    }
}
