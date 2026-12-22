//! This device's own state, never synced (`local.db` in Kosha's home):
//!
//! - `baseline`: for each synced file, the size, time and hash it had when this device last
//!   sent or received it. A local file that still matches its baseline was not edited here, so
//!   a newer version from elsewhere may replace it; one that does not match is kept, and the
//!   incoming version is written beside it as a conflict copy.
//! - `chunks`: where each chunk this device has seen is stored, so it is never sent twice.
//! - `state`: small values such as when the clean-up and check jobs last ran.
//! - `activity`: the last few thousand things syncs did here, for the app's activity view.
//! - `index_files`: every file of every folder, as this device knows it from all devices' lists.
//! - `changed`: rows this device wrote that are not in its published list yet (`published` <= 0),
//!   or were published since its last full list (1). Kept on disk, so a sync cut short by a
//!   crash or a lost connection still tells the other devices about what it had sent.
//! - `collided`: other devices' versions of a file that was changed here too, until a sync has
//!   written them beside the file here. Kept on disk, so a conflict found by a sync that is then
//!   cut short is not forgotten.

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::Result;
use crate::engine::{Change, ChangeKind};
use crate::hub::FileRow;
use crate::pack::ChunkRef;

/// Activity rows kept on this device.
pub const ACTIVITY_KEPT: i64 = 5000;

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Activity {
    pub at: u64,
    pub root: String,
    pub kind: ChangeKind,
    pub path: String,
}

fn kind_name(k: ChangeKind) -> String {
    serde_json::to_value(k)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub struct Local {
    conn: Connection,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: String,
}

/// Direct children of a folder in the local index: exact files plus immediate subdirectories
/// mapped to `(file_count, total_bytes)`.
pub type DirListing = (Vec<FileRow>, HashMap<String, (u64, u64)>);

/// Lightweight per-file metadata loaded from the local SQLite index during a 3-way diff,
/// avoiding deserializing `chunks`/`manifest` for unchanged files.
#[derive(Clone, Debug)]
pub struct IndexSummary {
    pub deleted: Option<u64>,
    pub updated: u64,
    pub size: u64,
    pub mtime_ns: i64,
    pub hash: String,
}

pub(crate) fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}

/// The range of paths under folder `dir`: from the first (included) to past the last. Not `LIKE`,
/// which reads `_` in a name as any letter and ignores capitals.
fn under(dir: &str) -> (String, String) {
    (format!("{dir}/"), format!("{dir}0")) // '0' comes right after '/'
}

fn parse_row(json: &str) -> Result<FileRow> {
    serde_json::from_str(json).map_err(|e| crate::Error::Message(e.to_string()))
}

fn read_row(conn: &Connection, root: &str, path: &str) -> Result<Option<FileRow>> {
    conn.prepare_cached("SELECT row_json FROM index_files WHERE root = ? AND path = ?")?
        .query_row(params![root, path], |r| r.get::<_, String>(0))
        .optional()?
        .map(|j| parse_row(&j))
        .transpose()
}

fn write_row(conn: &Connection, r: &FileRow) -> Result<()> {
    let json = serde_json::to_string(r).map_err(|e| crate::Error::Message(e.to_string()))?;
    conn.prepare_cached(
        "INSERT OR REPLACE INTO index_files
         (root, path, parent, deleted, updated, device, size, mtime_ns, hash, row_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute(params![
        r.root,
        r.path,
        parent_dir(&r.path),
        r.deleted.map(|t| t as i64),
        r.updated as i64,
        r.device,
        r.size as i64,
        r.mtime_ns,
        r.hash,
        json,
    ])?;
    Ok(())
}

fn is_unpublished(conn: &Connection, r: &FileRow) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM changed WHERE root = ? AND path = ? AND published <= 0")?
        .exists(params![r.root, r.path])?)
}

fn set_changed(conn: &Connection, r: &FileRow, published: i64) -> Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO changed (root, path, published) VALUES (?, ?, ?)")?
        .execute(params![r.root, r.path, published])?;
    Ok(())
}

fn mark_published(conn: &Connection, root: &str, full: bool) -> Result<()> {
    conn.execute(
        if full {
            "DELETE FROM changed WHERE root = ? AND published >= 0"
        } else {
            "UPDATE changed SET published = 1 WHERE root = ? AND published = 0"
        },
        [root],
    )?;
    Ok(())
}

fn note_collision(conn: &Connection, theirs: &FileRow) -> Result<()> {
    let json = serde_json::to_string(theirs).map_err(|e| crate::Error::Message(e.to_string()))?;
    conn.execute(
        "INSERT OR REPLACE INTO collided (root, path, hash, row_json) VALUES (?, ?, ?, ?)",
        params![theirs.root, theirs.path, theirs.hash, json],
    )?;
    Ok(())
}

