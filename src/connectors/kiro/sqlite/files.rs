//! Replaying a migrated database must not replace a readable file-backed
//! history merely because only the database/WAL changed since the last scan.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::super::{
    DiscoveredSourceFile, DiscoveredSourceRole, KiroConnector, NormalizedConversation, ScanContext,
    ScanRoot, SourceSnapshot, path_is_excluded, v3,
};

enum Candidate {
    V2(ScanRoot, PathBuf, Option<PathBuf>),
    V3(v3::sources::Source),
}

impl Candidate {
    fn read(&self) -> anyhow::Result<Option<NormalizedConversation>> {
        match self {
            Self::V2(root, path, sidecar) => {
                let descriptor = DiscoveredSourceFile::new(
                    "kiro",
                    root,
                    path.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata();
                let snapshot = SourceSnapshot::capture(&descriptor)?;
                snapshot.check(path)?;
                let conversation =
                    KiroConnector::parse_session_file(root, path, sidecar.as_deref())?;
                snapshot.check(path)?;
                Ok(conversation)
            }
            Self::V3(source) => v3::readable(source),
        }
    }
}

#[derive(Default)]
pub(in super::super) struct FileSessions {
    readable: HashMap<String, HashSet<String>>,
    candidates: HashMap<String, HashMap<String, Vec<Candidate>>>,
}

impl FileSessions {
    pub(in super::super) fn record(&mut self, conversation: &NormalizedConversation) {
        let meta = &conversation.metadata;
        let Some(origin) = meta.pointer("/origin/source_id").and_then(|s| s.as_str()) else {
            return;
        };
        let Some(id) = meta["session_id"]
            .as_str()
            .or(conversation.external_id.as_deref())
        else {
            return;
        };
        let sessions = self.readable.entry(origin.to_owned()).or_default();
        sessions.insert(id.to_owned());
        if meta["format"] == "cli_v3"
            && let Some(native) = id.strip_prefix("sess_")
        {
            sessions.insert(native.to_owned());
        }
    }

    pub(super) fn inventory(&mut self, ctx: &ScanContext, excluded: &[PathBuf]) {
        let mut all = ctx.clone();
        all.since_ts = None;
        for root in KiroConnector::source_roots(&all) {
            if path_is_excluded(&root.path, excluded) {
                continue;
            }
            for file in KiroConnector::session_files(&root.path) {
                let Some(id) = file.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if path_is_excluded(&file, excluded) {
                    continue;
                }
                let sidecar = KiroConnector::selected_metadata(&file, excluded);
                self.candidates
                    .entry(root.origin.source_id.clone())
                    .or_default()
                    .entry(id.to_owned())
                    .or_default()
                    .push(Candidate::V2(root.clone(), file, sidecar));
            }
        }
        for source in v3::sources::collect(&all, excluded) {
            self.candidates
                .entry(source.root.origin.source_id.clone())
                .or_default()
                .entry(source.session_id.clone())
                .or_default()
                .push(Candidate::V3(source));
        }
    }

    pub(super) fn contains(&mut self, origin: &str, id: &str) -> bool {
        if self
            .readable
            .get(origin)
            .is_some_and(|ids| ids.contains(id))
        {
            return true;
        }
        let Some(candidates) = self.candidates.get_mut(origin) else {
            return false;
        };
        // V3 stores the directory's "sess_" prefix as part of external_id.
        let mut twins = candidates.remove(id).unwrap_or_default();
        if let Some(other) = candidates.remove(&format!("sess_{id}")) {
            twins.extend(other);
        }
        for candidate in twins {
            if let Ok(Some(conv)) = candidate.read() {
                self.record(&conv);
            }
        }
        self.readable
            .get(origin)
            .is_some_and(|ids| ids.contains(id))
    }
}
