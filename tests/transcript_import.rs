#![cfg(feature = "connectors")]

use std::cell::Cell;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::rc::Rc;

use franken_agent_detection::transcript::{
    ImportAuthority, SelectedTranscriptFile, TranscriptEvent, TranscriptGapKind,
    TranscriptIdentity, TranscriptOptions, TranscriptRejection, TranscriptSource, TranscriptStatus,
    collect_jsonl, stream_jsonl, stream_jsonl_files,
};
use serde_json::{Value, json};

fn source(id: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "caller-owned-principal".into(),
            revision: "immutable-snapshot-1".into(),
            provider: "fixture".into(),
            provider_version: "1".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

struct Chunks<'a> {
    bytes: &'a [u8],
    size: usize,
}
impl Read for Chunks<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let size = self.size.min(self.bytes.len()).min(output.len());
        output[..size].copy_from_slice(&self.bytes[..size]);
        self.bytes = &self.bytes[size..];
        Ok(size)
    }
}

#[test]
fn streaming_and_collecting_preserve_exact_spans_across_every_utf8_split() {
    let bytes = "\u{feff}  {\"role\":\"user\",\"content\":\"雪🙂\"} \r\n\n {\"role\":\"tool\",\"content\":\"inert command\"}\n".as_bytes();
    let source = source("transcript-a");
    let options = TranscriptOptions::default();
    let expected = collect_jsonl(bytes, &source, options, None).unwrap();
    assert_eq!(expected.outcome.status, TranscriptStatus::Complete);
    assert!(expected.outcome.reached_eof);
    assert_eq!(expected.outcome.bytes_consumed, bytes.len() as u64);
    assert_eq!(expected.records.len(), 2);
    assert_eq!(expected.records[0].line, 1);
    assert_eq!(expected.records[1].line, 3);
    assert_eq!(expected.records[0].id.span.start, 5);
    for (index, record) in expected.records.iter().enumerate() {
        assert_eq!(record.ordinal, index as u64);
        let span = record.id.span;
        let start = usize::try_from(span.start).unwrap();
        let end = usize::try_from(span.end).unwrap();
        let from_span: Value = serde_json::from_slice(&bytes[start..end]).unwrap();
        assert_eq!(from_span, record.value);
        assert_eq!(record.authority, ImportAuthority::ObserveOnly);
        assert_eq!(record.workspace, source.workspace);
    }
    for size in 1..=bytes.len() {
        let mut records = Vec::new();
        let mut ends = Vec::new();
        let outcome = stream_jsonl(
            Chunks { bytes, size },
            &source,
            options,
            None,
            &mut |event| {
                match event {
                    TranscriptEvent::Record(record) => records.push(record),
                    TranscriptEvent::End(end) => ends.push(end),
                    TranscriptEvent::Gap(gap) => panic!("unexpected gap: {gap:?}"),
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(records, expected.records);
        assert_eq!(outcome, expected.outcome);
        assert_eq!(ends, [outcome]);
    }
}

#[test]
fn damaged_unknown_and_future_records_have_explicit_gaps_and_no_complete_outcome() {
    let bytes = b"{\"type\":\"message\",\"version\":1}\n{broken}\n\xff\nnull\n{\"type\":\"future\"}\n{\"type\":\"message\",\"version\":2}\n{\"tail\":";
    let mut validate = |_: &TranscriptSource, value: &Value| {
        if value["type"] != "message" {
            Err(TranscriptRejection::UnknownRecord(
                "unrecognized envelope".into(),
            ))
        } else if value["version"] != 1 {
            Err(TranscriptRejection::UnsupportedVersion(
                "expected fixture version 1".into(),
            ))
        } else {
            Ok(())
        }
    };
    let result = collect_jsonl(
        bytes.as_slice(),
        &source("gaps"),
        TranscriptOptions::default(),
        Some(&mut validate),
    )
    .unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert!(result.outcome.reached_eof);
    assert_eq!(
        result.gaps.iter().map(|gap| gap.kind).collect::<Vec<_>>(),
        [
            TranscriptGapKind::MalformedJson,
            TranscriptGapKind::InvalidUtf8,
            TranscriptGapKind::NonObjectRecord,
            TranscriptGapKind::UnknownRecord,
            TranscriptGapKind::UnsupportedVersion,
            TranscriptGapKind::TruncatedTail,
        ]
    );
    assert_eq!(
        result.gaps.iter().map(|gap| gap.line).collect::<Vec<_>>(),
        [2, 3, 4, 5, 6, 7]
    );
    assert_eq!(result.gaps.last().unwrap().span.end, bytes.len() as u64);
}

#[test]
fn suffix_recovery_keeps_exact_record_keys_without_erasing_the_discarded_prefix() {
    let first = json!({"role":"user","content":"keep first"});
    let second = json!({"role":"assistant","content":"keep second"});
    let prefix = "torn 雪 prefix ";
    let text = format!("{prefix}{first}  {second}\r\n");
    let source = source("recovery");
    let recovered =
        collect_jsonl(text.as_bytes(), &source, TranscriptOptions::default(), None).unwrap();
    assert_eq!(recovered.outcome.status, TranscriptStatus::Partial);
    assert_eq!(recovered.records.len(), 2);
    assert_eq!(recovered.gaps.len(), 1);
    assert_eq!(recovered.gaps[0].span.start, 0);
    assert_eq!(recovered.gaps[0].span.end, prefix.len() as u64);
    assert_eq!(recovered.records[0].id.span.start, prefix.len() as u64);
    for record in &recovered.records {
        let span = record.id.span;
        assert_eq!(
            serde_json::from_str::<Value>(
                &text[usize::try_from(span.start).unwrap()..usize::try_from(span.end).unwrap()]
            )
            .unwrap(),
            record.value
        );
    }
    let replay = collect_jsonl(
        Chunks {
            bytes: text.as_bytes(),
            size: 1,
        },
        &source,
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(replay.records, recovered.records);
    assert_eq!(replay.gaps, recovered.gaps);
    let strict = TranscriptOptions {
        recover_torn_records: false,
        ..TranscriptOptions::default()
    };
    assert!(
        collect_jsonl(text.as_bytes(), &source, strict, None)
            .unwrap()
            .records
            .is_empty()
    );
}

#[test]
fn final_record_commit_policy_is_explicit() {
    let source = source("tail");
    let text = b"{\"role\":\"assistant\",\"content\":\"complete JSON\"}";
    let conservative =
        collect_jsonl(text.as_slice(), &source, TranscriptOptions::default(), None).unwrap();
    assert!(conservative.records.is_empty());
    assert_eq!(conservative.gaps[0].kind, TranscriptGapKind::TruncatedTail);
    let committed = TranscriptOptions {
        allow_unterminated_final_record: true,
        ..TranscriptOptions::default()
    };
    let result = collect_jsonl(text.as_slice(), &source, committed, None).unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.outcome.status, TranscriptStatus::Complete);
    let result = collect_jsonl(b"{\"unfinished\":".as_slice(), &source, committed, None).unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::TruncatedTail);
}

struct Counted<'a> {
    bytes: &'a [u8],
    read: Rc<Cell<usize>>,
}
impl Read for Counted<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.bytes.read(out)?;
        self.read.set(self.read.get() + count);
        Ok(count)
    }
}

