//! A copy into a configured local source can preserve an old source mtime.
#![cfg(all(feature = "connectors", unix))]

use franken_agent_detection::{
    Connector, OmpConnector, Origin, PiAgentConnector, ScanContext, ScanRoot,
};
use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

#[test]
fn named_local_sources_find_backdated_arrivals_with_original_identity() {
    let tmp = TempDir::new().unwrap();
    let historic = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    for (connector, store) in [
        (&PiAgentConnector::new() as &dyn Connector, ".pi"),
        (&OmpConnector::new(), ".omp"),
    ] {
        let directory = tmp.path().join(store).join("agent/sessions/project");
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("2020-01-01T00-00-00_late.jsonl");
        let held = tmp.path().join("held");
        fs::write(&held, concat!(
            "{\"type\":\"session\",\"version\":3,\"id\":\"late\",\"cwd\":\"/work\"}\n",
            "{\"type\":\"message\",\"id\":\"a\",\"message\":{\"role\":\"user\",\"content\":\"late arrival\"}}\n"
        )).unwrap();
        fs::File::options()
            .write(true)
            .open(&held)
            .unwrap()
            .set_modified(historic)
            .unwrap();
        let cutoff = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap();
        fs::rename(held, &source).unwrap();
        let mut root = ScanRoot::local(tmp.path().into());
        root.origin.source_id = "portable".into();
        let ctx = |root: ScanRoot, since| {
            ScanContext::with_roots(tmp.path().join("cass"), vec![root], Some(since))
        };
        let named = ctx(root.clone(), cutoff);
        let discovered = connector.discover_source_files(&named).unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].source_path, source);
        assert_eq!(discovered[0].origin, root.origin);
        assert_eq!(discovered[0].modified_at_ms, Some(1_600_000_000_000));
        let conversation = connector.scan(&named).unwrap().pop().unwrap();
        assert_eq!(conversation.messages[0].content, "late arrival");
        assert_eq!(conversation.source_path, source);
        // Once both timestamps have aged out, a routine incremental scan is empty.
        assert!(
            connector
                .scan(&ctx(root, cutoff + 60_000))
                .unwrap()
                .is_empty()
        );
        for origin in [Origin::local(), Origin::remote("portable")] {
            let mut ordinary = ScanRoot::local(tmp.path().into());
            ordinary.origin = origin;
            assert!(connector.scan(&ctx(ordinary, cutoff)).unwrap().is_empty());
        }
    }
}
