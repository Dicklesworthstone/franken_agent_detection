//! Complete Qwen histories recovered from native compacted journal snapshots.
#![cfg(feature = "qwen-managed")]

#[path = "support/qwen_managed_fixture.rs"]
mod fixture;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use fixture::{
    COMMIT, EVENT, Fixture, JournalSnapshot, SESSION_ID, message_ids, record, text_record,
};
use franken_agent_detection::token_extraction::{TokenDataSource, extract_tokens_for_agent};
use franken_agent_detection::{
    Connector, DiscoveredSourceRole, Origin, QwenConnector, ScanContext, ScanRoot,
};
use serde_json::{Value, json};

const CUTOFF: i64 = 1_791_633_600_000;

fn compacted() -> (Fixture, JournalSnapshot, Value) {
    let mut fixture = Fixture::new();
    let body = fixture.add_message(text_record("user", None, "user", "Frozen question"));
    let snapshot = fixture.compact_prefix(512, std::slice::from_ref(&body));
    (fixture, snapshot, body)
}

fn assert_failed_without_delivery(fixture: &Fixture) {
    let before = fixture.snapshot();
    let mut delivered = 0;
    let result =
        QwenConnector::new().scan_with_callback(&fixture.context(&fixture.path), &mut |_| {
            delivered += 1;
            Ok(())
        });
    assert!(result.is_err(), "corrupt snapshot reported success");
    assert_eq!(delivered, 0, "corrupt snapshot delivered partial history");
    assert_eq!(fixture.snapshot(), before, "reader modified its source");
}

fn set_modified(path: &Path, millis: i64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_millis(u64::try_from(millis).unwrap()))
        .unwrap();
}

