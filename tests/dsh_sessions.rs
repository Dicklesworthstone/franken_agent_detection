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

#[test]
fn released_v0_archives_restore_legacy_messages_without_replaying_deltas() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".dsh");
    let dir = session_dir(&home);
    let header = json!({"type":"session","version":0,"id":ID,"createdAt":100,"cwd":"/work/project","delegationDepth":0,"seedLength":1});
    let records = [
        json!({"type":"user/message","seq":0,"time":101,"data":{"content":[{"type":"text","text":"Find it"}],"source":{"kind":"user"}}}),
        json!({"type":"steering/message","seq":1,"time":102,"data":{"turn":1,"message":{"id":"s1","role":"user","content":[{"type":"text","text":"Search tests"}],"source":{"kind":"user"}}}}),
        json!({"type":"steering/message","seq":2,"time":103,"data":{"turn":1,"content":[{"type":"text","text":"Ignore generated files"}],"source":{"kind":"user"}}}),
        json!({"type":"text-chunks","seq0":3,"time0":104,"data":{"turn":1,"step":1,"index":0,"texts":["stream delta"],"dt":[]}}),
        json!({"type":"assistant/message","seq":4,"time":105,"data":{"turn":1,"step":1,"provenance":{"model":"deepseek-chat","provider":"deepseek"},"usage":{"inputTokens":8,"outputTokens":3},"content":[{"type":"text","text":"Looking now"},{"type":"tool-call","id":"call-1","name":"read","arguments":"{}"}]}}),
        json!({"type":"tool/result","seq":5,"time":106,"data":{"turn":1,"step":1,"callId":"call-1","isError":true,"content":[{"type":"text","text":"File missing"}]}}),
        json!({"type":"compact/start","seq":6,"time":107,"data":{}}),
        json!({"type":"assistant/message","seq":7,"time":108,"surfaceOp":{"op":"replace","start":0,"end":5},"data":{"content":[{"type":"text","text":"model-only copy"}]}}),
        json!({"type":"user/message","seq":8,"time":109,"data":{"id":"sys","role":"user","content":[{"type":"text","text":"injected"}],"source":{"kind":"plugin","plugin":"compact"}}}),
    ];
    let body = records.iter().map(|e| format!("{e}\n")).collect::<String>();
    for compressed in [false, true] {
        let path = dir.join(if compressed {
            "session.jsonl.zstd"
        } else {
            "session.jsonl"
        });
        let first = format!("{header}\n");
        let bytes = if compressed {
            [frame(&first), frame(&body)].concat()
        } else {
            format!("{first}{body}").into_bytes()
        };
        fs::write(&path, bytes).unwrap();
        let ctx = local(&home);
        let files = DshConnector::new().discover_source_files(&ctx).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].source_path, path);
        assert_eq!(scan(&ctx).1, 1);
        let rows = DshConnector::new().scan(&ctx).unwrap();
        assert_eq!(rows.len(), 1);
        let c = &rows[0];
        assert_eq!(c.metadata["dsh"]["version"], 0);
        assert_eq!(c.external_id.as_deref(), Some(ID));
        assert_eq!(c.messages.len(), 5);
        let m = &c.messages;
        assert_eq!(
            (
                m[0].content.as_str(),
                m[1].content.as_str(),
                m[2].content.as_str()
            ),
            ("Find it", "Search tests", "Ignore generated files")
        );
        assert_eq!(m[0].extra["message_id"], format!("legacy-message:{ID}:0"));
        assert_eq!(m[0].extra["cass"]["inherited"], true);
        assert_eq!(m[1].extra["message_id"], "s1");
        assert_eq!(m[3].extra["model"], "deepseek-chat");
        assert_eq!(m[3].extra["usage"]["outputTokens"], 3);
        assert_eq!(m[3].invocations[0].call_id.as_deref(), Some("call-1"));
        assert_eq!(m[4].role, "tool");
        assert_eq!(m[4].content, "File missing");
        assert_eq!(m[4].extra["tool_call_id"], "call-1");
        assert_eq!(m[4].extra["is_error"], true);
        fs::remove_file(path).unwrap();
    }
}

const OTHER: &str = "00000000-0000-4000-8000-000000000002";
/// The reader's limit for one log: `MAX_SCAN_FILE_BYTES` on disk, and the
/// same number of bytes of decoded output.
const SCAN_BUDGET: usize = 100 << 20;

