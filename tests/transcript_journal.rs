//! Append generations retain committed record identities across bounded polls.
#![cfg(feature = "connectors")]

use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use franken_agent_detection::transcript::journal::{
    JournalCursor, JournalEvent, JournalIdentity, JournalOptions, JournalPoll, JournalRecord,
    JournalSource, JournalStatus, poll_jsonl_file_journal, poll_jsonl_journal,
};
use franken_agent_detection::transcript::{
    ImportAuthority, TranscriptGapKind, TranscriptIdentity, TranscriptOptions, TranscriptSource,
    collect_jsonl,
};
use serde_json::{Value, json};

fn source() -> JournalSource {
    JournalSource {
        identity: JournalIdentity {
            source_id: "selected-log".into(),
            principal_id: "owner".into(),
            generation: "generation-1".into(),
            provider: "fixture".into(),
            provider_version: "1".into(),
        },
        workspace: Some(PathBuf::from("/caller/workspace")),
    }
}

fn options(lines: u64) -> JournalOptions {
    JournalOptions {
        lines_per_poll: lines,
        ..JournalOptions::default()
    }
}

fn poll(
    reader: &mut (impl Read + Seek),
    options: JournalOptions,
    cursor: Option<&JournalCursor>,
) -> (JournalPoll, Vec<JournalEvent>) {
    let mut events = Vec::new();
    let result = poll_jsonl_journal(reader, &source(), options, cursor, &mut |event| {
        events.push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                JournalEvent::PollEnd(outcome) => Some(outcome),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [&result.outcome]
    );
    (result, events)
}

fn records(events: &[JournalEvent]) -> Vec<&JournalRecord> {
    events
        .iter()
        .filter_map(|event| match event {
            JournalEvent::Record(record) => Some(record),
            _ => None,
        })
        .collect()
}

fn append(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn empty_and_eof_cursors_resume_appends_without_reemitting_committed_records() {
    let mut reader = Cursor::new(Vec::new());
    let (empty, events) = poll(&mut reader, options(20), None);
    assert!(records(&events).is_empty());
    assert_eq!(empty.outcome.status, JournalStatus::CaughtUp);
    assert!(empty.outcome.caught_up);
    assert_eq!(empty.outcome.pending_bytes, Some(0));
    let cursor = empty.continuation.unwrap();
    assert_eq!(cursor.byte_offset(), 0);
    assert_eq!(cursor.lines_consumed(), 0);
    reader
        .get_mut()
        .extend_from_slice(b"{\"id\":\"same\"}\n{\"id\":\"same\"}\n");
    let (first, events) = poll(&mut reader, options(20), Some(&cursor));
    let first_records = records(&events);
    assert_eq!(first_records.len(), 2);
    assert_ne!(first_records[0].id, first_records[1].id);
    assert_eq!((first_records[0].ordinal, first_records[1].ordinal), (0, 1));
    assert_eq!((first_records[0].line, first_records[1].line), (1, 2));
    assert_eq!(first_records[0].id.source, source().identity);
    assert_eq!(first_records[0].workspace, source().workspace);
    assert_eq!(first_records[0].authority, ImportAuthority::ObserveOnly);
    assert!(
        json!(first_records[0].id)["source"]
            .get("revision")
            .is_none()
    );
    let cursor = first.continuation.unwrap();
    let encoded = serde_json::to_vec(&cursor).unwrap();
    let cursor: JournalCursor = serde_json::from_slice(&encoded).unwrap();
    let (unchanged, events) = poll(&mut reader, options(20), Some(&cursor));
    assert!(records(&events).is_empty());
    assert_eq!(unchanged.continuation.as_ref(), Some(&cursor));
    assert_eq!(unchanged.outcome.records_emitted, 2);
    reader.get_mut().extend_from_slice(b"{\"id\":\"same\"}\n");
    let (next, events) = poll(&mut reader, options(20), Some(&cursor));
    let next_records = records(&events);
    assert_eq!(next_records.len(), 1);
    assert_eq!(next_records[0].ordinal, 2);
    assert_eq!(next_records[0].line, 3);
    assert_eq!(next_records[0].id.span.start, cursor.byte_offset());
    assert_eq!(next.outcome.records_emitted, 3);
    assert_eq!(
        next.continuation.unwrap().byte_offset(),
        reader.get_ref().len() as u64
    );
}

#[test]
fn partial_utf8_and_unterminated_json_remain_pending_until_the_newline() {
    let prefix = b"{\"n\":0}\n";
    let mut bytes = prefix.to_vec();
    bytes.extend_from_slice(b"{\"text\":\"\xe9\x9b");
    let mut reader = Cursor::new(bytes);
    let (first, events) = poll(&mut reader, options(20), None);
    assert_eq!(records(&events).len(), 1);
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(first.outcome.gaps, 0);
    assert_eq!(
        first.outcome.pending_bytes,
        Some((reader.get_ref().len() - prefix.len()) as u64)
    );
    let cursor = first.continuation.unwrap();
    assert_eq!(cursor.byte_offset(), prefix.len() as u64);
    assert_eq!(cursor.lines_consumed(), 1);
    reader.get_mut().extend_from_slice(b"\xaa");
    reader.get_mut().extend_from_slice("🙂\"}".as_bytes());
    let (still_pending, events) = poll(&mut reader, options(20), Some(&cursor));
    assert!(records(&events).is_empty());
    assert_eq!(still_pending.continuation.as_ref(), Some(&cursor));
    assert_eq!(still_pending.outcome.gaps, 0);
    reader.get_mut().push(b'\n');
    let (complete, events) = poll(&mut reader, options(20), Some(&cursor));
    let emitted = records(&events);
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].value, json!({"text":"雪🙂"}));
    assert_eq!((emitted[0].ordinal, emitted[0].line), (1, 2));
    assert_eq!(emitted[0].id.span.start, prefix.len() as u64);
    assert_eq!(complete.outcome.pending_bytes, Some(0));
    assert_eq!(complete.continuation.unwrap().lines_consumed(), 2);
}