/// Settle this device's row for a file against another device's. Returns whether theirs is now
/// the current one.
///
/// Normally the newer version wins. But two devices can change a file without having heard of
/// each other, and a version says which one it replaced (`prev`), so that shows:
/// - both edited: the one that wins keeps the other beside it, as a conflict copy;
/// - one deleted, one edited: the edit wins.
fn merge(
    conn: &Connection,
    me: &str,
    mut mine: FileRow,
    theirs: &FileRow,
    unpublished: bool,
) -> Result<bool> {
    let newer = (theirs.updated, &theirs.device) > (mine.updated, &mine.device);
    let same = mine.hash == theirs.hash && mine.deleted.is_some() == theirs.deleted.is_some();
    let unseen_here = mine.device == me && theirs.updated > mine.prev;
    let unseen_there = theirs.prev < mine.updated;
    if mine.device == me && !same {
        // The change here wins, as a version that comes after theirs.
        let keep_mine = |mine: &mut FileRow| -> Result<()> {
            mine.updated = mine.updated.max(theirs.updated + 1);
            mine.prev = theirs.updated;
            write_row(conn, mine)?;
            set_changed(conn, mine, -1)
        };
        match (mine.deleted.is_some(), theirs.deleted.is_some()) {
            (false, false) if unseen_here && (unpublished || !newer) => {
                if unpublished {
                    keep_mine(&mut mine)?;
                } else {
                    mine.prev = theirs.updated;
                    write_row(conn, &mine)?;
                }
                note_collision(conn, theirs)?;
                return Ok(false);
            }
            (false, true) if unseen_here && (unpublished || newer && unseen_there) => {
                keep_mine(&mut mine)?;
                return Ok(false);
            }
            (true, false) if unseen_here && unpublished => {
                conn.execute(
                    "DELETE FROM changed WHERE root = ? AND path = ?",
                    params![mine.root, mine.path],
                )?;
                write_row(conn, theirs)?;
                return Ok(true);
            }
            _ => {}
        }
    }
    if newer {
        write_row(conn, theirs)?;
        return Ok(true);
    }
    Ok(false)
}

impl Local {
    pub fn open(home: &Path) -> Result<Local> {
        std::fs::create_dir_all(home)?;
        restrict_dir(home);
        let db = home.join("local.db");
        let mut conn = Connection::open(&db)?;
        // The window reads and writes this too. Taking the write lock at the start means waiting
        // for it; asking for it halfway fails at once if the other one wrote meanwhile.
        conn.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
        restrict_file(&db);
        conn.busy_timeout(std::time::Duration::from_secs(60))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS baseline (
                 root TEXT NOT NULL, path TEXT NOT NULL, size INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (root, path));
             CREATE TABLE IF NOT EXISTS chunks (
                 id TEXT PRIMARY KEY, pack TEXT NOT NULL, off INTEGER NOT NULL, len INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS activity (
                 n INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, root TEXT NOT NULL,
                 kind TEXT NOT NULL, path TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS index_files (
                 root TEXT NOT NULL, path TEXT NOT NULL, parent TEXT NOT NULL,
                 deleted INTEGER, updated INTEGER NOT NULL, device TEXT NOT NULL,
                 size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, hash TEXT NOT NULL,
                 row_json TEXT NOT NULL,
                 PRIMARY KEY (root, path));
             CREATE INDEX IF NOT EXISTS idx_index_files_parent
                 ON index_files (root, parent, deleted);
             CREATE INDEX IF NOT EXISTS idx_index_files_root_del
                 ON index_files (root, deleted, size);
             CREATE TABLE IF NOT EXISTS applied_snaps (
                 hash TEXT PRIMARY KEY, applied_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS changed (
                 root TEXT NOT NULL, path TEXT NOT NULL, published INTEGER NOT NULL,
                 PRIMARY KEY (root, path));
             CREATE INDEX IF NOT EXISTS idx_changed ON changed (root, published);
             CREATE TABLE IF NOT EXISTS collided (
                 root TEXT NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL,
                 row_json TEXT NOT NULL, PRIMARY KEY (root, path, hash));
             CREATE TABLE IF NOT EXISTS placing (
                 root TEXT NOT NULL, path TEXT NOT NULL, hash TEXT NOT NULL,
                 PRIMARY KEY (root, path));
             CREATE TABLE IF NOT EXISTS lists (id TEXT PRIMARY KEY, packs TEXT NOT NULL);",
        )?;
        Ok(Local { conn })
    }

    /// Whether anything inside the folder `dir` has been synced here.
    pub fn has_baselines_under(&self, root: &str, dir: &str) -> Result<bool> {
        let (from, to) = under(dir);
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM baseline WHERE root = ? AND path >= ? AND path < ?)",
            params![root, from, to],
            |r| r.get(0),
        )?)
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

