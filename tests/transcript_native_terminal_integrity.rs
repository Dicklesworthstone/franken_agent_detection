//! Final native-import and discovery callbacks cannot commit stale receipts.
#![cfg(feature = "connectors")]

use std::fs;
use std::io;
use std::path::Path;

use franken_agent_detection::transcript::discovery::{
    SelectedTranscriptDirectory, TranscriptDiscoveryEvent, TranscriptDiscoveryOptions,
    collect_transcript_directories, stream_transcript_directories,
};
use franken_agent_detection::transcript::normalized::{
    NativeTranscriptFormat, NormalizedImportOptions, NormalizedTranscriptEvent,
    stream_discovered_normalized_jsonl_files, stream_normalized_jsonl_files,
};
use franken_agent_detection::transcript::{
    SelectedTranscriptFile, TranscriptIdentity, TranscriptSource, TranscriptStatus,
};
use serde_json::{Value, json};

fn source(id: &str, provider: &str) -> TranscriptSource {
    TranscriptSource {
        identity: TranscriptIdentity {
            source_id: id.into(),
            principal_id: "archive-owner".into(),
            revision: "immutable-snapshot".into(),
            provider: provider.into(),
            provider_version: "captured-version".into(),
        },
        workspace: Some("/caller/workspace".into()),
    }
}

fn directory(path: &Path, id: &str, provider: &str) -> SelectedTranscriptDirectory {
    SelectedTranscriptDirectory {
        path: path.into(),
        source: source(id, provider),
    }
}

fn jsonl(rows: &[Value]) -> Vec<u8> {
    rows.iter()
        .map(|row| format!("{row}\n"))
        .collect::<String>()
        .into_bytes()
}

fn claude_bytes() -> Vec<u8> {
    jsonl(&[json!({
        "type":"user", "sessionId":"same-session",
        "message":{"role":"user","content":"Selected prompt"}
    })])
}

fn codex_bytes(terminal: bool) -> Vec<u8> {
    let mut rows = vec![
        json!({"type":"thread.started","thread_id":"same-session"}),
        json!({"type":"turn.started"}),
        json!({"type":"item.started","item":{
            "id":"pending-plan","type":"todo_list",
            "items":[{"text":"Deferred plan","completed":false}]
        }}),
    ];
    if terminal {
        rows.push(json!({"type":"turn.completed","usage":{
            "input_tokens":5,"cached_input_tokens":0,"output_tokens":2
        }}));
    }
    jsonl(&rows)
}

#[test]
fn normalized_end_mutation_rejects_receipts_after_immediate_and_deferred_messages() {
    for discovered in [false, true] {
        for capture in 0..3 {
            let (provider, format, bytes, expected_status) = match capture {
                0 => (
                    "claude_code",
                    NativeTranscriptFormat::ClaudeCodeProject,
                    claude_bytes(),
                    TranscriptStatus::Complete,
                ),
                1 => (
                    "codex",
                    NativeTranscriptFormat::CodexExec,
                    codex_bytes(true),
                    TranscriptStatus::Complete,
                ),
                _ => (
                    "codex",
                    NativeTranscriptFormat::CodexExec,
                    codex_bytes(false),
                    TranscriptStatus::Partial,
                ),
            };
            let tmp = tempfile::tempdir().unwrap();
            let selected_root = tmp.path().join("selected");
            let healthy_root = tmp.path().join("healthy");
            fs::create_dir(&selected_root).unwrap();
            fs::create_dir(&healthy_root).unwrap();
            let path = selected_root.join("capture.jsonl");
            let healthy = healthy_root.join("capture.jsonl");
            fs::write(&path, &bytes).unwrap();
            fs::write(&healthy, &bytes).unwrap();
            let options = NormalizedImportOptions {
                format,
                ..Default::default()
            };
            let mut messages = 0;
            let mut ends = 0;
            let mut on_event = |event| {
                assert_eq!(ends, 0, "nothing may follow the rejected terminal callback");
                match event {
                    NormalizedTranscriptEvent::Message(_) => messages += 1,
                    NormalizedTranscriptEvent::End(outcome) => {
                        assert_eq!(outcome.status, expected_status);
                        assert_eq!(outcome.messages_emitted, 1);
                        ends += 1;
                        let mut changed = bytes.clone();
                        changed.push(b'\n');
                        fs::write(&path, changed)?;
                    }
                    NormalizedTranscriptEvent::Observation(_)
                    | NormalizedTranscriptEvent::Gap(_) => {}
                }
                Ok(())
            };
            let result = if discovered {
                let files = collect_transcript_directories(
                    &[
                        directory(&selected_root, "selected", provider),
                        directory(&healthy_root, "healthy", provider),
                    ],
                    TranscriptDiscoveryOptions::default(),
                )
                .unwrap()
                .files;
                stream_discovered_normalized_jsonl_files(&files, options, &mut on_event)
            } else {
                stream_normalized_jsonl_files(
                    &[
                        SelectedTranscriptFile {
                            path: path.clone(),
                            source: source("selected", provider),
                        },
                        SelectedTranscriptFile {
                            path: healthy,
                            source: source("healthy", provider),
                        },
                    ],
                    options,
                    &mut on_event,
                )
            };
            let error = result.unwrap_err();
            assert!(error.to_string().contains("completion callback"));
            assert_eq!(messages, 1);
            assert_eq!(ends, 1);
        }
    }
}