#[test]
fn uncommitted_tails_can_be_replaced_or_shortened_between_polls() {
    let mut reader = Cursor::new(b"{}\n{\"pending-and-unfinished\":\"long tail".to_vec());
    let (first, _) = poll(&mut reader, options(10), None);
    let cursor = first.continuation.unwrap();
    reader.get_mut().truncate(cursor.byte_offset() as usize);
    reader.get_mut().extend_from_slice(b"{\"x\":1}\n");
    let (next, events) = poll(&mut reader, options(10), Some(&cursor));
    assert_eq!(next.outcome.status, JournalStatus::CaughtUp);
    assert_eq!(records(&events)[0].value, json!({"x":1}));
    assert_eq!(records(&events)[0].ordinal, 1);
    assert_eq!(next.outcome.gaps, 0);
}

#[test]
fn bounded_polls_match_one_shot_spans_order_and_gap_coverage() {
    let mut bytes = concat!(
        "\u{feff}  {\"role\":\"user\",\"content\":\"雪🙂\"} \r\n",
        "\n", "broken\n", "null\n",
        "torn {\"role\":\"user\",\"content\":\"one\"} {\"role\":\"assistant\",\"content\":\"two\"}\n",
        "{\"last\":true}\n",
    ).as_bytes().to_vec();
    bytes.extend_from_slice(b"\xff\n{}\n");
    let journal = source();
    let framing = TranscriptSource {
        identity: TranscriptIdentity {
            source_id: journal.identity.source_id,
            principal_id: journal.identity.principal_id,
            revision: journal.identity.generation,
            provider: journal.identity.provider,
            provider_version: journal.identity.provider_version,
        },
        workspace: journal.workspace,
    };
    let expected = collect_jsonl(&bytes[..], &framing, TranscriptOptions::default(), None).unwrap();
    for page_size in [1, 2, 5, 20] {
        let mut reader = Cursor::new(bytes.clone());
        let mut cursor = None;
        let mut seen_records = Vec::new();
        let mut seen_gaps = Vec::new();
        for _ in 0..=bytes.len() {
            let (next, events) = poll(&mut reader, options(page_size), cursor.as_ref());
            for event in events {
                match event {
                    JournalEvent::Record(record) => seen_records.push(record),
                    JournalEvent::Gap(gap) => seen_gaps.push(gap),
                    JournalEvent::PollEnd(_) => {}
                }
            }
            assert_eq!(next.outcome.records_emitted, seen_records.len() as u64);
            assert_eq!(next.outcome.gaps, seen_gaps.len() as u64);
            let saved = next.continuation.unwrap();
            assert_eq!(saved.records_emitted(), seen_records.len() as u64);
            assert_eq!(saved.gaps(), seen_gaps.len() as u64);
            cursor = Some(serde_json::from_value::<JournalCursor>(json!(saved)).unwrap());
            if next.outcome.caught_up {
                assert_eq!(next.outcome.status, JournalStatus::Partial);
                assert_eq!(next.outcome.pending_bytes, Some(0));
                break;
            }
            assert_eq!(next.outcome.status, JournalStatus::Limited);
            assert_eq!(next.outcome.pending_bytes, None);
        }
        let actual: Vec<_> = seen_records
            .iter()
            .map(|record| (&record.value, record.id.span, record.ordinal, record.line))
            .collect();
        let expected_records: Vec<_> = expected
            .records
            .iter()
            .map(|record| (&record.value, record.id.span, record.ordinal, record.line))
            .collect();
        assert_eq!(actual, expected_records);
        assert_eq!(
            seen_gaps
                .iter()
                .map(|gap| (gap.kind, gap.span, gap.line))
                .collect::<Vec<_>>(),
            expected
                .gaps
                .iter()
                .map(|gap| (gap.kind, gap.span, gap.line))
                .collect::<Vec<_>>()
        );
        let (again, events) = poll(&mut reader, options(page_size), cursor.as_ref());
        assert_eq!(again.outcome.status, JournalStatus::Partial);
        assert_eq!(
            events.len(),
            1,
            "accepted losses must not be delivered twice"
        );
    }
}

