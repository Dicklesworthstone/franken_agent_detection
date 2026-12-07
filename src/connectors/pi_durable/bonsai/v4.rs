//! Historical Pi harness format 4 used under the Bonsai desktop sessions root.
//! Writer and transaction codec: earendil-works/pi@f29ea3deb298280b,
//! packages/agent/src/harness/session/jsonl/{types,io,storage}.ts.

use super::*;
use crate::connectors::{pi_wire, utils::read_capped_bytes};

fn safe_integer(value: &Value, minimum: u64) -> Option<u64> {
    value
        .as_u64()
        .filter(|n| (minimum..=(1_u64 << 53) - 1).contains(n))
}

fn project(value: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .filter_map(|key| value.get(key).map(|v| ((*key).to_owned(), v.clone())))
            .collect(),
    )
}

fn entry_record(write: &Value) -> Value {
    let mut entry = project(write, &["id", "parentId", "type", "timestamp", "seq"]);
    match write["type"].as_str() {
        Some("message") => {
            let message = &write["message"];
            let mut visible = project(
                message,
                &[
                    "role",
                    "model",
                    "provider",
                    "api",
                    "timestamp",
                    "usage",
                    "stopReason",
                    "toolName",
                    "toolCallId",
                    "isError",
                    "command",
                    "output",
                    "exitCode",
                    "excludeFromContext",
                    "customType",
                    "summary",
                ],
            );
            if let Some(text) = message["content"].as_str() {
                visible["content"] = text.into();
            } else if let Some(blocks) = message["content"].as_array() {
                // Retain searchable blocks and tool arguments; screenshots and
                // signatures in the original model envelope can be very large.
                visible["content"] = Value::Array(
                    blocks
                        .iter()
                        .filter_map(|block| {
                            Some(match block["type"].as_str()? {
                                "text" => project(block, &["type", "text"]),
                                "thinking" => project(block, &["type", "thinking"]),
                                "toolCall" => project(block, &["type", "id", "name", "arguments"]),
                                _ => return None,
                            })
                        })
                        .collect(),
                );
            }
            entry["message"] = visible;
        }
        Some("compaction" | "branch_summary") => {
            for key in ["summary", "tokensBefore", "fromHook", "fromId", "usage"] {
                if let Some(value) = write.get(key) {
                    entry[key] = value.clone();
                }
            }
        }
        _ => {}
    }
    entry
}

#[derive(Default)]
struct Replay {
    last_seq: u64,
    /// An entry may be a parent; a usage row shares the ID space but cannot.
    ids: HashMap<String, bool>,
    title: Option<String>,
    main_tip: Option<String>,
    has_compaction: bool,
}

impl Replay {
    /// A transaction is written as either one object or an array on one line.
    /// The caller discards the entire session if any complete write is invalid.
    fn apply(&mut self, write: &Value) -> Result<Option<Value>> {
        let seq = safe_integer(&write["seq"], 1)
            .filter(|seq| *seq > self.last_seq)
            .ok_or_else(|| anyhow!("invalid transaction sequence"))?;
        self.last_seq = seq;
        let kind = write["kind"].as_str();
        if matches!(kind, Some("entry" | "usage")) {
            let id = write["id"]
                .as_str()
                .ok_or_else(|| anyhow!("missing write ID"))?;
            anyhow::ensure!(!self.ids.contains_key(id), "duplicate write ID");
            if kind == Some("entry") {
                anyhow::ensure!(
                    safe_integer(&write["timestamp"], 0).is_some(),
                    "invalid entry timestamp"
                );
                anyhow::ensure!(
                    write.get("parentId").is_some_and(|id| id.is_null()
                        || id
                            .as_str()
                            .is_some_and(|id| self.ids.get(id) == Some(&true))),
                    "invalid entry parent"
                );
                anyhow::ensure!(
                    matches!(
                        write["type"].as_str(),
                        Some("message" | "custom" | "compaction" | "branch_summary")
                    ),
                    "unsupported v4 entry type"
                );
                self.ids.insert(id.to_owned(), true);
                self.has_compaction |= write["type"] == "compaction";
                return Ok(Some(entry_record(write)));
            }
            self.ids.insert(id.to_owned(), false);
            // The usage ledger can refer back to an already charged assistant
            // message. Index charges on that message just once.
            return Ok(None);
        }
        match (kind, write["op"].as_str()) {
            (Some("value"), Some(op @ ("set" | "delete"))) => {
                let value = (op == "set").then(|| write["value"].as_str()).flatten();
                match (write["namespace"].as_str(), write["key"].as_str()) {
                    (Some("pi.session.name"), Some("")) => self.title = value.map(str::to_owned),
                    (Some("pi.branch.tip"), Some("main")) => {
                        self.main_tip = (op == "set").then(|| value.unwrap_or_default().to_owned());
                    }
                    _ => {}
                }
            }
            (Some("list"), Some("append" | "delete")) => {}
            _ => anyhow::bail!("unknown transaction write"),
        }
        Ok(None)
    }
}

