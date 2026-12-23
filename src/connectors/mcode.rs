//! MiniMax Code v2. Canonical transcripts and their manifests are the only
//! session files exposed by discovery. The optional local catalog supplies
//! visibility, parentage, workspace bindings, and usage metadata.
#[cfg(feature = "mcode")]
mod metadata;
mod transcript;

#[cfg(feature = "mcode")]
pub use metadata::is_mcode_container;

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;

use super::source_read::{SourceFailures, SourceSnapshot};
use super::sqlite_source::sidecar_path;
use super::utils::{env_var_nonempty, excluded_scan_paths_from_env, path_is_excluded};
use super::{
    Connector, DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot,
    file_modified_since, franken_detection_for_connector,
};
use crate::mcode_paths::{self, Session};
use crate::types::{DetectionResult, NormalizedConversation};

#[derive(Default)]
pub struct McodeConnector;

impl McodeConnector {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Resolve the runtime catalog associated with a selected store, dated
    /// partition, transcript, or SQLite watcher event. This does not open or
    /// validate the database; the scanner still enforces schema and visibility.
    #[must_use]
    pub fn database_for_root(root: &Path) -> Option<PathBuf> {
        mcode_paths::database_for(root)
    }
}

struct Source {
    root: ScanRoot,
    session: Session,
    manifest: DiscoveredSourceFile,
    messages: DiscoveredSourceFile,
}

/// Retain both filesystem observations through conversation delivery.
/// A final callback can change either file without a later source to notice.
struct SessionSnapshots {
    manifest: SourceSnapshot,
    messages: SourceSnapshot,
}

impl SessionSnapshots {
    fn check(&self, source: &Source) -> Result<()> {
        self.manifest
            .check(&source.manifest.source_path)
            .with_context(|| {
                format!(
                    "check MiniMax manifest {}",
                    source.manifest.source_path.display()
                )
            })?;
        self.messages
            .check(&source.messages.source_path)
            .with_context(|| {
                format!(
                    "check MiniMax transcript {}",
                    source.messages.source_path.display()
                )
            })
    }
}

impl Source {
    fn new(root: &ScanRoot, session: Session) -> Self {
        let file = |path, role| {
            DiscoveredSourceFile::new("mcode", root, path, role, true).with_fs_metadata()
        };
        Self {
            root: root.clone(),
            manifest: file(
                session.manifest.clone(),
                DiscoveredSourceRole::MetadataSidecar,
            ),
            messages: file(
                session.messages.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
            ),
            session,
        }
    }

    fn read(&self) -> Result<(Option<NormalizedConversation>, SessionSnapshots)> {
        let snapshots = SessionSnapshots {
            manifest: SourceSnapshot::capture(&self.manifest)?,
            messages: SourceSnapshot::capture(&self.messages)?,
        };
        let path = &self.session.messages;
        let dir = path
            .parent()
            .context("MiniMax transcript has no session directory")?;
        let session = mcode_paths::read_session(dir)?
            .filter(|s| s.session_id == self.session.session_id)
            .context("MiniMax session identity changed before scanning")?;
        let messages = transcript::read_messages(path)?;
        snapshots.check(self)?;
        if messages.is_empty() {
            return Ok((None, snapshots));
        }
        let title = messages
            .iter()
            .find(|m| m.role == "user")
            .and_then(|m| m.content.lines().find(|line| !line.trim().is_empty()))
            .map(|line| line.trim().chars().take(120).collect());
        let conversation = NormalizedConversation {
            agent_slug: "mcode".into(),
            external_id: Some(session.session_id),
            title,
            workspace: None,
            source_path: path.clone(),
            started_at: session
                .created_at_ms
                .or_else(|| messages.iter().filter_map(|m| m.created_at).min()),
            ended_at: session
                .updated_at_ms
                .or_else(|| messages.iter().filter_map(|m| m.created_at).max()),
            metadata: json!({"origin": self.root.origin}),
            messages,
        };
        Ok((Some(conversation), snapshots))
    }
}

fn roots(ctx: &ScanContext) -> Vec<ScanRoot> {
    if !ctx.use_default_detection() {
        let mut roots: Vec<_> = ctx
            .scan_roots
            .iter()
            .filter(|r| r.origin.is_local() && r.mirrored_source_path.is_none())
            .cloned()
            .collect();
        // An exact watcher event owns its source when a broader root overlaps.
        roots.sort_by_key(|r| std::cmp::Reverse(r.path.components().count()));
        return roots;
    }
    let path = &ctx.data_dir;
    if path.ends_with(".minimax")
        || path.is_file()
        || path.join("v2").is_dir()
        || (path.ends_with("v2") && path.join("sessions").is_dir())
        || path.join(".minimax/v2").is_dir()
        || path.join("manifest.json").is_file()
        || path
            .ancestors()
            .any(|p| p.ends_with("sessions") || p.ends_with(".minimax") || p.ends_with("v2/sqlite"))
    {
        return vec![ScanRoot::local(path.clone())];
    }
    mcode_paths::data_root()
        .map(ScanRoot::local)
        .into_iter()
        .collect()
}