#[test]
fn rewritten_prefixes_truncation_and_broken_newline_boundaries_are_refused_before_delivery() {
    for mutation in 0..3 {
        let mut reader = Cursor::new(b"{\"n\":1}\n{\"n\":2}\n".to_vec());
        let (first, _) = poll(&mut reader, options(1), None);
        let saved = first.continuation.unwrap();
        match mutation {
            0 => reader.get_mut()[5] = b'9',
            1 => reader.get_mut().truncate(saved.byte_offset() as usize - 1),
            _ => reader.get_mut()[saved.byte_offset() as usize - 1] = b' ',
        }
        assert!(
            poll_jsonl_journal(
                &mut reader,
                &source(),
                options(1),
                Some(&saved),
                &mut |_| { panic!("a changed accepted prefix must be refused before any event") }
            )
            .is_err()
        );
    }
    // Changes far before the boundary must be checked too, not just an anchor
    // near the last newline. Validation deliberately rereads the whole prefix.
    let mut reader = Cursor::new(b"{\"n\":1}\n".repeat(20_000));
    let (first, _) = poll(&mut reader, options(20_001), None);
    let saved = first.continuation.unwrap();
    assert!(saved.byte_offset() > 128 * 1024);
    reader.get_mut()[5] = b'9';
    assert!(
        poll_jsonl_journal(
            &mut reader,
            &source(),
            options(20_001),
            Some(&saved),
            &mut |_| { panic!("old accepted bytes were rewritten") }
        )
        .is_err()
    );
}

