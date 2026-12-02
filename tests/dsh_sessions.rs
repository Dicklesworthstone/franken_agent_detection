//! Physical DeepSeek Harness discovery, multi-frame recovery and resume behavior.
#![cfg(feature = "dsh")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, DshConnector, Origin, ScanContext, ScanRoot, SourceCompletion, SourceScanHooks,
};
use serde_json::json;

const ID: &str = "00000000-0000-4000-8000-000000000001";
const PROJECT: &str = "--work-project--";

fn session_dir(home: &Path) -> PathBuf {
    let dir = home
        .join("sessions")
        .join(PROJECT)
        .join(format!("session-{ID}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn header(version: u64) -> String {
    format!(
        "{}\n",
        json!({"type":"session","version":version,"id":ID,
        "cwd":"/work/project","createdAt":1767225600000_i64,
        "isSeeded":false,"delegationDepth":0})
    )
}

fn prompt(seq: u64, content: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"user/message","seq":seq,"time":1767225600001_i64,"surfaceOp":"append",
        "data":{"id":format!("m-{seq}"),"role":"user","source":{"kind":"user"},
        "content":[{"type":"text","text":content}]}})
    )
}

fn frame(text: &str) -> Vec<u8> {
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

fn local(path: &Path) -> ScanContext {
    ScanContext::with_roots(
        path.to_owned(),
        vec![ScanRoot::local(path.to_owned())],
        None,
    )
}

fn scan(ctx: &ScanContext) -> (Vec<String>, usize) {
    let mut receipts = 0;
    let mut messages = Vec::new();
    let mut done = |_: &SourceCompletion| {
        receipts += 1;
        Ok(())
    };
    let mut hooks = SourceScanHooks {
        should_scan_source: None,
        on_source_complete: Some(&mut done),
    };
    DshConnector::new()
        .scan_with_source_boundaries(ctx, &mut hooks, &mut |c| {
            messages.extend(c.messages.into_iter().map(|m| m.content));
            Ok(())
        })
        .unwrap();
    (messages, receipts)
}

#[test]
fn selects_one_generation_across_all_scopes_and_rejects_future_downgrade() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".dsh");
    let dir = session_dir(&home);
    let legacy = dir.join("session.jsonl");
    fs::write(&legacy, format!("{}{}", header(1), prompt(1, "older"))).unwrap();
    fs::write(
        dir.join("session.v04.jsonl"),
        format!("{}{}", header(4), prompt(1, "scratch")),
    )
    .unwrap();
    let path = dir.join("session.v4.jsonl.zstd");
    let expected = vec!["visible prompt".to_string()];
    fs::write(
        &path,
        [frame(&header(4)), frame(&prompt(1, &expected[0]))].concat(),
    )
    .unwrap();
    for scope in [
        &home,
        &home.join("sessions"),
        &dir.parent().unwrap().to_owned(),
        &dir,
        &path,
    ] {
        let ctx = local(scope);
        let files = DshConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source_path, path);
        assert_eq!(scan(&ctx), (expected.clone(), 1));
    }
    assert_eq!(scan(&local(&legacy)), (Vec::new(), 0));
    fs::write(
        dir.join("session.v5.jsonl"),
        format!("{}{}", header(5), prompt(1, "future")),
    )
    .unwrap();
    assert!(
        DshConnector::new()
            .discover_source_files(&local(&home))
            .unwrap()
            .is_empty()
    );
    assert_eq!(scan(&local(&home)), (Vec::new(), 0));
}

#[test]
fn torn_frame_discards_every_byte_from_that_batch_and_never_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session_dir(&tmp.path().join(".dsh"));
    let path = dir.join("session.v4.jsonl.zstd");
    let first = [frame(&header(4)), frame(&prompt(1, "committed"))].concat();
    let last = frame(&prompt(2, "not yet committed"));
    // The complete plaintext of the third batch is already decodable. Its
    // checksummed frame is not durable until the last byte arrives.
    fs::write(&path, [first.as_slice(), &last[..last.len() - 1]].concat()).unwrap();
    assert_eq!(scan(&local(&path)), (vec!["committed".into()], 0));
    fs::write(&path, [first.as_slice(), last.as_slice()].concat()).unwrap();
    assert_eq!(
        scan(&local(&path)),
        (vec!["committed".into(), "not yet committed".into()], 1)
    );
    let mut bad_checksum = last;
    *bad_checksum.last_mut().unwrap() ^= 1;
    fs::write(&path, [first.as_slice(), bad_checksum.as_slice()].concat()).unwrap();
    assert_eq!(scan(&local(&path)), (Vec::new(), 0));
}

#[test]
fn unsupported_required_events_invalidate_the_entire_snapshot() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session_dir(&tmp.path().join(".dsh"));
    let path = dir.join("session.v4.jsonl");
    let text = format!("{}{}", header(4), prompt(1, "prompt before extension"));
    for (ignorable, count) in [(true, 1), (false, 0)] {
        let event = json!({"type":"extension/new-event","seq":2,"time":1767225600002_i64,"ignorable":ignorable,"data":{}});
        fs::write(&path, format!("{text}{event}\n")).unwrap();
        let (messages, receipts) = scan(&local(&path));
        assert_eq!((messages.len(), receipts), (count, count));
    }
}

#[test]
fn remote_mirror_selects_only_the_identified_sessions_store() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = session_dir(tmp.path());
    fs::write(
        dir.join("session.v4.jsonl"),
        format!("{}{}", header(4), prompt(1, "remote")),
    )
    .unwrap();
    let context = |source: &str| {
        let root = ScanRoot::remote(
            tmp.path().into(),
            Origin::remote_with_host("remote", "host"),
            None,
        )
        .with_mirrored_source_path(source);
        ScanContext::with_roots(tmp.path().into(), vec![root], None)
    };
    assert_eq!(
        scan(&context("~/.dsh/sessions")),
        (vec!["remote".into()], 1)
    );
    assert_eq!(scan(&context("~/.dsh/profiles")), (Vec::new(), 0));
}
