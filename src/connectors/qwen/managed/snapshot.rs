//! Restore the complete committed prefix of a physically compacted journal.
//!
//! Oracle: QwenLM/qwen-code 635a76be0bbd924ef41f606ed6e7fb63ee0af200,
//! local-managed-journal-snapshot.ts and local-managed-session-writer.ts.
//! Snapshot pages contain original JSONL bytes, never a summarized transcript.

mod closure;

use std::fmt::{self, Write as _};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::journal::{self, Journal, ParsedJournal};

const HEADER: &str = "managed_session_header_v1";
const BASE: &str = "managed_session_snapshot_base_v1";
const FORMAT: &str = "qwen-managed-local-journal-snapshot/1";
const MANIFEST_KIND: &str = "managed-local-journal-snapshot";
const PAGE_KIND: &str = "managed-local-journal-snapshot-page";
const MAX_PAGE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOGICAL_BYTES: usize = 100 * 1024 * 1024;
const MAX_PAGES: usize = 4096;
const MAX_RESOURCES: usize = 65_536;
const MANIFEST_FIELDS: &[&str] = &[
    "format",
    "sessionKey",
    "pages",
    "byteLength",
    "digest",
    "committedSequence",
    "lastCommitDigest",
    "lastRecordUuid",
    "resources",
    "titleRef",
    "sourceRef",
];

struct PhysicalBase {
    header: Value,
    header_start: usize,
    header_end: usize,
    base_end: usize,
    manifest: Value,
}

/// Identify the owning resource namespace before any snapshot resource is read.
/// An ordinary journal returns None; a /2 reader barrier requires a valid base.
pub(super) fn session_id(bytes: &[u8]) -> Result<Option<String>> {
    Ok(physical_base(bytes)?.map(|base| {
        base.header["sessionKey"]["sessionId"]
            .as_str()
            .expect("validated session ID")
            .to_owned()
    }))
}

/// The callback verifies each resource's exact bytes and retains its source
/// snapshot. Ordinary journals keep their existing commit-reader behavior.
pub(super) fn parse(
    bytes: &[u8],
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Option<Journal>> {
    let Some(base) = physical_base(bytes)? else {
        return journal::parse(bytes);
    };
    let manifest = read_manifest(&base, read)?;
    let mut prefix = read_prefix(&manifest, read)?;
    let original = journal::parse_with_proof(&prefix)?
        .context("qwen managed snapshot: prefix has no Managed journal")?;
    check_prefix_proof(&original, &manifest, prefix.len())?;
    check_ownership(&prefix, &original, bytes, &base)?;
    drop(original);

    let tail = &bytes[base.base_end..];
    let logical_length = prefix
        .len()
        .checked_add(tail.len())
        .context("qwen managed snapshot: logical size overflow")?;
    ensure!(
        logical_length <= MAX_LOGICAL_BYTES,
        "qwen managed snapshot: logical journal exceeds 100 MiB"
    );
    prefix
        .try_reserve_exact(tail.len())
        .context("allocate bounded Qwen snapshot tail")?;
    prefix.extend_from_slice(tail);
    let journal = journal::parse(&prefix)?
        .context("qwen managed snapshot: reconstructed journal is missing")?;
    drop(prefix);
    closure::verify(&manifest, &journal, read)?;
    Ok(Some(journal))
}

fn physical_base(bytes: &[u8]) -> Result<Option<PhysicalBase>> {
    let mut offset = 0usize;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !line.ends_with(b"\n") || line.len() - 1 > journal::MAX_LINE {
            // The ordinary reader reports malformed Managed input. This probe
            // must retain its None result for unrelated, non-Managed content.
            return Ok(None);
        }
        let start = offset;
        offset += line.len();
        let Ok(record) = journal::parse_json(&line[..line.len() - 1]) else {
            return Ok(None);
        };
        ensure!(
            record["subtype"] != BASE,
            "qwen managed snapshot: base precedes its header"
        );
        if record["subtype"] != HEADER {
            continue;
        }
        let parsed = journal::parse_with_proof(&bytes[..offset])?
            .context("qwen managed snapshot: invalid physical header")?;
        if parsed.journal.header["minimumReader"] != "managed-session/2" {
            return Ok(None);
        }
        return parse_base_row(bytes, start, offset, parsed.journal.header).map(Some);
    }
    Ok(None)
}