fn append(path: &Path, bytes: &[u8]) {
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn multi_page_prefix_and_tail_restore_identical_messages_tools_usage_branches_and_title() {
    let mut fixture = Fixture::new();
    let user = fixture.add_message(text_record("u", None, "user", "Inspect the source"));
    let mut assistant = record(
        "tool-call",
        Some("u"),
        "assistant",
        &[
            json!({"thought":true,"text":"Read before editing"}),
            json!({"functionCall":{"id":"call-1","name":"read_file","args":{"absolute_path":"/home/remote/project/lib.rs"}}}),
        ],
    );
    assistant["model"] = json!("qwen3-coder-plus");
    assistant["usageMetadata"] = json!({
        "promptTokenCount":100,"candidatesTokenCount":20,"totalTokenCount":120,
        "cachedContentTokenCount":5,"thoughtsTokenCount":2,
    });
    let assistant = fixture.add_message(assistant);
    let tool = fixture.add_message(record(
        "tool-result",
        Some("tool-call"),
        "tool_result",
        &[json!({"functionResponse":{"id":"call-1","name":"read_file",
            "response":{"output":"pub fn recovered() {}"}}})],
    ));
    let abandoned = fixture.add_message(text_record(
        "abandoned",
        Some("tool-result"),
        "assistant",
        "An abandoned answer",
    ));
    let prefix_title = fixture.add_title("Title retained by compaction");
    let mut snapshot =
        fixture.compact_prefix(512, &[user, assistant, tool, abandoned, prefix_title]);
    assert!(snapshot.pages.len() > 1);
    let revision = fixture.add_message(text_record(
        "revision",
        Some("tool-result"),
        "user",
        "Try a different explanation",
    ));
    let answer = fixture.add_message(text_record(
        "answer",
        Some("revision"),
        "assistant",
        "The recovered source is intact 🦀",
    ));
    let title = fixture.add_title("Latest title from the committed tail");
    // `Fixture.rows` and add_message stay logical: this is the independent
    // uncompacted result for exactly the same original records and commits.
    let original = fixture.scan().remove(0);
    snapshot.write(&fixture);
    let before = fixture.snapshot();
    let connector = QwenConnector::new();
    let context = fixture.context(&fixture.path);
    let conversations = connector.scan(&context).unwrap();
    assert_eq!(conversations.len(), 1);
    let recovered = &conversations[0];
    assert_eq!(
        serde_json::to_value(&recovered.messages).unwrap(),
        serde_json::to_value(&original.messages).unwrap(),
    );
    assert_eq!(
        message_ids(recovered),
        ["u", "tool-call", "tool-result", "revision", "answer"]
    );
    assert_eq!(recovered.title, original.title);
    assert_eq!(recovered.workspace, original.workspace);
    assert_eq!(recovered.started_at, original.started_at);
    assert_eq!(recovered.ended_at, original.ended_at);
    assert_eq!(recovered.external_id.as_deref(), Some(SESSION_ID));
    assert_eq!(recovered.metadata["format"], "managed_jsonl_v1");
    assert_eq!(
        recovered.metadata["managed_session"]["committed_sequence"],
        8
    );
    assert_eq!(
        recovered.metadata["managed_session"]["title_source"],
        "manual"
    );
    let message = &recovered.messages[1];
    assert_eq!(message.invocations[0].call_id.as_deref(), Some("call-1"));
    let usage = extract_tokens_for_agent("qwen", &message.extra, &message.content, &message.role);
    assert_eq!(usage.data_source, TokenDataSource::Api);
    assert_eq!(usage.total_tokens(), Some(120));
    assert!(
        recovered.messages[2]
            .content
            .contains("pub fn recovered() {}")
    );

    let sources = connector.discover_source_files(&context).unwrap();
    let mut expected = BTreeSet::from([
        fixture.path.clone(),
        fixture.resource_path(&snapshot.manifest_ref),
    ]);
    for reference in snapshot
        .pages
        .iter()
        .chain(snapshot.manifest["resources"].as_array().unwrap())
        .chain([&revision, &answer, &title])
    {
        expected.insert(fixture.resource_path(reference));
    }
    assert_eq!(
        sources
            .iter()
            .map(|source| source.source_path.clone())
            .collect::<BTreeSet<_>>(),
        expected
    );
    for source in &sources {
        assert!(source.required_for_reconstruction);
        if source.source_path != fixture.path {
            assert_eq!(source.role, DiscoveredSourceRole::MetadataSidecar);
        }
    }
    assert_eq!(fixture.snapshot(), before);
}

#[test]
fn older_headers_and_large_ownership_rows_keep_the_producer_byte_order() {
    let mut fixture = Fixture::new();
    fixture.rows[0]["version"] = json!("v".repeat(160 * 1024));
    fixture.rows[1]["managedSession"]
        .as_object_mut()
        .unwrap()
        .remove("minimumReader");
    let body = fixture.add_message(text_record("user", None, "user", "Older managed history"));
    let snapshot = fixture.compact_prefix(64 * 1024, &[body]);
    assert!(snapshot.pages.len() > 1);
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["user"]);
    assert_eq!(
        conversations[0].messages[0].content,
        "Older managed history"
    );
}

#[test]
fn pending_and_torn_compacted_tails_are_neither_history_nor_dependencies() {
    let (mut fixture, mut snapshot, _) = compacted();
    fixture.add_message(text_record(
        "answer",
        Some("user"),
        "assistant",
        "Committed answer",
    ));
    let pending = fixture.add_message(text_record(
        "pending",
        Some("answer"),
        "assistant",
        "Not committed",
    ));
    assert_eq!(fixture.rows.last().unwrap()["subtype"], COMMIT);
    fixture.rows.pop();
    snapshot.write(&fixture);
    append(&fixture.path, b"{\"managedSession\":");
    // A pending resource is not needed even if it disappears before reading.
    fs::remove_file(fixture.resource_path(&pending)).unwrap();
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["user", "answer"]);
    assert_eq!(
        conversations[0].metadata["managed_session"]["committed_sequence"],
        2
    );
    assert_eq!(
        conversations[0].metadata["managed_session"]["uncommitted_records"],
        2
    );
    let sources = QwenConnector::new()
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap();
    assert!(
        !sources
            .iter()
            .any(|source| source.source_path == fixture.resource_path(&pending))
    );
}

