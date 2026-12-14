//! A key -> bytes cache in the store folder, for derived pictures. Safe to delete.

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

pub struct Cache(Mutex<Connection>);

impl Cache {
    pub fn open(file: &Path) -> Result<Self> {
        let db = Connection::open(file)?;
        db.busy_timeout(std::time::Duration::from_secs(30))?;
        db.execute_batch(
            "PRAGMA page_size=8192; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS t(key BLOB PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;",
        )?;
        Ok(Self(Mutex::new(db)))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn get(&self, key: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        Ok(self
            .db()
            .prepare_cached("SELECT data FROM t WHERE key = ?1")?
            .query_row([key.as_slice()], |r| r.get(0))
            .optional()?)
    }

    pub fn contains(&self, key: &[u8; 32]) -> Result<bool> {
        Ok(self
            .db()
            .prepare_cached("SELECT 1 FROM t WHERE key = ?1")?
            .exists([key.as_slice()])?)
    }

    pub fn put(&self, key: &[u8; 32], data: &[u8]) -> Result<()> {
        self.db()
            .prepare_cached("INSERT OR IGNORE INTO t(key, data) VALUES(?1, ?2)")?
            .execute(params![key.as_slice(), data])?;
        Ok(())
    }
}
