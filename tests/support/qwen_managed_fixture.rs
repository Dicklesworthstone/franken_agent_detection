//! Producer-shaped Qwen Managed Session fixtures.
//!
//! Oracle: QwenLM/qwen-code 635a76be0bbd924ef41f606ed6e7fb63ee0af200,
//! managed-session-storage.ts, managed-session-records.ts and
//! managed-session-message-projection.ts.
#![allow(dead_code)] // Shared builders serve separate integration test suites.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::{
    Connector, NormalizedConversation, QwenConnector, ScanContext, ScanRoot,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

pub const SESSION_ID: &str = "47c09e1e-9b87-401c-bdeb-6c357ab925f9";
pub const HEADER: &str = "managed_session_header_v1";
pub const EVENT: &str = "managed_session_event_v1";
pub const COMMIT: &str = "managed_session_commit_v1";

pub fn record(id: &str, parent: Option<&str>, kind: &str, parts: &[Value]) -> Value {
    json!({
        "uuid":id,"parentUuid":parent,"sessionId":SESSION_ID,"type":kind,
        "timestamp":"2026-10-10T12:00:00.000Z","cwd":"/home/remote/project","version":"0.19.0",
        "message":{"role":if kind=="assistant" {"model"} else {"user"},"parts":parts},
    })
}

pub fn text_record(id: &str, parent: Option<&str>, kind: &str, text: &str) -> Value {
    record(id, parent, kind, &[json!({"text":text})])
}

pub fn system_record(id: &str, parent: Option<&str>, subtype: &str, payload: Value) -> Value {
    let mut value = record(id, parent, "system", &[]);
    value.as_object_mut().unwrap().remove("message");
    value["subtype"] = json!(subtype);
    value["systemPayload"] = payload;
    value
}

