//! Upstream commits append batches as independent checksummed Zstandard frames.
//! Deliver records only after their enclosing frame passes decoder validation.

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Take};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::super::utils::MAX_SCAN_FILE_BYTES;

pub(super) struct ReadState {
    pub complete: bool,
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

fn open(path: &Path) -> Result<BufReader<Take<File>>> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_SCAN_FILE_BYTES,
        "oversized or nonregular DeepSeek log"
    );
    Ok(BufReader::new(file.take(metadata.len())))
}

/// A migrated log can be one large frame. Discovery only proves that its
/// header belongs to the selected store. Ingestion verifies the complete frame
/// before emitting any messages or recording a resume receipt.
pub(super) fn header(path: &Path) -> Result<Value> {
    const HEADER_LIMIT: u64 = 1024 * 1024;
    let input = open(path)?;
    let decoded: Box<dyn BufRead> = if path.extension().is_some_and(|s| s == "zstd") {
        let mut decoder = zstd::stream::read::Decoder::with_buffer(input)?;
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
            prefix.read_until(b'\n', &mut line)? > 0,
            "missing DeepSeek session header"
        );
        ensure!(prefix.limit() > 0, "oversized DeepSeek session header");
        if !line.iter().all(u8::is_ascii_whitespace) {
            return serde_json::from_slice(&line).context("malformed DeepSeek session header");
        }
    }
}

pub(super) fn visit(path: &Path, visit: impl FnMut(Value) -> Result<()>) -> Result<ReadState> {
    let mut input = open(path)?;
    let mut lines = Lines {
        visit,
        pending: Vec::new(),
    };
    if path.extension().is_some_and(|s| s == "zstd") {
        let mut remaining = MAX_SCAN_FILE_BYTES;
        let mut batch = Vec::new();
        while !input.fill_buf()?.is_empty() {
            let mut frame = zstd::stream::read::Decoder::with_buffer(&mut input)?.single_frame();
            // Limit the decoder window independently from the output budget.
            frame.window_log_max(27)?;
            batch.clear();
            match frame.take(remaining + 1).read_to_end(&mut batch) {
                Ok(_) => {}
                // The incomplete frame may have produced whole messages before
                // failing on its trailing checksum. Discard its entire output.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => {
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
            let bytes = input.fill_buf()?;
            if bytes.is_empty() {
                break;
            }
            let count = bytes.len();
            lines.push(bytes)?;
            input.consume(count);
        }
    }
    ensure!(
        input.get_ref().limit() == 0,
        "DeepSeek log shrank during the read"
    );
    lines.finish()
}
