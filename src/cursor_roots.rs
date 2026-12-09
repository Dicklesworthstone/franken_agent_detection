//! Cursor CLI stores resumable chats separately from IDE Composer data and
//! readable Agent transcripts. Only its chats directory is a history probe.
use std::path::PathBuf;

pub(super) fn cli_config_override() -> Option<PathBuf> {
    let directory = |key| {
        std::env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    directory("CURSOR_CONFIG_DIR")
        .or_else(|| directory("XDG_CONFIG_HOME").map(|p| p.join("cursor")))
}

pub(crate) fn cli_config_dir() -> Option<PathBuf> {
    cli_config_override().or_else(|| dirs::home_dir().map(|home| home.join(".cursor")))
}
