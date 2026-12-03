//! Explicit remote histories never follow a copied configuration's registrations.

use std::path::{Component, Path, PathBuf};

use super::{LOG, ScanRoot, child_dirs, ordinary_dir, path_is_excluded, readable_file};

#[derive(Clone, Copy)]
enum Scope {
    Transcript,
    Session,
    Sessions,
    Workspace,
}

pub(super) struct Selection {
    pub(super) root: ScanRoot,
    scope: Scope,
    original_path: Option<String>,
}

fn application_name(name: &str) -> bool {
    name == ".craft-agent"
        || name.strip_prefix(".craft-agent-").is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn scope(parts: &[&str]) -> Option<Scope> {
    let last = *parts.last()?;
    if last == LOG {
        return Some(Scope::Transcript);
    }
    if last == "sessions" {
        return Some(Scope::Sessions);
    }
    if parts.iter().rev().nth(1) == Some(&"sessions") {
        return Some(Scope::Session);
    }
    // A workspace or session may itself be named like an application.
    if parts
        .iter()
        .rev()
        .nth(1)
        .is_some_and(|parent| matches!(*parent, "workspaces" | "workspaces.noindex"))
    {
        return Some(Scope::Workspace);
    }
    if application_name(last)
        || matches!(
            last,
            "config.json" | "credentials.enc" | "workspaces" | "workspaces.noindex"
        )
    {
        return None;
    }
    // Registered external workspaces have arbitrary names. They are admitted
    // only through their own `sessions/<id>/session.jsonl`, never recursively
    // or by reading config.json. Header admission remains the parser's job.
    Some(Scope::Workspace)
}

fn source_parts(source: &str) -> Option<Vec<&str>> {
    if source.chars().any(char::is_control) {
        return None;
    }
    let parts: Vec<_> = source
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty()
        || parts.iter().enumerate().any(|(index, part)| {
            matches!(*part, "." | "..")
                || (part.contains(':')
                    && !(index == 0
                        && part.len() == 2
                        && part.as_bytes()[0].is_ascii_alphabetic()
                        && part.ends_with(':')))
        })
    {
        return None;
    }
    Some(parts)
}

impl Selection {
    pub(super) fn resolve(root: &ScanRoot, excluded: &[PathBuf]) -> Option<Self> {
        if path_is_excluded(&root.path, excluded)
            || root
                .path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return None;
        }
        if let Some(source) = root.mirrored_source_path.as_deref() {
            let parts = source_parts(source)?;
            let scope = scope(&parts)?;
            // The shared transport resolver uses '/' for an explicit
            // contents-copy suffix. Normalize only that resolver input;
            // placeholders retain the original remote separator spelling.
            let resolver = root
                .clone()
                .with_mirrored_source_path(source.replace('\\', "/"));
            let path = match scope {
                Scope::Transcript => resolver.mirrored_file()?,
                _ => resolver.mirrored_store(&[*parts.last()?])?,
            };
            return Some(Self {
                scope: selected_scope(scope, &path),
                root: root.with_path(path),
                original_path: Some(source.trim_end_matches(['/', '\\']).to_owned()),
            });
        }

        let parts: Vec<_> = root
            .path
            .iter()
            .map(|part| part.to_str().unwrap_or(""))
            .collect();
        let scope = scope(&parts)?;
        match scope {
            Scope::Transcript => {
                // The ordinary file check is repeated by sources(). Reject a
                // linked selected parent before reading the transcript too.
                if !root.path.parent().is_some_and(ordinary_dir) {
                    return None;
                }
            }
            _ if !ordinary_dir(&root.path) => return None,
            _ => {}
        }
        Some(Self {
            root: root.clone(),
            scope: selected_scope(scope, &root.path),
            original_path: None,
        })
    }

    pub(super) fn files(&self, excluded: &[PathBuf]) -> Vec<PathBuf> {
        if path_is_excluded(&self.root.path, excluded) {
            return Vec::new();
        }
        match self.scope {
            Scope::Transcript => vec![self.root.path.clone()],
            Scope::Session => vec![self.root.path.join(LOG)],
            Scope::Sessions => child_dirs(&self.root.path, excluded)
                .into_iter()
                .map(|session| session.join(LOG))
                .collect(),
            Scope::Workspace => child_dirs(&self.root.path.join("sessions"), excluded)
                .into_iter()
                .map(|session| session.join(LOG))
                .collect(),
        }
    }

    pub(super) fn session_directory(&self, file: &Path) -> Option<String> {
        let source = self.original_path.as_deref()?;
        if matches!(self.scope, Scope::Transcript) {
            return original_parent(source);
        }
        let relative = file.parent()?.strip_prefix(&self.root.path).ok()?;
        let mut original = source.to_owned();
        for part in relative {
            append_component(&mut original, part.to_str()?);
        }
        Some(original)
    }
}

fn selected_scope(scope: Scope, path: &Path) -> Scope {
    if matches!(scope, Scope::Workspace)
        && readable_file(&path.join(LOG))
        && !ordinary_dir(&path.join("sessions"))
    {
        Scope::Session
    } else {
        scope
    }
}

fn original_parent(path: &str) -> Option<String> {
    let boundary = path.rfind(['/', '\\'])?;
    let parent = &path[..boundary];
    // Keep the root separator; a bare drive prefix denotes a relative path.
    let keep_separator = boundary == 0
        || (parent.len() == 2
            && parent.as_bytes()[0].is_ascii_alphabetic()
            && parent.ends_with(':'));
    Some(path[..boundary + usize::from(keep_separator)].to_owned())
}

fn append_component(path: &mut String, component: &str) {
    let separator = if path.contains('\\') && !path.contains('/') {
        '\\'
    } else {
        '/'
    };
    if !path.ends_with(['/', '\\']) {
        path.push(separator);
    }
    path.push_str(component);
}

/// Direct remote roots have no transport mapping. Craft's recorded workspace
/// and session ID still identify the native session directory without opening it.
pub(super) fn recorded_session_directory(workspace: &str, session_id: &str) -> String {
    let mut directory = workspace.to_owned();
    append_component(&mut directory, "sessions");
    append_component(&mut directory, session_id);
    directory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_transcript_parents_keep_root_and_drive_separators() {
        for (source, expected) in [
            ("/session.jsonl", "/"),
            (r"C:\session.jsonl", r"C:\"),
            ("C:/session.jsonl", "C:/"),
            (r"\\server\share\session.jsonl", r"\\server\share"),
            ("~/sessions/demo/session.jsonl", "~/sessions/demo"),
        ] {
            assert_eq!(original_parent(source).as_deref(), Some(expected));
        }
        assert!(original_parent("session.jsonl").is_none());
    }
}
