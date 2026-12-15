//! Coverage checks for the native Pi/OMP archive projector.
//!
//! The shared Pi parser owns projection and tree reconstruction. These checks
//! distinguish unreadable structural state from partially readable content;
//! diagnostic strings never contain provider payloads.

use serde_json::Value;

use super::super::NormalizedGapKind;
use crate::connectors::pi_wire::{attachments, has_pi_usage, standalone_usage_attribution};

const MAX_DIAGNOSTICS: usize = 8;
const MAX_LABEL_BYTES: usize = 4096;

pub(super) struct Inspection {
    pub accepted: bool,
    pub gaps: Vec<(NormalizedGapKind, String)>,
}

impl Inspection {
    fn gap(&mut self, kind: NormalizedGapKind, detail: &'static str) {
        if self.gaps.len() < MAX_DIAGNOSTICS
            && !self
                .gaps
                .iter()
                .any(|(old, text)| *old == kind && text == detail)
        {
            self.gaps.push((kind, detail.to_owned()));
        }
    }

    fn invalid(&mut self, detail: &'static str) {
        self.gap(NormalizedGapKind::InvalidRecord, detail);
    }

    fn unknown(&mut self, detail: &'static str) {
        self.gap(NormalizedGapKind::UnknownRecord, detail);
    }

    fn require(&mut self, valid: bool, detail: &'static str) -> bool {
        if !valid {
            self.accepted = false;
            self.invalid(detail);
        }
        valid
    }

    fn unsupported(&mut self, detail: &'static str) {
        self.accepted = false;
        self.unknown(detail);
    }

    fn version(&mut self, detail: &'static str) {
        self.accepted = false;
        self.gap(NormalizedGapKind::UnsupportedVersion, detail);
    }
}

fn text(value: &Value, key: &str) -> bool {
    value.get(key).is_some_and(Value::is_string)
}

fn bounded(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.len() <= MAX_LABEL_BYTES)
}

/// Native null/absent identities mean no identity, and empty strings remain
/// strings. In particular, an empty Pi header leaf selects the saved root.
fn scope_labels(value: &Value, keys: &[&str], out: &mut Inspection) {
    for key in keys {
        if let Some(value) = value.get(*key).filter(|value| !value.is_null()) {
            out.require(
                bounded(value),
                "Pi native identity, model and control labels must be bounded strings",
            );
        }
    }
}

fn optional_text(value: &Value, keys: &[&str], out: &mut Inspection) {
    if keys.iter().any(|key| {
        value
            .get(*key)
            .is_some_and(|value| !value.is_null() && !value.is_string())
    }) {
        out.invalid("Pi optional native text field must be a string");
    }
}

fn optional_flags(value: &Value, keys: &[&str], out: &mut Inspection) {
    if keys.iter().any(|key| {
        value
            .get(*key)
            .is_some_and(|value| !value.is_null() && !value.is_boolean())
    }) {
        out.invalid("Pi native flags must be booleans");
    }
}

fn timestamp(value: &Value, out: &mut Inspection) {
    if let Some(timestamp) = value.get("timestamp").filter(|value| !value.is_null())
        && crate::connectors::parse_timestamp(timestamp).is_none()
    {
        out.invalid("Pi timestamp is not a supported native timestamp");
    }
}

fn content(value: &Value, out: &mut Inspection) {
    if value.is_string() {
        return;
    }
    let Some(parts) = value.as_array() else {
        out.invalid("Pi message content must be a string or native content array");
        return;
    };
    for part in parts {
        if !part.is_object() {
            out.invalid("Pi content array contains a non-object block");
            continue;
        }
        match part["type"].as_str() {
            Some("text") => {
                if !text(part, "text") {
                    out.invalid("Pi text content block has no string text");
                }
            }
            Some("thinking") => {
                if !text(part, "thinking") {
                    out.invalid("Pi thinking content block has no string thinking text");
                }
            }
            Some("toolCall") => {
                // Tool-block corruption is local content damage: it does not
                // alter the session's branch/model state. Other readable
                // blocks in the same message remain available to projection.
                if ["id", "name"].iter().any(|key| {
                    part.get(*key)
                        .is_some_and(|value| !value.is_null() && !bounded(value))
                }) {
                    out.invalid("Pi tool-call identity must use bounded native strings");
                }
                if !part["name"]
                    .as_str()
                    .is_some_and(|name| !name.trim().is_empty())
                {
                    out.invalid("Pi tool-call block has no nonblank tool name");
                }
                if part.get("arguments").is_none() {
                    out.invalid("Pi tool-call block has no arguments field");
                }
                // The shared parser preserves decoded arguments as inert JSON,
                // including non-object values. Do not reinterpret them here.
            }
            Some("image" | "media") => {
                if !attachments::supported(part) {
                    out.invalid("Pi attachment block has an unsupported native descriptor");
                }
            }
            Some(_) => out.unknown("Unsupported Pi native content block"),
            None => out.invalid("Pi content block has no native type string"),
        }
    }
}

