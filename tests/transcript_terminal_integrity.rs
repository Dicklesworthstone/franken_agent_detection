//! Terminal delivery cannot certify a source changed by the consumer callback.
#![cfg(feature = "connectors")]

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use franken_agent_detection::transcript::discovery::{
    DiscoveredTranscriptFile, SelectedTranscriptDirectory, TranscriptDiscoveryOptions,
    collect_transcript_directories,
};
use franken_agent_detection::transcript::{
    SelectedTranscriptFile, TranscriptEvent, TranscriptIdentity, TranscriptOptions,
    TranscriptOutcome, TranscriptPageOptions, TranscriptSource, TranscriptStatus,
    collect_discovered_jsonl_files, collect_jsonl, stream_discovered_jsonl_files,
    stream_jsonl_file_page, stream_jsonl_files,
};

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller".into(),
            revision: "immutable-1".into(),
            provider: "fixture".into(),
            provider_version: "1".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn selected(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_owned(),
        source: source(id),
    }
}

fn discover(path: &Path, id: &str) -> Vec<DiscoveredTranscriptFile> {
    let result = collect_transcript_directories(
        &[SelectedTranscriptDirectory {
            path: path.to_owned(),
            source: source(id),
        }],
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap();
    assert_eq!(result.outcomes[0].status, TranscriptStatus::Complete);
    result.files
}

fn stream(
    discovered: bool,
    files: &[DiscoveredTranscriptFile],
    options: TranscriptOptions,
    emit: &mut dyn FnMut(TranscriptEvent) -> Result<()>,
) -> Result<Vec<TranscriptOutcome>> {
    if discovered {
        stream_discovered_jsonl_files(files, options, None, emit)
    } else {
        let selections = files
            .iter()
            .map(|file| file.selected_file().clone())
            .collect::<Vec<_>>();
        stream_jsonl_files(&selections, options, None, emit)
    }
}

fn append(path: &Path) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{\"changed\":true}\n")
        .unwrap();
}

#[test]
fn exact_and_discovered_end_mutations_reject_every_accepted_coverage_kind() {
    for discovered in [false, true] {
        for (bytes, status, limit) in [
            (b"{}\n".as_slice(), TranscriptStatus::Complete, false),
            (b"".as_slice(), TranscriptStatus::Complete, false),
            (b"broken\n{}\n".as_slice(), TranscriptStatus::Partial, false),
            (b"{}\n{}\n".as_slice(), TranscriptStatus::Limited, true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let healthy = tempfile::tempdir().unwrap();
            let path = directory.path().join("same.jsonl");
            fs::write(&path, bytes).unwrap();
            fs::write(healthy.path().join("same.jsonl"), b"{\"sibling\":true}\n").unwrap();
            let mut files = discover(directory.path(), "first");
            files.extend(discover(healthy.path(), "second"));
            let first = files[0].selected_file().source.identity.clone();
            let mut options = TranscriptOptions::default();
            if limit {
                options.limits.max_records = 1;
            }
            let mut ends = 0;
            let error = stream(discovered, &files, options, &mut |event| {
                match event {
                    TranscriptEvent::Record(record) => assert_eq!(record.id.source, first),
                    TranscriptEvent::Gap(gap) => assert_eq!(gap.source, first),
                    TranscriptEvent::End(outcome) => {
                        assert_eq!(outcome.source.identity, first);
                        assert_eq!(outcome.status, status);
                        ends += 1;
                        append(&path);
                    }
                }
                Ok(())
            })
            .unwrap_err();
            assert!(error.to_string().contains("end callback"), "{error:#}");
            assert_eq!(ends, 1, "a failed End must not be followed by another End");
        }
    }
}

#[test]
fn changed_paths_cannot_return_an_accepted_page_or_continuation() {
    for operation in ["append", "truncate", "replace", "remove"] {
        for resume in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("history.jsonl");
            fs::write(&path, b"{\"row\":1}\n{\"row\":2}\n").unwrap();
            let selection = selected(&path, "archive");
            let options = TranscriptPageOptions {
                lines_per_page: 1,
                ..TranscriptPageOptions::default()
            };
            let cursor = resume.then(|| {
                stream_jsonl_file_page(&selection, options, None, &mut |_| Ok(()))
                    .unwrap()
                    .continuation
                    .unwrap()
            });
            let mut ends = 0;
            let mut records = 0;
            let error =
                stream_jsonl_file_page(&selection, options, cursor.as_ref(), &mut |event| {
                    match event {
                        TranscriptEvent::Record(_) => records += 1,
                        TranscriptEvent::Gap(gap) => panic!("unexpected gap: {gap:?}"),
                        TranscriptEvent::End(outcome) => {
                            ends += 1;
                            assert_eq!(
                                outcome.status,
                                if resume {
                                    TranscriptStatus::Complete
                                } else {
                                    TranscriptStatus::Limited
                                }
                            );
                            match operation {
                                "append" => append(&path),
                                "truncate" => fs::write(&path, b"").unwrap(),
                                "replace" => {
                                    fs::rename(&path, directory.path().join("old.jsonl")).unwrap();
                                    fs::write(&path, b"{\"replacement\":true}\n").unwrap();
                                }
                                "remove" => fs::remove_file(&path).unwrap(),
                                _ => unreachable!(),
                            }
                        }
                    }
                    Ok(())
                })
                .unwrap_err();
            assert!(error.to_string().contains("end callback"), "{error:#}");
            assert_eq!(records, 1);
            assert_eq!(ends, 1);
        }
    }
}

