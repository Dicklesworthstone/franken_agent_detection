//! Cursor puts the native minute-resolution time inside a user text block.
//! A redacted producer record is at https://forum.cursor.com/t/166592/7.

use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use serde_json::Value;

use crate::connectors::utils::{extract_content_part, flatten_content};

fn offset(text: &str) -> Option<FixedOffset> {
    let rest = text.strip_prefix("UTC")?;
    if rest.is_empty() {
        return FixedOffset::east_opt(0);
    }
    let (sign, digits) = rest.split_at_checked(1)?;
    let direction = match sign {
        "+" => 1,
        "-" => -1,
        _ => return None,
    };
    let (hour, minute) = digits.split_once(':').unwrap_or((digits, "00"));
    if hour.is_empty()
        || hour.len() > 2
        || minute.len() != 2
        || !hour
            .bytes()
            .chain(minute.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hours: i32 = hour.parse().ok()?;
    let minutes: i32 = minute.parse().ok()?;
    if minutes >= 60 {
        return None;
    }
    FixedOffset::east_opt(direction * (hours * 3600 + minutes * 60))
}

fn time(text: &str) -> Option<i64> {
    let (clock, zone) = text.trim().strip_suffix(')')?.rsplit_once('(')?;
    let local = NaiveDateTime::parse_from_str(clock.trim_end(), "%A, %b %e, %Y, %l:%M %p").ok()?;
    Some(
        offset(zone)?
            .from_local_datetime(&local)
            .single()?
            .timestamp_millis(),
    )
}

// Only accept a complete, leading producer envelope. A tag quoted in ordinary
// prose or a tool result is content. Preserve malformed envelopes verbatim.
pub(crate) fn unwrap(text: &str) -> Option<(&str, Option<i64>)> {
    let trimmed = text.trim();
    let (wrapped, stamp) = if let Some(tagged) = trimmed.strip_prefix("<timestamp>") {
        let (clock, rest) = tagged.split_once("</timestamp>")?;
        (rest.trim_start(), Some(time(clock)?))
    } else {
        (trimmed, None)
    };
    let query = wrapped
        .strip_prefix("<user_query>")?
        .strip_suffix("</user_query>")?;
    Some((query.trim_matches(['\r', '\n']), stamp))
}

pub(super) fn content(value: &Value) -> (String, Option<i64>) {
    if let Some(text) = value.as_str() {
        let (text, stamp) = unwrap(text).unwrap_or((text, None));
        return (text.to_owned(), stamp);
    }
    let Some(parts) = value.as_array() else {
        return (flatten_content(value), None);
    };
    let mut content = String::new();
    let mut timestamp = None;
    for part in parts {
        if let Some(text) = extract_content_part(part) {
            let (text, stamp) = unwrap(&text).unwrap_or((&text, None));
            if timestamp.is_none() {
                timestamp = stamp;
            }
            if !text.is_empty() {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(text);
            }
        }
    }
    (content, timestamp)
}
