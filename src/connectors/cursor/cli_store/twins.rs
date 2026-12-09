//! Select a resume store when its readable transcript is absent or unusable.

use std::collections::HashMap;
use std::path::PathBuf;

use super::super::{
    AgentSourceSnapshot, CursorConnector, ScanContext, ScanRoot, SqliteSource, agent_transcripts,
};

pub(in crate::connectors::cursor) struct TranscriptTwins {
    candidates: HashMap<String, HashMap<String, Vec<agent_transcripts::Source>>>,
    usable: HashMap<(String, String), bool>,
}
impl TranscriptTwins {
    pub(in crate::connectors::cursor) fn inventory(
        ctx: &ScanContext,
        selected: &[SqliteSource],
        excluded: &[PathBuf],
    ) -> Self {
        let mut candidates = HashMap::<String, HashMap<String, Vec<_>>>::new();
        if selected
            .iter()
            .any(|s| s.database.source_path.ends_with("store.db"))
        {
            // Older transcripts can still own an ID after only its DB/WAL
            // changed. Inventory filenames; parse only an actual matching twin.
            let mut all = ctx.clone();
            all.since_ts = None;
            for source in agent_transcripts::sources(&all, excluded) {
                if source.parent_session_id.is_none() {
                    candidates
                        .entry(source.root.origin.source_id.clone())
                        .or_default()
                        .entry(source.native_session_id.clone())
                        .or_default()
                        .push(source);
                }
            }
        }
        Self {
            candidates,
            usable: HashMap::new(),
        }
    }

    pub(in crate::connectors::cursor) fn owns(
        &mut self,
        root: &ScanRoot,
        id: &str,
        excluded: &[PathBuf],
    ) -> bool {
        let key = (root.origin.source_id.clone(), id.to_owned());
        if let Some(&known) = self.usable.get(&key) {
            return known;
        }
        let Some(twins) = self
            .candidates
            .get_mut(&key.0)
            .and_then(|ids| ids.remove(id))
        else {
            return false;
        };
        let usable = twins.iter().any(|source| {
            AgentSourceSnapshot::capture(source, excluded)
                .and_then(|snapshot| {
                    snapshot.check(&source.path)?;
                    let conversation = CursorConnector::parse_agent_transcript(source, excluded)?;
                    snapshot.check(&source.path)?;
                    Ok(conversation.is_some())
                })
                .unwrap_or(false)
        });
        self.usable.insert(key, usable);
        usable
    }

    pub(in crate::connectors::cursor) fn shadows(
        &mut self,
        source: &SqliteSource,
        excluded: &[PathBuf],
    ) -> bool {
        let db = &source.database.source_path;
        db.ends_with("store.db")
            && super::remote_id(&source.root)
                .or_else(|| {
                    db.parent()?
                        .file_name()?
                        .to_str()
                        .filter(|id| super::paths::uuid(id))
                })
                .is_some_and(|id| self.owns(&source.root, id, excluded))
    }
}