    pub fn unset(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM state WHERE key = ?", [key])?;
        Ok(())
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO state (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
            params![key, value],
        )?;
        Ok(())
    }

    /// Add what a sync did to the activity log, which keeps the newest [`ACTIVITY_KEPT`] rows.
    pub fn log(&mut self, root: &str, changes: &[Change], failed: &[String]) -> Result<()> {
        if changes.is_empty() && failed.is_empty() {
            return Ok(());
        }
        let now = crate::now_secs() as i64;
        let tx = self.conn.transaction()?;
        {
            let mut st =
                tx.prepare("INSERT INTO activity (at, root, kind, path) VALUES (?, ?, ?, ?)")?;
            let failed = failed.iter().map(|f| (ChangeKind::Failed, f.as_str()));
            for (kind, path) in changes
                .iter()
                .map(|c| (c.kind, c.path.as_str()))
                .chain(failed)
            {
                st.execute(params![now, root, kind_name(kind), path])?;
            }
            tx.execute(
                "DELETE FROM activity WHERE n <= (SELECT MAX(n) FROM activity) - ?",
                [ACTIVITY_KEPT],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The newest activity, newest first, for one folder or all.
    pub fn activity(&self, root: Option<&str>, limit: u32) -> Result<Vec<Activity>> {
        let mut st = self.conn.prepare(
            "SELECT at, root, kind, path FROM activity WHERE ?1 IS NULL OR root = ?1 ORDER BY n DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![root, limit], |r| {
            let kind: String = r.get(2)?;
            Ok(Activity {
                at: r.get::<_, i64>(0)? as u64,
                root: r.get(1)?,
                kind: serde_json::from_value(serde_json::Value::String(kind))
                    .unwrap_or(ChangeKind::Failed),
                path: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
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

    pub fn is_snap_applied(&self, hash: &str) -> Result<bool> {
        let found: Option<i64> = self
            .conn
            .query_row("SELECT 1 FROM applied_snaps WHERE hash = ?", [hash], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(found.is_some())
    }

    pub fn mark_snap_applied(&mut self, hash: &str, now: u64) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO applied_snaps (hash, applied_at) VALUES (?, ?)",
            params![hash, now as i64],
        )?;
        Ok(())
    }

    /// Take in file rows from other devices' lists. The newest version of each file wins (by
    /// `updated`, ties by device), except where that would hide a change made here at the same
    /// time (see [`merge`]). `me` is this device's id. Returns how many rows changed.
    pub fn apply_index_rows(&mut self, me: &str, rows: &[FileRow]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut applied = 0;
        for theirs in rows {
            let Some(mine) = read_row(&tx, &theirs.root, &theirs.path)? else {
                write_row(&tx, theirs)?;
                applied += 1;
                continue;
            };
            if mine.updated == theirs.updated && mine.device == theirs.device {
                continue;
            }
            let unpublished = mine.device == me && is_unpublished(&tx, &mine)?;
            applied += usize::from(merge(&tx, me, mine, theirs, unpublished)?);
        }
        tx.commit()?;
        Ok(applied)
    }

    /// Record rows this device wrote, and that they still have to be published. Each row's
    /// `prev` says which version it replaced; if another device's newer one arrived since, both
    /// are kept (see [`merge`]).
    pub fn put_index_rows(&mut self, rows: &[FileRow]) -> Result<()> {
        let tx = self.conn.transaction()?;
        for row in rows {
            let old = read_row(&tx, &row.root, &row.path)?;
            let mut mine = row.clone();
            let mut theirs = None;
            if let Some(old) = old {
                if old.device == row.device && is_unpublished(&tx, &old)? {
                    // Changed again before anyone heard of it: still based on the same version.
                    mine.prev = old.prev;
                    mine.updated = mine.updated.max(old.updated + 1);
                } else if old.updated > row.prev {
                    theirs = Some(old);
                }
            }
            write_row(&tx, &mine)?;
            set_changed(&tx, &mine, 0)?;
            if let Some(theirs) = theirs {
                merge(&tx, &row.device, mine, &theirs, true)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// How many rows of `root` this device still has to publish.
    pub fn unpublished(&self, root: &str) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM changed WHERE root = ? AND published <= 0",
            [root],
            |r| r.get::<_, i64>(0),
        )? as u64)
    }

    /// How many rows of `root` changed here since this device's last full list.
    pub fn changed_since_base(&self, root: &str) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM changed WHERE root = ?", [root], |r| {
                r.get::<_, i64>(0)
            })? as u64)
    }

    /// The rows behind [`Local::unpublished`], or with `all`, [`Local::changed_since_base`].
    pub fn changed_rows(&self, root: &str, all: bool) -> Result<Vec<FileRow>> {
        let mut st = self.conn.prepare(
            "SELECT i.row_json FROM changed c
             JOIN index_files i ON i.root = c.root AND i.path = c.path
             WHERE c.root = ? AND c.published <= ? ORDER BY c.path",
        )?;
        let mut rows = st.query(params![root, i64::from(all)])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(parse_row(&r.get::<_, String>(0)?)?);
        }
        Ok(out)
    }

    /// Whether this device still has to publish a change to this file.
    pub fn is_unpublished(&self, root: &str, path: &str) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT 1 FROM changed WHERE root = ? AND path = ? AND published <= 0")?
            .exists(params![root, path])?)
    }

    /// A list of `root` is about to be put together: rows settled from here on, marked -1, are
    /// not in it as they end up and go out with the next one.
    pub fn start_publish(&self, root: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE changed SET published = 0 WHERE root = ? AND published = -1",
            [root],
        )?;
        Ok(())
    }

    /// The server has the list put together since [`Local::start_publish`].
    pub fn mark_published(&mut self, root: &str, full: bool) -> Result<()> {
        let tx = self.conn.transaction()?;
        mark_published(&tx, root, full)?;
        tx.commit()?;
        Ok(())
    }

    /// This device is about to tell the others about list `hash`. Until the server is known to
    /// have it, the rows in it count as unpublished; but the server may have it and the answer
    /// got lost, so [`Local::publishing`] lets the next look settle that.
    pub fn start_telling(&self, root: &str, full: bool, hash: &str) -> Result<()> {
        self.set(
            &format!("publishing:{root}"),
            &format!("{} {hash}", u8::from(full)),
        )
    }

    /// Lists not yet known to have reached the server: folder, whether it is a full one, hash.
    pub fn publishing(&self) -> Result<Vec<(String, bool, String)>> {
        let mut st = self
            .conn
            .prepare("SELECT substr(key, 12), value FROM state WHERE key LIKE 'publishing:%'")?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (root, v): (String, String) = row?;
            if let Some((full, hash)) = v.split_once(' ') {
                out.push((root, full == "1", hash.to_string()));
            }
        }
        Ok(out)
    }

    /// The server has list `hash`. Nothing happens if that was settled before: this may be asked
    /// by the window while a sync goes on, and what the sync found since then is not in that list.
    pub fn told(&mut self, root: &str, full: bool, hash: &str) -> Result<()> {
        let tx = self.conn.transaction()?;
        let was = tx.execute(
            "DELETE FROM state WHERE key = ? AND value = ?",
            [
                format!("publishing:{root}"),
                format!("{} {hash}", u8::from(full)),
            ],
        )?;
        if was > 0 {
            mark_published(&tx, root, full)?;
            if full {
                tx.execute(
                    "INSERT OR REPLACE INTO state (key, value) VALUES (?, ?)",
                    [format!("base:{root}").as_str(), hash],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Files about to be put in place, with the hash of their new contents. Instead of those
    /// noted before.
    pub fn start_placing<'a>(
        &mut self,
        root: &str,
        files: impl IntoIterator<Item = &'a (String, String)>,
    ) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM placing WHERE root = ?", [root])?;
        for (path, hash) in files {
            tx.prepare_cached(
                "INSERT OR REPLACE INTO placing (root, path, hash) VALUES (?, ?, ?)",
            )?
            .execute(params![root, path, hash])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Files a sync that was cut short may have put in place without noting it.
    pub fn placing(&self, root: &str) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare("SELECT path, hash FROM placing WHERE root = ?")?;
        let rows = st.query_map([root], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// The packs that hold the contents listed in chunk list `id`, if it was read before. (Its id
    /// is made from its contents, so what it says never changes.)
    pub fn list_packs(&self, id: &str) -> Result<Option<Vec<String>>> {
        Ok(self
            .conn
            .prepare_cached("SELECT packs FROM lists WHERE id = ?")?
            .query_row([id], |r| r.get::<_, String>(0))
            .optional()?
            .map(|v| v.split(' ').map(str::to_string).collect()))
    }

    /// Not while rows of the index are being read: writing then fails when the window wrote
    /// something since.
    pub fn keep_list_packs(&mut self, lists: &HashMap<String, Vec<String>>) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (id, packs) in lists {
            tx.prepare_cached("INSERT OR REPLACE INTO lists (id, packs) VALUES (?, ?)")?
                .execute(params![id, packs.join(" ")])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remember that `theirs` has to be written beside the file here.
    pub fn note_collision(&self, theirs: &FileRow) -> Result<()> {
        note_collision(&self.conn, theirs)
    }

    /// Other devices' versions still to be written beside the files here.
    pub fn collisions(&self, root: &str) -> Result<Vec<FileRow>> {
        let mut st = self
            .conn
            .prepare("SELECT row_json FROM collided WHERE root = ? ORDER BY path")?;
        let mut rows = st.query([root])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(parse_row(&r.get::<_, String>(0)?)?);
        }
        Ok(out)
    }

    /// Those of every folder.
    pub fn all_collisions(&self) -> Result<Vec<FileRow>> {
        let mut st = self.conn.prepare("SELECT row_json FROM collided")?;
        let mut rows = st.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(parse_row(&r.get::<_, String>(0)?)?);
        }
        Ok(out)
    }

    pub fn collision_done(&self, theirs: &FileRow) -> Result<()> {
        self.conn.execute(
            "DELETE FROM collided WHERE root = ? AND path = ? AND hash = ?",
            params![theirs.root, theirs.path, theirs.hash],
        )?;
        Ok(())
    }

    /// Forget what is stored under deletions older than `cutoff`, so its space can be freed. The
    /// deletion itself is remembered: a device that was away, or an old list, must not bring the
    /// file back. Returns how many.
    pub fn strip_deleted(&mut self, cutoff: u64) -> Result<u64> {
        let mut old: Vec<FileRow> = Vec::new();
        let tx = self.conn.transaction()?;
        {
            let mut st = tx.prepare("SELECT row_json FROM index_files WHERE deleted <= ?")?;
            let mut rows = st.query([cutoff as i64])?;
            while let Some(r) = rows.next()? {
                let row = parse_row(&r.get::<_, String>(0)?)?;
                if row.has_contents() {
                    old.push(row);
                }
            }
        }
        for r in &mut old {
            r.chunks.clear();
            r.manifest = None;
            write_row(&tx, r)?;
        }
        tx.commit()?;
        Ok(old.len() as u64)
    }

    /// Folders whose index took in something new since they were last synced.
    pub fn roots_with_news(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT substr(n.key, 6) FROM state n
             LEFT JOIN state s ON s.key = 'seen:' || substr(n.key, 6)
             WHERE n.key LIKE 'news:%' AND s.value IS NOT n.value",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Signed out of `account`, where this device was called `device`: forget its file lists and
    /// where its chunks are stored. What this device last synced stays, so signing in again does
    /// not make every file look changed; except for changes nobody was told about, which must
    /// look like changes again (a deletion looks like one when the file was synced and is gone).
    pub fn forget_account(&mut self, device: &str, account: &str) -> Result<()> {
        let mut devices = self.old_devices()?;
        devices.push(device.to_string());
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "DELETE FROM baseline WHERE EXISTS (SELECT 1 FROM changed c WHERE c.root = baseline.root
                 AND c.path = baseline.path AND c.published <= 0);
             INSERT OR REPLACE INTO baseline (root, path, size, mtime_ns, hash)
                 SELECT i.root, i.path, i.size, i.mtime_ns, i.hash FROM changed c
                 JOIN index_files i ON i.root = c.root AND i.path = c.path
                 WHERE c.published <= 0 AND i.deleted IS NOT NULL;
             DELETE FROM index_files; DELETE FROM lists; DELETE FROM applied_snaps; DELETE FROM changed;
             DELETE FROM collided; DELETE FROM chunks;
             DELETE FROM state WHERE key = 'legacy' OR key LIKE 'base:%' OR key LIKE 'news:%'
                 OR key LIKE 'seen:%' OR key LIKE 'repair:%' OR key LIKE 'publishing:%'
                 OR key LIKE 'unread:%';",
        )?;
        for (k, v) in [
            ("account", account),
            ("old_devices", devices.join(",").as_str()),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO state (key, value) VALUES (?, ?)",
                params![k, v],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Signing in to `account`. When it is not the one signed out of, what was synced with that
    /// one says nothing about this one's files.
    pub fn expect_account(&mut self, account: &str) -> Result<()> {
        if self.get("account")?.is_some_and(|a| a != account) {
            self.conn.execute_batch(
                "BEGIN IMMEDIATE; DELETE FROM baseline; DELETE FROM placing;
                 DELETE FROM state WHERE key IN ('account', 'old_devices'); COMMIT;",
            )?;
        }
        Ok(())
    }

    /// What this device was called on this account before it signed out and in again.
    pub fn old_devices(&self) -> Result<Vec<String>> {
        Ok(self
            .get("old_devices")?
            .map(|v| v.split(',').map(str::to_string).collect())
            .unwrap_or_default())
    }

    /// Compact summary of all rows for `root` (for O(N) low-RAM 3-way sync diff).
    pub fn index_summary(&self, root: &str) -> Result<HashMap<String, IndexSummary>> {
        let mut st = self.conn.prepare(
            "SELECT path, deleted, updated, size, mtime_ns, hash
             FROM index_files WHERE root = ?",
        )?;
        let rows = st.query_map([root], |r| {
            Ok((
                r.get::<_, String>(0)?,
                IndexSummary {
                    deleted: r.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                    updated: r.get::<_, i64>(2)? as u64,
                    size: r.get::<_, i64>(3)? as u64,
                    mtime_ns: r.get::<_, i64>(4)?,
                    hash: r.get::<_, String>(5)?,
                },
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// Fetch one full `FileRow` by `(root, path)`.
    pub fn index_row(&self, root: &str, path: &str) -> Result<Option<FileRow>> {
        let json: Option<String> = self
            .conn
            .query_row(
                "SELECT row_json FROM index_files WHERE root = ? AND path = ?",
                params![root, path],
                |r| r.get(0),
            )
            .optional()?;
        match json {
            Some(j) => Ok(Some(
                serde_json::from_str(&j).map_err(|e| crate::Error::Message(e.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    /// Stream every `FileRow` for `root` (for snapshot compaction / verify / clean) without
    /// buffering the whole table in RAM.
    pub fn for_each_index_row(
        &self,
        root: Option<&str>,
        mut f: impl FnMut(FileRow) -> Result<()>,
    ) -> Result<()> {
        let sql = if root.is_some() {
            "SELECT row_json FROM index_files WHERE root = ? ORDER BY path"
        } else {
            "SELECT row_json FROM index_files ORDER BY root, path"
        };
        let mut st = self.conn.prepare(sql)?;
        let mut rows = if let Some(r) = root {
            st.query([r])?
        } else {
            st.query([])?
        };
        while let Some(row) = rows.next()? {
            let json: String = row.get(0)?;
            let fr: FileRow =
                serde_json::from_str(&json).map_err(|e| crate::Error::Message(e.to_string()))?;
            f(fr)?;
        }
        Ok(())
    }

    /// Live file count and total bytes per folder root, in one indexed SQL query.
    pub fn index_live_counts(&self) -> Result<HashMap<String, (u64, u64)>> {
        let mut st = self.conn.prepare(
            "SELECT root, COUNT(*), COALESCE(SUM(size), 0)
             FROM index_files WHERE deleted IS NULL GROUP BY root",
        )?;
        let rows = st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get::<_, i64>(1)? as u64, r.get::<_, i64>(2)? as u64),
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    /// Direct children of `prefix` ("" for root) in `root`: exact files in that directory
    /// plus immediate subdirectory names with their recursive file counts and byte totals.
    pub fn index_list_dir(&self, root: &str, prefix: &str) -> Result<DirListing> {
        let mut files = Vec::new();
        {
            let mut st = self.conn.prepare(
                "SELECT row_json FROM index_files
                 WHERE root = ? AND parent = ? AND deleted IS NULL ORDER BY path",
            )?;
            let mut rows = st.query(params![root, prefix])?;
            while let Some(row) = rows.next()? {
                let json: String = row.get(0)?;
                let fr: FileRow = serde_json::from_str(&json)
                    .map_err(|e| crate::Error::Message(e.to_string()))?;
                files.push(fr);
            }
        }
        let mut dirs: HashMap<String, (u64, u64)> = HashMap::new();
        let (from, to) = under(prefix);
        let mut st = self.conn.prepare(
            "SELECT parent, COUNT(*), COALESCE(SUM(size), 0)
             FROM index_files
             WHERE root = ? AND deleted IS NULL AND parent != '' AND (parent >= ? AND parent < ? OR ?)
             GROUP BY parent",
        )?;
        let mut rows = st.query(params![root, from, to, prefix.is_empty()])?;
        let cut = if prefix.is_empty() {
            0
        } else {
            prefix.len() + 1
        };
        while let Some(row) = rows.next()? {
            let parent: String = row.get(0)?;
            if parent.len() <= cut {
                continue;
            }
            let rest = &parent[cut..];
            let child = rest.split('/').next().unwrap_or(rest);
            let e = dirs.entry(child.to_string()).or_default();
            e.0 += row.get::<_, i64>(1)? as u64;
            e.1 += row.get::<_, i64>(2)? as u64;
        }
        Ok((files, dirs))
    }

    /// Live `FileRow`s at `path` or under `path/` (for `Kosha::fetch`).
    pub fn index_rows_under(&self, root: &str, path: &str) -> Result<Vec<FileRow>> {
        let mut out = Vec::new();
        if path.is_empty() {
            let mut st = self
                .conn
                .prepare("SELECT row_json FROM index_files WHERE root = ? AND deleted IS NULL")?;
            let mut rows = st.query([root])?;
            while let Some(row) = rows.next()? {
                let json: String = row.get(0)?;
                out.push(
                    serde_json::from_str(&json)
                        .map_err(|e| crate::Error::Message(e.to_string()))?,
                );
            }
        } else {
            let (from, to) = under(path);
            let mut st = self.conn.prepare(
                "SELECT row_json FROM index_files
                 WHERE root = ? AND deleted IS NULL AND (path = ? OR path >= ? AND path < ?)",
            )?;
            let mut rows = st.query(params![root, path, from, to])?;
            while let Some(row) = rows.next()? {
                let json: String = row.get(0)?;
                out.push(
                    serde_json::from_str(&json)
                        .map_err(|e| crate::Error::Message(e.to_string()))?,
                );
            }
        }
        Ok(out)
    }

    /// Live `(path, size)` pairs for `root` (for `select::entries` without loading full JSON).
    pub fn index_live_sizes(&self, root: &str) -> Result<Vec<(String, u64)>> {
        let mut st = self
            .conn
            .prepare("SELECT path, size FROM index_files WHERE root = ? AND deleted IS NULL")?;
        let rows = st.query_map([root], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

#[cfg(unix)]
pub(crate) fn restrict_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
pub(crate) fn restrict_dir(_path: &Path) {}

#[cfg(unix)]
pub(crate) fn restrict_file(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
pub(crate) fn restrict_file(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, device: &str, hash: &str, prev: u64, updated: u64) -> FileRow {
        FileRow {
            root: "r".into(),
            path: path.into(),
            size: 1,
            mtime_ns: 0,
            exec: false,
            hash: hash.into(),
            chunks: vec![ChunkRef(hash.into(), "p".into(), 0, 1)],
            manifest: None,
            device: device.into(),
            updated,
            prev,
            deleted: None,
        }
    }

    fn open() -> (tempfile::TempDir, Local) {
        let d = tempfile::tempdir().unwrap();
        let l = Local::open(d.path()).unwrap();
        (d, l)
    }

    fn hash(l: &Local, path: &str) -> String {
        l.index_row("r", path).unwrap().unwrap().hash
    }

    /// The window finds out late that a list arrived: what was recorded since is still unsent.
    #[test]
    fn told_twice() {
        let (_a, mut a) = open();
        a.put_index_rows(&[row("f", "a", "A", 0, 1)]).unwrap();
        a.start_telling("r", true, "list").unwrap();
        a.told("r", true, "list").unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 0);
        assert_eq!(a.get("base:r").unwrap().as_deref(), Some("list"));
        a.put_index_rows(&[row("g", "a", "B", 0, 2)]).unwrap();
        a.told("r", true, "list").unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 1);
        a.start_telling("r", false, "next").unwrap();
        a.told("r", true, "list").unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 1);
        assert_eq!(a.publishing().unwrap().len(), 1);
        a.told("r", false, "next").unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 0);
    }

    /// Both published at the same moment, each without the other's: both settle on the same
    /// version, and the device it came from keeps the other's as a conflict.
    #[test]
    fn published_at_the_same_moment() {
        let (_a, mut a) = open();
        let (_b, mut b) = open();
        for l in [&mut a, &mut b] {
            l.apply_index_rows("x", &[row("f", "c", "old", 0, 50)])
                .unwrap();
        }
        let (ra, rb) = (row("f", "a", "A", 50, 100), row("f", "b", "B", 50, 101));
        a.put_index_rows(std::slice::from_ref(&ra)).unwrap();
        b.put_index_rows(std::slice::from_ref(&rb)).unwrap();
        a.mark_published("r", false).unwrap();
        b.mark_published("r", false).unwrap();
        a.apply_index_rows("a", std::slice::from_ref(&rb)).unwrap();
        b.apply_index_rows("b", std::slice::from_ref(&ra)).unwrap();
        assert_eq!((hash(&a, "f"), hash(&b, "f")), ("B".into(), "B".into()));
        assert!(a.collisions("r").unwrap().is_empty());
        assert_eq!(b.collisions("r").unwrap()[0].hash, "A");
        // Hearing of it again changes nothing.
        b.collision_done(&ra).unwrap();
        b.apply_index_rows("b", &[ra]).unwrap();
        assert!(b.collisions("r").unwrap().is_empty());
    }

    /// An edit nobody has heard of yet beats a deletion and is published after it.
    #[test]
    fn an_edit_beats_a_deletion() {
        let (_a, mut a) = open();
        a.put_index_rows(&[row("f", "a", "A", 50, 100)]).unwrap();
        a.mark_published("r", false).unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 0);
        let mut gone = row("f", "b", "old", 50, 120);
        gone.deleted = Some(120);
        a.apply_index_rows("a", &[gone.clone()]).unwrap();
        let now = a.index_row("r", "f").unwrap().unwrap();
        assert_eq!(
            (now.hash.as_str(), now.deleted, now.updated),
            ("A", None, 121)
        );
        assert_eq!(a.unpublished("r").unwrap(), 1);
        // A deletion by someone who had seen the edit counts.
        gone.prev = 121;
        gone.updated = 130;
        a.start_publish("r").unwrap();
        a.mark_published("r", false).unwrap();
        a.apply_index_rows("a", &[gone]).unwrap();
        assert!(a.index_row("r", "f").unwrap().unwrap().deleted.is_some());
    }

    /// A row settled after its list was put together goes out again; one settled before does not,
    /// so a later edit by someone who saw it wins.
    #[test]
    fn settled_rows_are_published_once() {
        let (_a, mut a) = open();
        a.put_index_rows(&[row("f", "a", "A", 50, 100)]).unwrap();
        let theirs = row("f", "b", "B", 50, 110);
        a.apply_index_rows("a", std::slice::from_ref(&theirs))
            .unwrap();
        assert_eq!(
            (hash(&a, "f"), a.unpublished("r").unwrap()),
            ("A".into(), 1)
        );
        a.start_publish("r").unwrap();
        a.mark_published("r", false).unwrap();
        assert_eq!(a.unpublished("r").unwrap(), 0);
        a.apply_index_rows("a", &[row("f", "b", "B2", 111, 120)])
            .unwrap();
        assert_eq!(hash(&a, "f"), "B2");
        // Both conflicts of one file are kept until written.
        a.note_collision(&row("f", "c", "C", 0, 1)).unwrap();
        assert_eq!(a.collisions("r").unwrap().len(), 2);
        a.collision_done(&theirs).unwrap();
        assert_eq!(a.collisions("r").unwrap().len(), 1);
    }

    /// Signing out keeps what was synced, but not changes nobody heard of.
    #[test]
    fn signing_out_and_in() {
        let (_a, mut a) = open();
        let base = |h: &str| Baseline {
            size: 1,
            mtime_ns: 0,
            hash: h.into(),
        };
        a.put_index_rows(&[row("told", "a", "A", 0, 1)]).unwrap();
        a.mark_published("r", false).unwrap();
        a.put_index_rows(&[row("untold", "a", "B", 0, 1)]).unwrap();
        a.set_baselines(
            "r",
            &[("told".into(), base("A")), ("untold".into(), base("B"))],
        )
        .unwrap();
        a.mark_published("r", false).unwrap();
        let mut gone = row("gone", "a", "C", 1, 2);
        gone.deleted = Some(2);
        a.put_index_rows(&[gone, row("untold", "a", "B2", 1, 2)])
            .unwrap();
        a.forget_account("a", "one").unwrap();
        a.expect_account("one").unwrap();
        assert_eq!(a.old_devices().unwrap(), ["a"]);
        assert!(a.baseline("r", "told").unwrap().is_some());
        assert!(a.baseline("r", "untold").unwrap().is_none());
        // Deleted here and not told: still to be deleted elsewhere.
        assert_eq!(a.baseline("r", "gone").unwrap().unwrap().hash, "C");
        a.expect_account("two").unwrap();
        assert!(a.baseline("r", "told").unwrap().is_none());
        assert!(a.old_devices().unwrap().is_empty());
    }

    /// `_` and capitals in folder names are taken literally.
    #[test]
    fn folder_names_are_literal() {
        let (_a, mut a) = open();
        let rows: Vec<FileRow> = ["my_dir/x/1", "myXdir/x/2", "My_dir/x/3", "my_dir2/4"]
            .iter()
            .map(|p| row(p, "a", p, 0, 1))
            .collect();
        a.put_index_rows(&rows).unwrap();
        let under = a.index_rows_under("r", "my_dir").unwrap();
        assert_eq!(under.len(), 1, "{under:?}");
        let (files, dirs) = a.index_list_dir("r", "my_dir").unwrap();
        assert!(files.is_empty());
        assert_eq!(dirs, HashMap::from([("x".to_string(), (1, 1))]));
        assert_eq!(a.index_list_dir("r", "").unwrap().1.len(), 4);
    }

    /// An old deletion frees its contents but is not forgotten.
    #[test]
    fn old_deletions_are_remembered() {
        let (_a, mut a) = open();
        let mut r = row("f", "a", "A", 50, 100);
        r.deleted = Some(100);
        a.put_index_rows(&[r]).unwrap();
        assert_eq!(a.strip_deleted(99).unwrap(), 0);
        assert_eq!(a.strip_deleted(100).unwrap(), 1);
        assert_eq!(a.strip_deleted(100).unwrap(), 0);
        a.apply_index_rows("a", &[row("f", "b", "old", 0, 50)])
            .unwrap();
        assert!(a.index_row("r", "f").unwrap().unwrap().deleted.is_some());
    }
}
