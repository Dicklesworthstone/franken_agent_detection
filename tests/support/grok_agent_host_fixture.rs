//! Sanitized agent-host storage fixtures built from the native schema in FAD #38.
#![allow(dead_code)]

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use franken_agent_detection::connectors::sqlite_sync::{Connection, ConnectionExt};
use frankensqlite::params;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[path = "settled_sqlite.rs"]
mod settled_sqlite;

pub const SESSION: &str = "00000000-1111-4222-8333-444444444444";
pub const OTHER: &str = "00000000-1111-4222-8333-555555555555";
pub const STAMPED_MS: i64 = 1_736_763_300_000;

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 128 {
        bytes.push(u8::try_from(value & 127).unwrap() | 128);
        value >>= 7;
    }
    bytes.push(u8::try_from(value).unwrap());
    bytes
}

pub fn field(tag: u64, value: &[u8]) -> Vec<u8> {
    [
        varint(tag * 8 + 2),
        varint(u64::try_from(value.len()).unwrap()),
        value.to_vec(),
    ]
    .concat()
}

pub fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

pub fn insert_blob(db: &Connection, bytes: &[u8]) -> [u8; 32] {
    let id: [u8; 32] = Sha256::digest(bytes).into();
    db.execute_compat(
        "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
        params![format!("agentKv:blob:{}", hex(&id)), bytes],
    )
    .unwrap();
    id
}

pub fn put_item(db: &Connection, key: &str, value: &Value) {
    db.execute_compat(
        "INSERT INTO ItemTable (key, value) VALUES (?1, ?2)",
        params![key, value.to_string()],
    )
    .unwrap();
}

pub fn replace_messages(db: &Connection, id: &str, messages: &[Value]) -> String {
    let mut root = Vec::new();
    for message in messages {
        root.extend(field(1, &insert_blob(db, message.to_string().as_bytes())));
    }
    let root = hex(&insert_blob(db, &root));
    put_item(
        db,
        "agentHost:sessionManifest",
        &json!({"sessionId": id, "origin": "host-native", "latestRootBlobIdHex": root}),
    );
    root
}

pub fn write_session(home: &Path, id: &str, title: Option<&str>, messages: &[Value]) -> PathBuf {
    let directory = home.join("agent-host/sessions").join(id);
    fs::create_dir_all(&directory).unwrap();
    let db = Connection::open(directory.join("session.sqlite").to_str().unwrap()).unwrap();
    db.execute("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
        .unwrap();
    db.execute("CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
        .unwrap();
    let root = replace_messages(&db, id, messages);
    put_item(&db, "agentHost:turnModel", &json!({"modelId": "grok-4.7"}));
    settled_sqlite::settle(db, &directory.join("session.sqlite"));
    let mut meta = json!({
        "schemaVersion": 1,
        "sessionId": id,
        "origin": "host-native",
        "createdAtMs": STAMPED_MS - 60_000,
        "updatedAtMs": STAMPED_MS + 120_000,
        "workspacePaths": ["/work/demo"],
        "latestRootBlobIdHex": root,
    });
    if let Some(title) = title {
        meta["title"] = json!(title);
    }
    fs::write(directory.join("meta.json"), meta.to_string()).unwrap();
    directory
}

pub fn create(home: &Path, id: &str, text: &str) -> PathBuf {
    write_session(
        home,
        id,
        Some(text),
        &[
            json!({"role":"user", "content":format!("<user_query>{text}</user_query>")}),
            json!({"role":"assistant", "content":[{"type":"text", "text":format!("Reply to {text}")}]}),
        ],
    )
}
