//! Selected exports keep the existing small-file snapshot semantics. For a
//! larger account, retain at most one encoded conversation while decoding.
use super::ChatGptConnector;
use crate::connectors::utils::MAX_SCAN_FILE_BYTES;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Read, Seek};

pub(super) fn configured_limit() -> Result<u64> {
    match std::env::var("CASS_CHATGPT_EXPORT_MAX_BYTES") {
        Ok(value) if !value.trim().is_empty() => {
            let limit = value
                .trim()
                .parse::<u64>()
                .context("CASS_CHATGPT_EXPORT_MAX_BYTES must be a positive byte count")?;
            ensure!(limit > 0, "CASS_CHATGPT_EXPORT_MAX_BYTES must be positive");
            Ok(limit)
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(MAX_SCAN_FILE_BYTES),
        Err(error) => Err(error.into()),
    }
}

pub(super) enum ExportInput<R> {
    Buffered(Vec<u8>),
    Stream { source: R, size: u64 },
}

impl<R: Read> ExportInput<R> {
    pub(super) fn open(mut source: R, size: u64, limit: u64) -> Result<Self> {
        if size > limit && limit == MAX_SCAN_FILE_BYTES {
            anyhow::bail!("ChatGPT export exceeds the 100 MiB read limit");
        }
        ensure!(
            size <= limit,
            "ChatGPT export exceeds the configured {limit}-byte limit"
        );
        if size > MAX_SCAN_FILE_BYTES {
            return Ok(Self::Stream { source, size });
        }
        let mut bytes = Vec::new();
        source.by_ref().take(size + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == size,
            "ChatGPT export size changed while reading"
        );
        Ok(Self::Buffered(bytes))
    }

    pub(super) fn streamed(&self) -> bool {
        matches!(self, Self::Stream { .. })
    }

    pub(super) fn visit(
        &mut self,
        on_entry: &mut dyn FnMut(Value, usize) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::Buffered(bytes) => ChatGptConnector::visit_export_values(bytes, on_entry),
            Self::Stream { source, size } => {
                visit_array(source, *size, MAX_SCAN_FILE_BYTES, on_entry)
            }
        }
    }
}

impl<R: Seek> ExportInput<R> {
    pub(super) fn rewind(&mut self) -> io::Result<()> {
        if let Self::Stream { source, .. } = self {
            source.rewind()?;
        }
        Ok(())
    }
}

// Consume JSON whitespace in blocks so a large formatted export needs no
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
        ensure!(!buf.is_empty(), "incomplete ChatGPT export conversation");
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
            "one ChatGPT export conversation exceeds the {limit}-byte limit"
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
    let bound = size.checked_add(1).context("invalid ChatGPT export size")?;
    let mut limited = source.take(bound);
    // Handle a BOM even when the decoder returns one byte per read. Put an
    // ordinary prefix back before parsing the first token.
    let mut prefix = Vec::new();
    limited.by_ref().take(3).read_to_end(&mut prefix)?;
    let prefix = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&prefix);
    let mut input = BufReader::new(prefix.chain(&mut limited));
    ensure!(
        next_byte(&mut input)? == Some(b'['),
        "expected a ChatGPT export array"
    );
    let mut next = next_byte(&mut input)?;
    let mut bytes = Vec::new();
    let mut index = 0usize;
    if next != Some(b']') {
        loop {
            ensure!(
                next == Some(b'{'),
                "expected conversation object at index {index}"
            );
            let value = object(&mut input, entry_limit, &mut bytes)
                .with_context(|| format!("read ChatGPT export conversation {index}"))?;
            on_entry(value, index)?;
            index += 1;
            match next_byte(&mut input)? {
                Some(b']') => break,
                Some(b',') => next = next_byte(&mut input)?,
                _ => anyhow::bail!("expected comma or closing bracket after conversation"),
            }
        }
    }
    ensure!(
        next_byte(&mut input)?.is_none(),
        "trailing data after ChatGPT export array"
    );
    ensure!(
        limited.limit() == 1,
        "ChatGPT export does not match its declared size"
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
}
