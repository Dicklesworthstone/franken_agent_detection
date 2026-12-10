//! Observe every file that can change the selected native conversation.

use std::fs;
use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result};

use super::paths::Session;
use crate::connectors::source_read::SourceSnapshot;

/// The database transaction protects SQLite query consistency; these guards
/// also bind that transaction to discovery, sidecar metadata and delivery.
/// An absent WAL is an observation too: a late arrival cannot be certified
/// by the database-only version observed at selection time.
pub(super) struct Snapshot {
    files: Vec<(PathBuf, SourceSnapshot)>,
    absent: Vec<PathBuf>,
}

impl Snapshot {
    pub(super) fn capture(session: &Session) -> Result<Self> {
        let mut files = Vec::new();
        for source in session
            .discovered()
            .into_iter()
            .filter(|source| source.required_for_reconstruction)
        {
            let snapshot = SourceSnapshot::capture(&source)
                .with_context(|| format!("observe Grok source {}", source.source_path.display()))?;
            files.push((source.source_path, snapshot));
        }
        let absent = ["session.sqlite-wal", "session.sqlite-journal"]
            .into_iter()
            .map(|name| session.dir.join(name))
            .filter(|path| !files.iter().any(|(present, _)| present == path))
            .collect();
        let snapshot = Self { files, absent };
        snapshot.check()?;
        Ok(snapshot)
    }

    pub(super) fn check(&self) -> Result<()> {
        for (path, snapshot) in &self.files {
            snapshot
                .check(path)
                .with_context(|| format!("Grok source {}", path.display()))?;
        }
        for path in &self.absent {
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("observe Grok source {}", path.display()));
                }
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "Grok source {} appeared during scanning; retry required",
                        path.display(),
                    ))
                    .into());
                }
            }
        }
        Ok(())
    }
}
