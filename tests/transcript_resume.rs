//! Immutable source pagination preserves record provenance and coverage.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use franken_agent_detection::transcript::{
    SelectedTranscriptFile, TranscriptCursor, TranscriptEvent, TranscriptGapKind,
    TranscriptIdentity, TranscriptOptions, TranscriptPageOptions, TranscriptSource,
    TranscriptStatus, collect_jsonl, stream_jsonl_file_page, stream_jsonl_page,
};
use serde_json::json;

fn source() -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: "archive-1".into(),
            principal_id: "owner-1".into(),
            revision: "immutable-1".into(),
            provider: "fixture".into(),
            provider_version: "1".into(),
        },
        workspace: Some("/owned/workspace".into()),
    }
}

fn selected(path: &Path) -> SelectedTranscriptFile {
    SelectedTranscriptFile {
        path: path.to_owned(),
        source: source(),
    }
}

fn options(lines_per_page: u64) -> TranscriptPageOptions {
    TranscriptPageOptions {
        lines_per_page,
        ..TranscriptPageOptions::default()
    }
}

fn assert_paged_matches(bytes: &[u8], options: TranscriptPageOptions) {
    let source = source();
    let expected = collect_jsonl(bytes, &source, options.transcript, None).unwrap();
    let mut records = Vec::new();
    let mut gaps = Vec::new();
    let mut reader = Cursor::new(bytes);
    // Selection starts at the source beginning, independent of reader position.
    reader.set_position(bytes.len() as u64 / 2);
    let mut cursor = None;
    for _ in 0..=bytes.len() {
        let mut ends = Vec::new();
        let page = stream_jsonl_page(
            &mut reader,
            &source,
            options,
            cursor.as_ref(),
            &mut |event| {
                match event {
                    TranscriptEvent::Record(record) => records.push(record),
                    TranscriptEvent::Gap(gap) => gaps.push(gap),
                    TranscriptEvent::End(end) => ends.push(end),
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(ends, [page.outcome.clone()]);
        assert_eq!(page.outcome.records_emitted, records.len() as u64);
        assert_eq!(page.outcome.gaps, gaps.len() as u64);
        let Some(next) = page.continuation else {
            assert_eq!(page.outcome, expected.outcome);
            assert_eq!(records, expected.records);
            assert_eq!(gaps, expected.gaps);
            return;
        };
        assert_eq!(page.outcome.status, TranscriptStatus::Limited);
        assert!(!page.outcome.reached_eof);
        assert_eq!(next.byte_offset(), page.outcome.bytes_consumed);
        assert_eq!(next.records_emitted(), page.outcome.records_emitted);
        assert_eq!(next.gaps(), page.outcome.gaps);
        assert_eq!(next.snapshot_length(), bytes.len() as u64);
        assert!(next.lines_consumed() > 0);
        assert_eq!(bytes[next.byte_offset() as usize - 1], b'\n');
        if let Some(previous) = cursor {
            assert!(next.byte_offset() > previous.byte_offset());
        }
        let encoded = serde_json::to_vec(&next).unwrap();
        cursor = Some(serde_json::from_slice::<TranscriptCursor>(&encoded).unwrap());
        assert_eq!(cursor.as_ref(), Some(&next));
    }
    panic!("pagination made no progress");
}

#[test]
fn pages_match_one_shot_spans_order_and_gaps_including_recovered_lines() {
    let mut bytes = concat!(
        "\u{feff} {\"role\":\"user\",\"content\":\"雪🙂\"} \r\n",
        "\n",
        "broken JSON\n",
        "null\n",
        "torn 雪 prefix {\"role\":\"user\",\"content\":\"first\"}",
        " {\"role\":\"assistant\",\"content\":\"second\"}\r\n",
        "{\"id\":\"repeated\"}\n",
        "{\"id\":\"repeated\"}\n"
    )
    .as_bytes()
    .to_vec();
    bytes.extend_from_slice(b"\xff\n{\"healthy\":true}\n");
    for size in [1, 2, 3, 7, 20] {
        assert_paged_matches(&bytes, options(size));
    }
}

#[test]
fn earlier_gaps_prevent_complete_coverage_on_the_final_page() {
    let bytes = b"broken\n{}\n{}\n";
    let mut reader = Cursor::new(bytes);
    let first =
        stream_jsonl_page(&mut reader, &source(), options(1), None, &mut |_| Ok(())).unwrap();
    assert_eq!(first.outcome.gaps, 1);
    let cursor = first.continuation.unwrap();
    let mut second = stream_jsonl_page(
        &mut reader,
        &source(),
        options(1),
        Some(&cursor),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(second.outcome.gaps, 1);
    let cursor = second.continuation.take().unwrap();
    let final_page = stream_jsonl_page(
        &mut reader,
        &source(),
        options(1),
        Some(&cursor),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(final_page.outcome.status, TranscriptStatus::Partial);
    assert!(final_page.outcome.reached_eof);
    assert!(final_page.continuation.is_none());
    assert_eq!(final_page.outcome.records_emitted, 2);
}

#[test]
fn empty_exact_page_and_unterminated_tail_policies_match_full_imports() {
    for bytes in [
        b"".as_slice(),
        b"{}\n",
        b"{}\n{}\n",
        b"{}\n{}",
        b"{}\n{\"torn\":",
    ] {
        for committed in [false, true] {
            let mut options = options(1);
            options.transcript.allow_unterminated_final_record = committed;
            assert_paged_matches(bytes, options);
        }
    }
}

#[test]
fn hard_source_record_and_line_limits_remain_cumulative() {
    let bytes = b"{}\n{}\n{}\n{}\n{}\n{}\n";
    let mut limited = options(1);
    limited.transcript.limits.max_source_bytes = 10;
    assert_paged_matches(bytes, limited);
    limited = options(1);
    limited.transcript.limits.max_lines = 3;
    assert_paged_matches(bytes, limited);
    limited = options(1);
    limited.transcript.limits.max_records = 3;
    assert_paged_matches(bytes, limited);
    limited = options(1);
    limited.transcript.limits.max_record_bytes = 2;
    assert_paged_matches(bytes, limited);

    // A hard record limit can stop within recovery, where no safe physical-line
    // continuation exists. The accepted prefix and gap still match one shot.
    limited = options(1);
    limited.transcript.limits.max_records = 1;
    assert_paged_matches(
        b"torn {\"role\":\"user\",\"content\":\"first\"}{\"role\":\"assistant\",\"content\":\"second\"}\n{}\n",
        limited,
    );
}

#[derive(Default)]
struct Counted {
    inner: Cursor<Vec<u8>>,
    reads: Vec<(u64, usize)>,
    seeks: usize,
}

impl Read for Counted {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let position = self.inner.position();
        let count = self.inner.read(output)?;
        self.reads.push((position, count));
        Ok(count)
    }
}

impl Seek for Counted {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.seeks += 1;
        self.inner.seek(position)
    }
}

#[test]
fn zero_page_budget_is_refused_before_any_input_or_callback() {
    let mut reader = Counted::default();
    let error = stream_jsonl_page(&mut reader, &source(), options(0), None, &mut |_| {
        panic!("emitted a zero-budget event")
    })
    .unwrap_err();
    assert!(error.to_string().contains("physical line"));
    assert_eq!(reader.seeks, 0);
    assert!(reader.reads.is_empty());
}

#[test]
fn continuations_seek_without_reading_the_previously_accepted_prefix() {
    let mut reader = Counted {
        inner: Cursor::new(b"{\"role\":\"user\",\"content\":\"saved prompt\"}\n".repeat(6000)),
        ..Counted::default()
    };
    let first =
        stream_jsonl_page(&mut reader, &source(), options(2000), None, &mut |_| Ok(())).unwrap();
    let cursor = first.continuation.unwrap();
    assert_eq!(cursor.records_emitted(), 2000);
    assert!(cursor.byte_offset() > 64 * 1024);
    reader.reads.clear();
    let mut first_next = None;
    let next = stream_jsonl_page(
        &mut reader,
        &source(),
        options(2000),
        Some(&cursor),
        &mut |event| {
            if let TranscriptEvent::Record(record) = event {
                first_next.get_or_insert(record);
            }
            Ok(())
        },
    )
    .unwrap();
    let first_next = first_next.unwrap();
    assert_eq!(first_next.ordinal, 2000);
    assert_eq!(first_next.line, 2001);
    assert_eq!(first_next.id.span.start, cursor.byte_offset());
    assert_eq!(next.outcome.records_emitted, 4000);
    assert_eq!(reader.reads[0], (cursor.byte_offset() - 1, 1));
    assert!(
        reader.reads[1..]
            .iter()
            .all(|(position, _)| *position >= cursor.byte_offset())
    );
}

fn saved_cursor() -> (Cursor<Vec<u8>>, TranscriptCursor) {
    let mut reader = Cursor::new(b"{}\n{}\n{}\n".to_vec());
    let cursor = stream_jsonl_page(&mut reader, &source(), options(1), None, &mut |_| Ok(()))
        .unwrap()
        .continuation
        .unwrap();
    (reader, cursor)
}

#[test]
fn identities_workspace_options_versions_and_snapshot_lengths_bind_continuations() {
    let (mut reader, cursor) = saved_cursor();
    for field in [
        "source",
        "principal",
        "revision",
        "provider",
        "version",
        "workspace",
    ] {
        let mut changed = source();
        match field {
            "source" => changed.identity.source_id = "different".into(),
            "principal" => changed.identity.principal_id = "different".into(),
            "revision" => changed.identity.revision = "different".into(),
            "provider" => changed.identity.provider = "different".into(),
            "version" => changed.identity.provider_version = "different".into(),
            _ => changed.workspace = Some("/different".into()),
        }
        assert!(
            stream_jsonl_page(
                &mut reader,
                &changed,
                options(1),
                Some(&cursor),
                &mut |_| { panic!("emitted with changed identity") }
            )
            .is_err()
        );
    }
    for changed in [
        options(2),
        TranscriptPageOptions {
            transcript: TranscriptOptions {
                recover_torn_records: false,
                ..TranscriptOptions::default()
            },
            ..options(1)
        },
    ] {
        assert!(
            stream_jsonl_page(&mut reader, &source(), changed, Some(&cursor), &mut |_| {
                panic!("emitted with changed options")
            })
            .is_err()
        );
    }
    for field in ["cursor_version", "decoder_version"] {
        let mut encoded = serde_json::to_value(&cursor).unwrap();
        encoded[field] = json!(999);
        let changed = serde_json::from_value(encoded).unwrap();
        assert!(
            stream_jsonl_page(
                &mut reader,
                &source(),
                options(1),
                Some(&changed),
                &mut |_| { panic!("emitted with future cursor") }
            )
            .is_err()
        );
    }
    reader.get_mut().extend_from_slice(b"{}\n");
    let error = stream_jsonl_page(
        &mut reader,
        &source(),
        options(1),
        Some(&cursor),
        &mut |_| panic!("emitted after snapshot grew"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("snapshot changed"));
}

#[test]
fn corrupt_cursor_positions_and_non_boundary_offsets_are_refused() {
    let (mut reader, cursor) = saved_cursor();
    for (field, value) in [
        ("offset", 0),
        ("offset", 2),
        ("offset", 9),
        ("lines", 0),
        ("lines", 4),
        ("records", 2),
        ("gaps", 2),
    ] {
        let mut encoded = serde_json::to_value(&cursor).unwrap();
        encoded["position"][field] = json!(value);
        let corrupt = serde_json::from_value(encoded).unwrap();
        assert!(
            stream_jsonl_page(
                &mut reader,
                &source(),
                options(1),
                Some(&corrupt),
                &mut |_| { panic!("accepted invalid {field}={value}") }
            )
            .is_err()
        );
    }
}

#[test]
fn cancelling_any_page_event_returns_no_cursor_and_retry_preserves_record_keys() {
    for cancel in ["record", "gap", "end"] {
        let bytes = b"{}\nbroken\n{}\n";
        let mut reader = Cursor::new(bytes);
        let first =
            stream_jsonl_page(&mut reader, &source(), options(1), None, &mut |_| Ok(())).unwrap();
        let cursor = first.continuation.unwrap();
        let mut accepted = Vec::new();
        let options = options(1);
        let cancelled = stream_jsonl_page(
            &mut reader,
            &source(),
            options,
            if cancel == "record" {
                None
            } else {
                Some(&cursor)
            },
            &mut |event| {
                let kind = match &event {
                    TranscriptEvent::Record(_) => "record",
                    TranscriptEvent::Gap(_) => "gap",
                    TranscriptEvent::End(_) => "end",
                };
                accepted.push(event);
                if kind == cancel {
                    anyhow::bail!("cancel page");
                }
                Ok(())
            },
        );
        assert_eq!(cancelled.unwrap_err().to_string(), "cancel page");
        let mut replayed = Vec::new();
        let replay = stream_jsonl_page(
            &mut reader,
            &source(),
            options,
            if cancel == "record" {
                None
            } else {
                Some(&cursor)
            },
            &mut |event| {
                replayed.push(event);
                Ok(())
            },
        )
        .unwrap();
        assert!(replay.continuation.is_some());
        assert_eq!(accepted, replayed[..accepted.len()]);
    }
}

#[test]
fn exact_file_pages_preserve_spans_and_reject_generic_cursor_substitution() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("selected.jsonl");
    let bytes = b"{}\n{\"last\":true}\n";
    fs::write(&path, bytes).unwrap();
    fs::write(tmp.path().join("unselected.jsonl"), b"{}\n").unwrap();
    let selection = selected(&path);
    let mut emitted = Vec::new();
    let first = stream_jsonl_file_page(&selection, options(1), None, &mut |event| {
        if let TranscriptEvent::Record(record) = event {
            emitted.push(record);
        }
        Ok(())
    })
    .unwrap();
    let cursor = serde_json::from_slice::<TranscriptCursor>(
        &serde_json::to_vec(&first.continuation.unwrap()).unwrap(),
    )
    .unwrap();
    assert!(
        stream_jsonl_page(
            &mut Cursor::new(bytes),
            &source(),
            options(1),
            Some(&cursor),
            &mut |_| panic!("file cursor bypassed its metadata checks"),
        )
        .is_err()
    );
    let final_page = stream_jsonl_file_page(&selection, options(1), Some(&cursor), &mut |event| {
        if let TranscriptEvent::Record(record) = event {
            emitted.push(record);
        }
        Ok(())
    })
    .unwrap();
    let expected = collect_jsonl(
        bytes.as_slice(),
        &source(),
        TranscriptOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(emitted, expected.records);
    assert_eq!(final_page.outcome, expected.outcome);
    assert!(final_page.continuation.is_none());
}

#[test]
fn changed_file_between_pages_invalidates_continuation_before_delivery() {
    for change in ["append", "truncate", "remove", "replace"] {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("selected.jsonl");
        fs::write(&path, b"{}\n{}\n").unwrap();
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        let selection = selected(&path);
        let cursor = stream_jsonl_file_page(&selection, options(1), None, &mut |_| Ok(()))
            .unwrap()
            .continuation
            .unwrap();
        match change {
            "append" => fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"{}\n")
                .unwrap(),
            "truncate" => fs::write(&path, b"{}\n").unwrap(),
            "remove" => fs::remove_file(&path).unwrap(),
            _ => {
                let replacement = tmp.path().join("replacement");
                fs::write(&replacement, b"{}\n{}\n").unwrap();
                fs::File::options()
                    .write(true)
                    .open(&replacement)
                    .unwrap()
                    .set_times(fs::FileTimes::new().set_modified(stamp))
                    .unwrap();
                fs::rename(&replacement, &path).unwrap();
            }
        }
        assert!(
            stream_jsonl_file_page(&selection, options(1), Some(&cursor), &mut |_| {
                panic!("delivered after {change}")
            })
            .is_err()
        );
    }
}

#[test]
fn mutation_during_delivery_withholds_continuation_and_complete_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("selected.jsonl");
    fs::write(&path, b"{}\n{}\n").unwrap();
    let selection = selected(&path);
    let mut gaps = Vec::new();
    let mut delivered = 0;
    let page = stream_jsonl_file_page(&selection, options(1), None, &mut |event| {
        match event {
            TranscriptEvent::Record(_) => {
                delivered += 1;
                fs::OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"{}\n")?;
            }
            TranscriptEvent::Gap(gap) => gaps.push(gap),
            TranscriptEvent::End(_) => {}
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(delivered, 1);
    assert_eq!(page.outcome.status, TranscriptStatus::Changed);
    assert!(page.continuation.is_none());
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].kind, TranscriptGapKind::SourceChanged);
}

#[test]
fn missing_initial_file_has_explicit_unavailable_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let selection = selected(&tmp.path().join("missing.jsonl"));
    let mut events = Vec::new();
    let page = stream_jsonl_file_page(&selection, options(1), None, &mut |event| {
        events.push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(page.outcome.status, TranscriptStatus::Unavailable);
    assert!(page.continuation.is_none());
    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], TranscriptEvent::Gap(_)));
    assert!(matches!(events[1], TranscriptEvent::End(_)));
}

struct PrematureEof(Cursor<Vec<u8>>);

impl Read for PrematureEof {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.0.read(output)
    }
}

impl Seek for PrematureEof {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        match position {
            SeekFrom::End(0) => Ok(self.0.get_ref().len() as u64 + 3),
            _ => self.0.seek(position),
        }
    }
}

#[test]
fn eof_before_the_saved_length_cannot_certify_complete_coverage() {
    let mut reader = PrematureEof(Cursor::new(b"{}\n".to_vec()));
    let page =
        stream_jsonl_page(&mut reader, &source(), options(3), None, &mut |_| Ok(())).unwrap();
    assert_eq!(page.outcome.status, TranscriptStatus::Changed);
    assert!(page.continuation.is_none());
}
