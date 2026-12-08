//! Gemini records function responses in user-role API turns. Its scheduler
//! can also attach a copy of that response to the preceding model message.
use super::{
    HashSet, Value, append_gemini_text, append_gemini_tool_result, gemini_call_id,
    gemini_call_name, gemini_content_parts, gemini_part_text,
};

fn response(part: &Value) -> Option<&Value> {
    part.get("functionResponse")
        .filter(|r| gemini_call_name(r).is_some())
}

fn is_tool_turn(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("user")
        && gemini_content_parts(item)
            .iter()
            .any(|part| response(part).is_some())
        && !item
            .get("displayContent")
            .is_some_and(|v| !gemini_part_text(v).trim().is_empty())
}

/// convertSessionToClientHistory bounds result deduplication to one model
/// exchange. A later exchange can reuse the same call ID.
pub(super) fn recorded_in_round(following: &[Value]) -> HashSet<(Option<&str>, &str)> {
    following
        .iter()
        .take_while(|m| {
            !matches!(
                m.get("type").and_then(Value::as_str),
                Some("gemini" | "model") | None
            )
        })
        .filter(|m| is_tool_turn(m))
        .flat_map(gemini_content_parts)
        .filter_map(response)
        .filter_map(|r| Some((gemini_call_id(r), gemini_call_name(r)?)))
        .collect()
}

pub(super) fn project(
    item: &Value,
    seen: &mut HashSet<(String, String)>,
) -> Option<(String, Vec<String>)> {
    if !is_tool_turn(item) {
        return None;
    }
    let mut content = String::new();
    let mut ids = Vec::new();
    let mut any_new = false;
    for part in gemini_content_parts(item) {
        if let Some(r) = response(part) {
            let name = gemini_call_name(r).expect("validated named function response");
            let id = gemini_call_id(r);
            if let Some(id) = id {
                if !seen.insert((id.to_owned(), name.to_owned())) {
                    continue;
                }
                ids.push(id.to_owned());
            }
            any_new = true;
            let mut readable = false;
            append_gemini_tool_result(&mut content, part, name, id, &mut readable);
            if !readable {
                append_gemini_text(&mut content, &format!("[Tool result: {name}]"));
            }
        } else if let Some(text) = part
            .as_str()
            .or_else(|| part.get("text").and_then(Value::as_str))
        {
            append_gemini_text(&mut content, text);
        }
    }
    if !any_new {
        // Replaying an entire response turn can repeat its auxiliary text too.
        content.clear();
    }
    Some((content, ids))
}
