//! Native VS Code chat history locations shared by detection and scanning.

use std::fs;
use std::path::{Path, PathBuf};

/// VS Code product directories that host a `User` tree.
pub(crate) const PRODUCT_DIRS: &[&str] = &["Code", "Code - Insiders", "VSCodium"];

/// Default VS Code `User` roots probed when no explicit scan roots are given.
pub(crate) fn default_user_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for product in PRODUCT_DIRS {
            roots.push(home.join(".config").join(product).join("User"));
            roots.push(
                home.join("Library/Application Support")
                    .join(product)
                    .join("User"),
            );
            roots.push(home.join("AppData/Roaming").join(product).join("User"));
        }
    }
    if let Some(config) = dirs::config_dir() {
        for product in PRODUCT_DIRS {
            roots.push(config.join(product).join("User"));
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

/// Return the concrete chat containers only. A workspaceStorage directory
/// or state.vscdb exists in ordinary VS Code installs without chat history.
pub(crate) fn native_history_roots() -> Vec<PathBuf> {
    fn has_session(container: &Path) -> bool {
        let Ok(entries) = fs::read_dir(container) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("json" | "jsonl")
            ) && path.is_file()
        })
    }

    let mut roots = Vec::new();
    for user in default_user_roots() {
        for store in ["emptyWindowChatSessions", "transferredChatSessions"] {
            let container = user.join("globalStorage").join(store);
            if has_session(&container) {
                roots.push(container);
            }
        }
        if let Ok(workspaces) = fs::read_dir(user.join("workspaceStorage")) {
            for workspace in workspaces.flatten() {
                let container = workspace.path().join("chatSessions");
                if has_session(&container) {
                    roots.push(container);
                }
            }
        }
    }
    roots.sort();
    roots
}