pub(in crate::connectors::pi_durable) fn read_v4(
    candidate: &StoreCandidate,
) -> Result<ScannedStore> {
    let bytes = read_capped_bytes(&candidate.path)?.ok_or_else(|| {
        anyhow!(
            "{} exceeds the transcript size limit",
            candidate.path.display()
        )
    })?;
    let mut lines = bytes.split_inclusive(|b| *b == b'\n');
    let header: Value = lines
        .next()
        .and_then(|line| line.strip_suffix(b"\n"))
        .and_then(|line| serde_json::from_slice(line).ok())
        .filter(|h: &Value| {
            h["kind"] == "header"
                && h["id"].is_string()
                && h["cwd"].is_string()
                && safe_integer(&h["createdAt"], 0).is_some()
        })
        .ok_or_else(|| StoreError::NotADurableStore("missing Bonsai session header".into()))?;
    if header["v"] != 4 || header["storageVersion"] != 1 {
        return Err(StoreError::UnsupportedVersion(
            "unsupported Bonsai JSONL format or storage version".into(),
        )
        .into());
    }

    let mut state = Replay::default();
    let mut notes = Vec::new();
    // One batch per physical source line retains line numbers for entries
    // committed in the same transaction.
    let mut batches = vec![Vec::new()];
    for (index, line) in lines.enumerate() {
        let Some(line) = line.strip_suffix(b"\n") else {
            notes.push(note(
                "torn_final_marker",
                "Unterminated final transaction was ignored",
            ));
            break;
        };
        let value: Value = serde_json::from_slice(line)
            .map_err(|error| anyhow!("invalid transaction JSON on line {}: {error}", index + 2))?;
        let writes = value
            .as_array()
            .map_or_else(|| std::slice::from_ref(&value), Vec::as_slice);
        let mut batch = Vec::new();
        for write in writes {
            if let Some(entry) = state
                .apply(write)
                .map_err(|error| anyhow!("invalid transaction on line {}: {error}", index + 2))?
            {
                batch.push(entry);
            }
        }
        batches.push(batch);
    }
    let mut projected_header = json!({"type":"session", "id":header["id"], "cwd":header["cwd"],
        "version":4, "timestamp":header["createdAt"], "title":state.title, "leafId":state.main_tip});
    if let Some(parent) = header
        .get("parentSessionId")
        .or_else(|| header.get("legacyParentSessionPath"))
    {
        projected_header["parentSession"] = parent.clone();
    }
    batches[0].push(projected_header);
    let identity = store_identity(candidate);
    let mut conversation = pi_wire::parse_session_batches(
        batches.into_iter().map(Ok),
        candidate.path.clone(),
        Some(external_id(&identity, 1)),
        candidate.slug,
    )?;
    if let Some(conversation) = &mut conversation {
        conversation.metadata["store"] =
            json!({"backend":"jsonl","format_version":4,"store_id":identity.store_id});
        // V4 embeds its retained context after compaction. V3's ID-based
        // cutoffs cannot identify those messages, so only report branch membership.
        if state.has_compaction {
            if let Some(tree) = conversation.metadata["tree"].as_object_mut() {
                tree.remove("active_context");
            }
            for message in &mut conversation.messages {
                if let Some(cass) = message.extra["cass"].as_object_mut() {
                    cass.remove("in_active_context");
                }
            }
        }
        if !notes.is_empty() {
            conversation.metadata["store_notes"] = json!(notes);
        }
    }
    Ok(ScannedStore {
        conversations: conversation.into_iter().collect(),
        required_sidecars: Vec::new(),
        notes,
    })
}
