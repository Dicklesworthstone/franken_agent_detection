//! Bounded reads and retryable failures for file-backed session snapshots.

use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};

use super::{DiscoveredSourceFile, DiscoveredSourceRole, ScanRoot, SourceGroup};

/// Keep the full filesystem observation privately; the public resume identity
/// intentionally retains its existing millisecond precision and API shape.
pub(super) struct SourceSnapshot {
    metadata: Metadata,
}

impl SourceSnapshot {
    pub(super) fn capture(source: &DiscoveredSourceFile) -> Result<Self> {
        let metadata = fs::metadata(&source.source_path)?;
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok());
        if !metadata.is_file()
            || source.size_bytes != Some(metadata.len())
            || source.modified_at_ms != modified
        {
            return Err(changed_source());
        }
        Ok(Self { metadata })
    }

    pub(super) fn check(&self, path: &Path) -> Result<()> {
        let current = fs::metadata(path)?;
        if !current.is_file()
            || self.metadata.len() != current.len()
            || self.metadata.modified()? != current.modified()?
            || !same_identity(&self.metadata, &current)
        {
            return Err(changed_source());
        }
        Ok(())
    }
}

/// Persist the same high-resolution identity used for in-flight checks.
/// Size and the display timestamp already live in the discovered file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct SourceRevision {
    modified: std::time::SystemTime,
    #[cfg(unix)]
    unix_identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl SourceRevision {
    pub(super) fn from_metadata(metadata: &Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        Ok(Self {
            modified: metadata.modified()?,
            #[cfg(unix)]
            unix_identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(not(unix))]
            created: metadata.created().ok(),
        })
    }

    /// Match capability-relative metadata against the same native observation
    /// used by opened standard-library file handles.
    pub(super) fn from_cap_metadata(metadata: &cap_std::fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use cap_std::fs::MetadataExt;

        Ok(Self {
            modified: metadata.modified()?.into_std(),
            #[cfg(unix)]
            unix_identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
            #[cfg(not(unix))]
            created: metadata
                .created()
                .ok()
                .map(cap_std::time::SystemTime::into_std),
        })
    }
}

/// Validate the same file identities before parsing and after delivery.
/// Connectors additionally check the membership of their selected set.
pub(super) struct GroupSnapshot {
    pub(super) group: SourceGroup,
    snapshots: Vec<SourceSnapshot>,
}

impl GroupSnapshot {
    pub(super) fn capture(files: Vec<DiscoveredSourceFile>) -> Result<Self> {
        let mut snapshots = Vec::with_capacity(files.len());
        let mut revisions = Vec::with_capacity(files.len());
        for file in &files {
            let snapshot = SourceSnapshot::capture(file)
                .with_context(|| format!("snapshot source {}", file.source_path.display()))?;
            revisions.push(SourceRevision::from_metadata(&snapshot.metadata)?);
            snapshots.push(snapshot);
        }
        Ok(Self {
            group: SourceGroup { files, revisions },
            snapshots,
        })
    }