fn parse_base_row(
    bytes: &[u8],
    header_start: usize,
    header_end: usize,
    header: Value,
) -> Result<PhysicalBase> {
    let line = bytes[header_end..]
        .split_inclusive(|byte| *byte == b'\n')
        .next()
        .context("qwen managed snapshot: reader barrier has no base")?;
    ensure!(
        line.ends_with(b"\n") && line.len() - 1 <= journal::MAX_LINE,
        "qwen managed snapshot: base is incomplete or exceeds its byte limit"
    );
    let record = journal::parse_json(&line[..line.len() - 1])?;
    ensure!(
        record["type"] == "system"
            && record["subtype"] == BASE
            && record["uuid"].as_str().is_some_and(|id| !id.is_empty())
            && record
                .get("parentUuid")
                .is_some_and(|parent| parent.is_null() || parent.is_string())
            && record["sessionId"] == header["sessionKey"]["sessionId"],
        "qwen managed snapshot: invalid adjacent base envelope"
    );
    let body = &record["managedSessionSnapshot"];
    exact_fields(body, &["format", "sessionKey", "manifest"])?;
    ensure!(
        body["format"] == FORMAT && body["sessionKey"] == header["sessionKey"],
        "qwen managed snapshot: base format or scope differs"
    );
    content_addressed_ref(&body["manifest"], MANIFEST_KIND)?;
    Ok(PhysicalBase {
        header,
        header_start,
        header_end,
        base_end: header_end + line.len(),
        manifest: body["manifest"].clone(),
    })
}

fn exact_fields(value: &Value, fields: &[&str]) -> Result<()> {
    let object = value
        .as_object()
        .context("qwen managed snapshot: expected an object")?;
    ensure!(
        object.len() == fields.len() && fields.iter().all(|field| object.contains_key(*field)),
        "qwen managed snapshot: unexpected or missing fields"
    );
    Ok(())
}

fn content_addressed_ref(reference: &Value, kind: &str) -> Result<()> {
    journal::validate_ref(reference)?;
    ensure!(
        reference["kind"] == kind
            && journal::sequence(&reference["schemaVersion"])? == 1
            && reference["resourceId"] == reference["digest"],
        "qwen managed snapshot: invalid content-addressed resource reference"
    );
    Ok(())
}

fn digest_text(value: &Value) -> Result<&str> {
    let text = value
        .as_str()
        .context("qwen managed snapshot: missing digest")?;
    ensure!(
        text.len() == 64
            && text
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "qwen managed snapshot: invalid SHA-256 digest"
    );
    Ok(text)
}