fn usage(value: Option<&Value>, out: &mut Inspection) {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return;
    };
    if !value.is_object() {
        out.invalid("Pi usage must be an object");
        return;
    }
    for key in [
        "input",
        "output",
        "cacheRead",
        "cacheWrite",
        "totalTokens",
        "reasoning",
    ] {
        if let Some(count) = value.get(key)
            && !count.as_i64().is_some_and(|count| count >= 0)
        {
            out.invalid("Pi usage counters must be nonnegative native integers");
        }
    }
    if !has_pi_usage(Some(value)) {
        out.unknown("Pi usage without supported additive counters is not normalized");
    }
    if let Some(cost) = value.get("cost").filter(|value| !value.is_null()) {
        if !cost.is_object() {
            out.invalid("Pi usage cost must be an object");
            return;
        }
        for key in ["input", "output", "cacheRead", "cacheWrite", "total"] {
            if let Some(amount) = cost.get(key)
                && !amount
                    .as_f64()
                    .is_some_and(|amount| amount.is_finite() && amount >= 0.0)
            {
                out.invalid("Pi usage costs must be finite nonnegative numbers");
            }
        }
    }
}

fn message(value: &Value, out: &mut Inspection) {
    let native = &value["message"];
    if !out.require(
        native.is_object(),
        "Pi message entry requires a message object",
    ) {
        return;
    }
    scope_labels(
        native,
        &[
            "role",
            "model",
            "provider",
            "api",
            "stopReason",
            "toolCallId",
            "toolName",
            "customType",
        ],
        out,
    );
    timestamp(native, out);
    let Some(role) = native["role"].as_str().filter(|role| !role.is_empty()) else {
        out.require(false, "Pi message requires a nonempty native role string");
        return;
    };
    // Native system checkpoints are deliberately excluded from conversation
    // text. Their prompt sections and tool declarations are opaque metadata.
    if role == "system" {
        return;
    }
    optional_flags(
        native,
        &[
            "isError",
            "display",
            "cancelled",
            "truncated",
            "excludeFromContext",
        ],
        out,
    );
    optional_text(native, &["errorMessage"], out);
    match role {
        "user" | "toolResult" => content(&native["content"], out),
        "assistant" => {
            let billed = has_pi_usage(native.get("usage"));
            if native
                .get("content")
                .is_some_and(|content| !content.is_null())
                || !billed
            {
                content(&native["content"], out);
            }
            usage(native.get("usage"), out);
        }
        "bashExecution" => {
            optional_text(native, &["command", "output"], out);
            if !text(native, "command") && !text(native, "output") {
                out.invalid("Pi bash entry has no command or output string");
            }
            if native
                .get("exitCode")
                .is_some_and(|value| !value.is_null() && value.as_i64().is_none())
            {
                out.invalid("Pi bash exit code must be a native integer");
            }
        }
        "branchSummary" | "compactionSummary" => {
            if !text(native, "summary") {
                out.invalid("Pi summary message has no summary string");
            }
        }
        "custom" | "hookMessage" => {
            if !text(native, "customType") {
                out.invalid("Pi custom message has no custom-type string");
            }
            content(&native["content"], out);
        }
        _ => out.unsupported("Unsupported Pi native message role"),
    }
}

fn session(value: &Value, out: &mut Inspection) {
    if let Some(version) = value.get("version") {
        match version.as_u64() {
            Some(1..=3) => {}
            Some(4..) => out.version("Unsupported Pi session format version"),
            _ => {
                out.require(
                    false,
                    "Pi session version must be a supported positive integer",
                );
            }
        }
    }
    scope_labels(
        value,
        &["cwd", "parentSession", "branchedFrom", "thinkingLevel"],
        out,
    );
}

