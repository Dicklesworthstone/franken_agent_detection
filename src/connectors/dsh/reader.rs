//! Upstream commits append batches as independent checksummed Zstandard frames.
//! Deliver records only after their enclosing frame passes decoder validation.

use std::cell::Cell;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Take};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::super::utils::MAX_SCAN_FILE_BYTES;

pub(super) struct ReadState {
    pub complete: bool,
}

// Zstandard also uses io::Error for malformed frames and bad checksums. Keep
// actual filesystem errors distinguishable without changing their original
// error kind or losing the underlying error through an anyhow context.
#[derive(Debug)]
struct SourceIoFailure;

impl fmt::Display for SourceIoFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("could not read the DeepSeek session source")
    }
}

fn source_io(error: io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(SourceIoFailure)
}

pub(super) fn is_source_failure(error: &anyhow::Error) -> bool {
    error.is::<SourceIoFailure>()
}

struct SourceReader<'a, R> {
    inner: R,
    failed: &'a Cell<bool>,
}

impl<R: Read> Read for SourceReader<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(bytes);
        // A retry after Interrupted may succeed. Do not let a recovered read
        // misclassify a later decoder-format error as a filesystem failure.
        self.failed.set(result.is_err());
        result
    }
}

fn read_error(error: io::Error, failed: &Cell<bool>) -> anyhow::Error {
    if failed.get() {
        source_io(error)
    } else {
        error.into()
    }
}

struct Lines<F> {
    visit: F,
    pending: Vec<u8>,
}

impl<F: FnMut(Value) -> Result<()>> Lines<F> {
    fn push(&mut self, bytes: &[u8]) -> Result<()> {
        let mut start = 0;
        for (i, _) in bytes.iter().enumerate().filter(|(_, b)| **b == b'\n') {
            let line = &bytes[start..i];
            if self.pending.is_empty() {
                Self::line(&mut self.visit, line)?
            } else {
                self.pending.extend_from_slice(line);
                Self::line(&mut self.visit, &self.pending)?;
                self.pending.clear();
            }
            start = i + 1;
        }
        self.pending.extend_from_slice(&bytes[start..]);
        Ok(())
    }

    fn line(visit: &mut F, bytes: &[u8]) -> Result<()> {
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        visit(serde_json::from_slice(bytes).context("malformed DeepSeek session record")?)
    }

    fn finish(mut self) -> Result<ReadState> {
        if !self.pending.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice(&self.pending) {
                Ok(row) => {
                    (self.visit)(row)?;
                }
                Err(error) if error.is_eof() => return Ok(ReadState { complete: false }),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(ReadState { complete: true })
    }
}

fn open<'a>(
    path: &Path,
    failed: &'a Cell<bool>,
) -> Result<BufReader<Take<SourceReader<'a, File>>>> {
    let file = File::open(path).map_err(source_io)?;
    let metadata = file.metadata().map_err(source_io)?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_SCAN_FILE_BYTES,
        "oversized or nonregular DeepSeek log"
    );
    Ok(BufReader::new(
        SourceReader {
            inner: file,
            failed,
        }
        .take(metadata.len()),
    ))
}

/// A migrated log can be one large frame. Discovery only proves that its
/// header belongs to the selected store. Ingestion verifies the complete frame
/// before emitting any messages or recording a resume receipt.
pub(super) fn header(path: &Path) -> Result<Value> {
    const HEADER_LIMIT: u64 = 1024 * 1024;
    let failed = Cell::new(false);
    let input = open(path, &failed)?;
    let decoded: Box<dyn BufRead + '_> = if path.extension().is_some_and(|s| s == "zstd") {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(input)
            .map_err(|error| read_error(error, &failed))?;
        decoder.window_log_max(27)?;
        Box::new(BufReader::new(decoder))
    } else {
        Box::new(input)
    };
    let mut prefix = decoded.take(HEADER_LIMIT + 1);
    let mut line = Vec::new();
    loop {
        line.clear();
        ensure!(
            prefix
                .read_until(b'\n', &mut line)
                .map_err(|error| read_error(error, &failed))?
                > 0,
            "missing DeepSeek session header"
        );
        ensure!(prefix.limit() > 0, "oversized DeepSeek session header");
        if !line.iter().all(u8::is_ascii_whitespace) {
            return serde_json::from_slice(&line).context("malformed DeepSeek session header");
        }
    }
}

pub(super) fn visit(path: &Path, visit: impl FnMut(Value) -> Result<()>) -> Result<ReadState> {
    let failed = Cell::new(false);
    let input = open(path, &failed)?;
    visit_input(
        input,
        path.extension().is_some_and(|s| s == "zstd"),
        &failed,
        visit,
    )
}