#[test]
fn missing_files_are_unavailable_initially_and_refuse_existing_cursors() {
    let temporary = tempfile::tempdir().unwrap();
    let selected = temporary.path().join("selected.jsonl");
    fs::write(temporary.path().join("unrelated.jsonl"), b"{}\n").unwrap();
    let mut events = Vec::new();
    let missing = poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |event| {
        events.push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(missing.outcome.status, JournalStatus::Unavailable);
    assert!(!missing.outcome.caught_up);
    assert!(missing.continuation.is_none());
    assert!(records(&events).is_empty());
    assert!(
        matches!(&events[0], JournalEvent::Gap(gap) if gap.kind == TranscriptGapKind::ReadError)
    );
    fs::write(&selected, b"{}\n").unwrap();
    let saved = poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |_| Ok(()))
        .unwrap()
        .continuation
        .unwrap();
    fs::remove_file(&selected).unwrap();
    assert!(
        poll_jsonl_file_journal(&selected, &source(), options(10), Some(&saved), &mut |_| {
            panic!("a missing resumed selection cannot produce new events")
        })
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn identical_file_replacement_or_another_hardlink_path_cannot_reuse_the_cursor() {
    let temporary = tempfile::tempdir().unwrap();
    let selected = temporary.path().join("selected.jsonl");
    fs::write(&selected, b"{}\n").unwrap();
    let saved = poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |_| Ok(()))
        .unwrap()
        .continuation
        .unwrap();
    let alias = temporary.path().join("alias.jsonl");
    fs::hard_link(&selected, &alias).unwrap();
    assert!(
        poll_jsonl_file_journal(&alias, &source(), options(10), Some(&saved), &mut |_| {
            panic!("file cursor must keep its selected path")
        })
        .is_err()
    );
    let replacement = temporary.path().join("replacement.jsonl");
    fs::copy(&selected, &replacement).unwrap();
    fs::File::open(&replacement)
        .unwrap()
        .set_modified(fs::metadata(&selected).unwrap().modified().unwrap())
        .unwrap();
    fs::rename(&replacement, &selected).unwrap();
    assert!(
        poll_jsonl_file_journal(&selected, &source(), options(10), Some(&saved), &mut |_| {
            panic!("matching bytes and mtime do not make a replacement the same file")
        })
        .is_err()
    );
}

#[test]
fn appends_from_record_or_poll_end_callbacks_are_left_for_the_next_poll() {
    for append_at_end in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let selected = temporary.path().join("selected.jsonl");
        let initial = b"{\"n\":1}\n";
        fs::write(&selected, initial).unwrap();
        let mut events = Vec::new();
        let mut appended = false;
        let first =
            poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |event| {
                let target = if append_at_end {
                    matches!(event, JournalEvent::PollEnd(_))
                } else {
                    matches!(event, JournalEvent::Record(_))
                };
                if target && !appended {
                    append(&selected, b"{\"n\":2}\n");
                    appended = true;
                }
                events.push(event);
                Ok(())
            })
            .unwrap();
        assert!(appended);
        assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
        assert_eq!(first.outcome.observed_length, initial.len() as u64);
        assert_eq!(first.outcome.records_emitted, 1);
        assert_eq!(records(&events).len(), 1);
        let saved = first.continuation.unwrap();
        assert_eq!(saved.byte_offset(), initial.len() as u64);
        events.clear();
        let next = poll_jsonl_file_journal(
            &selected,
            &source(),
            options(10),
            Some(&saved),
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(next.outcome.records_emitted, 2);
        let new_records = records(&events);
        assert_eq!(new_records.len(), 1);
        assert_eq!(new_records[0].value, json!({"n":2}));
        assert_eq!((new_records[0].ordinal, new_records[0].line), (1, 2));
        assert_eq!(new_records[0].id.span.start, saved.byte_offset());
    }
}

