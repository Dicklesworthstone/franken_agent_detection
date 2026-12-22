//! Physical-record bounds for Craft's otherwise unbounded JSONL histories.
//!
//! Keep raw bytes so malformed UTF-8 still counts as a skipped Craft row. A
//! later valid row can recover the history, but cannot authorize its receipt.

use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::iter::FusedIterator;
use std::path::{Path, PathBuf};

use super::super::source_read::{BudgetReader, SourceRevision, changed_source_as};
use super::super::{ScanProgressTick, utils::MAX_SCAN_FILE_BYTES};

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

pub(super) struct SessionLines {
    records: Records<BufReader<BudgetReader<File>>>,
    opened: File,
    path: PathBuf,
    length: u64,
    revision: SourceRevision,
}

impl SessionLines {
    pub(super) fn open(path: &Path, progress: Option<&ScanProgressTick>) -> io::Result<Self> {
        let opened = File::open(path)?;
        let metadata = opened.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("Craft session is not a regular file"));
        }
        let length = metadata.len();
        let revision = SourceRevision::from_metadata(&metadata)?;
        let reader = BudgetReader::new(opened.try_clone()?, length).with_progress_tick(progress);
        let lines = Self {
            records: Records::new(BufReader::new(reader), MAX_SCAN_FILE_BYTES),
            opened,
            path: path.to_owned(),
            length,
            revision,
        };
        lines.check()?;
        Ok(lines)
    }

    /// Check both the opened object and the selected path. The outer source
    /// snapshot additionally retains the revision from before admission.
    pub(super) fn check(&self) -> io::Result<()> {
        for metadata in [self.opened.metadata()?, fs::metadata(&self.path)?] {
            if !metadata.is_file()
                || metadata.len() != self.length
                || SourceRevision::from_metadata(&metadata)? != self.revision
            {
                return Err(changed_source_as(
                    io::ErrorKind::Other,
                    "Craft session source changed during scanning; retry required",
                ));
            }
        }
        Ok(())
    }
}

impl Iterator for SessionLines {
    type Item = io::Result<Vec<u8>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.records.next()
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
