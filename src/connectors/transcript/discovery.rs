//! Bounded discovery in explicit caller-selected transcript directories.
//!
//! Discovery does not parse a transcript or choose a provider from its contents.
//! The caller supplies the root identity, workspace and filename scope. Each
//! candidate retains its exact filesystem observation and a directory handle;
//! use the discovered-file import APIs to preserve that binding through delivery.
//! A discovery receipt describes directory membership at discovery time, while
//! each import has its own independent content/normalization coverage outcome.

mod guard;

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, DirEntry};
use serde::{Deserialize, Serialize};

use super::selected::FileObservation;
use super::{SelectedTranscriptFile, TranscriptIdentity, TranscriptSource, TranscriptStatus};
use guard::{DirectoryGuard, DirectoryObservation};

pub use super::selected::{collect_discovered_jsonl_files, stream_discovered_jsonl_files};

/// An explicit directory and caller-owned attribution for everything selected
/// beneath it. Empty or missing selections never expand to home/default roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedTranscriptDirectory {
    pub path: PathBuf,
    pub source: TranscriptSource,
}

/// Entry/file budgets apply independently to each root, so an unreadable or
/// over-budget root does not prevent discovery in healthy selected siblings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptDiscoveryOptions {
    pub max_roots: usize,
    /// All directory entries count, including filtered files, links and errors.
    /// One additional entry may be observed to distinguish a limit from EOF.
    pub max_entries: u64,
    pub max_files: usize,
    /// Root files have depth zero. Deeper directories yield a limit gap.
    /// The maximum accepted value is 128, also bounding the traversal stack.
    pub max_depth: usize,
    /// Case-sensitive extensions without a leading dot. Empty means all files.
    /// The default selects `jsonl`; this is filename scope, not schema admission.
    pub extensions: Vec<String>,
}

impl Default for TranscriptDiscoveryOptions {
    fn default() -> Self {
        Self {
            max_roots: 64,
            max_entries: 100_000,
            max_files: 1024,
            max_depth: 32,
            extensions: vec!["jsonl".to_owned()],
        }
    }
}

/// A discovered file is immutable and retains an open capability to its root.
/// Clones share that handle; they do not reopen an ambient pathname. It is not a
/// serialized durable cursor. Rediscovery is required after restarting a host.
#[derive(Debug, Clone)]
pub struct DiscoveredTranscriptFile {
    selection: SelectedTranscriptFile,
    relative_path: PathBuf,
    observation: FileObservation,
    root: Arc<DirectoryGuard>,
    ancestors: Vec<DirectoryObservation>,
}

impl DiscoveredTranscriptFile {
    /// The path is a display/location label. Use discovered-file imports to
    /// retain the saved revision and handle-relative access checks.
    #[must_use]
    pub const fn selected_file(&self) -> &SelectedTranscriptFile {
        &self.selection
    }

    #[must_use]
    pub fn relative_path(&self) -> &Path {
        &self.relative_path
    }