fn database_excluded(db: &Path, excluded: &[PathBuf]) -> bool {
    ["", "-wal", "-shm", "-journal"].iter().any(|suffix| {
        let path = sidecar_path(db, suffix);
        path_is_excluded(&path, excluded) || path.ancestors().take(4).any(Path::is_symlink)
    })
}

#[cfg(feature = "mcode")]
pub(crate) fn has_local_catalog(selected: &Path) -> bool {
    // Only store-level selections may be detected from SQLite alone. A watcher
    // selecting a session or date partition must match that exact transcript scope.
    if selected.ancestors().any(|p| p.ends_with("v2/sessions")) {
        return false;
    }
    let Some(db) = mcode_paths::database_for(selected) else {
        return false;
    };
    !database_excluded(&db, &[])
        && db.is_file()
        && metadata::is_session_database(&db).unwrap_or(false)
}

struct CatalogFiles(Vec<(PathBuf, Option<SourceSnapshot>)>);

impl CatalogFiles {
    fn capture(root: &ScanRoot, db: &Path) -> Result<Self> {
        let mut files = Vec::new();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let path = sidecar_path(db, suffix);
            let state = match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
                Ok(metadata) => {
                    anyhow::ensure!(
                        metadata.is_file(),
                        "unexpected MiniMax catalog file {}",
                        path.display()
                    );
                    let file = DiscoveredSourceFile::new(
                        "mcode",
                        root,
                        path.clone(),
                        DiscoveredSourceRole::MetadataSidecar,
                        true,
                    )
                    .with_fs_metadata();
                    Some(SourceSnapshot::capture(&file)?)
                }
            };
            files.push((path, state));
        }
        Ok(Self(files))
    }

    fn check(&self) -> Result<()> {
        for (path, snapshot) in &self.0 {
            if let Some(snapshot) = snapshot {
                snapshot.check(path)?;
            } else {
                match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                    Ok(_) => {
                        anyhow::bail!("MiniMax catalog changed at {}; retry scan", path.display())
                    }
                }
            }
        }
        Ok(())
    }
}

enum Catalog {
    Standalone,
    Absent(CatalogFiles),
    Skip,
    #[cfg(feature = "mcode")]
    Live {
        sessions: HashMap<String, metadata::SessionMeta>,
        sessions_dir: PathBuf,
        changed: bool,
        files: CatalogFiles,
    },
}

impl Catalog {
    fn load(db: &Path, root: &ScanRoot, ctx: &ScanContext, excluded: &[PathBuf]) -> Result<Self> {
        if database_excluded(db, excluded) {
            return Ok(Self::Skip);
        }
        let files = CatalogFiles::capture(root, db)?;
        if files.0[0].1.is_none() {
            anyhow::ensure!(
                files.0.iter().all(|(_, state)| state.is_none()),
                "MiniMax runtime catalog is missing beside its SQLite sidecar"
            );
            return Ok(Self::Absent(files));
        }
        #[cfg(not(feature = "mcode"))]
        {
            let _ = ctx;
            anyhow::bail!("enable the mcode feature to read MiniMax runtime catalog visibility");
        }
        #[cfg(feature = "mcode")]
        {
            use super::sqlite_source::SqliteSource;
            let source = SqliteSource::new("mcode", root.clone(), db.to_owned(), excluded)
                .context("MiniMax runtime catalog changed during selection")?;
            let sessions_dir = db
                .parent()
                .and_then(Path::parent)
                .context("MiniMax catalog has no v2 directory")?
                .join("sessions");
            let sessions = metadata::read_sessions(db)?;
            files.check()?;
            Ok(Self::Live {
                sessions,
                sessions_dir,
                changed: source.modified_since(ctx),
                files,
            })
        }
    }

    fn check(&self) -> Result<()> {
        match self {
            Self::Absent(files) => files.check(),
            #[cfg(feature = "mcode")]
            Self::Live { files, .. } => files.check(),
            Self::Standalone | Self::Skip => Ok(()),
        }
    }

    fn selects(&self, session: &Session, skip_subagents: bool) -> bool {
        #[cfg(not(feature = "mcode"))]
        let _ = (session, skip_subagents);
        match self {
            Self::Standalone | Self::Absent(_) => true,
            Self::Skip => false,
            #[cfg(feature = "mcode")]
            Self::Live {
                sessions,
                sessions_dir,
                ..
            } => sessions.get(&session.session_id).is_some_and(|entry| {
                !entry.is_hidden()
                    && !(skip_subagents && entry.is_subagent())
                    && entry
                        .history_relative_dir
                        .as_deref()
                        .is_none_or(|recorded| {
                            session
                                .manifest
                                .parent()
                                .and_then(|dir| dir.strip_prefix(sessions_dir).ok())
                                .is_some_and(|relative| relative == recorded)
                        })
            }),
        }
    }

