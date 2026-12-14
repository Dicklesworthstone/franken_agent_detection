//! Limited journal receipts still verify every hash-covered source byte.
#![cfg(feature = "connectors")]

use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

use franken_agent_detection::transcript::TranscriptGapKind;
use franken_agent_detection::transcript::journal::{
    JournalEvent, JournalIdentity, JournalOptions, JournalSource, JournalStatus,
    poll_jsonl_file_journal, poll_jsonl_journal,
};

const BYTES: &[u8] = b"{\"n\":1}\n{\"payload\":\"abcdefghijklmnop\"}\n";
const FIRST_LENGTH: u64 = 8;
const LIMITS: [TranscriptGapKind; 4] = [
    TranscriptGapKind::SourceByteLimit,
    TranscriptGapKind::RecordByteLimit,
    TranscriptGapKind::LineLimit,
    TranscriptGapKind::RecordLimit,
];

fn source() -> JournalSource {
    JournalSource {
        identity: JournalIdentity {
            source_id: "selected-log".into(),
            principal_id: "owner".into(),
            generation: "generation-1".into(),
            provider: "fixture".into(),
            provider_version: "1".into(),
        },
        workspace: None,
    }
}

fn bounded(kind: TranscriptGapKind) -> JournalOptions {
    let mut options = JournalOptions::default();
    match kind {
        TranscriptGapKind::SourceByteLimit => options.limits.max_source_bytes = FIRST_LENGTH + 3,
        TranscriptGapKind::RecordByteLimit => options.limits.max_record_bytes = FIRST_LENGTH,
        TranscriptGapKind::LineLimit => options.limits.max_lines = 1,
        TranscriptGapKind::RecordLimit => options.limits.max_records = 1,
        _ => unreachable!(),
    }
    options
}

fn has_gap(events: &[JournalEvent], kind: TranscriptGapKind) -> bool {
    events
        .iter()
        .any(|event| matches!(event, JournalEvent::Gap(gap) if gap.kind == kind))
}

fn rewrite_prefix(path: &Path) {
    let mut bytes = BYTES.to_vec();
    bytes[2] = b'x';
    fs::write(path, bytes).unwrap();
}

#[test]
fn framing_limits_verify_the_hashed_prefix_without_including_overflow_probes() {
    for kind in LIMITS {
        let mut events = Vec::new();
        let result = poll_jsonl_journal(
            &mut Cursor::new(BYTES),
            &source(),
            bounded(kind),
            None,
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result.outcome.status, JournalStatus::Limited, "{kind:?}");
        assert_eq!(result.outcome.records_emitted, 1);
        assert!(!result.outcome.caught_up);
        assert!(result.continuation.is_none());
        assert!(has_gap(&events, kind));
        assert!(!has_gap(&events, TranscriptGapKind::SourceChanged));
        if matches!(
            kind,
            TranscriptGapKind::SourceByteLimit | TranscriptGapKind::RecordByteLimit
        ) {
            assert!(result.outcome.bytes_consumed > FIRST_LENGTH);
            assert!(result.outcome.bytes_consumed < BYTES.len() as u64);
        }
    }
}

#[test]
fn framing_limits_detect_prefix_edits_in_record_and_limit_gap_callbacks() {
    for kind in LIMITS {
        for at_gap in [false, true] {
            let temporary = tempfile::tempdir().unwrap();
            let selected = temporary.path().join("selected.jsonl");
            fs::write(&selected, BYTES).unwrap();
            let mut rewritten = false;
            let mut events = Vec::new();
            let result =
                poll_jsonl_file_journal(&selected, &source(), bounded(kind), None, &mut |event| {
                    let target = if at_gap {
                        matches!(&event, JournalEvent::Gap(gap) if gap.kind == kind)
                    } else {
                        matches!(&event, JournalEvent::Record(_))
                    };
                    if target && !rewritten {
                        rewrite_prefix(&selected);
                        rewritten = true;
                    }
                    events.push(event);
                    Ok(())
                })
                .unwrap();
            assert!(rewritten);
            assert_eq!(result.outcome.status, JournalStatus::Changed, "{kind:?}");
            assert!(result.continuation.is_none());
            assert!(has_gap(&events, TranscriptGapKind::SourceChanged));
            assert!(matches!(events.last(), Some(JournalEvent::PollEnd(outcome))
                if outcome.status == JournalStatus::Changed));
        }
    }
}

#[test]
fn framing_limit_poll_end_edits_reject_the_receipt_without_another_terminal_event() {
    for kind in LIMITS {
        let temporary = tempfile::tempdir().unwrap();
        let selected = temporary.path().join("selected.jsonl");
        fs::write(&selected, BYTES).unwrap();
        let mut ends = 0;
        let error =
            poll_jsonl_file_journal(&selected, &source(), bounded(kind), None, &mut |event| {
                if let JournalEvent::PollEnd(outcome) = event {
                    assert_eq!(outcome.status, JournalStatus::Limited);
                    ends += 1;
                    rewrite_prefix(&selected);
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.to_string().contains("poll-end callback"), "{kind:?}");
        assert_eq!(ends, 1);
    }
}

#[test]
fn framing_limit_poll_end_appends_keep_the_limited_receipt_without_a_cursor() {
    for kind in LIMITS {
        let temporary = tempfile::tempdir().unwrap();
        let selected = temporary.path().join("selected.jsonl");
        fs::write(&selected, BYTES).unwrap();
        let result =
            poll_jsonl_file_journal(&selected, &source(), bounded(kind), None, &mut |event| {
                if matches!(event, JournalEvent::PollEnd(_)) {
                    fs::OpenOptions::new()
                        .append(true)
                        .open(&selected)?
                        .write_all(b"{\"n\":3}\n")?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(result.outcome.status, JournalStatus::Limited, "{kind:?}");
        assert_eq!(result.outcome.observed_length, BYTES.len() as u64);
        assert_eq!(result.outcome.records_emitted, 1);
        assert!(result.continuation.is_none());
    }
}

struct FailingReader {
    bytes: Cursor<&'static [u8]>,
    fail_at: u64,
    failures: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.fail_at.saturating_sub(self.bytes.position());
        if remaining == 0 {
            self.failures += 1;
            return Err(io::Error::other("injected source read failure"));
        }
        let count = buffer.len().min(remaining as usize);
        self.bytes.read(&mut buffer[..count])
    }
}

impl Seek for FailingReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.bytes.seek(from)
    }
}

#[test]
fn source_read_failures_keep_their_explicit_outcome_without_prefix_retries() {
    for fail_at in [0, FIRST_LENGTH] {
        let mut reader = FailingReader {
            bytes: Cursor::new(BYTES),
            fail_at,
            failures: 0,
        };
        let mut events = Vec::new();
        let result = poll_jsonl_journal(
            &mut reader,
            &source(),
            JournalOptions::default(),
            None,
            &mut |event| {
                events.push(event);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            result.outcome.status,
            if fail_at == 0 {
                JournalStatus::Unavailable
            } else {
                JournalStatus::Partial
            }
        );
        assert_eq!(reader.failures, 1);
        assert!(result.continuation.is_none());
        assert!(has_gap(&events, TranscriptGapKind::ReadError));
        assert!(!has_gap(&events, TranscriptGapKind::SourceChanged));
    }
}
