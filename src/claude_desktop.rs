//! Claude Desktop's Code and Cowork session stores, shared by local and copied sources.
use std::path::{Path, PathBuf};

const WINDOWS_PACKAGE: &[&str] = &[
    "AppData",
    "Local",
    "Packages",
    "Claude_pzs8sxrjxfjjc",
    "LocalCache",
    "Roaming",
    "Claude",
];
const BASES: &[&[&str]] = &[
    &["Library", "Application Support", "Claude"],
    &[".config", "Claude"],
    &["AppData", "Roaming", "Claude"],
    WINDOWS_PACKAGE,
];
const SESSION_DIRS: [&str; 2] = ["claude-code-sessions", "local-agent-mode-sessions"];

pub(crate) fn stores() -> impl Iterator<Item = Vec<&'static str>> {
    BASES.iter().flat_map(|base| {
        SESSION_DIRS.map(|leaf| base.iter().copied().chain(std::iter::once(leaf)).collect())
    })
}

#[cfg(feature = "connectors")]
pub(crate) fn is_store(parts: &[&str]) -> bool {
    parts
        .split_last()
        .is_some_and(|(leaf, base)| SESSION_DIRS.contains(leaf) && BASES.contains(&base))
}

pub(crate) fn home_roots(home: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    stores().map(|parts| home.join(parts.iter().collect::<PathBuf>()))
}

pub(crate) fn native_roots(xdg: Option<&Path>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = home.into_iter().flat_map(home_roots).collect::<Vec<_>>();
    let mut add = |base: PathBuf| {
        for name in SESSION_DIRS {
            let path = base.join(name);
            if !roots.contains(&path) {
                roots.push(path);
            }
        }
    };
    if let Some(xdg) = xdg {
        add(xdg.join("Claude"));
    }
    #[cfg(windows)]
    {
        if let Some(roaming) = std::env::var_os("APPDATA").filter(|p| !p.is_empty()) {
            add(PathBuf::from(roaming).join("Claude"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|p| !p.is_empty()) {
            add(PathBuf::from(local).join(WINDOWS_PACKAGE[2..].iter().collect::<PathBuf>()));
        }
    }
    roots
}