#[test]
fn same_size_prefix_rewrites_during_record_or_gap_callbacks_withhold_the_cursor() {
    for rewrite_at_gap in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let selected = temporary.path().join("selected.jsonl");
        let initial = if rewrite_at_gap {
            b"bad\n{\"n\":2}\n".as_slice()
        } else {
            b"{\"n\":1}\n{\"n\":2}\n".as_slice()
        };
        fs::write(&selected, initial).unwrap();
        let mut events = Vec::new();
        let mut rewritten = false;
        let result =
            poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |event| {
                let target = if rewrite_at_gap {
                    matches!(event, JournalEvent::Gap(_))
                } else {
                    matches!(event, JournalEvent::Record(_))
                };
                if target && !rewritten {
                    let mut bytes = initial.to_vec();
                    bytes[0] = b'!';
                    fs::write(&selected, bytes).unwrap();
                    rewritten = true;
                }
                events.push(event);
                Ok(())
            })
            .unwrap();
        assert!(rewritten);
        assert_eq!(result.outcome.status, JournalStatus::Changed);
        assert!(!result.outcome.caught_up);
        assert!(result.continuation.is_none());
        assert!(events.iter().any(|event| matches!(event,
            JournalEvent::Gap(gap) if gap.kind == TranscriptGapKind::SourceChanged)));
        assert!(matches!(events.last(), Some(JournalEvent::PollEnd(outcome))
            if outcome.status == JournalStatus::Changed));
    }
}

#[cfg(unix)]
#[test]
fn replacement_during_delivery_stops_before_another_record() {
    let temporary = tempfile::tempdir().unwrap();
    let selected = temporary.path().join("selected.jsonl");
    let replacement = temporary.path().join("replacement.jsonl");
    fs::write(&selected, b"{}\n{}\n").unwrap();
    fs::copy(&selected, &replacement).unwrap();
    let mut events = Vec::new();
    let result = poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |event| {
        if matches!(event, JournalEvent::Record(_)) {
            fs::rename(&replacement, &selected).unwrap();
        }
        events.push(event);
        Ok(())
    })
    .unwrap();
    assert_eq!(records(&events).len(), 1);
    assert_eq!(result.outcome.status, JournalStatus::Changed);
    assert!(result.continuation.is_none());
}

#[test]
fn poll_end_callback_cannot_certify_a_prefix_it_just_rewrote() {
    let temporary = tempfile::tempdir().unwrap();
    let selected = temporary.path().join("selected.jsonl");
    fs::write(&selected, b"{\"n\":1}\n").unwrap();
    let mut events = Vec::new();
    let error = poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |event| {
        if matches!(event, JournalEvent::PollEnd(_)) {
            fs::write(&selected, b"{\"n\":2}\n").unwrap();
        }
        events.push(event);
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("poll-end callback"));
    assert_eq!(records(&events).len(), 1);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, JournalEvent::PollEnd(_)))
            .count(),
        1
    );
}

#[test]
fn hard_limits_remain_cumulative_across_pages_and_never_issue_a_cursor() {
    for kind in [
        TranscriptGapKind::SourceByteLimit,
        TranscriptGapKind::RecordByteLimit,
        TranscriptGapKind::LineLimit,
        TranscriptGapKind::RecordLimit,
    ] {
        let mut bounded = options(1);
        match kind {
            TranscriptGapKind::SourceByteLimit => bounded.limits.max_source_bytes = 10,
            TranscriptGapKind::RecordByteLimit => bounded.limits.max_record_bytes = 2,
            TranscriptGapKind::LineLimit => bounded.limits.max_lines = 2,
            TranscriptGapKind::RecordLimit => bounded.limits.max_records = 2,
            _ => unreachable!(),
        }
        let mut reader = Cursor::new(b"{}\n".repeat(5));
        let mut saved = None;
        let mut delivered = 0;
        let mut finished = false;
        for _ in 0..8 {
            let (next, events) = poll(&mut reader, bounded, saved.as_ref());
            delivered += records(&events).len() as u64;
            assert_eq!(next.outcome.records_emitted, delivered);
            assert_eq!(next.outcome.status, JournalStatus::Limited);
            assert!(!next.outcome.caught_up);
            if next.continuation.is_none() {
                assert!(
                    events.iter().any(|event| matches!(event,
                    JournalEvent::Gap(gap) if gap.kind == kind)),
                    "missing {kind:?}"
                );
                finished = true;
                break;
            }
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, JournalEvent::Gap(_)))
            );
            saved = next.continuation;
        }
        assert!(finished, "hard limit {kind:?} cannot yield forever");
        assert_eq!(
            delivered,
            match kind {
                TranscriptGapKind::SourceByteLimit => 3,
                TranscriptGapKind::RecordByteLimit => 0,
                _ => 2,
            }
        );
    }
}