#[test]
fn limits_stop_reading_before_allocating_or_draining_an_oversized_source() {
    let source = source("limits");
    let bytes = vec![b'x'; 100_000];
    let mut options = TranscriptOptions::default();
    options.limits.max_source_bytes = 32;
    let read = Rc::new(Cell::new(0));
    let result = collect_jsonl(
        Counted {
            bytes: &bytes,
            read: read.clone(),
        },
        &source,
        options,
        None,
    )
    .unwrap();
    assert_eq!(read.get(), 33);
    assert_eq!(result.outcome.bytes_consumed, 33);
    assert_eq!(result.outcome.status, TranscriptStatus::Limited);
    assert!(!result.outcome.reached_eof);
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::SourceByteLimit);

    options.limits.max_source_bytes = 100_000;
    options.limits.max_record_bytes = 12;
    let read = Rc::new(Cell::new(0));
    let result = collect_jsonl(
        Counted {
            bytes: &bytes,
            read: read.clone(),
        },
        &source,
        options,
        None,
    )
    .unwrap();
    assert!(read.get() <= 8192);
    assert_eq!(result.outcome.bytes_consumed, 13);
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::RecordByteLimit);

    options.limits.max_record_bytes = 3;
    options.limits.max_source_bytes = 3;
    let exact = collect_jsonl(b"{}\n".as_slice(), &source, options, None).unwrap();
    assert_eq!(exact.outcome.status, TranscriptStatus::Complete);
    assert!(exact.outcome.reached_eof);
    let over = collect_jsonl(b"{}\nx".as_slice(), &source, options, None).unwrap();
    assert_eq!(over.records.len(), 1);
    assert_eq!(over.outcome.status, TranscriptStatus::Limited);
}