fn summary(value: &Value, compaction: bool, out: &mut Inspection) {
    if !text(value, "summary") {
        out.invalid("Pi summary entry has no summary string");
    }
    if compaction {
        if let Some(index) = value
            .get("firstKeptEntryIndex")
            .filter(|value| !value.is_null())
        {
            out.require(
                index.as_u64().is_some(),
                "Pi compaction index must be a nonnegative native integer",
            );
        }
        if value.get("tokensBefore").is_some_and(|count| {
            !count.is_null() && !count.as_i64().is_some_and(|count| count >= 0)
        }) {
            out.invalid("Pi compaction token count must be a nonnegative native integer");
        }
        // systemMessage is an intentionally opaque prompt checkpoint, never
        // conversation text. Its contents must not produce content gaps.
    }
    optional_flags(value, &["fromHook"], out);
    usage(value.get("usage"), out);
    if has_pi_usage(value.get("usage"))
        && !value["summary"]
            .as_str()
            .is_some_and(|summary| !summary.trim().is_empty())
    {
        out.unknown("Pi billed summary without readable summary text is not projected");
    }
}

fn custom(value: &Value, omp: bool, out: &mut Inspection) {
    if !out.require(
        text(value, "customType"),
        "Pi custom entry requires a custom-type string",
    ) {
        return;
    }
    let kind = value["customType"].as_str().unwrap_or_default();
    if omp || !kind.starts_with("pi.session.workdir.") {
        // Ordinary extension state is opaque, but its native tree node still
        // participates in ancestry. OMP does not interpret Pi workdir state.
        return;
    }
    if kind != "pi.session.workdir.v1" {
        out.version("Unsupported Pi saved-workspace binding version");
        return;
    }
    let binding = &value["data"];
    if !out.require(
        binding.is_object(),
        "Pi saved-workspace binding requires a data object",
    ) {
        return;
    }
    for key in ["originalCwd", "previousCwd", "cwd"] {
        out.require(
            bounded(&binding[key]),
            "Pi saved-workspace paths must be bounded strings",
        );
    }
    // Whether originalCwd matches the session header, and whether cwd is an
    // absolute native path, are decided by the shared session-state resolver.
}