#[test]
fn exact_eof_limits_accept_a_cursor_but_do_not_reset_for_later_appends() {
    let mut bounded = options(1);
    bounded.limits.max_source_bytes = 3;
    bounded.limits.max_record_bytes = 3;
    bounded.limits.max_lines = 1;
    bounded.limits.max_records = 1;
    let mut reader = Cursor::new(b"{}\n".to_vec());
    let (first, _) = poll(&mut reader, bounded, None);
    assert_eq!(first.outcome.status, JournalStatus::CaughtUp);
    let saved = first.continuation.unwrap();
    let (unchanged, events) = poll(&mut reader, bounded, Some(&saved));
    assert_eq!(unchanged.continuation.as_ref(), Some(&saved));
    assert!(records(&events).is_empty());
    reader.get_mut().extend_from_slice(b"{}\n");
    let (grown, events) = poll(&mut reader, bounded, Some(&saved));
    assert_eq!(grown.outcome.status, JournalStatus::Limited);
    assert_eq!(grown.outcome.records_emitted, 1);
    assert!(grown.continuation.is_none());
    assert!(records(&events).is_empty());
}

struct EndlessTail {
    position: u64,
    bytes_read: u64,
}

impl Read for EndlessTail {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let take = buffer.len().min(7);
        buffer[..take].fill(b'x');
        self.position += take as u64;
        self.bytes_read += take as u64;
        Ok(take)
    }
}

impl Seek for EndlessTail {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.position = match from {
            SeekFrom::Start(offset) => offset,
            SeekFrom::End(offset) => (1_u64 << 40).checked_add_signed(offset).unwrap(),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset).unwrap(),
        };
        Ok(self.position)
    }
}

#[test]
fn an_unterminated_tail_is_bounded_without_draining_a_large_source() {
    for source_limit in [false, true] {
        let mut bounded = options(1);
        bounded.limits.max_source_bytes = if source_limit { 32 } else { 1000 };
        bounded.limits.max_record_bytes = if source_limit { 1000 } else { 32 };
        let mut reader = EndlessTail {
            position: 0,
            bytes_read: 0,
        };
        let (result, events) = poll(&mut reader, bounded, None);
        assert_eq!(result.outcome.status, JournalStatus::Limited);
        assert_eq!(result.outcome.observed_length, 1_u64 << 40);
        assert_eq!(result.outcome.bytes_consumed, 33);
        assert!(!result.outcome.caught_up);
        assert_eq!(result.outcome.pending_bytes, None);
        assert!(result.continuation.is_none());
        assert!(records(&events).is_empty());
        assert!(
            reader.bytes_read <= 35,
            "bounded proof must not drain the tail"
        );
        let expected = if source_limit {
            TranscriptGapKind::SourceByteLimit
        } else {
            TranscriptGapKind::RecordByteLimit
        };
        assert!(matches!(&events[0], JournalEvent::Gap(gap) if gap.kind == expected));
    }
}

struct FailingReader {
    bytes: Cursor<Vec<u8>>,
    fail_at: u64,
    kind: io::ErrorKind,
    failures: Cell<usize>,
}

impl Read for FailingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.bytes.position() >= self.fail_at {
            self.failures.set(self.failures.get() + 1);
            return Err(io::Error::new(self.kind, "injected journal read failure"));
        }
        let take = buffer
            .len()
            .min((self.fail_at - self.bytes.position()) as usize)
            .min(3);
        self.bytes.read(&mut buffer[..take])
    }
}

impl Seek for FailingReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.bytes.seek(from)
    }
}