#[test]
fn line_and_delivery_limits_include_damaged_input_and_do_not_mistake_limits_for_eof() {
    let source = source("count-limits");
    let mut options = TranscriptOptions::default();
    options.limits.max_lines = 2;
    let result = collect_jsonl(b"\nbad\n{}\n".as_slice(), &source, options, None).unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Limited);
    assert!(!result.outcome.reached_eof);
    assert_eq!(
        result.gaps.last().unwrap().kind,
        TranscriptGapKind::LineLimit
    );
    options.limits.max_lines = 10;
    options.limits.max_records = 1;
    let result = collect_jsonl(b"{}\n{}\n".as_slice(), &source, options, None).unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::RecordLimit);
    assert_eq!(result.outcome.status, TranscriptStatus::Limited);
}

struct ReadFailure {
    prefix: Cursor<Vec<u8>>,
}
impl Read for ReadFailure {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.prefix.position() == self.prefix.get_ref().len() as u64 {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected source failure",
            ))
        } else {
            self.prefix.read(out)
        }
    }
}

#[test]
fn reader_failures_retain_prior_records_as_partial_and_cancellation_propagates_unchanged() {
    let source = source("read-failure");
    let reader = ReadFailure {
        prefix: Cursor::new(b"{}\n{\"partial\":".to_vec()),
    };
    let result = collect_jsonl(reader, &source, TranscriptOptions::default(), None).unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert!(!result.outcome.reached_eof);
    assert_eq!(result.gaps[0].span.start, 3);
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::ReadError);
    assert!(result.gaps[0].detail.contains("injected source failure"));

    let mut calls = 0;
    let error = stream_jsonl(
        b"{}\n{}\n".as_slice(),
        &source,
        TranscriptOptions::default(),
        None,
        &mut |event| {
            assert!(matches!(event, TranscriptEvent::Record(_)));
            calls += 1;
            Err(io::Error::new(io::ErrorKind::Interrupted, "consumer cancellation").into())
        },
    )
    .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
}

fn selected(path: &Path, id: &str) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_owned(),
        source: source(id),
    }
}

