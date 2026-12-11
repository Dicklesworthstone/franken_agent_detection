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
pub const SNAPSHOT_BASE: &str = "managed_session_snapshot_base_v1";
pub const SNAPSHOT_FORMAT: &str = "qwen-managed-local-journal-snapshot/1";
pub const SNAPSHOT_KIND: &str = "managed-local-journal-snapshot";
pub const SNAPSHOT_PAGE_KIND: &str = "managed-local-journal-snapshot-page";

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

/// A frozen, committed logical prefix and its content-addressed resources.
/// Keep `Fixture.rows` logical so ordinary commits can append a native tail.
pub struct JournalSnapshot {
    pub prefix: Vec<u8>,
    pub pages: Vec<Value>,
    pub manifest: Value,
    pub manifest_ref: Value,
    prefix_rows: usize,
}

impl JournalSnapshot {
    /// Republish the prefix pages and aggregate hash after an intentional
    /// mutation. Commit-proof fields remain untouched for negative tests.
    pub fn replace_prefix(&mut self, fixture: &Fixture, bytes: &[u8], page_bytes: usize) {
        assert!(page_bytes > 0);
        self.prefix = bytes.to_vec();
        self.pages = bytes
            .chunks(page_bytes)
            .map(|page| fixture.put(&digest(page), SNAPSHOT_PAGE_KIND, page))
            .collect();
        self.manifest["pages"] = json!(self.pages);
        self.manifest["byteLength"] = json!(bytes.len());
        self.manifest["digest"] = json!(digest(bytes));
    }

    /// Match the producer's physical-prefix rewrite, then append the original
    /// logical tail without renumbering events or resetting the digest chain.
    pub fn write(&mut self, fixture: &Fixture) {
        let manifest_bytes = serde_json::to_vec(&self.manifest).unwrap();
        self.manifest_ref = fixture.put(&digest(&manifest_bytes), SNAPSHOT_KIND, &manifest_bytes);
        let header = fixture
            .rows
            .iter()
            .find(|row| row["subtype"] == HEADER)
            .unwrap();
        let base = json!({
            "uuid":"snapshot-base","parentUuid":header["uuid"],"type":"system",
            "subtype":SNAPSHOT_BASE,"sessionId":SESSION_ID,
            "managedSessionSnapshot":{
                "format":SNAPSHOT_FORMAT,"sessionKey":fixture.session_key(),
                "manifest":self.manifest_ref,
            },
        });
        let mut physical = physical_prefix(&fixture.rows);
        serde_json::to_writer(&mut physical, &base).unwrap();
        physical.push(b'\n');
        physical.extend_from_slice(&journal_bytes(&fixture.rows[self.prefix_rows..]));
        fs::write(&fixture.path, physical).unwrap();
    }
}

fn journal_bytes(rows: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    bytes
}