fn read_manifest(
    base: &PhysicalBase,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Value> {
    let bytes = read(&base.manifest)?;
    let manifest = journal::parse_json(bytes.as_slice())?;
    exact_fields(&manifest, MANIFEST_FIELDS)?;
    ensure!(
        manifest["format"] == FORMAT && manifest["sessionKey"] == base.header["sessionKey"],
        "qwen managed snapshot: manifest format or scope differs"
    );
    let length = journal::sequence(&manifest["byteLength"])?;
    ensure!(
        length > 0 && length <= u64::try_from(MAX_LOGICAL_BYTES)?,
        "qwen managed snapshot: prefix length is empty or exceeds 100 MiB"
    );
    ensure!(
        journal::sequence(&manifest["committedSequence"])? > 0
            && manifest["lastRecordUuid"].is_string(),
        "qwen managed snapshot: invalid prefix head"
    );
    digest_text(&manifest["digest"])?;
    digest_text(&manifest["lastCommitDigest"])?;
    validate_pages(&manifest)?;
    let resources = manifest["resources"]
        .as_array()
        .context("qwen managed snapshot: resources is not an array")?;
    ensure!(
        resources.len() <= MAX_RESOURCES,
        "qwen managed snapshot: too many retained resources"
    );
    for reference in resources {
        journal::validate_ref(reference)?;
    }
    for field in ["titleRef", "sourceRef"] {
        if !manifest[field].is_null() {
            journal::validate_ref(&manifest[field])?;
        }
    }
    Ok(manifest)
}

fn validate_pages(manifest: &Value) -> Result<()> {
    let pages = manifest["pages"]
        .as_array()
        .context("qwen managed snapshot: pages is not an array")?;
    ensure!(
        !pages.is_empty() && pages.len() <= MAX_PAGES,
        "qwen managed snapshot: empty or excessive page list"
    );
    let mut total = 0u64;
    for page in pages {
        content_addressed_ref(page, PAGE_KIND)?;
        let length = journal::sequence(&page["byteLength"])?;
        ensure!(
            length <= MAX_PAGE_BYTES,
            "qwen managed snapshot: page exceeds 16 MiB"
        );
        total = total
            .checked_add(length)
            .context("qwen managed snapshot: page size overflow")?;
        ensure!(
            total <= u64::try_from(MAX_LOGICAL_BYTES)?,
            "qwen managed snapshot: pages exceed 100 MiB"
        );
    }
    ensure!(
        total == journal::sequence(&manifest["byteLength"])?,
        "qwen managed snapshot: page lengths differ from prefix length"
    );
    Ok(())
}

fn read_prefix(
    manifest: &Value,
    read: &mut impl FnMut(&Value) -> Result<Arc<Vec<u8>>>,
) -> Result<Vec<u8>> {
    let length = usize::try_from(journal::sequence(&manifest["byteLength"])?)?;
    let mut prefix = Vec::new();
    prefix
        .try_reserve_exact(length)
        .context("allocate bounded Qwen snapshot prefix")?;
    for reference in manifest["pages"].as_array().expect("validated pages") {
        let bytes = read(reference)?;
        ensure!(
            u64::try_from(bytes.len())? == journal::sequence(&reference["byteLength"])?,
            "qwen managed snapshot: page byte length differs"
        );
        prefix.extend_from_slice(bytes.as_slice());
    }
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(&prefix).iter() {
        write!(digest, "{byte:02x}")?;
    }
    ensure!(
        prefix.len() == length && digest_text(&manifest["digest"])? == digest,
        "qwen managed snapshot: prefix bytes differ"
    );
    Ok(prefix)
}

fn check_prefix_proof(original: &ParsedJournal, manifest: &Value, length: usize) -> Result<()> {
    ensure!(
        original.journal.session_key == manifest["sessionKey"]
            && original.journal.uncommitted_records == 0
            && original.proof.committed_bytes == length
            && original.journal.committed_sequence
                == journal::sequence(&manifest["committedSequence"])?
            && original.proof.last_commit_digest.as_deref()
                == manifest["lastCommitDigest"].as_str()
            && original.proof.last_record_uuid.as_deref() == manifest["lastRecordUuid"].as_str(),
        "qwen managed snapshot: prefix commit proof differs"
    );
    Ok(())
}

fn check_ownership(
    prefix: &[u8],
    original: &ParsedJournal,
    physical: &[u8],
    base: &PhysicalBase,
) -> Result<()> {
    let proof = &original.proof;
    ensure!(
        prefix[..proof.header_start] == physical[..base.header_start],
        "qwen managed snapshot: ownership records differ"
    );
    let header_bytes = &prefix[proof.header_start..proof.header_end - 1];
    let mut envelope: OrderedJson = serde_json::from_slice(header_bytes)?;
    let OrderedJson::Object(fields) = &mut envelope else {
        anyhow::bail!("qwen managed snapshot: header envelope is not an object");
    };
    let (_, body) = fields
        .iter_mut()
        .find(|(name, _)| name == "managedSession")
        .context("qwen managed snapshot: header envelope has no body")?;
    *body = physical_header(&original.journal.header);
    let mut encoded = String::new();
    envelope.write_js(&mut encoded)?;
    ensure!(
        encoded.as_bytes() == &physical[base.header_start..base.header_end - 1],
        "qwen managed snapshot: ownership header differs from its source"
    );
    Ok(())
}

fn ordered_fields(value: &Value, fields: &[&str]) -> OrderedJson {
    OrderedJson::Object(
        fields
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    OrderedJson::Scalar(value[*name].clone()),
                )
            })
            .collect(),
    )
}