fn visit_input<R: Read>(
    mut input: BufReader<Take<SourceReader<'_, R>>>,
    compressed: bool,
    failed: &Cell<bool>,
    visit: impl FnMut(Value) -> Result<()>,
) -> Result<ReadState> {
    let mut lines = Lines {
        visit,
        pending: Vec::new(),
    };
    if compressed {
        let mut remaining = MAX_SCAN_FILE_BYTES;
        let mut batch = Vec::new();
        while !input.fill_buf().map_err(source_io)?.is_empty() {
            let mut frame = zstd::stream::read::Decoder::with_buffer(&mut input)
                .map_err(|error| read_error(error, failed))?
                .single_frame();
            // Limit the decoder window independently from the output budget.
            frame.window_log_max(27)?;
            batch.clear();
            let decoded = frame.take(remaining + 1).read_to_end(&mut batch);
            match decoded {
                Ok(_) => {}
                // A failed filesystem read can have the same error kind as
                // a torn frame. Only decoder EOF permits committed-prefix
                // recovery; actual source errors require a retry.
                Err(error) if failed.get() => return Err(source_io(error)),
                // The incomplete frame may have produced whole messages before
                // failing on its trailing checksum. Discard its entire output.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
                    // Recovery is valid only at the captured end of the file.
                    // An earlier Ok(0) from the source means it shrank, even
                    // though no underlying Read call returned an error.
                    if input.get_ref().limit() != 0 {
                        return Err(source_io(io::Error::new(
                            ErrorKind::UnexpectedEof,
                            "DeepSeek log shrank during the read",
                        )));
                    }
                    return Ok(ReadState { complete: false });
                }
                Err(error) => return Err(error.into()),
            }
            ensure!(
                batch.len() as u64 <= remaining,
                "decoded DeepSeek log exceeds scan budget"
            );
            remaining -= batch.len() as u64;
            lines.push(&batch)?;
        }
    } else {
        loop {
            let bytes = input.fill_buf().map_err(source_io)?;
            if bytes.is_empty() {
                break;
            }
            let count = bytes.len();
            lines.push(bytes)?;
            input.consume(count);
        }
    }
    if input.get_ref().limit() != 0 {
        return Err(source_io(io::Error::new(
            ErrorKind::UnexpectedEof,
            "DeepSeek log shrank during the read",
        )));
    }
    lines.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};

    struct FailsAfterPrefix {
        prefix: Cursor<Vec<u8>>,
        kind: ErrorKind,
    }

    impl Read for FailsAfterPrefix {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            if self.prefix.position() < self.prefix.get_ref().len() as u64 {
                self.prefix.read(bytes)
            } else {
                Err(io::Error::new(self.kind, "injected source read failure"))
            }
        }
    }

    fn frame(text: &str) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn underlying_read_errors_keep_their_category_through_plain_and_zstd_reads() {
        for compressed in [false, true] {
            for kind in [ErrorKind::PermissionDenied, ErrorKind::UnexpectedEof] {
                let prefix = if compressed {
                    let first = frame("{\"committed\":true}\n");
                    let last = frame("{\"uncommitted\":true}\n");
                    [first.as_slice(), &last[..last.len() - 1]].concat()
                } else {
                    b"{\"committed\":true}\n".to_vec()
                };
                let length = prefix.len() as u64 + 1;
                let failed = Cell::new(false);
                let input = BufReader::new(
                    SourceReader {
                        inner: FailsAfterPrefix {
                            prefix: Cursor::new(prefix),
                            kind,
                        },
                        failed: &failed,
                    }
                    .take(length),
                );
                let mut records = Vec::new();
                let error = visit_input(input, compressed, &failed, |row| {
                    records.push(row);
                    Ok(())
                })
                .err()
                .expect("source I/O failure must not become successful recovery");
                assert!(is_source_failure(&error));
                assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
                assert!(format!("{error:#}").contains("injected source read failure"));
                assert_eq!(records, [serde_json::json!({"committed": true})]);
            }
        }
    }

    #[test]
    fn compressed_prefix_recovery_requires_eof_at_the_captured_file_length() {
        let first = frame("{\"committed\":true}\n");
        let last = frame("{\"uncommitted\":true}\n");
        let prefix = [first.as_slice(), &last[..last.len() - 1]].concat();
        for missing_bytes in [0, 1] {
            let failed = Cell::new(false);
            let input = BufReader::new(
                SourceReader {
                    inner: Cursor::new(prefix.clone()),
                    failed: &failed,
                }
                .take(prefix.len() as u64 + missing_bytes),
            );
            let mut records = Vec::new();
            let result = visit_input(input, true, &failed, |row| {
                records.push(row);
                Ok(())
            });
            assert!(!failed.get());
            assert_eq!(records, [serde_json::json!({"committed": true})]);
            if missing_bytes == 0 {
                assert!(!result.unwrap().complete);
            } else {
                let error = result.err().expect("premature source EOF requires a retry");
                assert!(is_source_failure(&error));
                assert_eq!(
                    error.downcast_ref::<io::Error>().unwrap().kind(),
                    ErrorKind::UnexpectedEof
                );
            }
        }
    }
}