#[test]
fn actual_read_failures_are_losses_and_cannot_masquerade_as_pending_tails() {
    for kind in [
        io::ErrorKind::Other,
        io::ErrorKind::InvalidData,
        io::ErrorKind::Interrupted,
    ] {
        for fail_at in [0, 3, 5] {
            let mut reader = FailingReader {
                bytes: Cursor::new(b"{}\n{\"pending\":1}\n".to_vec()),
                fail_at,
                kind,
                failures: Cell::new(0),
            };
            let (result, events) = poll(&mut reader, options(10), None);
            assert_eq!(
                result.outcome.status,
                if fail_at == 0 {
                    JournalStatus::Unavailable
                } else {
                    JournalStatus::Partial
                }
            );
            assert_eq!(result.outcome.records_emitted, u64::from(fail_at > 0));
            assert!(result.continuation.is_none());
            assert!(!result.outcome.caught_up);
            assert_eq!(result.outcome.pending_bytes, None);
            assert_eq!(
                reader.failures.get(),
                1,
                "source errors are not retry loops"
            );
            assert!(events.iter().any(|event| matches!(event,
                JournalEvent::Gap(gap) if gap.kind == TranscriptGapKind::ReadError
                    && gap.detail.contains("injected journal read failure"))));
        }
    }
}