/// `parseManagedSessionHeader` constructs fields in this order before the
/// writer spreads it and installs the physical /2 reader barrier.
fn physical_header(header: &Value) -> OrderedJson {
    let mut fields = vec![(
        "formatVersion".to_owned(),
        OrderedJson::Scalar(header["formatVersion"].clone()),
    )];
    let reader = || OrderedJson::Scalar(Value::from("managed-session/2"));
    if header.get("minimumReader").is_some() {
        fields.push(("minimumReader".to_owned(), reader()));
    }
    fields.push((
        "sessionKey".to_owned(),
        ordered_fields(
            &header["sessionKey"],
            &["tenantId", "workspaceId", "sessionId"],
        ),
    ));
    fields.push((
        "engine".to_owned(),
        OrderedJson::Scalar(header["engine"].clone()),
    ));
    for field in ["definitionRef", "rootSnapshotRef"] {
        fields.push((field.to_owned(), ordered_reference(&header[field])));
    }
    fields.push((
        "createdBy".to_owned(),
        OrderedJson::Scalar(header["createdBy"].clone()),
    ));
    if let Some(reference) = header.get("baseTranscriptProof") {
        fields.push((
            "baseTranscriptProof".to_owned(),
            ordered_reference(reference),
        ));
    }
    if header.get("minimumReader").is_none() {
        fields.push(("minimumReader".to_owned(), reader()));
    }
    OrderedJson::Object(fields)
}

fn ordered_reference(reference: &Value) -> OrderedJson {
    ordered_fields(
        reference,
        &[
            "resourceId",
            "kind",
            "schemaVersion",
            "byteLength",
            "digest",
        ],
    )
}

/// Preserve JavaScript object insertion order only for the bounded ownership
/// header. Ordinary serde_json maps deliberately have a different ordering.
enum OrderedJson {
    Scalar(Value),
    Array(Vec<Self>),
    Object(Vec<(String, Self)>),
}

impl OrderedJson {
    fn write_js(&self, output: &mut String) -> Result<()> {
        match self {
            Self::Scalar(Value::Number(number)) => {
                journal::write_js_number(number, output)?;
            }
            Self::Scalar(value) => output.push_str(&serde_json::to_string(value)?),
            Self::Array(values) => {
                output.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    value.write_js(output)?;
                }
                output.push(']');
            }
            Self::Object(values) => {
                // JSON.parse/Object.keys enumerate canonical array indices
                // numerically before all other keys in insertion order.
                let mut members: Vec<_> = values.iter().collect();
                members.sort_by_key(|(key, _)| js_index(key).map_or((1, 0), |index| (0, index)));
                output.push('{');
                for (index, (key, value)) in members.into_iter().enumerate() {
                    if index > 0 {
                        output.push(',');
                    }
                    output.push_str(&serde_json::to_string(key)?);
                    output.push(':');
                    value.write_js(output)?;
                }
                output.push('}');
            }
        }
        ensure!(
            output.len() <= journal::MAX_HEADER,
            "qwen managed snapshot: rewritten header exceeds its byte limit"
        );
        Ok(())
    }
}