#[test]
fn missing_or_corrupt_pages_cannot_silently_emit_only_the_physical_tail() {
    for missing in [false, true] {
        let (mut fixture, mut snapshot, _) = compacted();
        fixture.add_message(text_record(
            "answer",
            Some("user"),
            "assistant",
            "Visible tail",
        ));
        snapshot.write(&fixture);
        assert_eq!(message_ids(&fixture.scan()[0]), ["user", "answer"]);
        let page = fixture.resource_path(&snapshot.pages[0]);
        if missing {
            fs::remove_file(page).unwrap();
        } else {
            let mut bytes = fs::read(&page).unwrap();
            bytes[0] ^= 1; // Preserve the length while violating content identity.
            fs::write(page, bytes).unwrap();
        }
        assert_failed_without_delivery(&fixture);
    }
}

#[test]
fn page_order_aggregate_and_commit_proofs_are_independently_enforced() {
    for field in [
        "pages",
        "byteLength",
        "digest",
        "committedSequence",
        "lastCommitDigest",
        "lastRecordUuid",
        "scope",
    ] {
        let (fixture, mut snapshot, _) = compacted();
        assert_eq!(fixture.scan().len(), 1);
        match field {
            "pages" => snapshot.manifest["pages"].as_array_mut().unwrap().reverse(),
            "byteLength" => snapshot.manifest[field] = json!(snapshot.prefix.len() + 1),
            "digest" | "lastCommitDigest" => snapshot.manifest[field] = json!("0".repeat(64)),
            "committedSequence" => snapshot.manifest[field] = json!(2),
            "lastRecordUuid" => snapshot.manifest[field] = json!("a-different-commit-record"),
            "scope" => snapshot.manifest["sessionKey"]["workspaceId"] = json!("another-workspace"),
            _ => unreachable!(),
        }
        // The manifest itself is freshly content-addressed, so rejection must
        // come from the inner source/proof contract rather than its raw hash.
        snapshot.write(&fixture);
        assert_failed_without_delivery(&fixture);
    }
}

#[test]
fn ownership_and_header_must_match_the_frozen_original_prefix() {
    for header in [false, true] {
        let (mut fixture, mut snapshot, _) = compacted();
        assert_eq!(fixture.scan().len(), 1);
        if header {
            fixture.rows[1]["managedSession"]["createdBy"] = json!("different-owner");
        } else {
            fixture.rows[0]["version"] = json!("different-ownership-row");
        }
        snapshot.write(&fixture);
        assert_failed_without_delivery(&fixture);
    }
}

#[test]
fn frozen_prefix_must_end_at_a_complete_commit_and_tail_must_continue_its_chain() {
    for pending_prefix in [false, true] {
        let (mut fixture, mut snapshot, _) = compacted();
        fixture.add_message(text_record(
            "answer",
            Some("user"),
            "assistant",
            "Tail answer",
        ));
        snapshot.write(&fixture);
        assert_eq!(fixture.scan().len(), 1);
        if pending_prefix {
            let event = fixture
                .rows
                .iter()
                .rev()
                .find(|row| row["subtype"] == EVENT)
                .unwrap();
            let mut prefix = snapshot.prefix.clone();
            serde_json::to_writer(&mut prefix, event).unwrap();
            prefix.push(b'\n');
            snapshot.replace_prefix(&fixture, &prefix, 512);
        } else {
            fixture.rows.last_mut().unwrap()["managedSession"]["previousCommitDigest"] =
                Value::Null;
        }
        snapshot.write(&fixture);
        assert_failed_without_delivery(&fixture);
    }
}

#[test]
fn compacted_retained_resources_are_required_even_when_they_are_not_messages() {
    let (fixture, snapshot, _) = compacted();
    assert_eq!(fixture.scan().len(), 1);
    let definition = &snapshot.manifest["resources"][0];
    assert_eq!(definition["kind"], "managed-definition");
    fs::remove_file(fixture.resource_path(definition)).unwrap();
    assert_failed_without_delivery(&fixture);
}

