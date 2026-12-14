//! Validate admitted Cline inputs through the consumer's final callback.
//!
//! Admission enumerates native stores once. Private dependency buckets retain
//! every selected same-ID manifest before migration is decided, but do not
//! expose durable receipts: new cross-store companions or aliases belong to a
//! subsequent scan and cannot be proved absent by checking a single task.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use super::{ClineConnector, ClineSource, parse_source_group};
use crate::connectors::scan::ScanContext;
use crate::connectors::source_read::GroupSnapshot;
use crate::types::NormalizedConversation;

struct NativeRoute {
    directory: PathBuf,
    primary: PathBuf,
    extension: Option<&'static str>,
}

impl NativeRoute {
    fn capture(source: &ClineSource) -> Option<Self> {
        if source.sdk
            || (ClineConnector::is_message_path(&source.root.path)
                && !source.root.path.is_dir())
        {
            // An explicitly selected transcript intentionally overrides native
            // task precedence. SDK pairs have no competing local log variant.
            return None;
        }
        let directory = source.primary.source_path.parent()?.to_owned();
        let extension = ClineConnector::legacy_extension(&source.root, &directory);
        Some(Self {
            directory,
            primary: source.primary.source_path.clone(),
            extension,
        })
    }

    fn check(&self) -> Result<()> {
        ensure!(
            ClineConnector::task_source(&self.directory, self.extension).as_ref()
                == Some(&self.primary),
            "Cline preferred transcript changed during scanning; retry required: {}",
            self.directory.display()
        );
        Ok(())
    }
}

struct CapturedInputs {
    snapshot: GroupSnapshot,
    absent_metadata: Vec<PathBuf>,
    routes: Vec<NativeRoute>,
}

impl CapturedInputs {
    fn capture(sources: &[ClineSource]) -> Result<Self> {
        let files = sources
            .iter()
            .flat_map(|source| {
                std::iter::once(source.primary.clone()).chain(source.metadata.iter().cloned())
            })
            .collect();
        // This precedes the first read of every manifest that informs pairing.
        // SourceRevision includes native timestamp precision and Unix identity,
        // so equal-size replacements with a restored mtime remain observable.
        let snapshot = GroupSnapshot::capture(files)?;
        let absent_metadata = sources
            .iter()
            .filter(|source| source.metadata.is_none())
            .map(|source| {
                ClineConnector::sdk_manifest_path(&source.primary.source_path)
                    .unwrap_or_else(|| {
                        source.primary.source_path.with_file_name("task_metadata.json")
                    })
            })
            .collect();
        let routes = sources.iter().filter_map(NativeRoute::capture).collect();
        Ok(Self {
            snapshot,
            absent_metadata,
            routes,
        })
    }

    fn check(&self) -> Result<()> {
        self.snapshot.check()?;
        for path in &self.absent_metadata {
            match fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => {
                    anyhow::bail!(
                        "Cline metadata appeared during scanning; retry required: {}",
                        path.display()
                    );
                }
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error)
                        .with_context(|| format!("check Cline metadata {}", path.display()));
                }
                _ => {}
            }
        }
        // Probe only the admitted task's three native transcript spellings;
        // never re-enumerate every archive for each consumer callback.
        for route in &self.routes {
            route.check()?;
        }
        self.snapshot.check()
    }
}

/// Same-ID selected candidates can change migration ownership even when they
/// remain independent because of ambiguity. Keep source origins separate and
/// capture all such inputs before reading a manifest.
pub(super) fn candidate_groups(ctx: &ScanContext) -> Result<Vec<Vec<ClineSource>>> {
    let mut indices = HashMap::new();
    let mut groups: Vec<Vec<ClineSource>> = Vec::new();
    for source in ClineConnector::source_candidates(ctx)? {
        let path = &source.primary.source_path;
        let id = if source.sdk {
            ClineConnector::sdk_message_id(path)
        } else {
            source
                .root
                .mirrored_file_parent_name()
                .or_else(|| path.parent()?.file_name()?.to_str())
        };
        let key = (
            serde_json::to_string(&source.primary.origin)?,
            id.map(str::to_owned),
            if id.is_some() {
                PathBuf::new()
            } else {
                path.clone()
            },
        );
        let index = *indices.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[index].push(source);
    }
    // Pairing cannot select a fresh conversation when every raw input is old.
    // Actual emission still applies the existing per-paired-source predicate.
    groups.retain(|group| group.iter().any(|source| source.changed_since(ctx.since_ts)));
    Ok(groups)
}

#[derive(Default)]
struct Failures {
    first: Option<anyhow::Error>,
    count: usize,
}

impl Failures {
    fn record(&mut self, path: &Path, error: anyhow::Error) {
        self.count += 1;
        tracing::debug!(path = %path.display(), %error, "cline: failed to read selected session");
        if self.first.is_none() {
            self.first = Some(error.context(format!(
                "failed to read Cline session: {}",
                path.display()
            )));
        }
    }

    fn finish(self) -> Result<()> {
        self.first.map_or(Ok(()), |error| {
            Err(error.context(format!(
                "cline: failed to read {} selected source(s)",
                self.count
            )))
        })
    }
}

pub(super) fn scan(
    ctx: &ScanContext,
    on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
) -> Result<()> {
    let mut failures = Failures::default();
    for mut candidates in candidate_groups(ctx)? {
        let path = candidates[0].primary.source_path.clone();
        let captured = match CapturedInputs::capture(&candidates) {
            Ok(captured) => captured,
            Err(error) => {
                failures.record(&path, error.context("Cline source changed before reading"));
                continue;
            }
        };
        for source in &mut candidates {
            source.probe_migration();
        }
        if let Err(error) = captured.check() {
            failures.record(&path, error.context("Cline source changed before reading"));
            continue;
        }
        for source in ClineConnector::pair_migrated_sources(candidates)
            .into_iter()
            .filter(|source| source.changed_since(ctx.since_ts))
        {
            ctx.tick();
            if let Err(error) = captured.check() {
                failures.record(
                    &source.primary.source_path,
                    error.context("Cline source changed before reading"),
                );
                break;
            }
            let parsed = parse_source_group(&source).and_then(|conversation| {
                captured.check().context("Cline source changed while reading")?;
                Ok(conversation)
            });
            match parsed {
                Ok(Some(mut conversation)) => {
                    // Invalid migrated snapshots can fall back to their native
                    // UI. Preserve that transcript's provenance and rewrites.
                    let root = source
                        .legacy
                        .as_deref()
                        .filter(|legacy| conversation.source_path == legacy.primary.source_path)
                        .map_or(&source.root, |legacy| &legacy.root);
                    conversation.metadata["origin"] = serde_json::to_value(&root.origin)?;
                    root.apply_workspace_rewrite(&mut conversation);
                    // Cancellation wins over retry checks and never opens a
                    // later source, even when the failed sink mutated a file.
                    on_conversation(conversation)?;
                    if let Err(error) = captured.check() {
                        failures.record(
                            &source.primary.source_path,
                            error.context("Cline source changed during delivery"),
                        );
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => failures.record(&source.primary.source_path, error),
            }
        }
    }
    failures.finish()
}
