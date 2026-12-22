//! Stream native chat arrays without an aggregate history-size cutoff.
//! Each message retains the 100 MiB record limit. The opened file length
//! bounds the entire read, and the caller validates all admitted inputs.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use crate::connectors::scan::ScanProgressTick;
use crate::connectors::source_read::{BudgetReader, SourceRevision, changed_source};
use crate::connectors::utils::MAX_SCAN_FILE_BYTES;

pub(super) fn visit(
    path: &Path,
    progress_tick: Option<&ScanProgressTick>,
    on_record: &mut dyn FnMut(Value, usize) -> Result<()>,
) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let before = file.metadata()?;
    ensure!(
        before.is_file(),
        "shared CLI transcript is not a regular file"
    );
    let revision = SourceRevision::from_metadata(&before)?;
    visit_array(
        &mut BudgetReader::new(&mut file, before.len()).with_progress_tick(progress_tick),
        before.len(),
        MAX_SCAN_FILE_BYTES,
        on_record,
    )
    .with_context(|| format!("read Codebuff / Freebuff transcript {}", path.display()))?;
    let after = file.metadata()?;
    if before.len() != after.len() || revision != SourceRevision::from_metadata(&after)? {
        return Err(changed_source(
            "Codebuff / Freebuff transcript changed while reading; retry required",
        ));
    }
    Ok(())
}

// Consume JSON whitespace in blocks so a large formatted chat needs no
// byte-at-a-time file reads. Return the first non-whitespace byte consumed.
fn next_byte(input: &mut impl BufRead) -> io::Result<Option<u8>> {
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        if let Some(index) = buf
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            let found = buf[index];
            input.consume(index + 1);
            return Ok(Some(found));
        }
        let consumed = buf.len();
        input.consume(consumed);
    }
}

// The opening brace is already consumed. Locate its matching brace without
// interpreting quoted content. serde_json validates the entire framed value.
fn object(input: &mut impl BufRead, limit: u64, bytes: &mut Vec<u8>) -> Result<Value> {
    bytes.clear();
    bytes.push(b'{');
    let mut depth = 1usize;
    let mut quoted = false;
    let mut escaped = false;
    while depth != 0 {
        let buf = input.fill_buf()?;
        ensure!(!buf.is_empty(), "incomplete Codebuff / Freebuff message");
        let mut len = 0;
        for &byte in buf {
            len += 1;
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        ensure!(
            bytes.len() as u64 + len as u64 <= limit,
            "one Codebuff / Freebuff message exceeds the {limit}-byte limit"
        );
        bytes.extend_from_slice(&buf[..len]);
        input.consume(len);
    }
    Ok(serde_json::from_slice(bytes)?)
}

fn visit_array(
    source: &mut impl Read,
    size: u64,
    entry_limit: u64,
    on_entry: &mut dyn FnMut(Value, usize) -> Result<()>,
) -> Result<()> {
    let bound = size
        .checked_add(1)
        .context("invalid Codebuff / Freebuff transcript size")?;
    let mut limited = source.take(bound);
    // Handle a BOM even when the decoder returns one byte per read. Put an
    // ordinary prefix back before parsing the first token.
    let mut prefix = Vec::new();
    limited.by_ref().take(3).read_to_end(&mut prefix)?;
    let prefix = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&prefix);
    let mut input = BufReader::new(prefix.chain(&mut limited));
    ensure!(
        next_byte(&mut input)? == Some(b'['),
        "expected a Codebuff / Freebuff transcript array"
    );
    let mut next = next_byte(&mut input)?;
    let mut bytes = Vec::new();
    let mut index = 0usize;
    if next != Some(b']') {
        loop {
            ensure!(
                next == Some(b'{'),
                "expected message object at index {index}"
            );
            let value = object(&mut input, entry_limit, &mut bytes)
                .with_context(|| format!("read Codebuff / Freebuff message {index}"))?;
            on_entry(value, index)?;
            index += 1;
            match next_byte(&mut input)? {
                Some(b']') => break,
                Some(b',') => next = next_byte(&mut input)?,
                _ => anyhow::bail!("expected comma or closing bracket after message"),
            }
        }
    }
    ensure!(
        next_byte(&mut input)?.is_none(),
        "trailing data after Codebuff / Freebuff transcript array"
    );
    ensure!(
        limited.limit() == 1,
        "Codebuff / Freebuff transcript does not match its declared size"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framed_entries_preserve_escaped_delimiters_and_utf8_across_short_reads() {
        struct Short<'a>(&'a [u8]);
        impl Read for Short<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                let len = out.len().min(1);
                self.0.read(&mut out[..len])
            }
        }
        let entries =
            serde_json::json!([{"messages":[{"content":"}, { \\\"π\\\\}"}]}, {"mapping":{}}]);
        let mut bytes = b"\xef\xbb\xbf".to_vec();
        bytes.extend(serde_json::to_vec(&entries).unwrap());
        let mut rows = Vec::new();
        visit_array(&mut Short(&bytes), bytes.len() as u64, 100, &mut |v, i| {
            assert_eq!(i, rows.len());
            rows.push(v);
            Ok(())
        })
        .unwrap();
        assert_eq!(rows, *entries.as_array().unwrap());
    }

    #[test]
    fn rejects_truncation_trailing_data_invalid_objects_and_oversized_entries() {
        for invalid in ["[{},]", "[{]", "[{}]x", "[{} {}]", "[1]", "[{x:0}]"] {
            let mut src = invalid.as_bytes();
            assert!(visit_array(&mut src, invalid.len() as u64, 100, &mut |_, _| Ok(())).is_err());
        }
        let bytes = br#"[{"messages":[]}]"#;
        for (size, limit) in [(bytes.len() as u64, 5), (bytes.len() as u64 + 1, 100)] {
            assert!(visit_array(&mut &bytes[..], size, limit, &mut |_, _| Ok(())).is_err());
        }
    }

    #[test]
    fn record_limit_is_independent_of_total_array_size() {
        let bytes = br#"[{"value":1},{"value":2},{"value":3}]"#;
        let mut count = 0;
        visit_array(&mut &bytes[..], bytes.len() as u64, 11, &mut |_, _| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 3);
        let mut count = 0;
        let error = visit_array(&mut &bytes[..], bytes.len() as u64, 10, &mut |_, _| {
            count += 1;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(count, 0);
        assert!(format!("{error:#}").contains("10-byte limit"));
    }

    #[test]
    fn consumer_error_stops_before_a_later_invalid_record() {
        let bytes = b"[{},invalid]";
        let error = visit_array(&mut &bytes[..], bytes.len() as u64, 100, &mut |_, _| {
            anyhow::bail!("stop this import")
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "stop this import");
    }
}
