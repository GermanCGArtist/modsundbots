//! Content-addressed block store for many snapshots of one world.
//!
//! Only what a map can show is kept: block states and biomes. Identical things are stored once,
//! as a tree: section (16x16x16 blocks) -> column (the sections of a chunk) -> region (32x32
//! columns) -> day. Two days that share an id share the content, whatever else changed in the
//! chunk data (timestamps, entities, light).

mod cache;
mod codec;
mod day_source;
mod ingest;
mod source;
mod window;

pub use cache::Cache;
pub use ingest::{
    forget_damaged, ingest, ingest_with_cancel, ingest_with_progress, ingest_world_dir,
    snapshot_names, Control, DayReport, IngestOptions, IngestProgress, MapCell,
};
pub use source::{compare_region, SharedStore, StoreDay, StoreSource};
pub use window::Window;

use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

pub const OVERWORLD: &str = "minecraft:overworld";
pub const NETHER: &str = "minecraft:the_nether";
pub const END: &str = "minecraft:the_end";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS states(id INTEGER PRIMARY KEY, key TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS biomes(id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS sections(id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, data BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS columns(id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, data BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS regions(id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, data BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS days(day INTEGER PRIMARY KEY, snapshot TEXT NOT NULL, errors INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS day_regions(day INTEGER, dim TEXT, x INTEGER, z INTEGER, region INTEGER NOT NULL,
    PRIMARY KEY(day, dim, x, z)) WITHOUT ROWID;
-- What has been decoded before: a chunk record, and a whole region file.
CREATE TABLE IF NOT EXISTS chunk_memo(key BLOB PRIMARY KEY, col INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS file_memo(digest BLOB PRIMARY KEY, region INTEGER NOT NULL) WITHOUT ROWID;
";

/// Open (and create, if `create`) the database of a store folder.
fn open_db(dir: &Path, create: bool) -> anyhow::Result<Connection> {
    let file = dir.join("claudius.db");
    if create {
        std::fs::create_dir_all(dir)?;
    } else {
        anyhow::ensure!(file.is_file(), "no block store in {}", dir.display());
    }
    let db = Connection::open(file)?;
    db.execute_batch(
        "PRAGMA page_size=8192; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
         PRAGMA cache_size=-1000000;",
    )?;
    db.execute_batch(SCHEMA)?;
    Ok(db)
}

/// Open an existing store database in read-only mode for querying/rendering.
pub(crate) fn open_db_readonly(dir: &Path) -> anyhow::Result<Connection> {
    let file = dir.join("claudius.db");
    anyhow::ensure!(file.is_file(), "no block store in {}", dir.display());
    let db = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.execute_batch(
        "PRAGMA mmap_size=68719476736; PRAGMA cache_size=-65536; PRAGMA query_only=ON;",
    )?;
    Ok(db)
}