#[test]
fn unchanged_terminal_callbacks_preserve_collecting_parity_and_page_replay() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.jsonl");
    fs::write(&path, b"{\"row\":1}\nbroken\n{\"row\":2}\n").unwrap();
    let files = discover(directory.path(), "archive");
    let options = TranscriptOptions::default();
    let collected = collect_discovered_jsonl_files(&files, options, None).unwrap();
    let selections = files
        .iter()
        .map(|file| file.selected_file().clone())
        .collect::<Vec<_>>();
    let plain = collect_jsonl(
        fs::File::open(&path).unwrap(),
        &selections[0].source,
        options,
        None,
    )
    .unwrap();
    assert_eq!(plain.records, collected[0].records);
    assert_eq!(plain.gaps, collected[0].gaps);
    for discovered in [false, true] {
        let mut records = Vec::new();
        let mut ends = Vec::new();
        let outcomes = stream(discovered, &files, options, &mut |event| {
            match event {
                TranscriptEvent::Record(record) => records.push(record),
                TranscriptEvent::End(end) => ends.push(end),
                TranscriptEvent::Gap(_) => {}
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(records, collected[0].records);
        assert_eq!(outcomes, [collected[0].outcome.clone()]);
        assert_eq!(ends, outcomes);
    }
    let options = TranscriptPageOptions {
        lines_per_page: 1,
        ..TranscriptPageOptions::default()
    };
    let mut cursor = None;
    let mut records = Vec::new();
    loop {
        let page = stream_jsonl_file_page(&selections[0], options, cursor.as_ref(), &mut |event| {
            if let TranscriptEvent::Record(record) = event {
                records.push(record);
            }
            Ok(())
        })
        .unwrap();
        cursor = page.continuation;
        if cursor.is_none() {
            assert_eq!(page.outcome, collected[0].outcome);
            break;
        }
    }
    assert_eq!(records, collected[0].records);
}

#[test]
fn an_already_changed_source_still_allows_healthy_sibling_delivery() {
    for discovered in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let healthy = tempfile::tempdir().unwrap();
        let path = directory.path().join("same.jsonl");
        fs::write(&path, b"{}\n{}\n").unwrap();
        fs::write(healthy.path().join("same.jsonl"), b"{\"healthy\":true}\n").unwrap();
        let mut files = discover(directory.path(), "first");
        files.extend(discover(healthy.path(), "second"));
        let first = files[0].selected_file().source.identity.clone();
        let mut delivered = Vec::new();
        let outcomes = stream(
            discovered,
            &files,
            TranscriptOptions::default(),
            &mut |event| {
                if let TranscriptEvent::Record(record) = event {
                    if record.id.source == first {
                        append(&path);
                    }
                    delivered.push(record);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
        assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[1].value["healthy"], true);
    }
}

#[test]
fn unavailable_selection_remains_explicit_and_does_not_block_healthy_files() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("healthy.jsonl");
    fs::write(&path, b"{}\n").unwrap();
    let selections = [
        selected(&directory.path().join("missing.jsonl"), "missing"),
        selected(&path, "healthy"),
    ];
    let mut ends = Vec::new();
    let outcomes = stream_jsonl_files(
        &selections,
        TranscriptOptions::default(),
        None,
        &mut |event| {
            if let TranscriptEvent::End(end) = event {
                ends.push(end);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcomes[0].status, TranscriptStatus::Unavailable);
    assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
    assert_eq!(ends, outcomes);
}

#[test]
fn consumer_error_from_end_has_priority_over_the_callback_mutation() {
    for discovered in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.jsonl");
        fs::write(&path, b"{}\n").unwrap();
        let files = discover(directory.path(), "archive");
        let error = stream(
            discovered,
            &files,
            TranscriptOptions::default(),
            &mut |event| {
                if matches!(event, TranscriptEvent::End(_)) {
                    append(&path);
                    return Err(
                        io::Error::new(io::ErrorKind::Interrupted, "consumer canceled").into(),
                    );
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "consumer canceled");
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
