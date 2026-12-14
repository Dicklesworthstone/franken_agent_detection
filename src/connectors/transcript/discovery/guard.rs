//! Handle-relative access to a caller-selected directory and its observations.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};

use super::super::selected::{FileObservation, changed_source};
use super::DiscoveredTranscriptFile;

#[derive(Debug, Clone)]
pub(super) struct DirectoryObservation {
    pub(super) relative_path: PathBuf,
    pub(super) observation: FileObservation,
}

/// Only this handle is opened using ambient authority. All descendants are
/// resolved one component at a time, refusing links on every component.
#[derive(Debug)]
pub(super) struct DirectoryGuard {
    pub(super) dir: Dir,
    path: PathBuf,
    observation: FileObservation,
}

impl DirectoryGuard {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        // Normalize a trailing slash or `/.` before inspecting the root leaf:
        // OS metadata calls can otherwise dereference a directory symlink.
        let path: PathBuf = std::path::absolute(path)?.components().collect();
        let before = fs::symlink_metadata(&path)?;
        if !before.is_dir() || before.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "selected transcript root must be a directory, not a link",
            ));
        }
        let observation = FileObservation::capture(&before)?;
        let dir = Dir::open_ambient_dir(&path, cap_std::ambient_authority())?;
        let guard = Self {
            dir,
            path,
            observation,
        };
        guard.check()?;
        Ok(guard)
    }

    pub(super) fn check(&self) -> io::Result<()> {
        let current = fs::symlink_metadata(&self.path).map_err(|_| changed_source())?;
        if !current.is_dir() || current.file_type().is_symlink() {
            return Err(changed_source());
        }
        self.observation.check(&current)?;
        self.observation.check_cap(&self.dir.dir_metadata()?)
    }

    pub(super) fn open_directory(&self, relative: &Path) -> io::Result<Dir> {
        let mut dir = self.dir.try_clone()?;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Err(changed_source());
            };
            dir = dir.open_dir_nofollow(name)?;
        }
        Ok(dir)
    }

    pub(super) fn check_directory(&self, saved: &DirectoryObservation) -> io::Result<()> {
        let dir = self.open_directory(&saved.relative_path)?;
        saved.observation.check_cap(&dir.dir_metadata()?)
    }
}

impl DiscoveredTranscriptFile {
    fn checked_parent(&self) -> io::Result<Dir> {
        self.root.check()?;
        let mut dir = self.root.dir.try_clone()?;
        for ancestor in &self.ancestors {
            let name = ancestor
                .relative_path
                .file_name()
                .ok_or_else(changed_source)?;
            let metadata = dir.symlink_metadata(name)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(changed_source());
            }
            ancestor.observation.check_cap(&metadata)?;
            let opened = dir.open_dir_nofollow(name);
            let child = match opened {
                Ok(child) => child,
                Err(error) => {
                    // Preserve genuine access failures, but classify a link
                    // or revision replacement between stat and open as drift.
                    let current = dir.symlink_metadata(name)?;
                    if !current.is_dir() || current.file_type().is_symlink() {
                        return Err(changed_source());
                    }
                    ancestor.observation.check_cap(&current)?;
                    return Err(error);
                }
            };
            dir = child;
            ancestor.observation.check_cap(&dir.dir_metadata()?)?;
        }
        Ok(dir)
    }

    fn check_leaf(&self, parent: &Dir) -> io::Result<()> {
        let name = self.relative_path.file_name().ok_or_else(changed_source)?;
        let metadata = parent.symlink_metadata(name)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(changed_source());
        }
        self.observation.check_cap(&metadata)
    }

    pub(in super::super) fn check_metadata(&self) -> io::Result<()> {
        let parent = self.checked_parent()?;
        self.check_leaf(&parent)?;
        self.root.check()
    }

    pub(in super::super) fn open_checked(&self) -> io::Result<File> {
        let parent = self.checked_parent()?;
        self.check_leaf(&parent)?;
        let name = self.relative_path.file_name().ok_or_else(changed_source)?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        // A selected regular file may become a FIFO just before open. The
        // handle must still pass the regular-file and revision checks below.
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        let file = match parent.open_with(name, &options) {
            Ok(file) => file.into_std(),
            Err(error) => {
                self.check_leaf(&parent)?;
                return Err(error);
            }
        };
        self.check(&file)?;
        Ok(file)
    }

    pub(in super::super) fn check(&self, file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(changed_source());
        }
        self.observation.check(&metadata)?;
        self.check_metadata()
    }
}
