//! This device's own state, never synced (`local.db` in Kosha's home):
//!
//! - `baseline`: for each synced file, the size, time and hash it had when this device last
//!   sent or received it. A local file that still matches its baseline was not edited here, so
//!   a newer version from elsewhere may replace it; one that does not match is kept, and the
//!   incoming version is written beside it as a conflict copy.
//! - `chunks`: where each chunk this device has seen is stored, so it is never sent twice.
//! - `state`: small values such as when the clean-up and check jobs last ran.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;
use crate::pack::ChunkRef;

pub struct Local {
    conn: Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: String,
}

impl Local {
    pub fn open(home: &Path) -> Result<Local> {
        std::fs::create_dir_all(home)?;
        let conn = Connection::open(home.join("local.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS baseline (
                 root TEXT NOT NULL, path TEXT NOT NULL, size INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (root, path));
             CREATE TABLE IF NOT EXISTS chunks (
                 id TEXT PRIMARY KEY, pack TEXT NOT NULL, off INTEGER NOT NULL, len INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        Ok(Local { conn })
    }

    pub fn baseline(&self, root: &str, path: &str) -> Result<Option<Baseline>> {
        Ok(self
            .conn
            .query_row(
                "SELECT size, mtime_ns, hash FROM baseline WHERE root = ? AND path = ?",
                params![root, path],
                |r| {
                    Ok(Baseline {
                        size: r.get::<_, i64>(0)? as u64,
                        mtime_ns: r.get(1)?,
                        hash: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// A small piece of this device's state, such as when a job last ran.
    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM state WHERE key = ?", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }

    /// Every baseline of folder `root`, by path.
    pub fn baselines(&self, root: &str) -> Result<std::collections::HashMap<String, Baseline>> {
        let mut st = self
            .conn
            .prepare("SELECT path, size, mtime_ns, hash FROM baseline WHERE root = ?")?;
        let rows = st.query_map([root], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Baseline {
                    size: r.get::<_, i64>(1)? as u64,
                    mtime_ns: r.get(2)?,
                    hash: r.get(3)?,
                },
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn set_baselines(&mut self, root: &str, items: &[(String, Baseline)]) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare(
                "INSERT INTO baseline (root, path, size, mtime_ns, hash) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(root, path) DO UPDATE SET size = ?3, mtime_ns = ?4, hash = ?5",
            )?;
            for (path, b) in items {
                st.execute(params![root, path, b.size as i64, b.mtime_ns, b.hash])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn forget_baselines(&mut self, root: &str, paths: &[String]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for p in paths {
            tx.execute(
                "DELETE FROM baseline WHERE root = ? AND path = ?",
                params![root, p],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn chunk(&self, id: &str) -> Result<Option<ChunkRef>> {
        Ok(self
            .conn
            .query_row(
                "SELECT pack, off, len FROM chunks WHERE id = ?",
                [id],
                |r| {
                    Ok(ChunkRef(
                        id.to_string(),
                        r.get(0)?,
                        r.get::<_, i64>(1)? as u64,
                        r.get::<_, i64>(2)? as u32,
                    ))
                },
            )
            .optional()?)
    }

    pub fn add_chunks<'a>(&mut self, refs: impl IntoIterator<Item = &'a ChunkRef>) -> Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut st = tx
                .prepare("INSERT OR IGNORE INTO chunks (id, pack, off, len) VALUES (?, ?, ?, ?)")?;
            for r in refs {
                st.execute(params![r.id(), r.pack(), r.offset() as i64, r.len() as i64])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop chunks whose pack is not (or no longer) in the index.
    pub fn retain_packs(&mut self, known: &dyn Fn(&str) -> bool) -> Result<usize> {
        let packs: Vec<String> = {
            let mut st = self.conn.prepare("SELECT DISTINCT pack FROM chunks")?;
            st.query_map([], |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?
        };
        let mut gone = 0;
        for p in packs.iter().filter(|p| !known(p)) {
            gone += self
                .conn
                .execute("DELETE FROM chunks WHERE pack = ?", [p])?;
        }
        Ok(gone)
    }
}