fn js_index(key: &str) -> Option<u32> {
    let value = key.parse::<u32>().ok()?;
    (value != u32::MAX && value.to_string() == key).then_some(value)
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct OrderedVisitor;
        impl<'de> Visitor<'de> for OrderedVisitor {
            type Value = OrderedJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an ordered JSON ownership header")
            }
            fn visit_bool<E: serde::de::Error>(
                self,
                value: bool,
            ) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(Value::Bool(value)))
            }
            fn visit_i64<E: serde::de::Error>(
                self,
                value: i64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(value.into()))
            }
            fn visit_u64<E: serde::de::Error>(
                self,
                value: u64,
            ) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(value.into()))
            }
            fn visit_f64<E: serde::de::Error>(
                self,
                value: f64,
            ) -> std::result::Result<Self::Value, E> {
                serde_json::Number::from_f64(value)
                    .map(|number| OrderedJson::Scalar(Value::Number(number)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }
            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(Value::String(value.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(
                self,
                value: String,
            ) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(Value::String(value)))
            }
            fn visit_none<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(Value::Null))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(OrderedJson::Scalar(Value::Null))
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(OrderedJson::Array(values))
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(pair) = map.next_entry::<String, OrderedJson>()? {
                    values.push(pair);
                }
                Ok(OrderedJson::Object(values))
            }
        }
        deserializer.deserialize_any(OrderedVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ownership_serializer_matches_javascript_property_and_number_order() {
        let value: OrderedJson = serde_json::from_str(
            r#"{"z":1.0,"10":"ten","2":"two","01":"one","a":{"last":-0.0,"first":"é"}}"#,
        )
        .unwrap();
        let mut encoded = String::new();
        value.write_js(&mut encoded).unwrap();
        assert_eq!(
            encoded,
            r#"{"2":"two","10":"ten","z":1,"01":"one","a":{"last":0,"first":"é"}}"#
        );
    }

    #[test]
    fn ownership_serializer_preserves_javascript_fractional_and_large_numbers() {
        let oracle: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/qwen_managed_numbers.json"
        )))
        .unwrap();
        for case in oracle["numbers"]
            .as_array()
            .unwrap()
            .iter()
            .chain(std::iter::once(&oracle["ordered"]))
        {
            let input = case["input"].as_str().unwrap();
            let value: OrderedJson = serde_json::from_str(input).unwrap();
            let mut encoded = String::new();
            value.write_js(&mut encoded).unwrap();
            assert_eq!(encoded, case["encoded"].as_str().unwrap(), "{input}");
        }
    }

    #[test]
    fn physical_header_appends_an_originally_absent_reader_barrier() {
        let reference = json!({"resourceId":"ref","kind":"definition","schemaVersion":1,
            "byteLength":2,"digest":"0".repeat(64)});
        let mut header = json!({"formatVersion":1,"engine":"managed","createdBy":"cli",
            "sessionKey":{"tenantId":"tenant","workspaceId":"workspace","sessionId":"session"},
            "definitionRef":reference,"rootSnapshotRef":reference});
        let mut encoded = String::new();
        physical_header(&header).write_js(&mut encoded).unwrap();
        assert!(encoded.ends_with(r#""minimumReader":"managed-session/2"}"#));
        assert!(encoded.starts_with(r#"{"formatVersion":1,"sessionKey":{"tenantId":"tenant","workspaceId":"workspace","sessionId":"session"}"#));
        header["minimumReader"] = json!("managed-session/3");
        encoded.clear();
        physical_header(&header).write_js(&mut encoded).unwrap();
        assert!(encoded.starts_with(
            r#"{"formatVersion":1,"minimumReader":"managed-session/2","sessionKey":"#
        ));
    }
}
