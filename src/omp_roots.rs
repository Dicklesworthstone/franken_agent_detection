//! Shared Oh My Pi profile and store resolution for detection and ingestion.

use std::path::{Path, PathBuf};

/// Normalize and validate an OMP profile name, mirroring upstream
/// `normalizeProfileName` (dirs.ts): trim; empty and the literal
/// `"default"` mean the default profile (`None`). Where upstream throws
/// (invalid syntax, `.`/`..`, trailing dot, Windows reserved device
/// names), this returns `None` — matching upstream's *module-load* safe
/// path, which falls back to the default profile instead of crashing.
pub(crate) fn normalize_profile_name(profile: &str) -> Option<String> {
    let name = profile.trim();
    if name.is_empty() || name == "default" || name == "." || name == ".." {
        return None;
    }
    if name.ends_with('.') || name.len() > 64 {
        return None;
    }
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !first_ok
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
    {
        return None;
    }
    // Windows reserved device basenames (CON, PRN, AUX, NUL, COM0-9,
    // LPT0-9), including any `BASENAME.<ext>` form, case-insensitive.
    let base = name.split('.').next().unwrap_or(name);
    let upper = base.to_ascii_uppercase();
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit());
    if reserved {
        return None;
    }
    Some(name.to_string())
}

/// Resolve the active profile from the two profile env vars, mirroring
/// upstream `resolveProfileEnv`: `OMP_PROFILE` is canonical and takes
/// precedence whenever it is *set* — an explicitly-empty `OMP_PROFILE`
/// selects the default profile rather than falling through to the
/// legacy `PI_PROFILE`.
pub(crate) fn active_profile(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env("OMP_PROFILE").map_or_else(
        || env("PI_PROFILE").and_then(|pi| normalize_profile_name(&pi)),
        |omp| normalize_profile_name(&omp),
    )
}

/// Enumerate `<profiles_root>/<name>` subdirectories whose names are
/// valid OMP profile names, sorted for determinism.
pub(crate) fn enumerate_profiles(profiles_root: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(profiles_root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let raw = entry.file_name().to_str()?.to_string();
            // A directory literally named "default" is not a valid
            // named profile (upstream maps it to the default profile).
            normalize_profile_name(&raw).map(|name| (name, entry.path()))
        })
        .collect();
    out.sort();
    out
}

/// Test-accessible derivation of candidate omp agent homes with profile
/// provenance, from an explicit home directory and an env lookup —
/// split out so precedence stays unit-testable without touching process
/// environment.
///
/// Mirrors the OMP v18 resolver (upstream `DirResolver` in dirs.ts),
/// as an existence-gated union suitable for archive indexing:
///
/// 1. `PI_CODING_AGENT_SESSION_DIR` — the exact launch-time sessions
///    dir, attributed to the active profile;
/// 2. `PI_CODING_AGENT_DIR` — agent-dir override; upstream ignores it
///    while a named profile is active, so we do too;
/// 3. the default agent dir `~/<cfg>/agent`, where `<cfg>` is
///    `PI_CONFIG_DIR` or `.omp`;
/// 4. every named-profile agent dir `~/<cfg>/profiles/<name>/agent`;
/// 5. XDG roots `$XDG_DATA_HOME/omp` and
///    `$XDG_DATA_HOME/omp/profiles/<name>` when those directories
///    exist (upstream gates XDG on existence; the app-root name is the
///    `omp` constant, not `PI_CONFIG_DIR`). XDG flattens the `agent/`
///    segment, which `pi_wire::sessions_dir` already handles.
///
/// Entries 1–3 are pushed unconditionally (scanning tolerates missing
/// dirs); 4–5 are enumerated from the filesystem. Callers dedupe by
/// canonical path, first-wins, so more-specific provenance stays ahead.
#[must_use]
pub(crate) fn homes_from(
    home: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<(PathBuf, Option<String>)> {
    let trimmed = |key: &str| {
        env(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    let profile = active_profile(env);

    if let Some(data_root) = trimmed("CASS_OMP_DATA_ROOT") {
        let root = PathBuf::from(data_root);
        for (name, dir) in enumerate_profiles(&root.join("profiles")) {
            out.push((dir.join("agent"), Some(name)));
        }
        let agent = root.join("agent");
        if agent.is_dir() {
            out.push((agent, None));
        }
        out.push((root, profile));
        return out;
    }

    if let Some(session_dir) = trimmed("PI_CODING_AGENT_SESSION_DIR") {
        out.push((PathBuf::from(session_dir), profile.clone()));
    }
    if profile.is_none() {
        if let Some(agent_dir) = trimmed("PI_CODING_AGENT_DIR") {
            out.push((PathBuf::from(agent_dir), None));
        }
    }

    if let Some(home) = home {
        // Upstream resolves the config root via Node `path.join(home,
        // name)`, which keeps even an absolute-looking override *under*
        // home; Rust `Path::join` would replace the whole path, so
        // strip leading separators to preserve upstream semantics.
        let cfg_name = trimmed("PI_CONFIG_DIR")
            .map(|v| v.trim_start_matches(['/', '\\']).to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| ".omp".to_string());
        let base = home.join(cfg_name);
        out.push((base.join("agent"), None));
        for (name, dir) in enumerate_profiles(&base.join("profiles")) {
            out.push((dir.join("agent"), Some(name)));
        }
    }

    if let Some(xdg_data) = trimmed("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.map(|home| home.join(".local/share")))
    {
        let app_root = xdg_data.join("omp");
        if app_root.is_dir() {
            for (name, dir) in enumerate_profiles(&app_root.join("profiles")) {
                out.push((dir, Some(name)));
            }
            out.push((app_root, None));
        }
    }

    out
}
