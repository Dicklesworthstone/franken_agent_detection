//! Select the highest canonical generation in each native project/session directory.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::super::utils::{excluded_scan_paths_from_env, path_is_excluded};
use super::{
    DiscoveredSourceFile, DiscoveredSourceRole, ScanContext, ScanRoot, file_modified_since,
};

pub(super) const STORE: &[&str] = &[".dsh", "sessions"];

/// Upstream encodes v0 without a tag. A tagged filename uses a nonzero
/// canonical decimal; leading zeroes and migration scratch suffixes are ignored.
pub(super) fn generation(path: &Path) -> Option<(u64, bool)> {
    let name = path.file_name()?.to_str()?;
    let plain = name.strip_suffix(".zstd").unwrap_or(name);
    let stem = plain.strip_suffix(".jsonl")?;
    let version = if stem == "session" {
        0
    } else {
        let number = stem.strip_prefix("session.v")?;
        if number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        number.parse::<u64>().ok().filter(|n| *n <= (1 << 53) - 1)?
    };
    Some((version, plain != name))
}

fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn is_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

fn project(name: &str) -> bool {
    name == "_no-cwd" || (name.len() > 4 && name.starts_with("--") && name.ends_with("--"))
}

fn project_dir(path: &Path) -> bool {
    is_dir(path)
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(project)
        && path
            .parent()
            .is_some_and(|p| p.ends_with("sessions") && is_dir(p))
}

fn newest(session: &Path) -> Option<PathBuf> {
    // Select before filtering. A hidden, excluded, or unsupported newer log
    // must never cause an older generation to be presented as current.
    fs::read_dir(session)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            Some((generation(&path)?, path))
        })
        .max_by_key(|(key, _)| *key)
        .map(|(_, path)| path)
}

fn children(path: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    if path_is_excluded(path, excluded) || !is_dir(path) {
        return Vec::new();
    }
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .filter(|p| !path_is_excluded(p, excluded))
        .collect()
}

fn session_file(session: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    if path_is_excluded(session, excluded) || !is_dir(session) {
        return Vec::new();
    }
    newest(session).into_iter().collect()
}

fn in_project(path: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    children(path, excluded)
        .into_iter()
        .filter_map(|d| newest(&d))
        .collect()
}

fn in_store(path: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    children(path, excluded)
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(project))
        .flat_map(|p| in_project(&p, excluded))
        .collect()
}

#[derive(Debug)]
pub(super) struct Candidate {
    pub path: PathBuf,
    session_name: String,
    exact_mirror: bool,
}

impl Candidate {
    pub fn still_current(&self) -> bool {
        self.exact_mirror || self.path.parent().and_then(newest).as_ref() == Some(&self.path)
    }

    pub fn check_header(&self, header: &serde_json::Value) -> Result<()> {
        let version = super::records::header_version(header)?;
        let (named, _) = generation(&self.path).expect("selected canonical filename");
        anyhow::ensure!(
            named == version || (named == 0 && version <= 3),
            "DeepSeek generation/header version mismatch"
        );
        let id = header["id"].as_str().expect("validated header id");
        let encoded = encode_id(id);
        // Both exporter layouts have been observed: the native writer uses
        // encodeSegment(id); the reported UUID archive adds "session-".
        anyhow::ensure!(
            self.session_name == encoded
                || self.session_name.strip_prefix("session-") == Some(encoded.as_str()),
            "DeepSeek directory/header id mismatch"
        );
        Ok(())
    }
}