#[test]
fn committed_tail_closure_follows_declared_dependencies_and_ignores_opaque_json() {
    let (mut fixture, mut snapshot, _) = compacted();
    let nested = fixture.put_json("skills", "managed-session-skills", &json!({"skills":[]}));
    let definition = fixture.put_json(
        "tail-definition",
        "managed-definition",
        &json!({"sessionSkillsRef":nested}),
    );
    let nonexistent = json!({"resourceId":"not-a-dependency","kind":"managed-input","schemaVersion":1,
        "byteLength":12,"digest":"0".repeat(64)});
    let arguments = fixture.put_json(
        "tail-args",
        "managed-tool-arguments",
        &json!({"example":nonexistent}),
    );
    fixture.commit(&[
        (
            "tool.intent",
            json!({"executionCallId":"execution-1","batchId":"batch-1","ordinal":0,
            "toolDefinitionRef":definition,"argsRef":arguments,"outcomeSource":"host"}),
        ),
        (
            "cancel.requested",
            json!({"requestId":"cancel-1","target":nonexistent,
            "reason":"User data can resemble a ref","requestedBy":"user"}),
        ),
    ]);
    fixture.add_message(text_record(
        "answer",
        Some("user"),
        "assistant",
        "Completed tail",
    ));
    snapshot.write(&fixture);
    let conversations = fixture.scan();
    assert_eq!(message_ids(&conversations[0]), ["user", "answer"]);
    let sources = QwenConnector::new()
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap();
    assert!(
        sources
            .iter()
            .any(|source| source.source_path == fixture.resource_path(&nested))
    );
    assert!(
        !sources
            .iter()
            .any(|source| source.source_path == fixture.resource_path(&nonexistent))
    );
    fs::remove_file(fixture.resource_path(&nested)).unwrap();
    assert_failed_without_delivery(&fixture);
}

#[test]
fn tail_resource_ids_cannot_change_kind_from_the_retained_prefix() {
    let (mut fixture, mut snapshot, body) = compacted();
    let conflicting = fixture.put_json(
        body["resourceId"].as_str().unwrap(),
        "managed-tool-arguments",
        &json!({}),
    );
    let definition = fixture.rows[1]["managedSession"]["definitionRef"].clone();
    fixture.commit(&[(
        "tool.intent",
        json!({
            "executionCallId":"execution-1","batchId":"batch-1","ordinal":0,
            "toolDefinitionRef":definition,"argsRef":conflicting,"outcomeSource":"host",
        }),
    )]);
    snapshot.write(&fixture);
    assert_failed_without_delivery(&fixture);
}

#[test]
fn snapshot_pages_and_nonprojected_resources_participate_in_incremental_freshness() {
    let (fixture, snapshot, _) = compacted();
    let connector = QwenConnector::new();
    let sources = connector
        .discover_source_files(&fixture.context(&fixture.path))
        .unwrap();
    for source in &sources {
        // The cutoff is inclusive with a one-second tolerance.
        set_modified(&source.source_path, CUTOFF - 2_000);
    }
    let mut context = fixture.context(&fixture.runtime);
    context.since_ts = Some(CUTOFF);
    assert!(connector.scan(&context).unwrap().is_empty());
    for reference in [&snapshot.pages[0], &snapshot.manifest["resources"][0]] {
        let path = fixture.resource_path(reference);
        set_modified(&path, CUTOFF + 2_000);
        assert_eq!(connector.scan(&context).unwrap().len(), 1);
        set_modified(&path, CUTOFF - 2_000);
        assert!(connector.scan(&context).unwrap().is_empty());
    }
    let missing_page = fixture.resource_path(&snapshot.pages[0]);
    fs::remove_file(&missing_page).unwrap();
    let mut event = fixture.context(&missing_page);
    event.since_ts = Some(CUTOFF);
    // The exact removal event still owns the old journal and exposes damage.
    assert!(connector.scan(&event).is_err());
}

