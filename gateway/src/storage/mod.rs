//! Authoritative SQLite storage layer for `kaguya.db`.
//!
//! Owns the shared schema initializer (`PRAGMA` configuration, DDL, `user_version`
//! enforcement), Gateway-minted prefixed UUIDv7 record IDs, and durable
//! conversation/provenance persistence ([`events::EventStore`]).

pub mod events;
pub mod ids;

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Result};
use rusqlite::Connection;
use tokio::sync::Mutex;

pub const CURRENT_SCHEMA_VERSION: u32 = 1;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS event_records (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    id              TEXT    NOT NULL UNIQUE,
    session_id      TEXT    NOT NULL,
    kind            TEXT    NOT NULL,
    parent_id       TEXT    REFERENCES event_records(id),
    client_msg_id   TEXT,
    content         TEXT,
    outcome         TEXT,
    payload_json    TEXT    NOT NULL DEFAULT '{}',
    created_at_ms   INTEGER NOT NULL,
    completed_at_ms INTEGER,
    deleted_at_ms   INTEGER
);

CREATE TABLE IF NOT EXISTS generation_triggers (
    generation_id TEXT    NOT NULL REFERENCES event_records(id),
    trigger_id    TEXT    NOT NULL REFERENCES event_records(id),
    ordinal       INTEGER NOT NULL,
    PRIMARY KEY (generation_id, trigger_id)
);

CREATE TABLE IF NOT EXISTS memories (
    id          TEXT    PRIMARY KEY,
    content     TEXT    NOT NULL,
    memory_type TEXT    NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
    content, memory_type,
    content='memories', content_rowid='rowid',
    tokenize='porter unicode61'
);

CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
    INSERT INTO memories_fts(rowid, content, memory_type)
    VALUES (new.rowid, new.content, new.memory_type);
END;

CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, content, memory_type)
    VALUES ('delete', old.rowid, old.content, old.memory_type);
END;

CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
    INSERT INTO memories_fts(memories_fts, rowid, content, memory_type)
    VALUES ('delete', old.rowid, old.content, old.memory_type);
    INSERT INTO memories_fts(rowid, content, memory_type)
    VALUES (new.rowid, new.content, new.memory_type);
END;

CREATE TABLE IF NOT EXISTS embeddings (
    memory_id  TEXT    PRIMARY KEY REFERENCES memories(id) ON DELETE CASCADE,
    vector     BLOB    NOT NULL,
    model      TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_sources (
    memory_id TEXT NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    record_id TEXT NOT NULL REFERENCES event_records(id),
    PRIMARY KEY (memory_id, record_id)
);

CREATE INDEX        IF NOT EXISTS idx_event_records_session_seq ON event_records(session_id, seq);
CREATE INDEX        IF NOT EXISTS idx_event_records_parent      ON event_records(parent_id);
CREATE INDEX        IF NOT EXISTS idx_event_records_active      ON event_records(session_id) WHERE outcome IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS idx_event_records_client_msg  ON event_records(session_id, client_msg_id) WHERE client_msg_id IS NOT NULL;
CREATE INDEX        IF NOT EXISTS idx_generation_triggers_trig  ON generation_triggers(trigger_id);
CREATE INDEX        IF NOT EXISTS idx_memory_sources_record     ON memory_sources(record_id);
"#;

/// Shared handle to one instance-local `kaguya.db` SQLite connection.
#[derive(Clone)]
pub struct KaguyaDb {
    conn: Arc<Mutex<Connection>>,
}

impl KaguyaDb {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(parent) = p.parent().filter(|parent| !parent.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(p)?;
        init_schema(&conn, false)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn, true)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn connection(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }
}

fn init_schema(conn: &Connection, is_memory: bool) -> Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    let user_version: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if user_version > CURRENT_SCHEMA_VERSION {
        bail!(
            "unsupported kaguya.db schema version {user_version} (max supported: {CURRENT_SCHEMA_VERSION})"
        );
    }
    if !is_memory {
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    conn.execute_batch(SCHEMA_SQL)?;
    if user_version < CURRENT_SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {CURRENT_SCHEMA_VERSION};"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schema_initializes_expected_pragmas_and_tables_without_dead_tables() {
        let db = KaguyaDb::open_in_memory().unwrap();
        let conn = db.connection();
        let guard = conn.lock().await;

        let version: u32 = guard
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, CURRENT_SCHEMA_VERSION);

        let fk: u32 = guard
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(fk, 1);

        let busy_timeout: u32 = guard
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);

        let mut stmt = guard
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .unwrap();
        let tables: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        for required in [
            "event_records",
            "generation_triggers",
            "memories",
            "memories_fts",
            "embeddings",
            "memory_sources",
        ] {
            assert!(
                tables.iter().any(|name| name == required),
                "missing table {required}"
            );
        }
        assert!(!tables.iter().any(|name| name == "user_profile"));
        assert!(!tables.iter().any(|name| name == "projects"));
    }

    #[test]
    fn newer_schema_version_fails_closed_at_startup() {
        let dir = std::env::temp_dir().join(format!("kaguya-db-ver-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let db_path = dir.join("kaguya.db");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = DELETE;
                 CREATE TABLE future_table (x INTEGER);
                 PRAGMA user_version = 99;",
            )
            .unwrap();
        }
        let bytes_before = std::fs::read(&db_path).unwrap();
        assert_eq!(&bytes_before[18..20], &[1, 1]);

        let err = KaguyaDb::open(&db_path).err().expect("must fail closed");
        assert!(err.to_string().contains("schema version 99"));

        let bytes_after = std::fs::read(&db_path).unwrap();
        assert_eq!(bytes_after, bytes_before);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
