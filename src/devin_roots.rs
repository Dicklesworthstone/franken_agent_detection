//! Devin CLI's roaming Windows store and Unix-style fallback (cass #580).
//! Keep the always-on detector and optional SQLite reader in agreement.

use std::path::{Path, PathBuf};

pub(crate) struct DevinRoots {
    app_data: Option<PathBuf>,
    home: Option<PathBuf>,
}

pub(crate) fn default_roots() -> DevinRoots {
    DevinRoots {
        app_data: if cfg!(windows) {
            dirs::data_dir()
        } else {
            None
        },
        home: dirs::home_dir(),
    }
}

impl DevinRoots {
    /// Prefer the native Windows store, including a redirected roaming
    /// folder, then the Unix-style store. A missing store still has a default
    /// location so the connector can handle absence as usual.
    pub(crate) fn database_path(&self) -> Option<PathBuf> {
        let candidates = [
            self.app_data
                .as_ref()
                .map(|dir| dir.join("devin/cli/sessions.db")),
            self.home
                .as_ref()
                .map(|home| home.join(".local/share/devin/cli/sessions.db")),
        ];
        candidates
            .iter()
            .flatten()
            .find(|db| db.is_file())
            .cloned()
            .or_else(|| candidates.into_iter().flatten().next())
    }

    pub(crate) fn probe_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(db) = self.database_path().filter(|db| db.is_file()) {
            paths.push(db);
        }
        if let Some(app_data) = &self.app_data {
            push_directory_probes(&mut paths, &app_data.join("devin"));
        }
        if let Some(home) = &self.home {
            paths.push(home.join(".local/bin/devin"));
            push_directory_probes(&mut paths, &home.join(".local/share/devin"));
            push_directory_probes(&mut paths, &home.join("AppData/Roaming/devin"));
        }
        paths
    }
}

fn push_directory_probes(paths: &mut Vec<PathBuf>, root: &Path) {
    // A standard roaming folder is also reached through the home fallback.
    if !paths.iter().any(|path| path == root) {
        paths.push(root.to_owned());
        paths.push(root.join("cli"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_and_scan_agree_on_redirected_store_and_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().join("redirected");
        let home = dir.path().join("home");
        let win_db = app_data.join("devin/cli/sessions.db");
        let unix_db = home.join(".local/share/devin/cli/sessions.db");
        let roots = DevinRoots {
            app_data: Some(app_data),
            home: Some(home.clone()),
        };

        assert_eq!(roots.database_path().as_ref(), Some(&win_db));
        assert_eq!(
            DevinRoots {
                app_data: None,
                home: Some(home)
            }
            .database_path()
            .as_ref(),
            Some(&unix_db)
        );
        for db in [&unix_db, &win_db] {
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            std::fs::write(db, b"").unwrap();
            let detected = crate::detect_roots("devin", &roots.probe_paths(), "default");
            assert_eq!(roots.database_path().as_ref(), Some(db));
            assert_eq!(detected.root_paths[0], db.display().to_string());
        }
    }
}