    fn changed(&self) -> bool {
        #[cfg(feature = "mcode")]
        if let Self::Live { changed, .. } = self {
            return *changed;
        }
        false
    }

    fn enrich(&self, conversation: &mut NormalizedConversation) {
        #[cfg(not(feature = "mcode"))]
        let _ = conversation;
        #[cfg(feature = "mcode")]
        if let Self::Live { sessions, .. } = self
            && let Some(entry) = conversation
                .external_id
                .as_ref()
                .and_then(|id| sessions.get(id))
        {
            entry.apply(conversation);
        }
    }
}

fn visit_sources(
    ctx: &ScanContext,
    mut visit: impl FnMut(Source, &Catalog, &mut SourceFailures) -> Result<()>,
) -> Result<()> {
    let excluded = excluded_scan_paths_from_env()?;
    let skip_subagents = env_var_nonempty("CASS_SKIP_SUBAGENTS")
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "yes" | "true"));
    let mut seen = HashSet::new();
    let mut catalogs = HashMap::new();
    let mut failures = SourceFailures::default();
    for root in roots(ctx) {
        if path_is_excluded(&root.path, &excluded)
            || mcode_paths::database_for(&root.path)
                .is_some_and(|db| database_excluded(&db, &excluded))
        {
            continue;
        }
        let mut sessions = Vec::new();
        mcode_paths::visit_sessions(
            &root.path,
            &|p| path_is_excluded(p, &excluded),
            &mut |s| sessions.push(s),
            &mut |p, e| failures.record(p, e.into()),
        );
        for session in sessions {
            let path = &session.messages;
            if !seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone())) {
                continue;
            }
            let catalog = match mcode_paths::database_for(path) {
                None => &Catalog::Standalone,
                Some(db) => catalogs.entry(db).or_insert_with_key(|db| {
                    Catalog::load(db, &root, ctx, &excluded).unwrap_or_else(|error| {
                        failures.record(db, error);
                        Catalog::Skip
                    })
                }),
            };
            if let Err(error) = catalog.check() {
                failures.record(path, error);
                continue;
            }
            if !catalog.selects(&session, skip_subagents) {
                continue;
            }
            if catalog.changed()
                || file_modified_since(path, ctx.since_ts)
                || file_modified_since(&session.manifest, ctx.since_ts)
            {
                if let Some(tick) = &ctx.progress_tick {
                    tick();
                }
                visit(Source::new(&root, session), catalog, &mut failures)?;
            }
        }
    }
    failures.finish("mcode")
}

impl Connector for McodeConnector {
    fn detect(&self) -> DetectionResult {
        franken_detection_for_connector("mcode").unwrap_or_else(DetectionResult::not_found)
    }

    fn supports_streaming_scan(&self) -> bool {
        true
    }

    fn discover_source_files(&self, ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        let mut files = Vec::new();
        visit_sources(ctx, |source, _, _| {
            files.extend([source.messages, source.manifest]);
            Ok(())
        })?;
        Ok(files)
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_callback(ctx, &mut |conversation| {
            conversations.push(conversation);
            Ok(())
        })?;
        Ok(conversations)
    }

    fn scan_with_callback(
        &self,
        ctx: &ScanContext,
        emit: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        visit_sources(ctx, |source, catalog, failures| {
            match source.read() {
                Ok((conversation, snapshots)) => {
                    if let Err(error) = catalog.check() {
                        failures.record(&source.messages.source_path, error);
                        return Ok(());
                    }
                    if let Some(mut conversation) = conversation {
                        catalog.enrich(&mut conversation);
                        if let Some(workspace) = &conversation.workspace {
                            let original = workspace.to_string_lossy().to_string();
                            let rewritten = source
                                .root
                                .rewrite_workspace(&original, Some(&conversation.agent_slug));
                            if rewritten != original {
                                conversation.metadata["cass"] =
                                    json!({"workspace_original": original});
                                conversation.workspace = Some(rewritten.into());
                            }
                        }
                        emit(conversation)?;
                    }
                    // Recheck after delivery even for the last selected source.
                    // Consumer errors above take precedence over retry failures.
                    if let Err(error) = snapshots.check(&source).and_then(|()| catalog.check()) {
                        failures.record(&source.messages.source_path, error);
                    }
                }
                Err(error) => failures.record(&source.messages.source_path, error),
            }
            Ok(())
        })
    }
}