#[test]
fn resumed_boundary_read_errors_stop_without_unbounded_interrupted_retries() {
    let bytes = b"{}\n{}\n".to_vec();
    let (first, _) = poll(&mut Cursor::new(&bytes), options(1), None);
    let saved = first.continuation.unwrap();
    for kind in [io::ErrorKind::Other, io::ErrorKind::Interrupted] {
        let mut reader = FailingReader {
            bytes: Cursor::new(bytes.clone()),
            fail_at: saved.byte_offset() - 1,
            kind,
            failures: Cell::new(0),
        };
        let error = poll_jsonl_journal(
            &mut reader,
            &source(),
            options(1),
            Some(&saved),
            &mut |_| panic!("failed saved-prefix validation must precede callbacks"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected journal read failure"));
        assert_eq!(reader.failures.get(), 1);
    }
}

#[test]
fn callback_errors_stop_at_records_gaps_and_poll_end_without_a_cursor() {
    for stop_at in 0..3 {
        let mut reader = Cursor::new(b"{}\nbroken\n{}\n".to_vec());
        let mut seen = Vec::new();
        let error = poll_jsonl_journal(&mut reader, &source(), options(10), None, &mut |event| {
            let target = matches!(
                (&event, stop_at),
                (JournalEvent::Record(_), 0)
                    | (JournalEvent::Gap(_), 1)
                    | (JournalEvent::PollEnd(_), 2)
            );
            seen.push(event);
            if target {
                anyhow::bail!("consumer stopped the journal");
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "consumer stopped the journal");
        assert_eq!(
            seen.len(),
            match stop_at {
                0 => 1,
                1 => 2,
                _ => 4,
            }
        );
        assert_eq!(
            seen.iter()
                .filter(|event| matches!(event, JournalEvent::PollEnd(_)))
                .count(),
            usize::from(stop_at == 2)
        );
    }
}

#[test]
fn cursors_bind_every_caller_identity_field_workspace_and_poll_option() {
    let bytes = b"{\"n\":1}\n{\"n\":2}\n".to_vec();
    let mut reader = Cursor::new(bytes.clone());
    let original_options = options(1);
    let (first, _) = poll(&mut reader, original_options, None);
    let saved = first.continuation.unwrap();
    for changed in 0..6 {
        let mut caller = source();
        match changed {
            0 => caller.identity.source_id.push_str("-other"),
            1 => caller.identity.principal_id.push_str("-other"),
            2 => caller.identity.generation.push_str("-other"),
            3 => caller.identity.provider.push_str("-other"),
            4 => caller.identity.provider_version.push_str("-other"),
            _ => caller.workspace = None,
        }
        assert!(
            poll_jsonl_journal(
                &mut Cursor::new(&bytes),
                &caller,
                original_options,
                Some(&saved),
                &mut |_| panic!("a cursor cannot cross caller identities")
            )
            .is_err()
        );
    }
    for changed in 0..7 {
        let mut changed_options = original_options;
        match changed {
            0 => changed_options.lines_per_poll += 1,
            1 => changed_options.recover_torn_records = false,
            2 => changed_options.limits.max_source_bytes += 1,
            3 => changed_options.limits.max_record_bytes += 1,
            4 => changed_options.limits.max_lines += 1,
            5 => changed_options.limits.max_records += 1,
            _ => changed_options.limits.max_sources += 1,
        }
        assert!(
            poll_jsonl_journal(
                &mut Cursor::new(&bytes),
                &source(),
                changed_options,
                Some(&saved),
                &mut |_| panic!("a cursor cannot reset or change its options")
            )
            .is_err()
        );
    }
}

#[test]
fn unsupported_or_structurally_impossible_cursors_are_refused_before_delivery() {
    let bytes = b"{\"n\":1}\n{\"n\":2}\n".to_vec();
    let (first, _) = poll(&mut Cursor::new(&bytes), options(1), None);
    let saved = first.continuation.unwrap();
    let serialized = serde_json::to_value(&saved).unwrap();
    for changed in 0..7 {
        let mut value: Value = serialized.clone();
        match changed {
            0 => value["cursor_version"] = json!(999),
            1 => value["decoder_version"] = json!(999),
            2 => value["prefix_hash"][0] = json!(value["prefix_hash"][0].as_u64().unwrap() ^ 1),
            3 => value["position"]["offset"] = json!(1),
            4 => value["position"]["lines"] = json!(0),
            5 => value["position"]["records"] = json!(99),
            _ => value["position"]["gaps"] = json!(99),
        }
        let tampered: JournalCursor = serde_json::from_value(value).unwrap();
        assert!(
            poll_jsonl_journal(
                &mut Cursor::new(&bytes),
                &source(),
                options(1),
                Some(&tampered),
                &mut |_| panic!("invalid saved state must not deliver events")
            )
            .is_err()
        );
    }
    let mut unknown = serialized.clone();
    unknown["ignored_trust_me"] = json!(true);
    assert!(serde_json::from_value::<JournalCursor>(unknown).is_err());
    let mut unknown = serialized;
    unknown["position"]["ignored_counter"] = json!(1);
    assert!(serde_json::from_value::<JournalCursor>(unknown).is_err());
}

struct NeverRead;
impl Read for NeverRead {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("invalid configuration must be refused before source reads")
    }
}
impl Seek for NeverRead {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        panic!("invalid configuration must be refused before source seeks")
    }
}

#[test]
fn invalid_selection_or_poll_configuration_is_refused_before_source_access() {
    for invalid in 0..3 {
        let mut caller = source();
        let mut settings = options(1);
        match invalid {
            0 => settings.lines_per_poll = 0,
            1 => settings.limits.max_sources = 0,
            _ => caller.identity.generation.clear(),
        }
        assert!(
            poll_jsonl_journal(&mut NeverRead, &caller, settings, None, &mut |_| panic!(
                "invalid configuration must not emit events"
            ))
            .is_err()
        );
    }
}

#[test]
fn generic_stream_and_selected_file_cursors_are_not_interchangeable() {
    let bytes = b"{}\n".to_vec();
    let temporary = tempfile::tempdir().unwrap();
    let selected = temporary.path().join("selected.jsonl");
    fs::write(&selected, &bytes).unwrap();
    let (generic, _) = poll(&mut Cursor::new(&bytes), options(10), None);
    let generic = generic.continuation.unwrap();
    let selected_cursor =
        poll_jsonl_file_journal(&selected, &source(), options(10), None, &mut |_| Ok(()))
            .unwrap()
            .continuation
            .unwrap();
    assert!(
        poll_jsonl_file_journal(
            &selected,
            &source(),
            options(10),
            Some(&generic),
            &mut |_| panic!("generic cursor lacks the selected file binding")
        )
        .is_err()
    );
    assert!(
        poll_jsonl_journal(
            &mut Cursor::new(&bytes),
            &source(),
            options(10),
            Some(&selected_cursor),
            &mut |_| panic!("selected file cursor cannot shed its file binding")
        )
        .is_err()
    );
}
