//! Physical-record bounds for Craft's otherwise unbounded JSONL histories.
//!
//! Keep raw bytes so malformed UTF-8 still counts as a skipped Craft row. A
//! later valid row can recover the history, but cannot authorize its receipt.

use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Take};
use std::iter::FusedIterator;
use std::path::Path;

use super::super::{scan::ScanProgressTick, utils::MAX_SCAN_FILE_BYTES};

pub(super) struct Records<R> {
    reader: R,
    limit: u64,
    done: bool,
}

impl<R: BufRead> Records<R> {
    pub(super) const fn new(reader: R, limit: u64) -> Self {
        Self {
            reader,
            limit,
            done: false,
        }
    }

    fn read_record(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut bytes = Vec::new();
        let mut remaining = self.limit;
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                self.done = true;
                return Ok((!bytes.is_empty()).then_some(bytes));
            }
            // Inspect at most the remaining budget and one probe byte. Do not
            // allocate or drain the rest of an oversized physical record.
            let inspected = &available[..available.len().min(
                usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .saturating_add(1),
            )];
            let newline = inspected.iter().position(|&byte| byte == b'\n');
            let consumed = newline.map_or(inspected.len(), |index| index + 1);
            if consumed as u64 > remaining {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Craft session record exceeds the {} byte read limit",
                        self.limit
                    ),
                ));
            }
            bytes.extend_from_slice(&inspected[..consumed]);
            self.reader.consume(consumed);
            remaining -= consumed as u64;
            if newline.is_some() {
                bytes.pop();
                return Ok(Some(bytes));
            }
        }
    }
}

impl<R: BufRead> Iterator for Records<R> {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.read_record() {
            Ok(record) => record.map(Ok),
            Err(error) => {
                self.done = true;
                Some(Err(error))
            }
        }
    }
}

impl<R: BufRead> FusedIterator for Records<R> {}

/// Report progress to the host this often during a long read.
const PROGRESS_BYTES: usize = 4 * 1024 * 1024;

/// Rows of one opened session, up to the length it had when it was opened.
pub(super) struct SessionLines {
    records: Records<BufReader<Take<File>>>,
    progress: Option<ScanProgressTick>,
    unreported: usize,
}

impl SessionLines {
    pub(super) fn open(path: &Path, progress: Option<&ScanProgressTick>) -> io::Result<Self> {
        let file = File::open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("Craft session is not a regular file"));
        }
        Ok(Self {
            records: Records::new(
                BufReader::new(file.take(metadata.len())),
                MAX_SCAN_FILE_BYTES,
            ),
            progress: progress.cloned(),
            unreported: 0,
        })
    }
}

impl Iterator for SessionLines {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        let ended = self.records.done;
        let record = self.records.next();
        if let Some(Ok(row)) = &record {
            self.unreported += row.len();
            if self.unreported >= PROGRESS_BYTES {
                self.unreported = 0;
                if let Some(tick) = &self.progress {
                    tick();
                }
            }
        }
        if record.is_none() && !ended && self.records.reader.get_ref().limit() != 0 {
            return Some(Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "Craft session was truncated while it was read",
            )));
        }
        record
    }
}

impl FusedIterator for SessionLines {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::{Cursor, Read};

    #[test]
    fn bounds_each_physical_record_including_line_endings() {
        let rows = Records::new(Cursor::new(b"123\n\xff\n1234"), 4)
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, [b"123".to_vec(), vec![0xff], b"1234".to_vec()]);
        for bytes in [&b"1234\n"[..], &b"123\r\n"[..]] {
            let mut rows = Records::new(Cursor::new(bytes), 4);
            assert_eq!(
                rows.next().unwrap().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(rows.next().is_none());
        }
    }

    #[test]
    fn oversized_record_stops_before_draining_an_unbounded_tail() {
        struct Endless<'a>(&'a Cell<usize>);
        impl Read for Endless<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                buffer.fill(b'x');
                self.0.set(self.0.get() + buffer.len());
                Ok(buffer.len())
            }
        }
        let read = Cell::new(0);
        let mut rows = Records::new(BufReader::with_capacity(7, Endless(&read)), 17);
        assert_eq!(
            rows.next().unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read.get(),
            21,
            "only one buffer may extend beyond the record bound"
        );
        assert!(rows.next().is_none());
        assert_eq!(read.get(), 21);
    }
}
