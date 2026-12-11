//! Physical transaction lines with a per-record byte bound.
//!
//! Unlike tolerant transcript lines, native v4 transactions must retain their
//! LF terminator and raw bytes. The caller ignores an unterminated final write
//! and rejects malformed committed JSON without losing physical line numbers.

use std::io::{self, BufRead};
use std::iter::FusedIterator;

pub(super) struct TransactionLines<R> {
    reader: R,
    limit: usize,
    done: bool,
}

impl<R: BufRead> TransactionLines<R> {
    pub(super) const fn new(reader: R, limit: usize) -> Self {
        Self {
            reader,
            limit,
            done: false,
        }
    }
}

impl<R: BufRead> Iterator for TransactionLines<R> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut line = Vec::new();
        loop {
            let available = match self.reader.fill_buf() {
                Ok(available) => available,
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            if available.is_empty() {
                self.done = true;
                return (!line.is_empty()).then_some(Ok(line));
            }
            // Probe one byte beyond the record bound. Never copy an oversized
            // suffix, drain a growing source, or turn a failure into a partial
            // transaction. The supplied reader separately bounds the source.
            let remaining = self.limit - line.len();
            let inspected = &available[..available.len().min(remaining.saturating_add(1))];
            let newline = inspected.iter().position(|byte| *byte == b'\n');
            let consumed = newline.map_or(inspected.len(), |index| index + 1);
            if consumed > remaining {
                self.reader.consume(consumed);
                self.done = true;
                return Some(Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Bonsai transaction exceeds the {} byte read limit",
                        self.limit
                    ),
                )));
            }
            line.extend_from_slice(&inspected[..consumed]);
            self.reader.consume(consumed);
            if newline.is_some() {
                return Some(Ok(line));
            }
        }
    }
}

impl<R: BufRead> FusedIterator for TransactionLines<R> {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor, Read};

    #[test]
    fn separate_commits_reset_the_bound_and_retain_terminators() {
        let source = Cursor::new(b"123\n45\r\nlast");
        let lines = TransactionLines::new(source, 4)
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            lines,
            [b"123\n".to_vec(), b"45\r\n".to_vec(), b"last".to_vec()]
        );
    }

    #[test]
    fn overflow_stops_after_one_probe_byte_without_draining_the_suffix() {
        let source = Cursor::new(b"12345\nDO_NOT_READ");
        let mut lines = TransactionLines::new(source, 4);
        assert_eq!(
            lines.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(lines.reader.position(), 5);
        assert!(lines.next().is_none());
        assert_eq!(lines.reader.position(), 5);
    }

    #[test]
    fn raw_invalid_utf8_remains_at_its_physical_line_for_the_transaction_parser() {
        let mut lines = TransactionLines::new(Cursor::new(b"\xff\n\xfe"), 4);
        assert_eq!(lines.next().unwrap().unwrap(), b"\xff\n");
        assert_eq!(lines.next().unwrap().unwrap(), b"\xfe");
        assert!(lines.next().is_none());
    }

    #[test]
    fn empty_input_and_zero_limit_do_not_fabricate_records() {
        assert!(TransactionLines::new(Cursor::new(b""), 0).next().is_none());
        let error = TransactionLines::new(Cursor::new(b"\n"), 0)
            .next()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    struct FailingRead {
        prefix: Cursor<&'static [u8]>,
        reads_after_failure: usize,
    }

    impl Read for FailingRead {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.prefix.read(buffer)?;
            if count > 0 {
                return Ok(count);
            }
            self.reads_after_failure += 1;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read failed",
            ))
        }
    }

    #[test]
    fn io_failure_retains_its_kind_and_never_emits_a_partial_commit() {
        let source = FailingRead {
            prefix: Cursor::new(b"ok\npartial"),
            reads_after_failure: 0,
        };
        let mut lines = TransactionLines::new(BufReader::with_capacity(2, source), 20);
        assert_eq!(lines.next().unwrap().unwrap(), b"ok\n");
        assert_eq!(
            lines.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(lines.next().is_none());
        assert_eq!(lines.reader.get_ref().reads_after_failure, 1);
    }
}