    #[must_use]
    pub const fn size_bytes(&self) -> u64 {
        self.observation.length()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptDiscoveryGapKind {
    ReadError,
    UnsupportedEntry,
    EntryLimit,
    FileLimit,
    DepthLimit,
    SourceChanged,
    InvalidSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptDiscoveryGap {
    pub root: TranscriptIdentity,
    /// Relative to the explicit root. None denotes the root itself.
    pub relative_path: Option<PathBuf>,
    pub kind: TranscriptDiscoveryGapKind,
    /// Bounded to 512 UTF-8 bytes; never contains transcript contents.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptDiscoveryOutcome {
    pub root: SelectedTranscriptDirectory,
    pub status: TranscriptStatus,
    pub entries_observed: u64,
    pub files_discovered: u64,
    pub gaps: u64,
}

#[derive(Debug, Clone)]
pub enum TranscriptDiscoveryEvent {
    File(DiscoveredTranscriptFile),
    Gap(TranscriptDiscoveryGap),
    /// Consumer errors suppress the current root's End and stop later roots.
    End(TranscriptDiscoveryOutcome),
}

#[derive(Debug, Clone)]
pub struct CollectedTranscriptDiscovery {
    pub files: Vec<DiscoveredTranscriptFile>,
    pub gaps: Vec<TranscriptDiscoveryGap>,
    pub outcomes: Vec<TranscriptDiscoveryOutcome>,
}

fn validate_request(
    selections: &[SelectedTranscriptDirectory],
    options: &TranscriptDiscoveryOptions,
) -> Result<()> {
    if selections.len() > options.max_roots {
        bail!("transcript discovery exceeds the root count limit");
    }
    if options.max_depth > 128 {
        bail!("transcript discovery depth exceeds 128");
    }
    if options.extensions.len() > 256
        || options.extensions.iter().any(|extension| {
            extension.is_empty()
                || extension.len() > 255
                || extension.starts_with('.')
                || extension.contains(['/', '\\'])
        })
    {
        bail!("invalid transcript discovery extension scope");
    }
    let mut identities = HashSet::new();
    for root in selections {
        root.source.validate()?;
        if root.path.as_os_str().is_empty() {
            bail!("transcript discovery root path must be nonempty");
        }
        if !identities.insert(&root.source.identity) {
            bail!("duplicate transcript root identity in discovery selection");
        }
    }
    Ok(())
}

fn bounded_detail(detail: &str) -> String {
    let mut end = detail.len().min(512);
    while !detail.is_char_boundary(end) {
        end -= 1;
    }
    detail[..end].to_owned()
}

/// Derive identity from the caller's root key and lossless relative path bytes,
/// never the ambient location, lossy display name, timestamp or native text.
fn file_source(root: &TranscriptSource, relative: &Path) -> Result<TranscriptSource> {
    #[cfg(unix)]
    let (platform, bytes) = {
        use std::os::unix::ffi::OsStrExt;
        ("unix", relative.as_os_str().as_bytes().to_vec())
    };
    #[cfg(windows)]
    let (platform, bytes) = {
        use std::os::windows::ffi::OsStrExt;
        (
            "windows",
            relative
                .as_os_str()
                .encode_wide()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        )
    };
    #[cfg(not(any(unix, windows)))]
    let (platform, bytes) = (
        std::env::consts::OS,
        relative.as_os_str().as_encoded_bytes().to_vec(),
    );
    let key = serde_json::to_vec(&(
        &root.identity.source_id,
        platform,
        URL_SAFE_NO_PAD.encode(bytes),
    ))?;
    let mut source = root.clone();
    source.identity.source_id = format!("fad-discovered-file-v1:{}", URL_SAFE_NO_PAD.encode(key));
    source.validate()?;
    Ok(source)
}

struct Walker<'a> {
    selection: &'a SelectedTranscriptDirectory,
    options: &'a TranscriptDiscoveryOptions,
    root: Arc<DirectoryGuard>,
    outcome: TranscriptDiscoveryOutcome,
    directories: Vec<DirectoryObservation>,
    files: Vec<DiscoveredTranscriptFile>,
    stopped: bool,
    on_event: &'a mut dyn FnMut(TranscriptDiscoveryEvent) -> Result<()>,
}

impl Walker<'_> {
    fn gap(
        &mut self,
        path: Option<&Path>,
        kind: TranscriptDiscoveryGapKind,
        detail: &str,
    ) -> Result<()> {
        use TranscriptDiscoveryGapKind as Kind;
        let status = match kind {
            Kind::SourceChanged => TranscriptStatus::Changed,
            Kind::EntryLimit | Kind::FileLimit | Kind::DepthLimit => TranscriptStatus::Limited,
            _ => TranscriptStatus::Partial,
        };
        if self.outcome.status != TranscriptStatus::Changed
            && (status != TranscriptStatus::Partial
                || self.outcome.status == TranscriptStatus::Complete)
        {
            self.outcome.status = status;
        }
        self.outcome.gaps += 1;
        (self.on_event)(TranscriptDiscoveryEvent::Gap(TranscriptDiscoveryGap {
            root: self.selection.source.identity.clone(),
            relative_path: path
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_owned),
            kind,
            detail: bounded_detail(detail),
        }))
    }

    fn changed(&mut self, path: Option<&Path>) -> Result<()> {
        self.stopped = true;
        self.gap(
            path,
            TranscriptDiscoveryGapKind::SourceChanged,
            "selected directory or file changed; rediscovery required",
        )
    }

