//! The pi-family JSONL source budget is process-wide, so this target holds a
//! single test: no other test in this binary can observe a changed budget.
#![cfg(feature = "connectors")]

use std::path::Path;

use franken_agent_detection::connectors::pi_wire;
use franken_agent_detection::connectors::{
    ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use tempfile::TempDir;

const DEFAULT_BUDGET: u64 = 100 * 1024 * 1024;

fn write_session(path: &Path) -> u64 {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines = [
        r#"{"type":"session","id":"budget-session","timestamp":"2026-12-18T10:00:00.000Z","cwd":"/work/budget"}"#,
        r#"{"type":"message","id":"m1","timestamp":"2026-12-18T10:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"budgetheadneedle"}]}}"#,
        r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-18T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"budgettailneedle"}]}}"#,
    ];
    std::fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
    std::fs::metadata(path).unwrap().len()
}

/// Scan one Pi home through the real boundary scan; return the delivered
/// conversations' text and how many sources were certified complete.
fn scan(home: &Path, data_dir: &Path) -> (Vec<String>, usize) {
    let ctx = ScanContext::with_roots(
        data_dir.to_path_buf(),
        vec![ScanRoot::local(home.to_path_buf())],
        None,
    );
    let mut completed = 0_usize;
    let mut complete = |_: &SourceCompletion| -> anyhow::Result<()> {
        completed += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut complete),
    };
    let mut text = Vec::new();
    pi_wire::scan_roots_with_boundaries(
        &[(ScanRoot::local(home.to_path_buf()), None)],
        &ctx,
        "pi_agent",
        &mut hooks,
        &mut |conversation| {
            text.extend(
                conversation
                    .messages
                    .into_iter()
                    .map(|message| message.content),
            );
            Ok(())
        },
    )
    .unwrap();
    (text, completed)
}

#[test]
fn pi_family_source_budget_bounds_parse_and_scan_and_can_be_raised() {
    let root = TempDir::new().unwrap();
    let home = root.path().join(".pi/agent");
    let sessions = home.join("sessions");
    let path = sessions.join("--work-budget--/2026-12-18T10-00-00-000Z_budget.jsonl");
    let len = write_session(&path);
    let data_dir = root.path().join("data");

    // Default: the shared 100 MiB cap admits the small session.
    assert_eq!(pi_wire::pi_family_source_byte_budget(), DEFAULT_BUDGET);
    let parsed = pi_wire::parse_session_file(&path, &sessions, "pi_agent").expect("parsed");
    assert_eq!(parsed.messages.len(), 2);

    // One byte under the session: the parser refuses it and the scan neither
    // delivers nor certifies the source, so a host can report it incomplete.
    pi_wire::set_pi_family_source_byte_budget(len - 1);
    assert_eq!(pi_wire::pi_family_source_byte_budget(), len - 1);
    assert!(pi_wire::parse_session_file(&path, &sessions, "pi_agent").is_none());
    let (text, completed) = scan(&home, &data_dir);
    assert!(text.is_empty(), "{text:?}");
    assert_eq!(completed, 0);

    // Exactly the session's length: delivered whole and certified.
    pi_wire::set_pi_family_source_byte_budget(len);
    let (text, completed) = scan(&home, &data_dir);
    assert_eq!(text, ["budgetheadneedle", "budgettailneedle"]);
    assert_eq!(completed, 1);

    // Zero is clamped to one byte rather than disabling the bound.
    pi_wire::set_pi_family_source_byte_budget(0);
    assert_eq!(pi_wire::pi_family_source_byte_budget(), 1);
    assert!(pi_wire::parse_session_file(&path, &sessions, "pi_agent").is_none());

    pi_wire::set_pi_family_source_byte_budget(DEFAULT_BUDGET);
    assert!(pi_wire::parse_session_file(&path, &sessions, "pi_agent").is_some());
}