    pub(super) fn transcript(
        provider: &str,
        root: &ScanRoot,
        path: &Path,
        metadata: Option<&Path>,
    ) -> Result<Self> {
        let mut files = vec![
            DiscoveredSourceFile::new(
                provider,
                root,
                path.to_owned(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata(),
        ];
        if let Some(path) = metadata {
            files.push(
                DiscoveredSourceFile::new(
                    provider,
                    root,
                    path.to_owned(),
                    DiscoveredSourceRole::MetadataSidecar,
                    false,
                )
                .with_fs_metadata(),
            );
        }
        Self::capture(files)
    }

    pub(super) fn check(&self) -> Result<()> {
        for (file, snapshot) in self.group.files.iter().zip(&self.snapshots) {
            snapshot
                .check(&file.source_path)
                .with_context(|| format!("check source {}", file.source_path.display()))?;
        }
        Ok(())
    }

    pub(super) fn check_with_missing(&self, missing: Option<&Path>) -> Result<()> {
        self.check()?;
        if let Some(path) = missing {
            match fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    return Err(changed_source().context(format!(
                        "metadata appeared during scanning: {}",
                        path.display()
                    )));
                }
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(error)
                        .with_context(|| format!("check metadata {}", path.display()));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn changed_source() -> anyhow::Error {
    io::Error::other("session source changed during scanning; retry required").into()
}

#[cfg(unix)]
fn same_identity(before: &Metadata, after: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.ctime() == after.ctime()
        && before.ctime_nsec() == after.ctime_nsec()
}

#[cfg(not(unix))]
fn same_identity(before: &Metadata, after: &Metadata) -> bool {
    before.created().ok() == after.created().ok()
}

/// A byte budget that also checks EOF. `Read::take(limit)` alone would turn
/// an over-budget snapshot into a successful truncated read at exactly limit.
pub(super) struct BudgetReader<R> {
    inner: R,
    remaining: u64,
    progress_tick: Option<super::scan::ScanProgressTick>,
    bytes_since_tick: usize,
}

impl<R: Read> BudgetReader<R> {
    pub(super) const fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
            progress_tick: None,
            bytes_since_tick: 0,
        }
    }

    /// Report progress during long reads, including a single large record or
    /// malformed bytes that a tolerant JSONL decoder will later skip.
    pub(super) fn with_progress_tick(
        mut self,
        tick: Option<&super::scan::ScanProgressTick>,
    ) -> Self {
        self.progress_tick = tick.cloned();
        self
    }
}

impl<R: Read> Read for BudgetReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0_u8; 1];
            if self.inner.read(&mut probe)? == 0 {
                return Ok(0);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "session source exceeds the byte read limit",
            ));
        }
        let len = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..len])?;
        self.remaining -= read as u64;
        self.bytes_since_tick = self.bytes_since_tick.saturating_add(read);
        if self.bytes_since_tick >= 4 * 1024 * 1024 {
            if let Some(tick) = &self.progress_tick {
                tick();
            }
            self.bytes_since_tick = 0;
        }
        Ok(read)
    }
}

/// Deliver healthy siblings, then retain the first underlying failure and the
/// count. Consumer callback errors bypass this accumulator and stop at once.
#[derive(Default)]
pub(super) struct SourceFailures {
    count: usize,
    first: Option<anyhow::Error>,
}

impl SourceFailures {
    pub(super) fn record(&mut self, path: &Path, error: anyhow::Error) {
        tracing::warn!(path = %path.display(), %error, "session source needs retry");
        self.count += 1;
        if self.first.is_none() {
            self.first = Some(error.context(format!("session source {}", path.display())));
        }
    }

    pub(super) fn finish(self, provider: &str) -> Result<()> {
        self.first.map_or(Ok(()), |error| {
            Err(error).with_context(|| {
                format!(
                    "{provider}: {} source(s) could not be read completely",
                    self.count
                )
            })
        })
    }
}

/// JSON deserialization wraps reader failures; retain their I/O category so
/// callers can distinguish a retry from the connector's tolerant format skip.
pub(super) fn json_read_error(error: serde_json::Error) -> anyhow::Error {
    match error.io_error_kind() {
        Some(kind) => io::Error::new(kind, error).into(),
        None => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_reads_report_progress_without_losing_the_eof_budget() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        let tick: super::super::scan::ScanProgressTick = Arc::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        });
        let limit = 8 * 1024 * 1024;
        let mut reader = BudgetReader::new(io::repeat(0), limit).with_progress_tick(Some(&tick));
        let mut block = vec![0; 1024 * 1024];
        for _ in 0..8 {
            reader.read_exact(&mut block).unwrap();
        }
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert_eq!(
            reader.read(&mut block[..1]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(count.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn budget_accepts_exact_limit_and_probes_only_one_extra_byte() {
        for limit in [0_u64, 1, 7] {
            let bytes = vec![b'x'; usize::try_from(limit).unwrap()];
            let mut accepted = BudgetReader::new(bytes.as_slice(), limit);
            let mut output = Vec::new();
            accepted.read_to_end(&mut output).unwrap();
            assert_eq!(output, bytes);
            let oversized = vec![b'x'; bytes.len() + 20];
            let mut rejected = BudgetReader::new(io::Cursor::new(oversized), limit);
            let error = rejected.read_to_end(&mut Vec::new()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(rejected.inner.position(), limit + 1);
        }
    }
}
