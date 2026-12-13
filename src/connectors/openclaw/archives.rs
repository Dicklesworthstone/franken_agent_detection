//! Native transcript names and bounded archive reads.
//!
//! Producer contract (including generation suffixes and runtime-only files):
//! https://github.com/openclaw/openclaw/blob/ec37fc66b11eb589d4844adb670c5ec58aec3989/src/config/sessions/transcript-file-names.ts
//! https://github.com/openclaw/openclaw/blob/ec37fc66b11eb589d4844adb670c5ec58aec3989/src/config/sessions/session-accessor.sqlite-archive-artifact.ts
//! https://github.com/openclaw/openclaw/blob/ec37fc66b11eb589d4844adb670c5ec58aec3989/src/config/sessions/archive-compression.ts

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};

use super::super::scan::ScanProgressTick;
use super::super::source_read::BudgetReader;
use super::super::utils::{dedupe_path_key, file_modified_since};

// Match the producer's streaming archive reader. This bounds decoded work;
// individual JSONL records keep the independent 100 MiB line limit.
const MAX_DECODED_ARCHIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Archive<'a> {
    pub(super) reason: &'static str,
    pub(super) timestamp: &'a str,
    pub(super) archived_at_ms: i64,
    pub(super) generation: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TranscriptName<'a> {
    pub(super) session_id: &'a str,
    /// Active IDs retain their old stem; archives keep the entire generation.
    /// Compression is only an encoding and never changes this identity.
    pub(super) identity: &'a str,
    pub(super) archive: Option<Archive<'a>>,
    pub(super) compressed: bool,
}

impl<'a> TranscriptName<'a> {
    pub(super) fn for_path(path: &'a Path) -> Option<Self> {
        Self::parse(path.file_name()?.to_str()?)
    }

    fn parse(name: &'a str) -> Option<Self> {
        if let Some(session_id) = name.strip_suffix(".jsonl") {
            return primary_stem(session_id).then_some(Self {
                session_id,
                identity: session_id,
                archive: None,
                compressed: false,
            });
        }
        let normalized = name.strip_suffix(".zst").unwrap_or(name);
        for reason in ["reset", "deleted"] {
            let marker = if reason == "reset" {
                ".jsonl.reset."
            } else {
                ".jsonl.deleted."
            };
            let Some((session_id, suffix)) = normalized.rsplit_once(marker) else {
                continue;
            };
            if !primary_stem(session_id) {
                return None;
            }
            let (timestamp, generation) = parse_archive_suffix(suffix)?;
            let archived_at_ms =
                chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%dT%H-%M-%S%.fZ")
                    .ok()?
                    .and_utc()
                    .timestamp_millis();
            return Some(Self {
                session_id,
                identity: normalized,
                archive: Some(Archive {
                    reason,
                    timestamp,
                    archived_at_ms,
                    generation,
                }),
                compressed: normalized.len() != name.len(),
            });
        }
        None
    }

    pub(super) const fn supported(self) -> bool {
        !self.compressed || cfg!(feature = "openclaw-zstd")
    }

    pub(super) fn modified_since(self, path: &Path, since_ts: Option<i64>) -> bool {
        // Renaming a completed transcript does not update its mtime. The
        // producer's strict UTC archive timestamp is independent change evidence.
        file_modified_since(path, since_ts)
            || since_ts.is_some_and(|since| {
                self.archive
                    .is_some_and(|archive| archive.archived_at_ms >= since.saturating_sub(1_000))
            })
    }

    pub(super) fn dedupe_key(self, path: &Path) -> PathBuf {
        if self.archive.is_some() {
            let parent = path.parent().unwrap_or_else(|| Path::new(""));
            // The parent exists for admitted files, including symlink aliases;
            // the uncompressed representation need not exist.
            fs::canonicalize(parent)
                .unwrap_or_else(|_| parent.to_path_buf())
                .join(self.identity)
        } else {
            dedupe_path_key(path)
        }
    }
}

fn parse_archive_suffix(suffix: &str) -> Option<(&str, Option<&str>)> {
    let end = suffix.find('Z')? + 1;
    let timestamp = &suffix[..end];
    if !matches!(timestamp.len(), 20 | 24)
        || !timestamp
            .bytes()
            .enumerate()
            .all(|(index, byte)| match index {
                4 | 7 | 13 | 16 => byte == b'-',
                10 => byte == b'T',
                19 if timestamp.len() == 24 => byte == b'.',
                last if last == timestamp.len() - 1 => byte == b'Z',
                _ => byte.is_ascii_digit(),
            })
    {
        return None;
    }
    let generation = match &suffix[end..] {
        "" => None,
        remaining => {
            let generation = remaining.strip_prefix('.')?;
            if generation.len() != 32
                || !generation
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return None;
            }
            Some(generation)
        }
    };
    Some((timestamp, generation))
}

fn primary_stem(stem: &str) -> bool {
    if stem.is_empty() || stem.ends_with(".trajectory") {
        return false;
    }
    // Checkpoint transcripts replay a prefix of another session. Importing
    // them as independent history duplicates messages and API usage.
    let lower = stem.to_ascii_lowercase();
    if let Some((_, uuid)) = lower.rsplit_once(".checkpoint.") {
        let bytes = uuid.as_bytes();
        if bytes.len() == 36
            && bytes.iter().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    *byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
            && matches!(bytes[14], b'1'..=b'5')
            && matches!(bytes[19], b'8' | b'9' | b'a' | b'A' | b'b' | b'B')
        {
            return false;
        }
    }
    true
}

pub(super) fn open(
    path: &Path,
    name: TranscriptName<'_>,
    progress_tick: Option<&ScanProgressTick>,
) -> io::Result<Box<dyn BufRead>> {
    open_archive(path, name.compressed, MAX_DECODED_ARCHIVE_BYTES, progress_tick)
}

