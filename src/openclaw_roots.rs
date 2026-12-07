//! Native OpenClaw state directory selection (openclaw/openclaw,
//! src/config/state-dir.ts and src/cli/profile-utils.ts).

use std::path::{Path, PathBuf};

use crate::lexical_absolute;

fn setting(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn home_setting(key: &str) -> Option<String> {
    setting(key).filter(|v| v != "undefined" && v != "null")
}

// Replace the tilde prefix before lexical resolution, like Node. Joining a
// suffix as a separate path would discard the selected home for "~//dir".
fn user_path(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    let path = if value == "~" || value.starts_with("~/") || value.starts_with("~\\") {
        let mut expanded = home?.as_os_str().to_owned();
        expanded.push(&value[1..]);
        PathBuf::from(expanded)
    } else {
        PathBuf::from(value)
    };
    lexical_absolute(path)
}

pub(crate) fn state_dir() -> Option<PathBuf> {
    let os_home = home_setting("HOME")
        .or_else(|| home_setting("USERPROFILE"))
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .or_else(|| std::env::current_dir().ok());
    let home = match home_setting("OPENCLAW_HOME") {
        Some(value) => user_path(&value, os_home.as_deref()),
        None => os_home.and_then(lexical_absolute),
    };
    if let Some(value) = setting("OPENCLAW_STATE_DIR") {
        return user_path(&value, home.as_deref());
    }
    let profile = setting("OPENCLAW_PROFILE").filter(|name| {
        !name.eq_ignore_ascii_case("default")
            && name.len() <= 64
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    });
    Some(home?.join(profile.map_or_else(|| ".openclaw".to_owned(), |p| format!(".openclaw-{p}"))))
}