/// `localJournalPhysicalPrefix` replaces the parsed header body in typed
/// producer field order. Alphabetical serde_json map order is not equivalent:
/// the producer compares these ownership bytes exactly with the frozen pages.
fn physical_prefix(rows: &[Value]) -> Vec<u8> {
    fn ordered(value: &Value, keys: &[&str]) -> String {
        format!(
            "{{{}}}",
            keys.iter()
                .map(|key| format!(
                    "{}:{}",
                    serde_json::to_string(key).unwrap(),
                    serde_json::to_string(&value[*key]).unwrap(),
                ))
                .collect::<Vec<_>>()
                .join(",")
        )
    }
    fn reference(value: &Value) -> String {
        ordered(
            value,
            &[
                "resourceId",
                "kind",
                "schemaVersion",
                "byteLength",
                "digest",
            ],
        )
    }
    let mut bytes = Vec::new();
    for row in rows {
        if row["subtype"] != HEADER {
            serde_json::to_writer(&mut bytes, row).unwrap();
            bytes.push(b'\n');
            continue;
        }
        let header = &row["managedSession"];
        let mut fields = vec![format!("\"formatVersion\":{}", header["formatVersion"])];
        if header.get("minimumReader").is_some() {
            fields.push("\"minimumReader\":\"managed-session/2\"".to_owned());
        }
        fields.push(format!(
            "\"sessionKey\":{}",
            ordered(
                &header["sessionKey"],
                &["tenantId", "workspaceId", "sessionId"],
            )
        ));
        fields.push(format!("\"engine\":{}", header["engine"]));
        fields.push(format!(
            "\"definitionRef\":{}",
            reference(&header["definitionRef"])
        ));
        fields.push(format!(
            "\"rootSnapshotRef\":{}",
            reference(&header["rootSnapshotRef"])
        ));
        fields.push(format!("\"createdBy\":{}", header["createdBy"]));
        if let Some(proof) = header.get("baseTranscriptProof") {
            fields.push(format!("\"baseTranscriptProof\":{}", reference(proof)));
        }
        if header.get("minimumReader").is_none() {
            fields.push("\"minimumReader\":\"managed-session/2\"".to_owned());
        }
        let body = format!("{{{}}}", fields.join(","));
        let outer = row
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| {
                let value = if key == "managedSession" {
                    body.clone()
                } else {
                    serde_json::to_string(value).unwrap()
                };
                format!("{}:{value}", serde_json::to_string(key).unwrap())
            })
            .collect::<Vec<_>>()
            .join(",");
        bytes.extend_from_slice(format!("{{{outer}}}\n").as_bytes());
        return bytes;
    }
    panic!("snapshot fixture has no header")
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

    /// Freeze the current complete commit prefix. `resources` contains the
    /// retained prefix closure; mandatory header and title/source refs are
    /// supplied automatically, exactly as the native compaction publisher does.
    pub fn compact_prefix(&self, page_bytes: usize, resources: &[Value]) -> JournalSnapshot {
        let last = self.rows.last().unwrap();
        assert_eq!(
            last["subtype"], COMMIT,
            "prefix must end at a complete commit"
        );
        let header = &self
            .rows
            .iter()
            .find(|row| row["subtype"] == HEADER)
            .unwrap()["managedSession"];
        let mut retained = vec![
            header["definitionRef"].clone(),
            header["rootSnapshotRef"].clone(),
        ];
        if let Some(proof) = header.get("baseTranscriptProof") {
            retained.push(proof.clone());
        }
        for reference in resources {
            if !retained.contains(reference) {
                retained.push(reference.clone());
            }
        }
        let latest_domain = |domain: &str| {
            self.rows
                .iter()
                .rev()
                .find(|row| {
                    row["subtype"] == EVENT
                        && row["managedSession"]["kind"] == "domain.committed"
                        && row["managedSession"]["payload"]["domain"] == domain
                })
                .map_or(Value::Null, |row| {
                    row["managedSession"]["payload"]["recordRef"].clone()
                })
        };
        let title = latest_domain("session_metadata");
        let source = latest_domain("session_source");
        for reference in [&title, &source] {
            if !reference.is_null() && !retained.contains(reference) {
                retained.push(reference.clone());
            }
        }
        let mut snapshot = JournalSnapshot {
            prefix: Vec::new(),
            pages: Vec::new(),
            manifest: json!({
                "format":SNAPSHOT_FORMAT,"sessionKey":self.session_key(),"pages":[],
                "byteLength":0,"digest":"0".repeat(64),
                "committedSequence":last["managedSession"]["lastSequence"],
                "lastCommitDigest":canonical_digest(&last["managedSession"]),
                "lastRecordUuid":last["uuid"],"resources":retained,
                "titleRef":title,"sourceRef":source,
            }),
            manifest_ref: Value::Null,
            prefix_rows: self.rows.len(),
        };
        snapshot.replace_prefix(self, &journal_bytes(&self.rows), page_bytes);
        snapshot.write(self);
        snapshot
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
