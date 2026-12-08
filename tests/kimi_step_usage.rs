//! Kimi reports usage at the step boundary in both storage generations.
#![cfg(feature = "connectors")]

use franken_agent_detection::{
    Connector, KimiConnector, ScanContext, ScanRoot, TokenDataSource, extract_tokens_for_agent,
};
use serde_json::{Value, json};
use std::fs;

type Observation = (String, Option<String>, [Option<i64>; 4]);

fn observed(file: &str, rows: &[Value]) -> Vec<Observation> {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("sessions/workdir/sess").join(file);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(
        &file,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let ctx = ScanContext::with_roots(temp.path().to_owned(), vec![ScanRoot::local(file)], None);
    let conversations = KimiConnector::new().scan(&ctx).unwrap();
    assert_eq!(conversations.len(), 1);
    conversations[0]
        .messages
        .iter()
        .filter_map(|m| {
            let u = extract_tokens_for_agent("kimi", &m.extra, &m.content, &m.role);
            (u.data_source == TokenDataSource::Api).then_some((
                m.content.clone(),
                u.model_name,
                [
                    u.input_tokens,
                    u.output_tokens,
                    u.cache_read_tokens,
                    u.cache_creation_tokens,
                ],
            ))
        })
        .collect()
}

#[test]
fn python_status_updates_attribute_reported_buckets_only_within_their_step() {
    let event = |kind: &str, payload: Value| json!({"message":{"type":kind,"payload":payload}});
    let usage = |input| {
        event(
            "StatusUpdate",
            json!({"context_tokens":5000,"token_usage":{
                "input_other":input,"output":3,"input_cache_read":7,"input_cache_creation":2
            }}),
        )
    };
    let found = observed(
        "wire.jsonl",
        &[
            event("TurnBegin", json!({"user_input":"hello"})),
            event("StepBegin", json!({"n":1})),
            event("ContentPart", json!({"text":"one"})),
            usage(10),
            usage(11),
            event("StepBegin", json!({"n":2})),
            usage(9000),
            event("TurnEnd", json!({})),
            event("TurnBegin", json!({"user_input":"again"})),
            event("StepBegin", json!({"n":1})),
            event(
                "ToolCall",
                json!({"id":"c","function":{"name":"Read","arguments":"{}"}}),
            ),
            usage(0),
            event("StatusUpdate", json!({"context_tokens":7000})),
        ],
    );
    assert_eq!(
        found,
        [
            ("one".into(), None, [Some(11), Some(3), Some(7), Some(2)]),
            (
                "[Tool: Read]".into(),
                None,
                [Some(0), Some(3), Some(7), Some(2)]
            ),
        ]
    );
}

#[test]
fn modern_turn_usage_before_or_after_reply_is_counted_once_per_step() {
    let event = |event: Value| json!({"type":"context.append_loop_event","event":event});
    let usage =
        |input| json!({"inputOther":input,"output":4,"inputCacheRead":2,"inputCacheCreation":1});
    let record = |scope, model, input| json!({"type":"usage.record","usageScope":scope,"model":model,"usage":usage(input)});
    let found = observed(
        "agents/main/wire.jsonl",
        &[
            json!({"type":"turn.prompt","input":"hello"}),
            event(json!({"type":"step.begin","uuid":"s1"})),
            record("turn", "tool-model", 10),
            event(
                json!({"type":"tool.call","stepUuid":"s1","name":"Read","toolCallId":"c","args":{}}),
            ),
            event(json!({"type":"step.end","uuid":"s1","usage":usage(10)})),
            record("session", "auxiliary", 900),
            record("prediction", "predictor", 901),
            event(json!({"type":"step.begin","uuid":"s2"})),
            event(
                json!({"type":"content.part","stepUuid":"s2","part":{"type":"text","text":"two"}}),
            ),
            event(json!({"type":"step.end","uuid":"s2","usage":usage(20)})),
            record("turn", "text-model", 20),
            event(json!({"type":"step.begin","uuid":"empty"})),
            record("turn", "other", 902),
            json!({"type":"turn.ended"}),
            json!({"type":"turn.prompt","input":"again"}),
            json!({"type":"usage.record","usage":{"input_tokens":903,"output_tokens":500}}),
            event(json!({"type":"content.part","part":{"type":"text","text":"unreported"}})),
        ],
    );
    assert_eq!(
        found,
        [
            (
                "[Tool: Read]".into(),
                Some("tool-model".into()),
                [Some(10), Some(4), Some(2), Some(1)]
            ),
            (
                "two".into(),
                Some("text-model".into()),
                [Some(20), Some(4), Some(2), Some(1)]
            ),
        ]
    );
}