fn open_archive(
    path: &Path,
    compressed: bool,
    decoded_byte_limit: u64,
    progress_tick: Option<&ScanProgressTick>,
) -> io::Result<Box<dyn BufRead>> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "OpenClaw transcript is not a regular file",
        ));
    }
    // Plain histories and encoded archives can exceed the old aggregate
    // 100 MiB cutoff. Bound every handle to its opened length, plus an EOF
    // probe, so a growing source cannot keep the scanner reading forever.
    // The caller's SourceSnapshot also fences shrinkage and replacement.
    let source = BudgetReader::new(file, metadata.len());
    if compressed {
        #[cfg(feature = "openclaw-zstd")]
        {
            let mut decoder = zstd::stream::read::Decoder::new(source)?;
            // Do not trust a crafted frame's requested allocation. Ordinary
            // level-3 producer archives fit well within this 128 MiB window.
            decoder.window_log_max(27)?;
            // Count progress on decoded bytes: a highly compressed archive
            // can take a long time to replay despite a small physical file.
            return Ok(Box::new(BufReader::new(
                BudgetReader::new(decoder, decoded_byte_limit).with_progress_tick(progress_tick),
            )));
        }
        #[cfg(not(feature = "openclaw-zstd"))]
        {
            let _ = decoded_byte_limit;
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "compressed OpenClaw archives require the openclaw-zstd feature",
            ));
        }
    }
    Ok(Box::new(BufReader::new(
        source.with_progress_tick(progress_tick),
    )))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[test]
    fn archive_names_admit_only_native_generations() {
        for suffix in [
            "2026-08-01T12-30-45Z",
            "2026-08-01T12-30-45.123Z",
            "2026-08-01T12-30-45.123Z.0123456789abcdef0123456789abcdef",
        ] {
            for reason in ["reset", "deleted"] {
                let plain = format!("history.jsonl.{reason}.{suffix}");
                let compressed = format!("{plain}.zst");
                for name in [&plain, &compressed] {
                    let parsed = TranscriptName::parse(name).unwrap();
                    assert_eq!(parsed.identity, plain);
                    assert_eq!(parsed.session_id, "history");
                    assert_eq!(parsed.archive.unwrap().reason, reason);
                    assert_eq!(parsed.compressed, name == &compressed);
                }
            }
        }
        for name in [
            "history.jsonl.bak.2026-08-01T12-30-45.123Z",
            "history.jsonl.reset.2026-08-01T12-30-45.123Z.tmp",
            "history.jsonl.reset.2026-99-01T12-30-45.123Z",
            "history.jsonl.reset.2026-08-01T12:30:45.123Z",
            "history.jsonl.reset.2026-08-01T12-30-45.12Z",
            "history.jsonl.reset.2026-08-01T12-30-45.123Z.badgeneration",
            "history.jsonl.zst",
            "history.trajectory.jsonl",
            "history.checkpoint.81da155f-cc4c-58b3-aadf-770858d5e55c.jsonl",
            "history.trajectory.jsonl.deleted.2026-08-01T12-30-45.123Z.zst",
            "history.checkpoint.81da155f-cc4c-58b3-aadf-770858d5e55c.jsonl.reset.2026-08-01T12-30-45.123Z",
        ] {
            assert!(TranscriptName::parse(name).is_none(), "{name}");
        }
    }

    #[test]
    fn plain_archives_use_the_opened_length_without_a_decoded_limit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("archive");
        fs::write(&path, b"complete archive").unwrap();
        let mut bytes = Vec::new();
        open_archive(&path, false, 1, None)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"complete archive");
    }

    #[test]
    fn archive_reader_rejects_input_growth_after_opening() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("archive");
        fs::write(&path, b"original").unwrap();
        let mut reader = open_archive(&path, false, 1, None).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"appended")
            .unwrap();
        let mut bytes = Vec::new();
        let error = reader.read_to_end(&mut bytes).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(bytes, b"original");
    }

    #[cfg(feature = "openclaw-zstd")]
    #[test]
    fn compressed_archive_decoded_budget_is_independent_of_encoded_size() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("archive.zst");
        let compressed = zstd::stream::encode_all(&b"x"[..], 3).unwrap();
        assert!(compressed.len() > 1);
        fs::write(&path, compressed).unwrap();
        let mut bytes = Vec::new();
        open_archive(&path, true, 1, None)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"x");
    }

    #[cfg(feature = "openclaw-zstd")]
    #[test]
    fn compressed_archive_reads_all_frames_with_one_decoded_budget() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("archive.zst");
        let mut compressed = zstd::stream::encode_all(&b"first\n"[..], 3).unwrap();
        compressed.extend(zstd::stream::encode_all(&b"second\n"[..], 3).unwrap());
        fs::write(&path, compressed).unwrap();
        let mut bytes = Vec::new();
        open_archive(&path, true, 13, None)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"first\nsecond\n");
        let error = open_archive(&path, true, 12, None)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(feature = "openclaw-zstd")]
    #[test]
    fn compressed_archive_limits_decoded_bytes_and_rejects_truncated_frames() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("archive.zst");
        let bytes = vec![b'x'; 1024];
        let compressed = zstd::stream::encode_all(bytes.as_slice(), 3).unwrap();
        fs::write(&path, &compressed).unwrap();
        let error = open_archive(&path, true, 128, None)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        fs::write(&path, &compressed[..compressed.len() - 1]).unwrap();
        assert!(
            open_archive(&path, true, 2048, None)
                .unwrap()
                .read_to_end(&mut Vec::new())
                .is_err()
        );
    }
}
