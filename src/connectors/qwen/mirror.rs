//! Preserve the native layout of selected Qwen stores inside opaque transports.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use super::{QwenConnector, QwenSourceRoot, ScanRoot};

impl QwenSourceRoot {
    pub(super) fn append_mirrors(roots: &mut Vec<Self>, selection: &ScanRoot) {
        let relative = selection.mirrored_source_suffix(&[".qwen"]);
        for store in ["projects", "tmp"] {
            let suffix = match relative.as_deref() {
                Some([name, suffix @ ..]) if *name == store => suffix,
                Some([_, ..]) => continue,
                _ => &[],
            };
            let store_path = [".qwen", store];
            let is_directory = matches!(
                (store, suffix),
                (_, [] | [_] | [_, "chats"])
                    | (
                        "projects",
                        [_, "chats", "archive"] | [_, "subagents"] | [_, "subagents", _]
                    )
            );
            let root = if is_directory {
                selection
                    .mirrored_store(&store_path)
                    .map(|path| selection.with_path(path))
            } else {
                selection.mirrored_file_in_store(&store_path)
            };
            if let Some(root) = root {
                // This path represents provider layout for classification and ID checks.
                // It is never opened, nor is it joined onto the transport path.
                let logical_root = Path::new(store).join(suffix.iter().collect::<PathBuf>());
                roots.push(Self {
                    root,
                    include_legacy: store == "tmp",
                    mirror_layout: Some(logical_root),
                });
            }
        }
    }

    pub(super) fn layout_for<'a>(&'a self, path: &'a Path) -> Cow<'a, Path> {
        match &self.mirror_layout {
            Some(base) if path == self.root.path => Cow::Borrowed(base),
            Some(base) => Cow::Owned(
                base.join(
                    path.strip_prefix(&self.root.path)
                        .expect("walked transcript belongs to its root"),
                ),
            ),
            None => Cow::Borrowed(path),
        }
    }
}

pub(super) fn is_transcript(layout: &Path) -> bool {
    let parts: Vec<_> = layout
        .iter()
        .map(|part| part.to_str().unwrap_or_default())
        .collect();
    match parts.as_slice() {
        ["projects", _, "chats", _] | ["projects", _, "chats", "archive", _] => {
            QwenConnector::is_native_session_file(layout)
        }
        ["projects", _, "subagents", _, _] => QwenConnector::is_subagent_session_file(layout),
        ["tmp", _, "chats", _] => QwenConnector::is_legacy_session_file(layout),
        _ => false,
    }
}