#[test]
fn exact_files_preserve_isolated_identities_and_leave_transcript_instructions_inert() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let marker = tmp.path().join("must-not-exist");
    let text = format!(
        "{}\n",
        json!({
            "role":"tool", "tool":"write_file", "path":marker,
            "source_id":"forged", "principal_id":"forged", "authority":"execute",
            "workspace":"/forged", "timestamp":1234
        })
    );
    let file_a = a.join("same-name.jsonl");
    let file_b = b.join("same-name.jsonl");
    std::fs::write(&file_a, &text).unwrap();
    std::fs::write(&file_b, &text).unwrap();
    std::fs::write(a.join("unselected.jsonl"), "{\"unselected\":true}\n").unwrap();
    let files = [selected(&file_a, "a"), selected(&file_b, "b")];
    let mut records = Vec::new();
    let outcomes = stream_jsonl_files(&files, TranscriptOptions::default(), None, &mut |event| {
        if let TranscriptEvent::Record(record) = event {
            records.push(record);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(records.len(), 2);
    assert_ne!(records[0].id, records[1].id);
    assert!(
        outcomes
            .iter()
            .all(|o| o.status == TranscriptStatus::Complete)
    );
    assert!(
        records
            .iter()
            .all(|r| r.authority == ImportAuthority::ObserveOnly
                && r.id.source.principal_id == "caller-owned-principal")
    );
    assert!(!marker.exists());
    assert_eq!(records[0].workspace, Some("/caller/workspace".into()));
}

#[test]
fn missing_files_and_directory_roots_have_coverage_outcomes_while_healthy_files_continue() {
    let tmp = tempfile::tempdir().unwrap();
    let healthy = tmp.path().join("healthy.jsonl");
    std::fs::write(&healthy, "{}\n").unwrap();
    let files = [
        selected(&tmp.path().join("missing.jsonl"), "missing"),
        selected(tmp.path(), "directory"),
        selected(&healthy, "healthy"),
    ];
    let mut records = 0;
    let outcomes = stream_jsonl_files(&files, TranscriptOptions::default(), None, &mut |event| {
        if matches!(event, TranscriptEvent::Record(_)) {
            records += 1;
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(records, 1);
    assert_eq!(
        outcomes.iter().map(|o| o.status).collect::<Vec<_>>(),
        [
            TranscriptStatus::Unavailable,
            TranscriptStatus::Unavailable,
            TranscriptStatus::Complete
        ]
    );
}

#[cfg(unix)]
#[test]
fn replacement_before_delivery_and_after_last_callback_suppresses_complete_receipts() {
    for during_delivery in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("selected.jsonl");
        let healthy = tmp.path().join("healthy.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        std::fs::write(&healthy, "{}\n").unwrap();
        let stamp = std::fs::metadata(&file).unwrap().modified().unwrap();
        let replace = || {
            let replacement = tmp.path().join("replacement.jsonl");
            std::fs::write(&replacement, "{}\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&replacement)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(stamp))
                .unwrap();
            std::fs::rename(&replacement, &file).unwrap();
        };
        let files = [selected(&file, "changed"), selected(&healthy, "healthy")];
        let mut validate = |source: &TranscriptSource, _: &Value| {
            if !during_delivery && source.identity.source_id == "changed" {
                replace();
            }
            Ok(())
        };
        let mut records = 0;
        let outcomes = stream_jsonl_files(
            &files,
            TranscriptOptions::default(),
            Some(&mut validate),
            &mut |event| {
                if let TranscriptEvent::Record(record) = event {
                    records += 1;
                    if during_delivery && record.id.source.source_id == "changed" {
                        replace();
                    }
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(records, if during_delivery { 2 } else { 1 });
        assert_eq!(outcomes[0].status, TranscriptStatus::Changed);
        assert_eq!(outcomes[1].status, TranscriptStatus::Complete);
    }
}

#[test]
fn retry_keys_distinguish_duplicate_positions_principals_and_revisions() {
    let bytes = b"{\"id\":\"provider-duplicate\"}\n{\"id\":\"provider-duplicate\"}\n";
    let source = source("identity");
    let result = collect_jsonl(
        bytes.as_slice(),
        &source,
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_ne!(result.records[0].id, result.records[1].id);
    let replay = collect_jsonl(
        bytes.as_slice(),
        &source,
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(result.records, replay.records);
    for field in ["principal", "revision", "provider_version"] {
        let mut changed = source.clone();
        match field {
            "principal" => changed.identity.principal_id = "different".into(),
            "revision" => changed.identity.revision = "different".into(),
            _ => changed.identity.provider_version = "different".into(),
        }
        let changed = collect_jsonl(
            bytes.as_slice(),
            &changed,
            TranscriptOptions::default(),
            None,
        )
        .unwrap();
        assert_ne!(result.records[0].id, changed.records[0].id);
    }
    let encoded = serde_json::to_string(&result.records[0]).unwrap();
    assert_eq!(
        serde_json::from_str::<franken_agent_detection::transcript::ImportedJsonRecord>(&encoded)
            .unwrap(),
        result.records[0]
    );
}

#[test]
fn empty_selections_do_nothing_and_duplicate_or_oversized_selections_fail_before_delivery() {
    let mut callbacks = 0;
    let mut sink = |_| {
        callbacks += 1;
        Ok(())
    };
    assert!(
        stream_jsonl_files(&[], TranscriptOptions::default(), None, &mut sink)
            .unwrap()
            .is_empty()
    );
    let file = selected(Path::new("does-not-exist"), "duplicate");
    assert!(
        stream_jsonl_files(
            &[file.clone(), file.clone()],
            TranscriptOptions::default(),
            None,
            &mut sink
        )
        .is_err()
    );
    let mut options = TranscriptOptions::default();
    options.limits.max_sources = 0;
    assert!(stream_jsonl_files(&[file], options, None, &mut sink).is_err());
    assert_eq!(callbacks, 0);
}

#[test]
fn schema_diagnostics_are_bounded_at_utf8_boundaries() {
    let mut validate = |_: &TranscriptSource, _: &Value| {
        Err(TranscriptRejection::InvalidRecord("雪".repeat(1000)))
    };
    let result = collect_jsonl(
        b"{}\n".as_slice(),
        &source("diagnostic"),
        TranscriptOptions::default(),
        Some(&mut validate),
    )
    .unwrap();
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::InvalidRecord);
    assert!(result.gaps[0].detail.len() <= 512);
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
}

#[test]
fn non_json_whitespace_is_a_gap_instead_of_a_successfully_empty_source() {
    for line in ["\u{00a0}\n", "\u{000b}\n", "\u{000c}\n", "\u{2003}\n"] {
        let result = collect_jsonl(
            line.as_bytes(),
            &source("whitespace"),
            TranscriptOptions::default(),
            None,
        )
        .unwrap();
        assert!(result.records.is_empty());
        assert_eq!(result.outcome.status, TranscriptStatus::Partial);
        assert_eq!(result.gaps.len(), 1);
    }
    let result = collect_jsonl(
        b" \t\r\n".as_slice(),
        &source("whitespace"),
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(result.outcome.status, TranscriptStatus::Complete);
}

#[test]
fn bounded_recovery_reports_its_limit_and_keeps_later_lines() {
    let prefix = "torn{\"unknown\":0} ".repeat(70);
    let bytes =
        format!("{prefix}{{\"role\":\"user\",\"content\":\"suffix\"}}\n{{\"healthy\":true}}\n");
    let result = collect_jsonl(
        bytes.as_bytes(),
        &source("recovery-limit"),
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(result.gaps[0].kind, TranscriptGapKind::RecoveryLimit);
    assert_eq!(result.outcome.status, TranscriptStatus::Partial);
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.records[0].value["healthy"], true);
}

#[cfg(unix)]
#[test]
fn special_files_are_refused_before_opening() {
    // A character device exercises admission without requiring the process
    // to create a Unix socket (which some read-only sandboxes forbid).
    let special = Path::new("/dev/null");
    let mut gaps = Vec::new();
    let results = stream_jsonl_files(
        &[selected(special, "special")],
        TranscriptOptions::default(),
        None,
        &mut |event| {
            if let TranscriptEvent::Gap(gap) = event {
                gaps.push(gap);
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(results[0].status, TranscriptStatus::Unavailable);
    assert!(gaps[0].detail.contains("not a regular file"));
}

#[test]
fn cancelling_a_selected_source_stops_sibling_delivery_and_withholds_end() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.jsonl");
    let b = tmp.path().join("b.jsonl");
    std::fs::write(&a, "{}\n").unwrap();
    std::fs::write(&b, "{}\n").unwrap();
    let mut events = 0;
    let result = stream_jsonl_files(
        &[selected(&a, "a"), selected(&b, "b")],
        TranscriptOptions::default(),
        None,
        &mut |event| {
            assert!(matches!(event, TranscriptEvent::Record(_)));
            events += 1;
            anyhow::bail!("stop import")
        },
    );
    assert_eq!(result.unwrap_err().to_string(), "stop import");
    assert_eq!(events, 1);
}
