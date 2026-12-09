#![cfg(feature = "connectors")]

use std::fs;

use chrono::DateTime;
use franken_agent_detection::{Connector, CursorConnector, ScanContext, ScanRoot};
use serde_json::{Value, json};

fn instant(rfc3339: &str) -> i64 {
    DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .timestamp_millis()
}

fn wrapped(clock: &str, query: &str) -> String {
    format!("<timestamp>{clock}</timestamp>\n<user_query>\n{query}\n</user_query>")
}

fn user(text: &str) -> Value {
    json!({"role":"user","message":{"content":[{"type":"text","text":text}]}})
}

#[test]
fn native_user_times_and_titles_survive_copying_a_session_in_either_format() {
    let temp = tempfile::tempdir().unwrap();
    let transcripts = temp.path().join("projects/example/agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let first = wrapped("Thursday, Jul 23, 2026, 11:20 PM (UTC+2)", "What changed?");
    let last = wrapped(
        "Friday, Jul 24, 2026, 4:43 AM (UTC+5:30)",
        "  Show the diff",
    );
    for extension in ["jsonl", "txt"] {
        let path = transcripts.join(format!("record.{extension}"));
        let data = if extension == "jsonl" {
            [
                user(&first),
                json!({"role":"assistant","message":{"content":"A reply"}}),
                user(&last),
            ]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
        } else {
            format!("user:\n{first}\nassistant:\nA reply\nuser:\n{last}")
        };
        fs::write(&path, data).unwrap();
        let ctx = ScanContext::with_roots(temp.path().into(), vec![ScanRoot::local(path)], None);
        let conv = CursorConnector::new().scan(&ctx).unwrap().pop().unwrap();
        assert_eq!(conv.started_at, Some(instant("2026-07-23T21:20:00Z")));
        assert_eq!(conv.ended_at, Some(instant("2026-07-23T23:13:00Z")));
        assert_eq!(conv.messages[0].created_at, conv.started_at);
        assert_eq!(conv.messages[1].created_at, None);
        assert_eq!(conv.messages[2].created_at, conv.ended_at);
        assert_eq!(conv.title.as_deref(), Some("What changed?"));
        assert_eq!(conv.messages[2].content, "  Show the diff");
    }
}

#[test]
fn explicit_times_win_and_quoted_or_invalid_tags_remain_text() {
    let temp = tempfile::tempdir().unwrap();
    let transcripts = temp.path().join("projects/example/agent-transcripts");
    fs::create_dir_all(&transcripts).unwrap();
    let path = transcripts.join("bounded.jsonl");
    let native = wrapped(
        "Thursday, Jul 23, 2026, 11:20 PM (UTC-4)",
        "The primary question",
    );
    let quoted = format!("An example:\n{native}");
    let invalid = wrapped("Thursday, Jul 23, 2026, 11:20 PM (UTC+4:75)", "Incomplete");
    let mut request = user(&native);
    request["timestamp"] = json!("2026-07-23T22:01:23Z");
    request["message"]["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "type":"text","text":"Extra context"
        }));
    let records = [
        request,
        json!({"role":"assistant","content":native}),
        user(&quoted),
        user(&invalid),
        user(&native),
    ];
    fs::write(
        &path,
        records
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(temp.path().into(), vec![ScanRoot::local(path)], None);
    let conv = CursorConnector::new().scan(&ctx).unwrap().pop().unwrap();
    assert_eq!(
        conv.messages[0].created_at,
        Some(instant("2026-07-23T22:01:23Z"))
    );
    assert_eq!(
        conv.messages[0].content,
        "The primary question\nExtra context"
    );
    for (message, expected) in conv.messages[1..4].iter().zip([&native, &quoted, &invalid]) {
        assert_eq!(&message.content, expected);
        assert_eq!(message.created_at, None);
    }
    assert_eq!(
        conv.messages[4].created_at,
        Some(instant("2026-07-24T03:20:00Z"))
    );
}
