//! SQLite storage. The schema is identical to the Python version, so an existing
//! `neo.db` keeps working.

use std::path::Path;

use anyhow::{Context, Result};
use chrono::NaiveDateTime;
pub use rusqlite::Connection;

pub const SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;

CREATE TABLE IF NOT EXISTS chunks (
    id          INTEGER PRIMARY KEY,
    path        TEXT UNIQUE,
    source      TEXT,              -- 'mic' | 'system' | 'room'
    mode        TEXT,              -- 'meeting' | 'room'
    started_at  TEXT,              -- ISO8601 local time
    status      TEXT DEFAULT 'pending'   -- pending | done | error
);

CREATE TABLE IF NOT EXISTS segments (
    id              INTEGER PRIMARY KEY,
    chunk_id        INTEGER,
    source          TEXT,
    speaker         TEXT,          -- 'me' | 'others' | 'room'
    started_at      TEXT,
    text            TEXT,
    conversation_id INTEGER
);

CREATE INDEX IF NOT EXISTS idx_seg_time ON segments(started_at);
CREATE INDEX IF NOT EXISTS idx_seg_conv ON segments(conversation_id);

CREATE VIRTUAL TABLE IF NOT EXISTS segments_fts
    USING fts5(text, content='segments', content_rowid='id');

CREATE TRIGGER IF NOT EXISTS segments_ai AFTER INSERT ON segments BEGIN
    INSERT INTO segments_fts(rowid, text) VALUES (new.id, new.text);
END;

CREATE TABLE IF NOT EXISTS conversations (
    id          INTEGER PRIMARY KEY,
    day         TEXT,
    started_at  TEXT,
    ended_at    TEXT,
    title       TEXT,
    summary     TEXT,
    actions     TEXT,              -- JSON list of strings
    status      TEXT DEFAULT 'pending'
);
"#;

/// Timestamp format used everywhere in the database (matches Python's
/// `isoformat(timespec="seconds")` on a naive local datetime).
pub const TS: &str = "%Y-%m-%dT%H:%M:%S";

pub fn fmt_ts(t: NaiveDateTime) -> String {
    t.format(TS).to_string()
}

/// Parse a stored timestamp. Accepts fractional seconds too, since older rows
/// written by Python may carry them.
pub fn parse_ts(s: &str) -> Result<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s, TS)
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f"))
        .with_context(|| format!("bad timestamp {s:?}"))
}

pub fn connect(db_path: &Path) -> Result<Connection> {
    if let Some(dir) = db_path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let conn =
        Connection::open(db_path).with_context(|| format!("opening {}", db_path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// In-memory database with the full schema, for tests.
pub fn connect_memory() -> Result<Connection> {
    let conn = Connection::open_in_memory()?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

pub fn insert_chunk(
    conn: &Connection,
    path: &Path,
    source: &str,
    mode: &str,
    started: NaiveDateTime,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO chunks(path, source, mode, started_at) VALUES (?1, ?2, ?3, ?4)",
        (path.to_string_lossy(), source, mode, fmt_ts(started)),
    )?;
    Ok(())
}

pub fn count(conn: &Connection, sql: &str) -> Result<i64> {
    Ok(conn.query_row(sql, [], |r| r.get(0))?)
}
