//! Bounded reads and retryable failures for file-backed session snapshots.

use std::borrow::Cow;
use std::fmt;
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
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
        // Without a size there was no readable file at selection either.
        let metadata = if source.size_bytes.is_some() {
            selected_metadata(&source.source_path)?
        } else {
            fs::metadata(&source.source_path)?
        };
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|duration| i64::try_from(duration.as_millis()).ok());
        if source.size_bytes != Some(metadata.len()) || source.modified_at_ms != modified {
            return Err(changed_source(CHANGED));
        }
        // It was selected like this, so the next scan finds the same.
        if !metadata.is_file() {
            return Err(io::Error::other("session source is not a regular file").into());
        }
        Ok(Self { metadata })
    }

    pub(super) fn check(&self, path: &Path) -> Result<()> {
        let current = selected_metadata(path)?;
        if !current.is_file()
            || self.metadata.len() != current.len()
            || self.metadata.modified()? != current.modified()?
            || !same_identity(&self.metadata, &current)
        {
            return Err(changed_source(CHANGED));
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
                    return Err(changed_source(CHANGED).context(format!(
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

const CHANGED: &str = "session source changed during scanning; retry required";

/// Marks the cause of a failed read as a change of the source, inside an
/// `io::Error` because callers tell retries from format errors by that type.
#[derive(Debug)]
struct ChangedSource(Cow<'static, str>);

impl fmt::Display for ChangedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChangedSource {}

/// The source was written, replaced or removed after the scan selected it.
/// The next scan reads it, so this is not a fault of the source.
pub(super) fn changed_source(message: impl Into<Cow<'static, str>>) -> anyhow::Error {
    changed_source_as(io::ErrorKind::Other, message).into()
}

pub(super) fn changed_source_as(
    kind: io::ErrorKind,
    message: impl Into<Cow<'static, str>>,
) -> io::Error {
    io::Error::new(kind, ChangedSource(message.into()))
}

/// Metadata of a file that existed when the scan selected it.
fn selected_metadata(path: &Path) -> io::Result<Metadata> {
    fs::metadata(path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            changed_source_as(error.kind(), format!("session source is gone: {error}"))
        } else {
            error
        }
    })
}

fn is_change(error: &anyhow::Error) -> bool {
    // `io::Error::source` skips the error it wraps, so look inside each one.
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<ChangedSource>)
    })
}

/// True for a removed file, but not for a link whose target is missing: that
/// one stays selected and stays unreadable.
fn is_gone(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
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

/// What a scan could not read. It is part of the error that a scan returns
/// after it has delivered every other source:
/// `error.downcast_ref::<UnreadSources>()`.
///
/// Sessions are often written while a scan reads them. A host can leave the
/// `changed` sources for its next scan, and treat the scan as failed only when
/// `failed` is not zero.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct UnreadSources {
    /// Sources written, replaced or removed while the scan read them.
    pub changed: Vec<PathBuf>,
    /// How many sources failed for any other reason. If there is one, it is
    /// also the cause that this error reports.
    pub failed: usize,
    summary: String,
}

impl fmt::Display for UnreadSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

pub(super) struct SourceFailure {
    pub(super) path: PathBuf,
    pub(super) error: anyhow::Error,
}

/// Deliver healthy siblings, then report one underlying failure and the count.
/// Consumer callback errors bypass this accumulator and stop at once.
#[derive(Default)]
pub(super) struct SourceFailures {
    changed: Vec<PathBuf>,
    failed: usize,
    reported: Option<SourceFailure>,
}

impl SourceFailures {
    pub(super) fn record(&mut self, path: &Path, error: anyhow::Error) {
        tracing::warn!(path = %path.display(), %error, "session source needs retry");
        let changed = is_change(&error) || is_gone(path);
        // Report the first failure, but do not let a source that the next scan
        // reads hide one that stays unreadable.
        if self.reported.is_none() || (!changed && self.failed == 0) {
            self.reported = Some(SourceFailure {
                path: path.to_owned(),
                error,
            });
        }
        if changed {
            self.changed.push(path.to_owned());
        } else {
            self.failed += 1;
        }
    }

    pub(super) fn finish(self, provider: &str) -> Result<()> {
        self.finish_with(|count, _| {
            format!("{provider}: {count} source(s) could not be read completely")
        })
    }

    /// `summary` gets the number of sources and the failure that is reported.
    pub(super) fn finish_with(
        self,
        summary: impl FnOnce(usize, &SourceFailure) -> String,
    ) -> Result<()> {
        let Some(reported) = self.reported else {
            return Ok(());
        };
        let unread = UnreadSources {
            summary: summary(self.changed.len() + self.failed, &reported),
            changed: self.changed,
            failed: self.failed,
        };
        Err(reported
            .error
            .context(format!("session source {}", reported.path.display()))
            .context(unread))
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

    fn selected(path: &Path) -> DiscoveredSourceFile {
        DiscoveredSourceFile::new(
            "test",
            &ScanRoot::local(path.to_owned()),
            path.to_owned(),
            DiscoveredSourceRole::PrimarySessionLog,
            true,
        )
        .with_fs_metadata()
    }

    fn finish(recorded: Vec<(&Path, anyhow::Error)>) -> anyhow::Error {
        let mut failures = SourceFailures::default();
        for (path, error) in recorded {
            failures.record(path, error);
        }
        failures.finish("test").unwrap_err()
    }

    #[test]
    fn a_source_written_during_the_scan_is_told_apart_from_a_broken_one() {
        let temp = tempfile::tempdir().unwrap();
        let [live, broken, later] = ["live", "broken", "later"].map(|name| {
            let path = temp.path().join(name);
            fs::write(&path, "one\n").unwrap();
            path
        });
        let snapshot = SourceSnapshot::capture(&selected(&live)).unwrap();
        fs::write(&live, "one\ntwo\n").unwrap();
        let change = || {
            snapshot
                .check(&live)
                .context("read the transcript")
                .unwrap_err()
        };
        let fault = || io::Error::new(io::ErrorKind::InvalidData, "not a session").into();

        let error = finish(vec![(&live, change())]).context("scan of one machine");
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((&unread.changed, unread.failed), (&vec![live.clone()], 0));
        assert_eq!(
            unread.to_string(),
            "test: 1 source(s) could not be read completely"
        );
        // Hosts and callers still find the I/O error and its message.
        assert!(error.downcast_ref::<io::Error>().is_some());
        assert!(format!("{error:#}").contains("retry required"));

        // The change comes first, but the reported cause is the fault.
        let error = finish(vec![
            (&live, change()),
            (&broken, fault()),
            (&later, fault()),
        ]);
        let unread = error.downcast_ref::<UnreadSources>().unwrap();
        assert_eq!((&unread.changed, unread.failed), (&vec![live.clone()], 2));
        let text = format!("{error:#}");
        assert!(text.starts_with("test: 3 source(s)"), "{text}");
        assert!(text.contains(broken.to_str().unwrap()), "{text}");
        assert!(!text.contains(live.to_str().unwrap()), "{text}");
        assert!(!text.contains(later.to_str().unwrap()), "{text}");

        assert!(SourceFailures::default().finish("test").is_ok());
    }

    #[test]
    fn a_source_removed_during_the_scan_counts_as_changed() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("session");
        fs::write(&path, "one\n").unwrap();
        let source = selected(&path);
        let snapshot = SourceSnapshot::capture(&source).unwrap();
        fs::remove_file(&path).unwrap();
        let open = || fs::read(&path).map(drop).context("open").unwrap_err();
        for error in [
            snapshot.check(&path).unwrap_err(),
            SourceSnapshot::capture(&source).err().unwrap(),
            open(),
        ] {
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
            let error = finish(vec![(&path, error)]);
            let unread = error.downcast_ref::<UnreadSources>().unwrap();
            assert_eq!((&unread.changed, unread.failed), (&vec![path.clone()], 0));
        }

        // A dangling link and a folder stay as they are, so no scan can wait
        // for them.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(temp.path().join("missing"), &path).unwrap();
            for error in [
                open(),
                SourceSnapshot::capture(&selected(&path)).err().unwrap(),
            ] {
                let error = finish(vec![(&path, error)]);
                assert_eq!(error.downcast_ref::<UnreadSources>().unwrap().failed, 1);
            }
        }
        let folder = temp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let error = SourceSnapshot::capture(&selected(&folder)).err().unwrap();
        let error = finish(vec![(&folder, error)]);
        assert_eq!(error.downcast_ref::<UnreadSources>().unwrap().failed, 1);
    }
}
