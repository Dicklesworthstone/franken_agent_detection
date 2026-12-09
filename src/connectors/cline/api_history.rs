//! Legacy history readers: Cline v3.18.0 core/storage/disk.ts and Roo Code
//! b867ec9145750d0ae1ff7f02d35406e9bf2a0b16 core/task-persistence/apiMessages.ts.
//! Roo's core/condense/index.ts::getEffectiveApiHistory preserves an archive
//! of messages which may be absent from the model context after compaction.

use std::collections::HashSet;
use std::path::Path;

use serde_json::{Value, json};

pub(super) fn is_display_history(path: &Path, rows: &[Value]) -> bool {
    match path.file_name().and_then(|name| name.to_str()) {
        Some("ui_messages.json") => true,
        // Both writers used this historical filename. The row envelope, not
        // the name of the directory an archive was copied into, identifies it.
        Some("claude_messages.json") => rows.iter().any(|row| {
            matches!(row.get("type").and_then(Value::as_str), Some("say" | "ask"))
                && row.get("role").is_none()
        }),
        _ => false,
    }
}

fn flag(row: &Value, field: &str) -> bool {
    row.get(field).and_then(Value::as_bool) == Some(true)
}

fn id<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field)?.as_str().filter(|id| !id.is_empty())
}

// Plain Cline API archives have no evidence about Roo's effective context.
pub(super) fn has_context_records(rows: &[Value]) -> bool {
    rows.iter().any(|row| {
        flag(row, "isSummary")
            || flag(row, "isTruncationMarker")
            || id(row, "truncationParent").is_some()
            || id(row, "condenseParent").is_some()
    })
}

pub(super) struct EffectiveContext<'a> {
    last_summary: Option<usize>,
    tool_calls: HashSet<&'a str>,
    truncations: HashSet<&'a str>,
}

impl<'a> EffectiveContext<'a> {
    pub(super) fn new(rows: &'a [Value]) -> Self {
        let last_summary = rows.iter().rposition(|row| flag(row, "isSummary"));
        let active = &rows[last_summary.unwrap_or(0)..];
        let mut context = Self {
            last_summary,
            tool_calls: HashSet::new(),
            truncations: HashSet::new(),
        };
        if last_summary.is_some() {
            // Roo checks links across the entire suffix before filtering
            // truncated messages; a tool result may follow a summary which
            // replaced its original request.
            for row in active {
                if row["role"] == "assistant"
                    && let Some(blocks) = row["content"].as_array()
                {
                    context.tool_calls.extend(
                        blocks
                            .iter()
                            .filter(|block| block["type"] == "tool_use")
                            .filter_map(|block| id(block, "id")),
                    );
                }
            }
        }
        for row in active {
            if flag(row, "isTruncationMarker")
                && !context.wholly_orphaned(row)
                && let Some(marker) = id(row, "truncationId")
            {
                context.truncations.insert(marker);
            }
        }
        context
    }

    fn orphaned_result(&self, block: &Value) -> bool {
        self.last_summary.is_some()
            && block["type"] == "tool_result"
            && !id(block, "tool_use_id").is_some_and(|call| self.tool_calls.contains(call))
    }

    fn wholly_orphaned(&self, row: &Value) -> bool {
        self.last_summary.is_some()
            && row["role"] == "user"
            && row["content"]
                .as_array()
                .is_some_and(|blocks| blocks.iter().all(|block| self.orphaned_result(block)))
    }

    pub(super) fn annotate<'r>(
        &self,
        index: usize,
        row: &Value,
        extra: &mut Value,
        role: &'r str,
    ) -> &'r str {
        let in_context = self.last_summary.is_none_or(|summary| index >= summary)
            && !id(row, "truncationParent").is_some_and(|id| self.truncations.contains(id))
            && !self.wholly_orphaned(row);
        if !extra["cass"].is_object() {
            extra["cass"] = json!({});
        }
        extra["cass"]["in_active_context"] = Value::Bool(in_context);
        if in_context
            && self.last_summary.is_some()
            && row["role"] == "user"
            && let Some(blocks) = row["content"].as_array()
        {
            let omitted: Vec<_> = blocks
                .iter()
                .enumerate()
                .filter_map(|(index, block)| self.orphaned_result(block).then_some(index))
                .collect();
            if !omitted.is_empty() {
                extra["cass"]["inactive_content_block_indices"] = json!(omitted);
            }
        }
        if flag(row, "isSummary") {
            extra["cass"]["context_record"] = json!("summary");
            "system"
        } else if flag(row, "isTruncationMarker") {
            extra["cass"]["context_record"] = json!("truncation");
            "system"
        } else {
            role
        }
    }
}