    fn check_root(&mut self) -> Result<bool> {
        if self.root.check().is_err() {
            self.changed(None)?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Finish enumerating a directory before sorting or delivering any of its
    /// entries. Never expose an OS-order-dependent prefix on an entry limit.
    fn entries(&mut self, dir: &Dir, relative: &Path) -> Result<Option<Vec<DirEntry>>> {
        let mut entries = Vec::new();
        let read = match dir.entries() {
            Ok(read) => read,
            Err(error) => {
                self.gap(
                    Some(relative),
                    TranscriptDiscoveryGapKind::ReadError,
                    &error.to_string(),
                )?;
                return Ok(None);
            }
        };
        for entry in read {
            self.outcome.entries_observed = self.outcome.entries_observed.saturating_add(1);
            if self.outcome.entries_observed > self.options.max_entries {
                self.stopped = true;
                self.gap(
                    Some(relative),
                    TranscriptDiscoveryGapKind::EntryLimit,
                    "directory entry limit reached",
                )?;
                return Ok(None);
            }
            match entry {
                Ok(entry) => entries.push(entry),
                Err(error) => {
                    self.gap(
                        Some(relative),
                        TranscriptDiscoveryGapKind::ReadError,
                        &error.to_string(),
                    )?;
                    return Ok(None);
                }
            }
        }
        entries.sort_by_cached_key(DirEntry::file_name);
        Ok(Some(entries))
    }

    fn walk(
        &mut self,
        dir: &Dir,
        relative: &Path,
        ancestors: &[DirectoryObservation],
        depth: usize,
    ) -> Result<()> {
        if !self.check_root()? {
            return Ok(());
        }
        let Some(entries) = self.entries(dir, relative)? else {
            return Ok(());
        };
        for entry in entries {
            if self.stopped || !self.check_root()? {
                break;
            }
            let path = relative.join(entry.file_name());
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.gap(
                        Some(&path),
                        TranscriptDiscoveryGapKind::ReadError,
                        &error.to_string(),
                    )?;
                    continue;
                }
            };
            if metadata.is_dir() {
                self.child(dir, &path, &metadata, ancestors, depth)?;
            } else if metadata.is_file() {
                let selected = self.options.extensions.is_empty()
                    || path.extension().is_some_and(|extension| {
                        self.options
                            .extensions
                            .iter()
                            .any(|value| extension == value.as_str())
                    });
                if selected {
                    self.file(&path, &metadata, ancestors)?;
                }
            } else {
                self.gap(
                    Some(&path),
                    TranscriptDiscoveryGapKind::UnsupportedEntry,
                    "symlinks and special files are not traversed or imported",
                )?;
            }
        }
        Ok(())
    }

    fn child(
        &mut self,
        parent: &Dir,
        relative: &Path,
        metadata: &cap_std::fs::Metadata,
        ancestors: &[DirectoryObservation],
        depth: usize,
    ) -> Result<()> {
        if depth == self.options.max_depth {
            return self.gap(
                Some(relative),
                TranscriptDiscoveryGapKind::DepthLimit,
                "directory depth limit reached",
            );
        }
        let opened = (|| {
            let observation = FileObservation::capture_cap(metadata)?;
            let name = relative
                .file_name()
                .ok_or_else(super::selected::changed_source)?;
            let dir = parent.open_dir_nofollow(name)?;
            observation.check_cap(&dir.dir_metadata()?)?;
            Ok::<_, io::Error>((dir, observation))
        })();
        let (dir, observation) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                self.gap(
                    Some(relative),
                    TranscriptDiscoveryGapKind::ReadError,
                    &error.to_string(),
                )?;
                return Ok(());
            }
        };
        let saved = DirectoryObservation {
            relative_path: relative.to_owned(),
            observation,
        };
        self.directories.push(saved.clone());
        let mut ancestors = ancestors.to_vec();
        ancestors.push(saved);
        self.walk(&dir, relative, &ancestors, depth + 1)
    }

    fn file(
        &mut self,
        relative: &Path,
        metadata: &cap_std::fs::Metadata,
        ancestors: &[DirectoryObservation],
    ) -> Result<()> {
        if self.files.len() == self.options.max_files {
            self.stopped = true;
            return self.gap(
                Some(relative),
                TranscriptDiscoveryGapKind::FileLimit,
                "discovered file limit reached",
            );
        }
        let source = match file_source(&self.selection.source, relative) {
            Ok(source) => source,
            Err(error) => {
                return self.gap(
                    Some(relative),
                    TranscriptDiscoveryGapKind::InvalidSource,
                    &error.to_string(),
                );
            }
        };
        let observation = match FileObservation::capture_cap(metadata) {
            Ok(observation) => observation,
            Err(error) => {
                return self.gap(
                    Some(relative),
                    TranscriptDiscoveryGapKind::ReadError,
                    &error.to_string(),
                );
            }
        };
        let file = DiscoveredTranscriptFile {
            selection: SelectedTranscriptFile {
                path: self.selection.path.join(relative),
                source,
            },
            relative_path: relative.to_owned(),
            observation,
            root: Arc::clone(&self.root),
            ancestors: ancestors.to_vec(),
        };
        if file.check_metadata().is_err() {
            return self.changed(Some(relative));
        }
        self.files.push(file.clone());
        self.outcome.files_discovered += 1;
        (self.on_event)(TranscriptDiscoveryEvent::File(file.clone()))?;
        if file.check_metadata().is_err() {
            self.changed(Some(relative))?;
        }
        Ok(())
    }

    fn check_observations(&self) -> io::Result<()> {
        self.root.check()?;
        for saved in &self.directories {
            self.root.check_directory(saved)?;
        }
        for file in &self.files {
            file.check_metadata()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        if self.outcome.status != TranscriptStatus::Changed && self.check_observations().is_err() {
            self.changed(None)?;
        }
        (self.on_event)(TranscriptDiscoveryEvent::End(self.outcome.clone()))?;
        // End participates in delivery: a host may persist its observations
        // there, but the receipt is only usable after this call succeeds. Do
        // not emit another terminal event after a newly observed mutation.
        if self.outcome.status != TranscriptStatus::Changed {
            self.check_observations()
                .context("transcript discovery changed during completion callback")?;
        }
        Ok(())
    }
}