pub fn canonical_digest(value: &Value) -> String {
    // The producer recursively sorts object keys by JavaScript UTF-16 order.
    // Test journals use safe integer envelope numbers; bodies may use floats.
    fn encode(value: &Value) -> String {
        match value {
            Value::Object(object) => {
                let mut keys: Vec<_> = object.keys().collect();
                keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
                format!(
                    "{{{}}}",
                    keys.into_iter()
                        .map(|key| format!(
                            "{}:{}",
                            serde_json::to_string(key).unwrap(),
                            encode(&object[key])
                        ))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            }
            Value::Array(values) => format!(
                "[{}]",
                values.iter().map(encode).collect::<Vec<_>>().join(",")
            ),
            _ => serde_json::to_string(value).unwrap(),
        }
    }
    digest(encode(value).as_bytes())
}

fn digest(bytes: &[u8]) -> String {
    let mut result = String::with_capacity(64);
    for byte in Sha256::digest(bytes).iter() {
        write!(&mut result, "{byte:02x}").unwrap();
    }
    result
}

pub struct Fixture {
    pub root: TempDir,
    pub runtime: PathBuf,
    pub path: PathBuf,
    pub rows: Vec<Value>,
    committed: u64,
    previous_digest: Value,
    next_resource: u64,
}

impl Fixture {
    pub fn new() -> Self {
        let root = TempDir::new().unwrap();
        let runtime = root.path().join(".qwen");
        let path = runtime.join(format!(
            "projects/-home-remote-project/chats/{SESSION_ID}.jsonl"
        ));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut fixture = Self {
            root,
            runtime,
            path,
            rows: Vec::new(),
            committed: 0,
            previous_digest: Value::Null,
            next_resource: 1,
        };
        let definition = fixture.put_json(
            "definition",
            "managed-definition",
            &json!({"name":"fixture"}),
        );
        let snapshot = fixture.put_json(
            "root",
            "managed-root-snapshot",
            &json!({"cwd":"/home/remote/project"}),
        );
        let mut engine = system_record(
            "engine",
            None,
            "session_execution_engine",
            json!({"engine":"managed"}),
        );
        engine["version"] = json!("0.19.0");
        fixture.rows.push(engine);
        fixture.push_envelope(
            HEADER,
            json!({
                "formatVersion":1,"minimumReader":"managed-session/3",
                "sessionKey":fixture.session_key(),"engine":"managed",
                "definitionRef":definition,"rootSnapshotRef":snapshot,"createdBy":"cli",
            }),
        );
        fixture.persist();
        fixture
    }

    pub fn session_key(&self) -> Value {
        json!({"tenantId":"local","workspaceId":"fixture-workspace","sessionId":SESSION_ID})
    }

    pub fn put(&self, id: &str, kind: &str, bytes: &[u8]) -> Value {
        let path = self
            .runtime
            .join("resources")
            .join(SESSION_ID)
            .join(kind)
            .join(id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
        json!({"resourceId":id,"kind":kind,"schemaVersion":1,"byteLength":bytes.len(),
            "digest":digest(bytes)})
    }

    pub fn put_json(&self, id: &str, kind: &str, value: &Value) -> Value {
        self.put(id, kind, &serde_json::to_vec(value).unwrap())
    }

    pub fn resource_path(&self, reference: &Value) -> PathBuf {
        self.runtime
            .join("resources")
            .join(SESSION_ID)
            .join(reference["kind"].as_str().unwrap())
            .join(reference["resourceId"].as_str().unwrap())
    }

    pub fn add_message(&mut self, value: Value) -> Value {
        let id = format!("body-{}", self.next_resource);
        self.next_resource += 1;
        let reference = self.put_json(&id, "managed-message", &value);
        self.commit(&[(
            "message.committed",
            json!({
                "messageId":value["uuid"],"parentMessageId":value["parentUuid"],
                "role":value["type"],"contentRef":reference,
            }),
        )]);
        reference
    }

    pub fn add_title(&mut self, title: &str) -> Value {
        let id = format!("title-{}", self.next_resource);
        self.next_resource += 1;
        let reference = self.put_json(
            &id,
            "managed-session_metadata",
            &json!({"title":title,"titleSource":"manual"}),
        );
        self.commit(&[("domain.committed",json!({
            "domain":"session_metadata","version":1,"operationId":format!("set-{id}"),"recordRef":reference,
        }))]);
        reference
    }

    /// Commit the full event batch with the actual producer digest chain.
    pub fn commit(&mut self, payloads: &[(&str, Value)]) {
        assert!(!payloads.is_empty() && payloads.len() <= 256);
        let first = self.committed + 1;
        let mut events = Vec::new();
        for (index, (kind, payload)) in payloads.iter().enumerate() {
            let sequence = first + u64::try_from(index).unwrap();
            let mut event = json!({
                "v":1,"sequence":sequence,"eventId":format!("event-{sequence}"),
                "sessionKey":self.session_key(),"kind":kind,
                "occurredAt":1_791_633_600_000_u64,"payload":payload,
            });
            if matches!(
                *kind,
                "model.attempt"
                    | "tool.intent"
                    | "message.delta"
                    | "message.retracted"
                    | "hosted.batch.planned"
                    | "hosted.cleanup"
                    | "tool.measured"
                    | "checkpoint.committed"
                    | "context.compacted"
            ) {
                event["subject"] = json!({"type":"activation","scopeId":"main","activationId":"activation-1","epoch":1});
            }
            events.push(event);
        }
        let count = u64::try_from(events.len()).unwrap();
        let marker = json!({
            "transactionId":format!("tx-{first}"),"commandId":format!("cmd-{first}"),
            "operation":"fixture_commit","contentDigest":"0".repeat(64),
            "firstSequence":first,"lastSequence":first+count-1,"eventCount":count,
            "eventsDigest":canonical_digest(&json!(events)),
            "previousCommitDigest":self.previous_digest,
        });
        for event in events {
            self.push_envelope(EVENT, event);
        }
        self.previous_digest = json!(canonical_digest(&marker));
        self.committed += count;
        self.push_envelope(COMMIT, marker);
        self.persist();
    }

    pub fn push_envelope(&mut self, subtype: &str, body: Value) {
        let previous = self.rows.last().and_then(|row| row["uuid"].as_str());
        let mut envelope = system_record(
            &format!("journal-row-{}", self.rows.len()),
            previous,
            subtype,
            Value::Null,
        );
        envelope.as_object_mut().unwrap().remove("systemPayload");
        envelope["managedSession"] = body;
        self.rows.push(envelope);
    }

    pub fn persist(&self) {
        let mut bytes = Vec::new();
        for row in &self.rows {
            serde_json::to_writer(&mut bytes, row).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&self.path, bytes).unwrap();
    }

    pub fn context(&self, path: &Path) -> ScanContext {
        ScanContext::with_roots(
            self.root.path().join("unused-state"),
            vec![ScanRoot::local(path.to_path_buf())],
            None,
        )
    }

    pub fn scan(&self) -> Vec<NormalizedConversation> {
        QwenConnector::new()
            .scan(&self.context(&self.path))
            .unwrap()
    }

    pub fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        source_bytes(self.root.path())
    }
}

pub fn source_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .map(Result::unwrap)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| {
            (
                entry.path().strip_prefix(root).unwrap().to_path_buf(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

pub fn message_ids(conversation: &NormalizedConversation) -> Vec<&str> {
    conversation
        .messages
        .iter()
        .map(|message| {
            message.extra["uuid"]
                .as_str()
                .unwrap_or_else(|| message.extra["cass"]["message_id"].as_str().unwrap())
        })
        .collect()
}