fn other_session_dir(home: &Path) -> PathBuf {
    let dir = home
        .join("sessions")
        .join("--work-other--")
        .join(format!("session-{OTHER}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A header for session `id` whose line, newline included, is `len` bytes long.
fn padded_header(id: &str, len: usize) -> String {
    let line = |pad: usize| {
        format!(
            "{}\n",
            json!({"type":"session","version":4,"id":id,"cwd":"/work/project",
            "createdAt":1767225600000_i64,"isSeeded":false,"delegationDepth":0,
            "pad":"p".repeat(pad)})
        )
    };
    let text = line(len - line(0).len());
    assert_eq!(text.len(), len);
    text
}

/// One frame with a user message of `len` bytes of text. The text goes to the
/// encoder in pieces, so the plaintext is never held whole.
fn large_prompt_frame(seq: u64, len: usize) -> Vec<u8> {
    let whole = prompt(seq, "@");
    let (start, end) = whole.split_once('@').unwrap();
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(start.as_bytes()).unwrap();
    let piece = vec![b'a'; 1 << 20];
    let mut left = len;
    while left > 0 {
        let count = left.min(piece.len());
        encoder.write_all(&piece[..count]).unwrap();
        left -= count;
    }
    encoder.write_all(end.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

/// The text lengths of every message a scan of `home` delivers, sorted, and
/// the number of completion receipts.
fn lengths(home: &Path) -> (Vec<usize>, usize) {
    let (messages, receipts) = scan(&local(home));
    let mut lengths: Vec<usize> = messages.iter().map(String::len).collect();
    lengths.sort_unstable();
    (lengths, receipts)
}

#[test]
fn decoded_output_over_the_scan_budget_is_refused_without_hiding_a_healthy_session() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".dsh");
    let neighbour = "healthy neighbour";
    fs::write(
        other_session_dir(&home).join("session.v4.jsonl.zstd"),
        [
            frame(&padded_header(OTHER, 200)),
            frame(&prompt(1, neighbour)),
        ]
        .concat(),
    )
    .unwrap();
    let path = session_dir(&home).join("session.v4.jsonl.zstd");
    let write = |texts: &[usize]| {
        let mut bytes = frame(&header(4));
        for (seq, len) in (1..).zip(texts) {
            bytes.extend(large_prompt_frame(seq, *len));
        }
        fs::write(&path, &bytes).unwrap();
        bytes.len()
    };
    let quarter = SCAN_BUDGET / 4 + (1 << 20);

    // One frame that decodes past the budget. The file is far below the size
    // limit for a log on disk, so only the decoded output can refuse it.
    let size = write(&[SCAN_BUDGET + 1]);
    assert!(size < 1 << 20, "{size} bytes on disk");
    assert_eq!(lengths(&home), (vec![neighbour.len()], 1));

    // Frames that each fit, but not together.
    write(&[quarter; 4]);
    assert_eq!(lengths(&home), (vec![neighbour.len()], 1));

    // Below the budget the whole log is read and the session completes.
    write(&[quarter; 3]);
    assert_eq!(
        lengths(&home),
        (vec![neighbour.len(), quarter, quarter, quarter], 2)
    );
}

#[test]
fn a_session_without_a_usable_header_or_over_the_size_limit_is_not_admitted() {
    const HEADER_LIMIT: usize = 1 << 20;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join(".dsh");
    let neighbour = "healthy neighbour";
    let other = other_session_dir(&home).join("session.v4.jsonl");
    fs::write(
        &other,
        format!("{}{}", padded_header(OTHER, 200), prompt(1, neighbour)),
    )
    .unwrap();
    let path = session_dir(&home).join("session.v4.jsonl");
    let body = "behind the header";
    let admitted = |path: &Path| {
        let files = DshConnector::new()
            .discover_source_files(&local(&home))
            .unwrap();
        assert!(files.iter().any(|file| file.source_path == other));
        files.iter().any(|file| file.source_path == path)
    };
    let delivered = |want_body: bool| {
        let (mut messages, receipts) = scan(&local(&home));
        messages.sort();
        let mut expected = vec![neighbour.to_owned()];
        if want_body {
            expected.insert(0, body.to_owned());
        }
        assert_eq!(messages, expected);
        receipts
    };

    // Without a header: an empty file, blank lines, or a message first.
    for (text, what) in [
        (String::new(), "an empty file"),
        ("\n \n\t\n".to_owned(), "blank lines"),
        (prompt(1, body), "a message first"),
    ] {
        fs::write(&path, &text).unwrap();
        assert!(!admitted(&path), "{what}");
        let receipts = delivered(false);
        if what == "a message first" {
            assert_eq!(receipts, 1, "{what}");
        }
    }

    // Discovery decodes at most HEADER_LIMIT bytes to find the header,
    // counting blank lines before it.
    for (header, admit) in [
        (padded_header(ID, HEADER_LIMIT - 64), true),
        (padded_header(ID, HEADER_LIMIT), true),
        (padded_header(ID, HEADER_LIMIT + 1), false),
        (
            format!(
                "{}{}",
                "\n".repeat(64),
                padded_header(ID, HEADER_LIMIT - 64)
            ),
            true,
        ),
        (
            format!(
                "{}{}",
                "\n".repeat(64),
                padded_header(ID, HEADER_LIMIT - 63)
            ),
            false,
        ),
    ] {
        let bytes = header.len();
        fs::write(&path, format!("{header}{}", prompt(1, body))).unwrap();
        assert_eq!(admitted(&path), admit, "{bytes} bytes up to the header");
        if admit {
            assert_eq!(delivered(true), 2, "{bytes} bytes up to the header");
        }
    }

    // The same readable session, once its file exceeds the limit on disk.
    fs::write(
        &path,
        format!("{}{}", padded_header(ID, 200), prompt(1, body)),
    )
    .unwrap();
    assert!(admitted(&path));
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(SCAN_BUDGET as u64 + 1)
        .unwrap();
    assert!(!admitted(&path));
    assert_eq!(scan(&local(&home)), (vec![neighbour.into()], 1));
}
