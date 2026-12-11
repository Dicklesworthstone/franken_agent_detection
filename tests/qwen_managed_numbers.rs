//! JavaScript-produced commit proofs and physical snapshot ownership bytes.
//!
//! Oracle: QwenLM/qwen-code 635a76be0bbd924ef41f606ed6e7fb63ee0af200,
//! managed-session-records.ts::canonicalManagedSessionJson and
//! utils/local-managed-journal-snapshot.ts::localJournalPhysicalPrefix.
#![cfg(feature = "qwen-managed")]

use std::fs;
use std::path::PathBuf;

use franken_agent_detection::{Connector, QwenConnector, ScanContext, ScanRoot};
use serde_json::Value;
use tempfile::TempDir;

struct Store {
    directory: TempDir,
    runtime: PathBuf,
    journal: PathBuf,
    bytes: String,
}

impl Store {
    fn new(compacted: bool) -> Self {
        let oracle: Value =
            serde_json::from_str(include_str!("fixtures/qwen_managed_numbers.json")).unwrap();
        let directory = TempDir::new().unwrap();
        let runtime = directory.path().join(".qwen");
        let store = &oracle["store"];
        for (path, content) in store["files"].as_object().unwrap() {
            let path = runtime.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content.as_str().unwrap()).unwrap();
        }
        let journal = runtime.join(format!(
            "projects/-workspace-qwen-numbers/chats/{}.jsonl",
            store["session_id"].as_str().unwrap()
        ));
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let key = if compacted {
            "snapshot_journal"
        } else {
            "journal"
        };
        let bytes = store[key].as_str().unwrap().to_owned();
        fs::write(&journal, &bytes).unwrap();
        Self {
            directory,
            runtime,
            journal,
            bytes,
        }
    }

    fn context(&self) -> ScanContext {
        ScanContext::with_roots(
            self.directory.path().join("unused-state"),
            vec![ScanRoot::local(self.runtime.clone())],
            None,
        )
    }

    fn assert_failed_without_delivery(&self) {
        let mut delivered = 0;
        let result = QwenConnector::new().scan_with_callback(&self.context(), &mut |_| {
            delivered += 1;
            Ok(())
        });
        assert!(result.is_err(), "invalid number proof reported success");
        assert_eq!(delivered, 0, "invalid proof exposed partial history");
    }
}

#[test]
fn finite_numbers_preserve_committed_history_in_journals_and_snapshot_pages() {
    for compacted in [false, true] {
        let store = Store::new(compacted);
        let connector = QwenConnector::new();
        let conversations = connector.scan(&store.context()).unwrap();
        assert_eq!(conversations.len(), 1);
        let conversation = &conversations[0];
        assert_eq!(conversation.messages.len(), 2);
        assert_eq!(
            conversation.messages[0].content,
            "A question before a fractional cancellation target"
        );
        assert_eq!(
            conversation.messages[1].content,
            "The verified history remains readable"
        );
        assert_eq!(
            conversation.metadata["managed_session"]["committed_sequence"],
            3
        );
        assert_eq!(
            conversation.metadata["managed_session"]["journal_storage"],
            if compacted {
                "snapshot_pages_v1"
            } else {
                "jsonl"
            }
        );
        assert_eq!(conversation.source_path, store.journal);
        let sources = connector.discover_source_files(&store.context()).unwrap();
        assert!(
            sources
                .iter()
                .any(|source| source.source_path == store.journal)
        );
        assert_eq!(fs::read_to_string(&store.journal).unwrap(), store.bytes);
    }
}

#[test]
fn changing_a_fractional_event_still_invalidates_its_commit_proof() {
    let store = Store::new(false);
    let changed = store
        .bytes
        .replace("\"target\":{\"2\":0.25", "\"target\":{\"2\":0.5");
    assert_ne!(changed, store.bytes, "oracle no longer contains the target");
    fs::write(&store.journal, changed).unwrap();
    store.assert_failed_without_delivery();
}

#[test]
fn changing_a_fractional_header_still_invalidates_snapshot_ownership() {
    let store = Store::new(true);
    let changed = store
        .bytes
        .replace("\"measured\":{\"2\":0.25", "\"measured\":{\"2\":0.5");
    assert_ne!(changed, store.bytes, "oracle no longer contains the header");
    fs::write(&store.journal, changed).unwrap();
    store.assert_failed_without_delivery();
}