/// Inspect one complete native row. Rejected structural records must prevent
/// canonical reconstruction; content gaps can preserve readable native parts.
pub(super) fn inspect(value: &Value, omp: bool) -> Inspection {
    let mut out = Inspection {
        accepted: true,
        gaps: Vec::new(),
    };
    if !out.require(value.is_object(), "Pi archive record must be an object") {
        return out;
    }
    if !out.require(
        text(value, "type"),
        "Pi archive record requires a type string",
    ) {
        return out;
    }
    if value["type"] == "model_usage" && standalone_usage_attribution(value).is_none() {
        // The shared native parser discards these rows before constructing
        // its tree. Their ids, parents and selected-leaf fields cannot alter
        // retained history, even when they shadow a valid entry. Report the
        // lost billing coverage without discarding unrelated readable turns.
        // Ordinary `usage` entries do participate in the native tree and must
        // still pass the structural checks below.
        usage(value.get("usage"), &mut out);
        out.invalid("Pi ignored model-usage row has incomplete attribution or reported counters");
        return out;
    }
    scope_labels(
        value,
        &[
            "id",
            "parentId",
            "leafId",
            "activeLeafId",
            "provider",
            "model",
            "modelId",
            "targetId",
            "firstKeptEntryId",
            "fromId",
            "customType",
            "title",
            "name",
            "label",
            "thinkingLevel",
            "level",
            "kind",
            "purpose",
            "role",
            "api",
            "stopReason",
        ],
        &mut out,
    );
    timestamp(value, &mut out);
    match value["type"].as_str().unwrap_or_default() {
        "session" => session(value, &mut out),
        "message" => message(value, &mut out),
        "custom_message" => {
            if !text(value, "customType") {
                out.invalid("Pi custom message has no custom-type string");
            }
            optional_flags(value, &["display"], &mut out);
            content(&value["content"], &mut out);
        }
        "compaction" => summary(value, true, &mut out),
        "branch_summary" => summary(value, false, &mut out),
        "usage" | "model_usage" => {
            usage(value.get("usage"), &mut out);
            out.require(
                standalone_usage_attribution(value).is_some(),
                "Pi standalone usage requires its own kind, provider, model and reported counters",
            );
        }
        "model_change" => {
            out.require(
                ["provider", "modelId", "model"]
                    .iter()
                    .any(|key| text(value, key)),
                "Pi model change requires a provider or model string",
            );
        }
        "thinking_level_change" => {
            out.require(
                text(value, "thinkingLevel") || text(value, "level"),
                "Pi thinking-level change requires a level string",
            );
        }
        "title" => {
            out.require(
                text(value, "title"),
                "Pi title entry requires a title string",
            );
        }
        "session_info" => {}
        "label" | "context_edit" => {
            out.require(
                text(value, "targetId"),
                "Pi label or context edit requires a target-id string",
            );
            // Missing/null labels remove a label. Missing/null replacement
            // omits context; every other replacement value denotes replacement.
        }
        "custom" => custom(value, omp, &mut out),
        _ => out.unsupported("Unsupported Pi native archive record type"),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn clean(value: &Value, omp: bool) {
        let checked = inspect(value, omp);
        assert!(checked.accepted, "record was rejected: {:?}", checked.gaps);
        assert!(
            checked.gaps.is_empty(),
            "unexpected gaps: {:?}",
            checked.gaps
        );
    }

    fn has(inspection: &Inspection, kind: NormalizedGapKind) -> bool {
        inspection.gaps.iter().any(|(found, _)| *found == kind)
    }

    #[test]
    fn shared_native_vocabulary_and_null_empty_controls_are_covered() {
        let rows = [
            json!({"type":"session","version":3,"id":"","cwd":"/work","leafId":"","provider":null,"modelId":null}),
            json!({"type":"message","id":null,"parentId":"","activeLeafId":null,"message":{"role":"user","content":"question"}}),
            json!({"type":"message","message":{"role":"assistant","content":[],"usage":{"input":0,"output":0},"stopReason":"aborted"}}),
            json!({"type":"message","message":{"role":"assistant","usage":{"cacheRead":0}}}),
            json!({"type":"message","message":{"role":"toolResult","toolCallId":"call","toolName":"read","isError":false,"content":[]}}),
            json!({"type":"message","message":{"role":"bashExecution","command":"echo","output":null,"exitCode":0,"cancelled":false}}),
            json!({"type":"message","message":{"role":"branchSummary","summary":"archived branch"}}),
            json!({"type":"message","message":{"role":"compactionSummary","summary":"archived context"}}),
            json!({"type":"message","message":{"role":"custom","customType":"extension","content":"injected","display":false}}),
            json!({"type":"message","message":{"role":"hookMessage","customType":"legacy-extension","content":[]}}),
            json!({"type":"message","message":{"role":"system","content":{"future-prompt-sections":true}}}),
            json!({"type":"custom_message","customType":"extension","content":"injected","display":true}),
            json!({"type":"compaction","summary":"checkpoint","firstKeptEntryId":null,"firstKeptEntryIndex":0,"tokensBefore":0,"fromHook":false,"systemMessage":{"future-checkpoint":true},"usage":{"input":1,"cost":{"input":0.25,"total":0.25}}}),
            json!({"type":"branch_summary","summary":"another branch","fromId":""}),
            json!({"type":"usage","kind":"cache_warm","provider":"native","model":"warm","usage":{"cacheRead":0}}),
            json!({"type":"model_usage","purpose":"discarded-turn","provider":"native","model":"tiny","activeLeafId":null,"usage":{"output":0}}),
            json!({"type":"model_change","model":"native/model"}),
            json!({"type":"model_change","modelId":null,"provider":""}),
            json!({"type":"thinking_level_change","thinkingLevel":"high"}),
            json!({"type":"thinking_level_change","level":"off"}),
            json!({"type":"title","title":""}),
            json!({"type":"session_info","name":null}),
            json!({"type":"session_info"}),
            json!({"type":"label","targetId":"","label":null}),
            json!({"type":"context_edit","targetId":"","replacement":{"opaque-replacement":true}}),
            json!({"type":"custom","customType":"extension.state","data":["opaque"]}),
            json!({"type":"custom","customType":"pi.session.workdir.v1","data":{"originalCwd":"/old","previousCwd":"/old","cwd":"/new"}}),
        ];
        for omp in [false, true] {
            for value in &rows {
                clean(value, omp);
            }
        }
    }

    #[test]
    fn native_content_and_attachment_validation_share_the_parser_contract() {
        let reference = json!({"$piBlob":format!("sha256:{}", "a".repeat(64)),"encoding":"base64NoPad","sizeBytes":1});
        let content = json!([
            {"type":"text","text":"visible"},
            {"type":"thinking","thinking":"reasoning"},
            {"type":"toolCall","id":"call","name":"read","arguments":{"path":"file"}},
            {"type":"image","mimeType":"image/png","data":"encoded"},
            {"type":"image","mimeType":"image/jpeg","data":reference},
            {"type":"media","mimeType":"audio/wav","name":"clip.wav","data":"encoded"},
            {"type":"media","mimeType":"video/mp4","data":reference},
        ]);
        clean(
            &json!({"type":"message","message":{"role":"assistant","content":content}}),
            false,
        );

        for block in [
            json!({"type":"text"}),
            json!({"type":"thinking","thinking":false}),
            json!({"type":"toolCall","id":false,"name":false}),
            json!({"type":"image","mimeType":"image/png","data":{"path":"/never/read"}}),
            json!({"type":"media","mimeType":"application/json","data":"encoded"}),
            json!("plain array text is not a native block"),
        ] {
            let checked = inspect(
                &json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"kept"},block]}}),
                false,
            );
            assert!(checked.accepted);
            assert!(has(&checked, NormalizedGapKind::InvalidRecord));
        }
        let checked = inspect(
            &json!({"type":"custom_message","customType":"extension","content":[{"type":"text","text":"kept"},{"type":"future-block","payload":"PRIVATE_SENTINEL"}]}),
            false,
        );
        assert!(checked.accepted);
        assert!(has(&checked, NormalizedGapKind::UnknownRecord));
    }

    #[test]
    fn structural_damage_is_rejected_before_reconstruction() {
        for value in [
            Value::Null,
            json!({}),
            json!({"type":false}),
            json!({"type":"future-record"}),
            json!({"type":"message","message":"broken"}),
            json!({"type":"message","message":{"content":"body"}}),
            json!({"type":"message","message":{"role":"future-role","content":"body"}}),
            json!({"type":"message","parentId":7,"message":{"role":"user","content":"body"}}),
            json!({"type":"model_change","model":false}),
            json!({"type":"thinking_level_change"}),
            json!({"type":"title","title":[]}),
            json!({"type":"label","targetId":null}),
            json!({"type":"context_edit","targetId":false}),
            json!({"type":"compaction","summary":"summary","firstKeptEntryIndex":-1}),
            json!({"type":"custom","customType":null}),
            json!({"type":"custom","customType":"pi.session.workdir.v1","data":{"cwd":"/new"}}),
        ] {
            let checked = inspect(&value, false);
            assert!(!checked.accepted, "structural row was admitted");
            assert!(!checked.gaps.is_empty());
        }
    }

    #[test]
    fn session_versions_and_reserved_workdir_versions_are_explicit() {
        clean(&json!({"type":"session"}), false);
        for version in 1..=3 {
            clean(&json!({"type":"session","version":version}), false);
        }
        for version in [json!(4), json!(u64::MAX)] {
            let checked = inspect(&json!({"type":"session","version":version}), false);
            assert!(!checked.accepted);
            assert!(has(&checked, NormalizedGapKind::UnsupportedVersion));
        }
        for version in [Value::Null, json!(0), json!(-1), json!("3")] {
            let checked = inspect(&json!({"type":"session","version":version}), false);
            assert!(!checked.accepted);
            assert!(has(&checked, NormalizedGapKind::InvalidRecord));
        }
        let future_binding =
            json!({"type":"custom","customType":"pi.session.workdir.v2","data":{"future":true}});
        let checked = inspect(&future_binding, false);
        assert!(!checked.accepted);
        assert!(has(&checked, NormalizedGapKind::UnsupportedVersion));
        clean(&future_binding, true);
    }

    #[test]
    fn partial_usage_and_unprojected_billing_never_claim_complete_coverage() {
        let partial = json!({"type":"model_usage","purpose":"cache","provider":"native","model":"billing","usage":{"input":-1,"output":"5","cacheRead":0,"cacheWrite":false}});
        let checked = inspect(&partial, true);
        assert!(checked.accepted);
        assert!(has(&checked, NormalizedGapKind::InvalidRecord));
        let mut invalid = partial;
        invalid["usage"]["cacheRead"] = Value::Null;
        let ignored = inspect(&invalid, true);
        assert!(ignored.accepted);
        assert!(has(&ignored, NormalizedGapKind::InvalidRecord));
        for kind in ["compaction", "branch_summary"] {
            let checked = inspect(
                &json!({"type":kind,"summary":"","usage":{"input":1}}),
                false,
            );
            assert!(checked.accepted);
            assert!(has(&checked, NormalizedGapKind::UnknownRecord));
        }
        let checked = inspect(
            &json!({"type":"message","message":{"role":"assistant","content":"body","usage":{"totalTokens":7}}}),
            false,
        );
        assert!(checked.accepted);
        assert!(has(&checked, NormalizedGapKind::UnknownRecord));
    }

    #[test]
    fn ignored_model_usage_cannot_poison_unrelated_native_history() {
        let valid = json!({
            "type":"model_usage", "id":"existing-entry", "parentId":"missing-parent",
            "activeLeafId":"archived-branch", "purpose":"title", "provider":"native",
            "model":"billing-model", "usage":{"input":1},
        });
        for omp in [false, true] {
            for (key, value) in [
                ("purpose", Value::Null),
                ("purpose", json!(" ")),
                ("provider", json!(false)),
                ("model", json!("")),
                ("usage", Value::Null),
                ("usage", json!({"input":-1,"output":"5"})),
            ] {
                let mut ignored = valid.clone();
                ignored[key] = value;
                // The parser drops the entire row before looking at identity
                // or branch fields. A corrupt ignored row cannot shadow an id.
                ignored["parentId"] = json!(["PRIVATE_SENTINEL"]);
                ignored["activeLeafId"] = json!(false);
                let checked = inspect(&ignored, omp);
                assert!(checked.accepted);
                assert!(has(&checked, NormalizedGapKind::InvalidRecord));
                assert!(checked.gaps.iter().all(|(_, detail)| {
                    detail.len() <= 512 && !detail.contains("PRIVATE_SENTINEL")
                }));
            }
            let mut structural = valid.clone();
            structural["parentId"] = json!(false);
            assert!(!inspect(&structural, omp).accepted);
            structural["type"] = json!("usage");
            structural["kind"] = json!("cache_warm");
            structural["usage"] = Value::Null;
            assert!(!inspect(&structural, omp).accepted);
        }
    }

    #[test]
    fn scope_bounds_use_utf8_bytes_and_diagnostics_never_copy_payloads() {
        let at_limit = "é".repeat(MAX_LABEL_BYTES / 2);
        clean(&json!({"type":"session","id":at_limit}), false);
        for key in [
            "id",
            "parentId",
            "leafId",
            "activeLeafId",
            "provider",
            "modelId",
            "title",
            "cwd",
        ] {
            let mut value = json!({"type":"session"});
            value[key] = format!("{at_limit}é").into();
            let checked = inspect(&value, false);
            assert!(!checked.accepted);
            assert!(has(&checked, NormalizedGapKind::InvalidRecord));
        }
        let checked = inspect(
            &json!({"type":"message","timestamp":"PRIVATE_SENTINEL","message":{"role":"assistant","isError":"PRIVATE_SENTINEL","errorMessage":false,"content":[false,{}, {"type":"text"},{"type":"thinking"},{"type":"toolCall"},{"type":"image"},{"type":"PRIVATE_SENTINEL"}],"usage":{"input":-1,"cost":false}}}),
            false,
        );
        assert!(checked.accepted);
        assert_eq!(checked.gaps.len(), MAX_DIAGNOSTICS);
        assert!(
            checked
                .gaps
                .iter()
                .all(|(_, detail)| detail.len() <= 512 && !detail.contains("PRIVATE_SENTINEL"))
        );
    }
}
