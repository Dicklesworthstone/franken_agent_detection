//! Inventory launch boundaries without retaining the entire Markdown archive.
//!
//! A balanced fence can contain a launch example, whereas an abandoned fence
//! can precede a real restart. The first pass resolves these boundaries and
//! validates UTF-8. The second reads one bounded launch before delivery.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Result, ensure};
use chrono::NaiveDateTime;

use super::super::scan::ScanProgressTick;
use super::super::source_read::{BudgetReader, SourceRevision, changed_source};
use super::super::utils::MAX_SCAN_FILE_BYTES;

#[derive(Clone, Copy)]
pub(super) struct HistoryRange {
    start: u64,
    end: u64,
    pub(super) started: Option<NaiveDateTime>,
}

pub(super) struct HistoryReader {
    file: File,
    path: PathBuf,
    length: u64,
    revision: SourceRevision,
    pub(super) modified_at_ms: i64,
    pub(super) runs: Vec<HistoryRange>,
}

impl HistoryReader {
    pub(super) fn open(path: &Path, progress: Option<&ScanProgressTick>) -> Result<Option<Self>> {
        let mut options = File::options();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "Aider history is not a regular file");
        let length = metadata.len();
        let revision = SourceRevision::from_metadata(&metadata)?;
        let modified_at_ms = i64::try_from(
            metadata
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(i64::MAX);
        let mut history = Self {
            file,
            path: path.to_owned(),
            length,
            revision,
            modified_at_ms,
            runs: Vec::new(),
        };
        history.check()?;
        let reader =
            BufReader::new(BudgetReader::new(&history.file, length).with_progress_tick(progress));
        let runs = inventory(reader, MAX_SCAN_FILE_BYTES)?;
        history.check()?;
        let Some(runs) = runs else {
            tracing::warn!(path = %path.display(), "aider: invalid UTF-8 or an oversized launch; skipping history");
            return Ok(None);
        };
        history.runs = runs;
        Ok(Some(history))
    }

    pub(super) fn check(&self) -> Result<()> {
        for metadata in [self.file.metadata()?, fs::metadata(&self.path)?] {
            if !metadata.is_file()
                || metadata.len() != self.length
                || SourceRevision::from_metadata(&metadata)? != self.revision
            {
                return Err(changed_source(
                    "Aider history changed during scanning; retry required",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn read_run(
        &mut self,
        run: HistoryRange,
        progress: Option<&ScanProgressTick>,
    ) -> Result<String> {
        self.check()?;
        self.file.seek(SeekFrom::Start(run.start))?;
        let length = run.end - run.start;
        let reader = Read::by_ref(&mut self.file).take(length);
        let mut bytes = Vec::new();
        BudgetReader::new(reader, length)
            .with_progress_tick(progress)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == length,
            "Aider history ended before its selected launch"
        );
        self.check()?;
        Ok(String::from_utf8(bytes)?)
    }
}

fn inventory(mut reader: impl BufRead, limit: u64) -> Result<Option<Vec<HistoryRange>>> {
    let mut starts = Vec::new();
    let mut fence = None;
    let mut before_fence = 0;
    let mut offset = 0_u64;
    let mut first_nonblank = None;
    let mut bom = 0_u64;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = Read::by_ref(&mut reader)
            .take(limit.saturating_add(1))
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            break;
        }
        if read as u64 > limit {
            return Ok(None);
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            return Ok(None);
        };
        let line = if offset == 0 {
            let trimmed = line.trim_start_matches('\u{feff}');
            bom = (line.len() - trimmed.len()) as u64;
            trimmed
        } else {
            line
        };
        let start = offset.max(bom);
        if first_nonblank.is_none() && !line.trim().is_empty() {
            first_nonblank = Some(start);
        }
        let body = line.trim_end_matches(['\r', '\n']);
        let was_fenced = fence.is_some();
        super::fenced_line(body, &mut fence);
        if !was_fenced && fence.is_some() {
            before_fence = starts.len();
        } else if was_fenced && fence.is_none() {
            starts.truncate(before_fence);
        } else if let Some(date) = body.strip_prefix("# aider chat started at ")
            && date.len() == 19
            && let Ok(started) = NaiveDateTime::parse_from_str(date, "%Y-%m-%d %H:%M:%S")
        {
            starts.push((start, Some(started)));
        }
        offset += read as u64;
    }
    if starts
        .first()
        .is_none_or(|(start, _)| first_nonblank.is_some_and(|first| first < *start))
    {
        starts.insert(0, (bom, None));
    }
    let mut runs = Vec::with_capacity(starts.len());
    let mut starts = starts.into_iter().peekable();
    while let Some((start, started)) = starts.next() {
        let end = starts.peek().map_or(offset, |(next, _)| *next);
        // Preserve the established launch bound while admitting an archive
        // whose aggregate size is larger than any individual invocation.
        if end - start > limit {
            return Ok(None);
        }
        runs.push(HistoryRange {
            start,
            end,
            started,
        });
    }
    Ok(Some(runs))
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor};

    use super::*;

    #[test]
    fn ranges_match_existing_launch_and_fence_semantics() {
        let header = "# aider chat started at 2026-01-09 12:30:00\n";
        let example = format!("{header}#### prompt\n```markdown\n{header}```\nreply\n");
        for text in [
            String::new(),
            "\u{feff} \r\n".into(),
            format!("\u{feff}\r\n{example}{header}#### next\n"),
            format!("earlier\n{header}prompt\n```\n{header}after abandoned fence"),
            format!("\u{feff}{header}> Model: gpt-4o\n#### prompt\nanswer\n"),
        ] {
            let ranges = inventory(Cursor::new(text.as_bytes()), 4096)
                .unwrap()
                .unwrap();
            let expected: Vec<_> =
                super::super::history_runs(text.trim_start_matches('\u{feff}')).collect();
            assert_eq!(ranges.len(), expected.len());
            for (range, run) in ranges.iter().zip(expected) {
                assert_eq!(&text[range.start as usize..range.end as usize], run.content);
                assert_eq!(range.started, run.started);
            }
        }
    }

    #[test]
    fn cap_applies_to_each_launch_and_does_not_certify_bad_later_input() {
        let launch = "# aider chat started at 2026-01-09 12:30:00\n#### prompt\nanswer\n";
        let limit = launch.len() as u64;
        assert_eq!(
            inventory(Cursor::new(launch.repeat(8)), limit)
                .unwrap()
                .unwrap()
                .len(),
            8
        );
        assert!(
            inventory(Cursor::new(format!("{launch} ")), limit)
                .unwrap()
                .is_none()
        );
        assert!(
            inventory(Cursor::new([launch.as_bytes(), b"\xff\n"].concat()), limit)
                .unwrap()
                .is_none()
        );
        let mut oversized = Cursor::new(vec![b'x'; 4096]);
        assert!(inventory(&mut oversized, 64).unwrap().is_none());
        assert_eq!(oversized.position(), 65);
    }

    #[test]
    fn inventory_propagates_underlying_read_errors_after_a_launch() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::InvalidData, "failed input"))
            }
        }
        let reader =
            Cursor::new(b"# aider chat started at 2026-01-09 12:30:00\n#### hello\n").chain(Broken);
        let error = inventory(BufReader::new(reader), 4096).err().unwrap();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