fn encode_id(id: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for unit in id.encode_utf16() {
        if let Ok(b) = u8::try_from(unit)
            && (b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && !matches!(id, "." | "..")
        {
            out.push(char::from(b));
        } else {
            write!(out, "~{unit:04X}").expect("write to String");
        }
    }
    out
}

fn local_files(path: &Path, excluded: &[PathBuf]) -> Vec<PathBuf> {
    if path.ancestors().skip(1).any(|ancestor| {
        (ancestor.ends_with(".dsh") || crate::dsh_home().as_deref() == Some(ancestor))
            && !path.starts_with(ancestor.join("sessions"))
    }) {
        return Vec::new();
    }
    if generation(path).is_some() {
        return path
            .parent()
            .filter(|p| is_dir(p) && p.parent().is_some_and(project_dir))
            .and_then(newest)
            .filter(|p| p == path)
            .into_iter()
            .collect();
    }
    if !is_dir(path) {
        return Vec::new();
    }
    if path.parent().is_some_and(project_dir) {
        session_file(path, excluded)
    } else if project_dir(path) {
        in_project(path, excluded)
    } else if path.ends_with("sessions") {
        in_store(path, excluded)
    } else if path.ends_with(".dsh") || crate::dsh_home().as_deref() == Some(path) {
        in_store(&path.join("sessions"), excluded)
    } else if is_dir(&path.join(".dsh")) {
        in_store(&path.join(".dsh/sessions"), excluded)
    } else {
        in_store(&path.join("sessions"), excluded)
    }
}

fn candidates(root: &ScanRoot, excluded: &[PathBuf]) -> Vec<Candidate> {
    if path_is_excluded(&root.path, excluded) {
        return Vec::new();
    }
    let mut selected_session = None;
    let paths = if root.origin.is_remote() {
        match root.mirrored_source_suffix(STORE).as_deref() {
            Some([p, id, name]) if project(p) && generation(Path::new(name)).is_some() => {
                return root
                    .mirrored_file_in_store(STORE)
                    .into_iter()
                    .filter(|r| !path_is_excluded(&r.path, excluded))
                    .map(|r| Candidate {
                        path: r.path,
                        session_name: (*id).to_string(),
                        exact_mirror: true,
                    })
                    .collect();
            }
            suffix => {
                let Some(dir) = root.mirrored_store(STORE) else {
                    return Vec::new();
                };
                match suffix {
                    None | Some([]) => in_store(&dir, excluded),
                    Some([p]) if project(p) => in_project(&dir, excluded),
                    Some([p, id]) if project(p) => {
                        selected_session = Some((*id).to_string());
                        session_file(&dir, excluded)
                    }
                    _ => Vec::new(),
                }
            }
        }
    } else {
        local_files(&root.path, excluded)
    };
    paths
        .into_iter()
        .filter(|p| !path_is_excluded(p, excluded) && is_file(p))
        .filter_map(|path| {
            Some(Candidate {
                session_name: selected_session
                    .clone()
                    .or_else(|| Some(path.parent()?.file_name()?.to_str()?.to_string()))?,
                path,
                exact_mirror: false,
            })
        })
        .collect()
}

pub(super) struct Source {
    pub root: ScanRoot,
    pub candidate: Candidate,
    pub file: DiscoveredSourceFile,
}

pub(super) fn sources(ctx: &ScanContext) -> Result<Vec<Source>> {
    let excluded = excluded_scan_paths_from_env()?;
    let roots = if ctx.use_default_detection() {
        crate::dsh_home().map(ScanRoot::local).into_iter().collect()
    } else {
        ctx.scan_roots.clone()
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        let mut choices = candidates(&root, &excluded);
        choices.sort_by(|a, b| a.path.cmp(&b.path));
        for candidate in choices {
            let Ok(key) = fs::canonicalize(&candidate.path) else {
                continue;
            };
            if !file_modified_since(&candidate.path, ctx.since_ts)
                || !seen.insert((root.origin.source_id.clone(), key))
            {
                continue;
            }
            let file = DiscoveredSourceFile::new(
                "dsh",
                &root,
                candidate.path.clone(),
                DiscoveredSourceRole::PrimarySessionLog,
                true,
            )
            .with_fs_metadata();
            out.push(Source {
                root: root.clone(),
                candidate,
                file,
            });
        }
    }
    Ok(out)
}

pub(crate) fn detect_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let Ok(excluded) = excluded_scan_paths_from_env() else {
        return Vec::new();
    };
    roots
        .iter()
        .filter(|p| {
            if path_is_excluded(p, &excluded) {
                return false;
            }
            let marker_dir = p.join("storages");
            let marker = marker_dir.join("session_projcache.json");
            (is_dir(p)
                && is_dir(&marker_dir)
                && !path_is_excluded(&marker, &excluded)
                && is_file(&marker))
                || candidates(&ScanRoot::local((*p).clone()), &excluded)
                    .iter()
                    .any(super::admitted)
        })
        .cloned()
        .collect()
}
