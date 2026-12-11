#![cfg(feature = "connectors")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    BonsaiConnector, Connector, DiscoveredSourceRole, PiAgentConnector, ScanContext, ScanRoot,
    TokenDataSource, extract_tokens_for_agent,
};
use serde_json::json;
use tempfile::TempDir;

const STEM: &str = "2026-01-02T03-04-05-678Z_01234567-89ab-4cde-8f01-23456789abcd";

fn archive(base: &Path) -> PathBuf {
    let directory = base.join("Bonsai/config/agent/sessions/--project--");
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("{STEM}.jsonl"));
    fs::write(&path, include_bytes!("../fixtures/bonsai/v4.jsonl")).unwrap();
    path
}

fn context(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.to_owned(),
        vec![ScanRoot::local(root.to_owned())],
        None,
    )
}

#[test]
fn archived_v4_turns_preserve_branch_identity_calls_usage_and_source_lines() {
    let tmp = TempDir::new().unwrap();
    let path = archive(tmp.path());
    let connector = BonsaiConnector::new();
    for selected in [tmp.path(), path.parent().unwrap(), path.as_path()] {
        let ctx = context(selected);
        let files = connector.discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source_path, path);
        assert_eq!(files[0].role, DiscoveredSourceRole::PrimarySessionLog);
        let sessions = connector.scan(&ctx).unwrap();
        assert_eq!(sessions.len(), 1);
        let conversation = &sessions[0];
        assert_eq!(conversation.external_id, Some(format!("bonsai:{STEM}:1")));
        assert_eq!(conversation.agent_slug, "bonsai");
        assert_eq!(
            conversation.workspace.as_deref(),
            Some(Path::new("/project"))
        );
        assert_eq!(conversation.title.as_deref(), Some("Review notes"));
        assert_eq!(conversation.metadata["store"]["format_version"], 4);
        assert_eq!(conversation.metadata["parent_session"], "previous");
        assert_eq!(conversation.metadata["tree"]["active_leaf_id"], "s");
        assert_eq!(conversation.messages.len(), 6);
        let m: Vec<_> = conversation
            .messages
            .iter()
            .filter(|message| message.extra["cass"]["entry_kind"] != "usage")
            .collect();
        assert_eq!(m[0].content, "What changed?");
        assert_eq!(m[0].extra["cass"]["source_line"], 2);
        assert_eq!(m[1].invocations[0].call_id.as_deref(), Some("tc"));
        assert_eq!(m[1].invocations[0].name, "read");
        let usage = extract_tokens_for_agent("bonsai", &m[1].extra, &m[1].content, &m[1].role);
        assert_eq!(usage.data_source, TokenDataSource::Suppressed);
        assert_eq!(usage.model_name.as_deref(), Some("model-1"));
        assert_eq!(usage.tool_call_count, 1);
        let bill = &conversation.messages[2];
        assert_eq!(bill.extra["id"], "bill");
        assert_eq!(bill.extra["entryId"], "a");
        assert_eq!(bill.extra["cass"]["source_line"], 3);
        assert!(bill.created_at.is_none());
        let usage = extract_tokens_for_agent("bonsai", &bill.extra, &bill.content, &bill.role);
        assert_eq!(usage.data_source, TokenDataSource::Api);
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(11), Some(3))
        );
        assert_eq!(m[2].role, "tool");
        assert_eq!(m[2].extra["message"]["toolCallId"], "tc");
        assert_eq!(m[3].content, "[compaction] Searchable summary");
        assert_eq!(m[4].extra["cass"]["on_active_branch"], false);
        assert!(
            !serde_json::to_string(conversation)
                .unwrap()
                .contains("PRIVATE_")
        );
    }
}

#[test]
fn migrated_twin_owns_even_an_exact_archive_selection_and_other_pi_providers_skip_it() {
    let tmp = TempDir::new().unwrap();
    let path = archive(tmp.path());
    let pi = PiAgentConnector::new();
    assert!(
        pi.discover_source_files(&context(&path))
            .unwrap()
            .is_empty()
    );
    assert!(pi.scan(&context(&path)).unwrap().is_empty());
    let db = path.with_extension("sqlite");
    fs::write(&db, []).unwrap();
    for selected in [tmp.path(), path.as_path()] {
        let files = BonsaiConnector::new()
            .discover_source_files(&context(selected))
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source_path, db);
        assert_eq!(files[0].role, DiscoveredSourceRole::SqliteDatabase);
    }
    let foreign = tmp.path().join(format!("{STEM}.jsonl"));
    fs::copy(&path, &foreign).unwrap();
    assert!(
        BonsaiConnector::new()
            .scan(&context(&foreign))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn incomplete_append_is_ignored_but_invalid_committed_transaction_discards_the_session() {
    let tmp = TempDir::new().unwrap();
    let path = archive(tmp.path());
    let connector = BonsaiConnector::new();
    let event = json!({"kind":"entry","seq":11,"id":"tail","parentId":"s","timestamp":1767323045699_i64,
        "type":"message","message":{"role":"user","content":"Uncommitted"}});
    let batch = json!([event, {"kind":"usage","id":"bill","seq":12}]);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(file, "{batch}").unwrap();
    let sessions = connector.scan(&context(&path)).unwrap();
    assert_eq!(sessions[0].messages.len(), 6);
    assert_eq!(
        connector.store_diagnostics(&context(&path))[0].code,
        "torn_final_marker"
    );
    writeln!(file).unwrap();
    let mut delivered = Vec::new();
    let result = connector.scan_with_callback(&context(&path), &mut |c| {
        delivered.push(c);
        Ok(())
    });
    assert!(result.is_err());
    assert!(delivered.is_empty());
}

#[test]
fn migration_during_archive_scan_requires_retry_before_delivery() {
    let tmp = TempDir::new().unwrap();
    let path = archive(tmp.path());
    let db = path.with_extension("sqlite");
    let ctx = context(&path).with_progress_tick(std::sync::Arc::new(move || {
        fs::write(&db, []).unwrap();
    }));
    let mut emitted = 0;
    let result = BonsaiConnector::new().scan_with_callback(&ctx, &mut |_| {
        emitted += 1;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(emitted, 0);
}

#[test]
fn overlapping_roots_keep_the_archive_once_and_unrelated_sidecars_do_not_refresh_it() {
    let tmp = TempDir::new().unwrap();
    let path = archive(tmp.path());
    let ctx = ScanContext::with_roots(
        tmp.path().to_owned(),
        vec![
            ScanRoot::local(tmp.path().to_owned()),
            ScanRoot::local(path.clone()),
        ],
        None,
    );
    let connector = BonsaiConnector::new();
    assert_eq!(connector.scan(&ctx).unwrap().len(), 1);
    let epoch = std::time::UNIX_EPOCH;
    fs::File::open(&path)
        .unwrap()
        .set_modified(epoch + std::time::Duration::from_secs(100))
        .unwrap();
    fs::write(path.with_file_name("doc-2.jsonl"), []).unwrap();
    let ctx = ScanContext {
        since_ts: Some(1_000_000),
        ..ctx
    };
    assert!(connector.discover_source_files(&ctx).unwrap().is_empty());
    assert!(connector.scan(&ctx).unwrap().is_empty());
}
