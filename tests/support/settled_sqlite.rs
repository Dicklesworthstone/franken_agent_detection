//! Close a fixture database the way stock `SQLite` leaves one when its last
//! program exits: every row in the main file, no `-wal` or `-shm` beside it.

use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use frankensqlite::compat::RowExt;

/// Dropping a connection leaves its rows in the `-wal`. Leaving WAL mode moves
/// them into the main file, but this engine keeps the emptied `-wal` around.
pub fn settle(connection: Connection, database: &Path) {
    let mode: String = connection
        .query_row_map("PRAGMA journal_mode=DELETE", &[], |row| row.get_typed(0))
        .unwrap();
    assert_eq!(mode.to_ascii_lowercase(), "delete");
    drop(connection);
    for suffix in ["-wal", "-shm"] {
        let mut name = database.as_os_str().to_os_string();
        name.push(suffix);
        let sidecar = PathBuf::from(name);
        let Ok(metadata) = fs::metadata(&sidecar) else {
            continue;
        };
        assert!(
            suffix != "-wal" || metadata.len() == 0,
            "rows left in {}",
            sidecar.display()
        );
        fs::remove_file(sidecar).unwrap();
    }
}