#[test]
fn normalized_terminal_cancellation_preserves_the_original_error_after_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("capture.jsonl");
    fs::write(&path, claude_bytes()).unwrap();
    let mut ends = 0;
    let error = stream_normalized_jsonl_files(
        &[SelectedTranscriptFile {
            path: path.clone(),
            source: source("selected", "claude_code"),
        }],
        NormalizedImportOptions::default(),
        &mut |event| {
            if matches!(event, NormalizedTranscriptEvent::End(_)) {
                ends += 1;
                fs::write(&path, b"changed")?;
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "cancel native commit").into(),
                );
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "cancel native commit");
    assert_eq!(ends, 1);
}

#[cfg(unix)]
#[test]
fn normalized_discovered_end_keeps_directory_authority_when_display_path_still_matches() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("selected");
    let parked = tmp.path().join("parked");
    fs::create_dir(&root).unwrap();
    let path = root.join("capture.jsonl");
    fs::write(&path, codex_bytes(false)).unwrap();
    let original_length = fs::metadata(&path).unwrap().len();
    let files = collect_transcript_directories(
        &[directory(&root, "selected", "codex")],
        TranscriptDiscoveryOptions::default(),
    )
    .unwrap()
    .files;
    let mut ends = 0;
    let error = stream_discovered_normalized_jsonl_files(
        &files,
        NormalizedImportOptions {
            format: NativeTranscriptFormat::CodexExec,
            ..Default::default()
        },
        &mut |event| {
            if let NormalizedTranscriptEvent::End(outcome) = event {
                assert_eq!(outcome.status, TranscriptStatus::Partial);
                assert_eq!(outcome.messages_emitted, 1);
                ends += 1;
                fs::rename(&root, &parked)?;
                symlink(&parked, &root)?;
                // Ambient lookup still finds the exact same file. Only the
                // retained discovery capability detects the rebound root.
                assert_eq!(fs::metadata(&path)?.len(), original_length);
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("completion callback"));
    assert_eq!(ends, 1);
}

#[test]
fn discovery_end_changes_reject_the_receipt_and_stop_healthy_sibling_roots() {
    for mutation in 0..3 {
        let tmp = tempfile::tempdir().unwrap();
        let selected_root = tmp.path().join("selected");
        let nested = selected_root.join("nested");
        let healthy_root = tmp.path().join("healthy");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&healthy_root).unwrap();
        let path = nested.join("capture.jsonl");
        fs::write(&path, claude_bytes()).unwrap();
        fs::write(healthy_root.join("capture.jsonl"), claude_bytes()).unwrap();
        let mut files = 0;
        let mut ends = 0;
        let error = stream_transcript_directories(
            &[
                directory(&selected_root, "selected", "claude_code"),
                directory(&healthy_root, "healthy", "claude_code"),
            ],
            TranscriptDiscoveryOptions::default(),
            &mut |event| {
                assert_eq!(
                    ends, 0,
                    "a terminal callback cannot be followed by another event"
                );
                match event {
                    TranscriptDiscoveryEvent::File(_) => files += 1,
                    TranscriptDiscoveryEvent::Gap(gap) => panic!("unexpected early gap: {gap:?}"),
                    TranscriptDiscoveryEvent::End(outcome) => {
                        assert_eq!(outcome.status, TranscriptStatus::Complete);
                        ends += 1;
                        match mutation {
                            0 => fs::write(&path, b"{\"changed\":true}\n")?,
                            // The root and its admitted file are unchanged;
                            // discovery must still recheck visited directories.
                            1 => fs::write(nested.join("arrived.jsonl"), b"{}\n")?,
                            _ => {
                                fs::rename(&selected_root, tmp.path().join("parked"))?;
                                fs::create_dir(&selected_root)?;
                            }
                        }
                    }
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("completion callback"));
        assert_eq!(files, 1);
        assert_eq!(ends, 1);
    }
}

#[cfg(unix)]
#[test]
fn discovery_end_checks_file_identity_when_size_and_mtime_are_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("capture.jsonl");
    let replacement_dir = tempfile::tempdir().unwrap();
    let replacement = replacement_dir.path().join("replacement.jsonl");
    fs::write(&path, b"{\"old\":true}\n").unwrap();
    fs::write(&replacement, b"{\"new\":true}\n").unwrap();
    let original_modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(original_modified))
        .unwrap();
    let error = stream_transcript_directories(
        &[directory(tmp.path(), "selected", "claude_code")],
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            if matches!(event, TranscriptDiscoveryEvent::End(_)) {
                fs::rename(&replacement, &path)?;
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("completion callback"));
}

#[test]
fn discovery_end_cancellation_preserves_the_original_error() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("capture.jsonl");
    fs::write(&path, claude_bytes()).unwrap();
    let error = stream_transcript_directories(
        &[directory(tmp.path(), "selected", "claude_code")],
        TranscriptDiscoveryOptions::default(),
        &mut |event| {
            if matches!(event, TranscriptDiscoveryEvent::End(_)) {
                fs::write(&path, b"changed")?;
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "cancel discovery commit").into(),
                );
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(error.to_string(), "cancel discovery commit");
}