/// Discover only the supplied directories, in caller root order and sorted
/// depth-first filename order within each root. Descendant components are
/// opened relative to directory handles without following symlinks. Ancestor
/// aliases in the caller's explicit root path are resolved at root admission.
/// Root leaves that are symlinks are refused, including directory symlinks.
///
/// Every partial enumeration, unsupported entry and exhausted budget yields a
/// gap and a noncomplete root outcome. Filename filters define scope and do not
/// themselves produce gaps. File contents remain unopened during discovery.
/// Missing or unreadable roots do not stop healthy selected roots. A callback
/// error is returned immediately and suppresses the current root's completion.
///
/// Files and visited directory observations are checked around delivery,
/// including after End. Commit a receipt only after this call succeeds; a
/// mutation inside End returns an error without a second terminal event or
/// later root delivery. These checks detect observed filesystem changes, not a
/// frozen multi-file snapshot or cryptographic byte identity. The caller must
/// still bind its revision label to immutable content before committing history.
pub fn stream_transcript_directories(
    selections: &[SelectedTranscriptDirectory],
    options: TranscriptDiscoveryOptions,
    on_event: &mut dyn FnMut(TranscriptDiscoveryEvent) -> Result<()>,
) -> Result<Vec<TranscriptDiscoveryOutcome>> {
    validate_request(selections, &options)?;
    let mut outcomes = Vec::with_capacity(selections.len());
    for selection in selections {
        let mut outcome = TranscriptDiscoveryOutcome {
            root: selection.clone(),
            status: TranscriptStatus::Complete,
            entries_observed: 0,
            files_discovered: 0,
            gaps: 0,
        };
        let root = match DirectoryGuard::open(&selection.path) {
            Ok(root) => Arc::new(root),
            Err(error) => {
                outcome.status = TranscriptStatus::Unavailable;
                outcome.gaps = 1;
                on_event(TranscriptDiscoveryEvent::Gap(TranscriptDiscoveryGap {
                    root: selection.source.identity.clone(),
                    relative_path: None,
                    kind: if error.kind() == io::ErrorKind::InvalidInput {
                        TranscriptDiscoveryGapKind::UnsupportedEntry
                    } else {
                        TranscriptDiscoveryGapKind::ReadError
                    },
                    detail: bounded_detail(&error.to_string()),
                }))?;
                on_event(TranscriptDiscoveryEvent::End(outcome.clone()))?;
                outcomes.push(outcome);
                continue;
            }
        };
        let mut walker = Walker {
            selection,
            options: &options,
            root: Arc::clone(&root),
            outcome,
            directories: Vec::new(),
            files: Vec::new(),
            stopped: false,
            on_event,
        };
        walker.walk(&root.dir, Path::new(""), &[], 0)?;
        walker.finish()?;
        outcomes.push(walker.outcome);
    }
    Ok(outcomes)
}

/// Collect the exact same candidates, gaps and root outcomes as streaming.
/// Successful candidates remain usable when another selected root fails, but
/// callers must retain each discovery outcome when claiming scan coverage.
pub fn collect_transcript_directories(
    selections: &[SelectedTranscriptDirectory],
    options: TranscriptDiscoveryOptions,
) -> Result<CollectedTranscriptDiscovery> {
    let mut files = Vec::new();
    let mut gaps = Vec::new();
    let outcomes = stream_transcript_directories(selections, options, &mut |event| {
        match event {
            TranscriptDiscoveryEvent::File(file) => files.push(file),
            TranscriptDiscoveryEvent::Gap(gap) => gaps.push(gap),
            TranscriptDiscoveryEvent::End(_) => {}
        }
        Ok(())
    })?;
    Ok(CollectedTranscriptDiscovery {
        files,
        gaps,
        outcomes,
    })
}