#[test]
fn snapshot_changes_during_progress_or_delivery_require_retry() {
    let (fixture, snapshot, _) = compacted();
    let page = fixture.resource_path(&snapshot.pages[0]);
    let context = fixture
        .context(&fixture.path)
        .with_progress_tick(Arc::new(move || {
            append(&page, b" ");
        }));
    let mut delivered = 0;
    let result = QwenConnector::new().scan_with_callback(&context, &mut |_| {
        delivered += 1;
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(delivered, 0);

    let (fixture, snapshot, _) = compacted();
    let manifest = fixture.resource_path(&snapshot.manifest_ref);
    let mut delivered = 0;
    let result =
        QwenConnector::new().scan_with_callback(&fixture.context(&fixture.path), &mut |_| {
            delivered += 1;
            append(&manifest, b" ");
            Ok(())
        });
    assert!(result.is_err());
    assert_eq!(delivered, 1);
}

#[test]
fn excluded_snapshot_dependencies_omit_the_entire_bundle() {
    const PROBE: &str = "FAD_QWEN_SNAPSHOT_EXCLUSION_JOURNAL";
    if let Some(path) = std::env::var_os(PROBE).map(PathBuf::from) {
        let context = ScanContext::with_roots(PathBuf::new(), vec![ScanRoot::local(path)], None);
        let connector = QwenConnector::new();
        assert!(connector.scan(&context).unwrap().is_empty());
        assert!(
            connector
                .discover_source_files(&context)
                .unwrap()
                .is_empty()
        );
        return;
    }
    let (fixture, snapshot, _) = compacted();
    assert_eq!(fixture.scan().len(), 1);
    for reference in [
        &snapshot.manifest_ref,
        &snapshot.pages[0],
        &snapshot.manifest["resources"][0],
    ] {
        let excluded = fixture.resource_path(reference);
        let result = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "excluded_snapshot_dependencies_omit_the_entire_bundle",
            ])
            .env(PROBE, &fixture.path)
            .env("CASS_EXCLUDE_PATHS", &excluded)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}: {}{}",
            excluded.display(),
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
}

#[test]
fn complete_remote_runtime_copies_recover_snapshots_but_transcript_only_copies_cannot() {
    let (fixture, snapshot, _) = compacted();
    let connector = QwenConnector::new();
    for (path, selected) in [
        (fixture.runtime.as_path(), "~/.qwen/"),
        (fixture.root.path(), "~/"),
    ] {
        let root = ScanRoot::remote(path.to_path_buf(), Origin::remote("snapshot-copy"), None)
            .with_mirrored_source_path(selected)
            .with_rewrite("/home/remote", "/mapped");
        let context = ScanContext::with_roots(PathBuf::new(), vec![root], None);
        let conversations = connector.scan(&context).unwrap();
        assert_eq!(message_ids(&conversations[0]), ["user"]);
        assert_eq!(
            conversations[0].workspace.as_deref(),
            Some(Path::new("/mapped/project"))
        );
        let sources = connector.discover_source_files(&context).unwrap();
        assert!(
            sources
                .iter()
                .any(|source| source.source_path == fixture.resource_path(&snapshot.pages[0]))
        );
        assert!(
            sources
                .iter()
                .all(|source| source.origin == Origin::remote("snapshot-copy"))
        );
    }
    let root = ScanRoot::remote(
        fixture.path.parent().unwrap().to_path_buf(),
        Origin::remote("snapshot-copy"),
        None,
    )
    .with_mirrored_source_path(format!(
        "~/.qwen/projects/-home-remote-project/chats/{SESSION_ID}.jsonl"
    ));
    let context = ScanContext::with_roots(PathBuf::new(), vec![root], None);
    let sources = connector.discover_source_files(&context).unwrap();
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].source_path, fixture.path);
    let error = connector.scan(&context).unwrap_err();
    assert!(format!("{error:#}").contains("runtime/resources"));
}
