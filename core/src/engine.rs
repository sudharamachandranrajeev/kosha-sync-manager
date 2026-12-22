//! Push, pull and verify.
//!
//! Push walks a folder, cuts changed files into chunks, seals the new chunks into packs and
//! sends each full pack to the storage server. A file's index row is written only after every
//! pack it needs is stored, so the index never points at bytes that are not there.
//!
//! A pack is written to the spool folder before it is sent, with its upload session. A push
//! that is killed resumes that upload on the next run instead of starting again.
//!
//! Pull writes each file to a temporary name beside it, checks the whole file's BLAKE3, then
//! renames it into place. It never overwrites a file that was edited here since the last sync:
//! the incoming version is written beside it as a conflict copy instead.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::crypto::Keys;
use crate::hub::{FileRow, FolderRow, HeadRow, Hub, Mode, PackRow, SnapRef, Storage, VersionRow};
use crate::local::{Baseline, IndexSummary, Local};
use crate::pack::{AVG_CHUNK, ChunkRef, INLINE_CHUNKS, MAX_CHUNK, MIN_CHUNK, PackWriter};
use crate::teldrive::Teldrive;
use crate::{Error, Result, now_secs};

/// The storage server folder that holds every pack.
pub const PACKS_FOLDER: &str = "/kosha/packs";
pub(crate) const TMP_PREFIX: &str = ".kosha-tmp-";
/// File rows are written in groups of this many.
const ROW_BATCH: usize = 500;
/// Versions are sent to Brahma after this many: it takes at most 1.9 MB at a time, and one
/// version is at most about a kilobyte.
const VERSION_BATCH: usize = 800;
/// A long upload tells the other devices what it has sent this often.
const PUBLISH_EVERY: Duration = Duration::from_secs(5 * 60);
/// The damaged list of a device not heard of for this long (seconds) is given up on: it will not
/// be sent again, and must not stop the others from syncing for ever.
const GONE_FOR_GOOD: u64 = 7 * 24 * 3600;
/// Whole packs kept in memory while pulling.
const PACK_CACHE: usize = 2;

/// What happened, for progress display. Return `false` from the callback to stop.
#[derive(Debug)]
pub enum Event<'a> {
    File {
        path: &'a str,
    },
    Part {
        pack: &'a str,
        no: u64,
        of: u64,
    },
    PackSent {
        pack: &'a str,
        bytes: u64,
    },
    Pulled {
        path: &'a str,
    },
    Conflict {
        path: &'a str,
        copy: &'a str,
    },
    PackChecked {
        pack: &'a str,
        ok: bool,
    },
    /// Working on the `no`th of `of` files to send in this sync.
    Sending {
        no: u64,
        of: u64,
    },
    /// Working on the `no`th of `of` files to receive in this sync.
    Receiving {
        no: u64,
        of: u64,
    },
}

pub type Progress<'a> = &'a mut dyn FnMut(&Event) -> bool;

#[derive(Debug, Default, Serialize)]
pub struct SyncReport {
    /// Files sent that were not in Kosha yet.
    pub sent_new: u64,
    /// Files sent that replaced an earlier version.
    pub sent_changed: u64,
    /// Deletions made here and sent.
    pub sent_deleted: u64,
    /// Deletions not carried out, in either direction: too many at once, or part of the folder
    /// could not be read.
    pub held_deletes: u64,
    pub held_reason: Option<String>,
    /// Files written here because they changed elsewhere.
    pub received: u64,
    /// Files here moved to the folder's `.kosha-trash` because they were deleted elsewhere.
    pub trashed: u64,
    pub same: u64,
    /// `path -> copy`: changed on both sides; this device's version stays, the other is beside it.
    pub conflicts: Vec<String>,
    pub packs: u64,
    pub bytes_sent: u64,
    pub bytes_read: u64,
    pub bytes_fetched: u64,
    /// Received files that were copied from a file already here (a move elsewhere) instead of
    /// being fetched.
    pub copied_here: u64,
    /// Files sent again from this device's intact copy because a pack they used is damaged.
    pub repaired: u64,
    pub failed: Vec<String>,
    pub skipped: Vec<String>,
    /// `path: why`: files from other devices this computer cannot hold under that name
    /// (Windows refuses `a:b.txt`; two names that differ only in capitals). Left alone until
    /// renamed on the device that has them.
    pub refused: Vec<String>,
    /// What this sync did, file by file (also kept in this device's activity log).
    pub changes: Vec<Change>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Sent,
    Deleted,
    Received,
    Trashed,
    Conflict,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change {
    pub kind: ChangeKind,
    pub path: String,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SyncOptions {
    /// Carry out a large deletion (more than 20 files and more than a tenth of the folder).
    pub allow_mass_delete: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct CleanReport {
    pub versions_dropped: u64,
    pub deletions_dropped: u64,
    /// Unused packs marked for removal by a later clean-up.
    pub packs_marked: u64,
    /// Marked packs that turned out to be in use again, unmarked.
    pub packs_kept: u64,
    pub packs_dropped: u64,
    pub bytes_freed: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct VerifyReport {
    pub packs_checked: u64,
    pub packs_bad: Vec<String>,
    pub files_checked: u64,
    pub files_bad: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct VerifyOptions {
    /// Rebuild every file in memory and check its hash, instead of only checking packs.
    pub deep: bool,
    /// Check only this many packs, picked at random.
    pub sample: Option<usize>,
}

#[derive(Serialize, Deserialize)]
struct SpoolMeta {
    hash: String,
    size: u64,
    refs: Vec<ChunkRef>,
    #[serde(default)]
    session: Option<String>,
}

pub struct Kosha {
    home: PathBuf,
    pub hub: Hub,
}

/// A folder name as it appears in the index: plain, no separators.
pub fn check_root(root: &str) -> Result<()> {
    if root.is_empty()
        || root.len() > 200
        || root.contains(['/', '\\', '\0'])
        || root == "."
        || root == ".."
    {
        return Err(Error::Message(format!(
            "'{root}' cannot be a folder name in Kosha"
        )));
    }
    Ok(())
}

/// Convert long Windows paths (>= 240 chars) to extended-length `\\?\` paths so deep trees
/// (e.g. `node_modules`, `.kosha-trash`) never hit MAX_PATH.
pub(crate) fn long_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && s.len() >= 240
            && !s.starts_with(r"\\?\")
            && path.is_absolute()
        {
            if let Some(unc) = s.strip_prefix(r"\\") {
                return PathBuf::from(format!(r"\\?\UNC\{unc}"));
            }
            return PathBuf::from(format!(r"\\?\{}", s.replace('/', r"\")));
        }
    }
    path.to_path_buf()
}

/// `dir` joined with an index path, refusing anything that could step outside `dir`,
/// any Windows-reserved name, or any existing symlink component inside `dir`.
pub fn safe_join(dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains(['\0', '\\']) || rel.starts_with('/') {
        return None;
    }
    #[cfg(windows)]
    if crate::skip::windows_refuses(rel).is_some() {
        return None;
    }
    let mut out = dir.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
        #[cfg(windows)]
        if part.contains([':', '*', '?', '"', '<', '>', '|']) {
            return None;
        }
        out.push(part);
        // Reject traversal through any existing symlink inside `dir`.
        if let Ok(m) = std::fs::symlink_metadata(long_path(&out))
            && m.file_type().is_symlink()
        {
            return None;
        }
    }
    // Belt and braces: every component must be a plain name.
    out.strip_prefix(dir)
        .ok()?
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then_some(out)
}

pub(crate) fn rel_path(dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(dir).ok()?;
    let mut parts = Vec::new();
    for c in rel.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str()?),
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

fn mtime_ns(m: &std::fs::Metadata) -> i64 {
    match m.modified() {
        Ok(t) => match t.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i64,
            Err(e) => -(e.duration().as_nanos() as i64),
        },
        Err(_) => 0,
    }
}

fn to_time(ns: i64) -> SystemTime {
    if ns >= 0 {
        UNIX_EPOCH + Duration::from_nanos(ns as u64)
    } else {
        UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
    }
}

#[cfg(unix)]
fn is_exec(m: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}
#[cfg(not(unix))]
fn is_exec(_: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn set_exec(f: &File, exec: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = f.metadata()?.permissions().mode();
    let want = if exec {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    };
    if want != mode {
        f.set_permissions(std::fs::Permissions::from_mode(want))
    } else {
        Ok(())
    }
}
#[cfg(not(unix))]
fn set_exec(_: &File, _: bool) -> std::io::Result<()> {
    Ok(())
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut h = blake3::Hasher::new();
    h.update_reader(File::open(path)?)?;
    Ok(h.finalize().to_hex().to_string())
}

/// `name (2).ext`, `name (3).ext`, …: the first that is free beside `p`.
fn free_name(p: &Path) -> PathBuf {
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    (2..)
        .map(|i| p.with_file_name(format!("{stem} ({i}){ext}")))
        .find(|c| c.symlink_metadata().is_err())
        .expect("some name is free")
}

/// One line of a folder listing (see [`Kosha::list`]).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub name: String,
    /// A sub-folder; its size, file count and last change cover everything under it.
    pub dir: bool,
    pub size: u64,
    pub files: u64,
    /// When the file was last changed (seconds since 1970).
    pub changed: u64,
    /// Device id of the device that wrote this version (files only).
    pub device: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchReport {
    /// Files written.
    pub written: usize,
    /// Files that were already there, unchanged.
    pub already: usize,
}

fn conflict_name(target: &Path, device: &str, at: u64) -> PathBuf {
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = target
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let short: String = device
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect();
    target.with_file_name(format!("{stem}.kosha-conflict-{short}-{at}{ext}"))
}

/// Hold the sync lock of `home`. With `patience`, give up after that long.
pub(crate) fn sync_lock(home: &Path, patience: Option<Duration>) -> Result<File> {
    std::fs::create_dir_all(home)?;
    let f = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("sync.lock"))?;
    let Some(patience) = patience else {
        f.lock()?;
        return Ok(f);
    };
    let began = Instant::now();
    while f.try_lock().is_err() {
        if began.elapsed() >= patience {
            return Err(Error::Message(
                "Kosha is syncing. Wait until it is done, or quit it, and try again.".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(f)
}

/// Whether a pack is damaged or gone. An error says nothing about the pack: a revoked key or a
/// server in trouble must not make intact packs look lost, nor must a slow connection.
fn is_lost(td: &Teldrive, packs: &HashMap<String, PackRow>, id: &str, p: &PackRow) -> Result<bool> {
    let gone = |e: &Error| matches!(e.status(), Some(404 | 410));
    let differs = |b: Vec<u8>| blake3::hash(&b).to_hex().as_str() != p.hash;
    match td.read_whole(&p.remote, p.size) {
        Ok(b) => return Ok(differs(b)),
        Err(e) if gone(&e) => return Ok(true),
        Err(e) if blames_pack(&e) => {}
        Err(e) => return Err(e),
    }
    // Which piece does not come?
    let (at, e) = match td.read_pieces(&p.remote, p.size) {
        Ok(b) => return Ok(differs(b)),
        Err((_, e)) if gone(&e) => return Ok(true),
        Err((at, e)) if blames_pack(&e) => (at, e),
        Err((_, e)) => return Err(e),
    };
    // That is the pack's fault only if as much of another pack does come, and this piece still
    // does not after that.
    let want = crate::teldrive::PIECE.min(p.size - at);
    let mut others: Vec<&PackRow> = packs
        .iter()
        .filter(|(o, q)| *o != id && q.bad.is_none() && q.size > 0 && !q.remote.is_empty())
        .map(|(_, q)| q)
        .collect();
    // (In no order beyond this, so that the next look tries others.)
    others.sort_by_key(|q| std::cmp::Reverse(q.size.min(want)));
    for q in others.into_iter().take(3) {
        let len = q.size.min(want);
        match td.read_range(&q.remote, 0, len) {
            Ok(_) => {
                return match td.read_range(&p.remote, at, len) {
                    Err(e) if gone(&e) || blames_pack(&e) => Ok(true),
                    Err(e) => Err(e),
                    Ok(_) => Err(e),
                };
            }
            Err(Error::Network(_)) => break,
            Err(_) => {}
        }
    }
    Err(e)
}

/// Whether an error may be the fault of the pack that was read.
fn blames_pack(e: &Error) -> bool {
    e.is_damage() || matches!(e.status(), Some(500 | 502..=504)) || matches!(e, Error::BrokenOff(_))
}

impl Kosha {
    pub fn new(home: &Path, hub: Hub) -> Kosha {
        Kosha {
            home: home.to_path_buf(),
            hub,
        }
    }

    /// Kosha with its state in `home` and its secrets in the system keyring.
    pub fn open(home: &Path) -> Kosha {
        Kosha::new(home, Hub::open(home))
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn keys(&self) -> Result<Keys> {
        Ok(Keys::new(&*self.hub.data_key()?))
    }

    /// The storage server: `KOSHA_TELDRIVE_URL` and `KOSHA_TELDRIVE_KEY` if both are set, else
    /// the one saved in the Brahma account by [`Kosha::connect`].
    fn storage(&self) -> Result<Teldrive> {
        if let (Ok(url), Ok(key)) = (
            std::env::var("KOSHA_TELDRIVE_URL"),
            std::env::var("KOSHA_TELDRIVE_KEY"),
        ) {
            return Teldrive::new(&url, &key);
        }
        match self.hub.storage()? {
            Some(s) => Teldrive::new(&s.url, &s.api_key),
            None => Err(Error::Message(
                "No storage server yet: run `kosha connect` on one device first.".into(),
            )),
        }
    }

    /// Check the storage server's address and key, then save them in the Brahma account so
    /// every other device signed in to it can use them.
    pub fn connect(&self, url: &str, api_key: &str) -> Result<()> {
        let td = Teldrive::new(url, api_key)?;
        td.check()?;
        td.folder(PACKS_FOLDER)?;
        self.hub.set_storage(&Storage {
            url: url.trim().to_string(),
            api_key: api_key.trim().to_string(),
        })?;
        self.hub.sync()?;
        Ok(())
    }

    fn spool(&self) -> PathBuf {
        self.home.join("spool")
    }

    /// Upload a spooled pack, resuming its session if it has one. Returns teldrive's file id.
    fn send_spooled(
        &self,
        td: &Teldrive,
        folder: &str,
        id: &str,
        progress: Progress,
    ) -> Result<(String, SpoolMeta)> {
        let dir = self.spool();
        let meta_path = dir.join(format!("{id}.json"));
        let mut meta: SpoolMeta = serde_json::from_slice(&std::fs::read(&meta_path)?)
            .map_err(|e| Error::Message(format!("spool {id}: {e}")))?;
        let data = std::fs::read(dir.join(format!("{id}.kp")))?;
        if data.len() as u64 != meta.size || blake3::hash(&data).to_hex().as_str() != meta.hash {
            return Err(Error::Integrity(format!("spooled pack {id} is damaged")));
        }
        let mut session = meta.session.clone();
        let mut name = format!("{id}.kp");
        for attempt in 0..3u8 {
            let resumed = session.is_some();
            let mut keep = |s: &str| -> Result<()> {
                meta.session = Some(s.to_string());
                write_atomic(
                    &meta_path,
                    &serde_json::to_vec(&meta).map_err(|e| Error::Message(e.to_string()))?,
                )
            };
            let remote = td.upload(
                folder,
                &name,
                &data,
                session.as_deref(),
                &mut keep,
                &mut |no, of| {
                    if progress(&Event::Part { pack: id, no, of }) {
                        Ok(())
                    } else {
                        Err(Error::Stopped)
                    }
                },
            )?;
            if !resumed {
                return Ok((remote, meta));
            }
            // Parts sent before an interruption were checked on arrival, but what happened to
            // them while the transfer was broken off is not known: read the pack back once.
            let ok = td
                .read_all(&remote, meta.size)
                .is_ok_and(|b| blake3::hash(&b).to_hex().as_str() == meta.hash);
            if ok {
                return Ok((remote, meta));
            }
            td.trash(&remote)?;
            if attempt == 2 {
                return Err(Error::Integrity(format!(
                    "resumed pack {id} failed verification after 3 attempts"
                )));
            }
            session = None;
            name = format!("{id}.{}.kp", &crate::random_id()[..8]);
        }
        unreachable!()
    }

    fn drop_spooled(&self, id: &str) {
        let _ = std::fs::remove_file(self.spool().join(format!("{id}.json")));
        let _ = std::fs::remove_file(self.spool().join(format!("{id}.kp")));
    }

    /// Finish packs left in the spool by an interrupted push.
    fn finish_spool(
        &self,
        td: &Teldrive,
        folder: &str,
        local: &mut Local,
        progress: Progress,
    ) -> Result<u64> {
        let dir = self.spool();
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Ok(0);
        };
        let mut names: Vec<String> = entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect();
        names.sort();
        let device = self.hub.device_id()?;
        let mut sent = 0;
        for name in &names {
            if name.ends_with(".tmp") {
                let _ = std::fs::remove_file(dir.join(name));
                continue;
            }
            if let Some(id) = name.strip_suffix(".kp") {
                if !names.iter().any(|n| n == &format!("{id}.json")) {
                    // Never finished writing: its chunks were not recorded anywhere.
                    let _ = std::fs::remove_file(dir.join(name));
                }
                continue;
            }
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            if !dir.join(format!("{id}.kp")).exists() {
                self.drop_spooled(id);
                continue;
            }
            if self.hub.has_pack(id)? {
                // Recover chunk dedup entries if we crashed between hub.put_pack and local.add_chunks.
                if let Ok(raw) = std::fs::read(dir.join(name))
                    && let Ok(meta) = serde_json::from_slice::<SpoolMeta>(&raw)
                {
                    let _ = local.add_chunks(&meta.refs);
                }
                self.drop_spooled(id);
                continue;
            }
            let (remote, meta) = self.send_spooled(td, folder, id, progress)?;
            let row = PackRow {
                remote,
                size: meta.size,
                hash: meta.hash.clone(),
                device: device.clone(),
                created: now_secs(),
                dropped: None,
                bad: None,
            };
            self.hub.put_pack(id, &row)?;
            local.add_chunks(&meta.refs)?;
            self.drop_spooled(id);
            sent += 1;
        }
        Ok(sent)
    }

    fn head_id(&self, keys: &Keys, device: &str, root: &str) -> String {
        keys.row_id(&format!("head\0{device}"), root)
    }

    /// Lists of files published by any device that this one has not taken in yet, with the head
    /// each belongs to.
    fn unapplied(&self, local: &Local, root: Option<&str>) -> Result<Vec<(Arc<HeadRow>, SnapRef)>> {
        let mut todo = Vec::new();
        for h in self.hub.heads()?.into_values() {
            if root.is_some_and(|r| r != h.root) {
                continue;
            }
            let h = Arc::new(h);
            for s in h.base.iter().chain(&h.deltas) {
                if !local.is_snap_applied(&s.hash)? {
                    todo.push((h.clone(), s.clone()));
                }
            }
        }
        Ok(todo)
    }

    /// Folders another device changed since this one last looked.
    pub(crate) fn behind(&self) -> Result<HashSet<String>> {
        let local = Local::open(&self.home)?;
        let mut out: HashSet<String> = self
            .unapplied(&local, None)?
            .into_iter()
            .map(|(h, _)| h.root.clone())
            .collect();
        // Taken into the index, by a sync under way or a look at the files, but not acted on.
        out.extend(local.roots_with_news()?);
        Ok(out)
    }

    /// Bring this device's index up to date with every device's published lists. Fast when
    /// there is nothing new.
    fn materialize_index(&self, local: &mut Local, root: Option<&str>) -> Result<()> {
        let me = self.hub.device_id()?;
        // A list may have reached the server although the sync that sent it never heard so. The
        // others may have acted on it by now, so what is in it must not count as unheard of.
        for (r, full, hash) in local.publishing()? {
            if root.is_some_and(|root| root != r) {
                continue;
            }
            let heads = self.hub.heads()?;
            let has = |h: &HeadRow| h.base.iter().chain(&h.deltas).any(|s| s.hash == hash);
            if let Some((id, _)) = heads
                .iter()
                .find(|(_, h)| h.device == me && h.root == r && has(h))
                && self.hub.is_sent(crate::hub::HEADS, id)?
            {
                local.told(&r, full, &hash)?;
            }
        }
        // Rows from before alpha.7, one per file. The newest simply won then, which is the same
        // as every version having seen all that came before it.
        let stamp = self.hub.files_stamp()?;
        if local.get("legacy")?.as_ref() != Some(&stamp) {
            let mut rows: Vec<FileRow> = self.hub.files()?.into_values().collect();
            for r in rows.iter_mut().filter(|r| r.prev == 0) {
                r.prev = r.updated;
            }
            local.apply_index_rows(&me, &rows)?;
            for root in rows.iter().map(|r| r.root.as_str()).collect::<HashSet<_>>() {
                local.set(&format!("news:{root}"), &stamp)?;
            }
            local.set("legacy", &stamp)?;
        }

        let todo = self.unapplied(local, root)?;
        if todo.is_empty() {
            return Ok(());
        }
        let keys = self.keys()?;
        let td = self.storage()?;
        let packs = self.hub.packs()?;
        let mut need: HashMap<String, u64> = HashMap::new();
        for (_, s) in &todo {
            for c in s.manifest.iter().chain(s.chunks.iter()) {
                *need.entry(c.pack().to_string()).or_default() += c.len() as u64;
            }
            if let Some(m) = &s.manifest {
                *need.entry(m.pack().to_string()).or_default() += s.size;
            }
        }
        let mut fetch = Fetcher::new(&td, &packs, need);
        for (head, snap) in todo {
            let got = fetch_snap_bytes(&keys, &mut fetch, &snap)
                .and_then(|bytes| crate::snap::decode_into_local(&bytes, local, &me));
            let read = got.is_ok();
            if let Err(e) = got {
                if !blames_pack(&e) {
                    return Err(e);
                }
                let mut ids: HashSet<String> = pack_ids(snap.manifest.iter().chain(&snap.chunks));
                if let Ok(cs) = snap_chunks(&keys, &mut fetch, &snap) {
                    ids.extend(pack_ids(cs.iter()));
                }
                self.mark_damaged(&td, ids.iter().cloned())?;
                if !e.is_damage() {
                    let packs = self.hub.packs()?;
                    if ids
                        .iter()
                        .all(|id| packs.get(id).is_some_and(|p| p.bad.is_none()))
                    {
                        return Err(e); // It can be read again by now.
                    }
                }
                // Counted from when this device first ran into it: the other one may be in use
                // every day and still never send this list again.
                let key = format!("unread:{}", snap.hash);
                let since = match local.get(&key)?.and_then(|v| v.parse::<u64>().ok()) {
                    Some(t) => t,
                    None => {
                        local.set(&key, &now_secs().to_string())?;
                        now_secs()
                    }
                };
                if head.device != me && now_secs() < since + GONE_FOR_GOOD {
                    // Going on without it could send an old file over a newer one, so stop here.
                    // Its device sends a new list once it hears that this one is damaged.
                    return Err(Error::Integrity(format!(
                        "a device's list of files is damaged on the storage server ({e}); that device sends a new one the next time it is online"
                    )));
                }
            }
            // After the list itself, so that a sync that began while it was being taken in still
            // finds out.
            local.set(&format!("news:{}", head.root), &snap.hash)?;
            if read {
                local.unset(&format!("unread:{}", snap.hash))?;
            }
            local.mark_snap_applied(&snap.hash, now_secs())?;
        }
        Ok(())
    }

    /// Read these packs back and mark the bad ones for every device, so that a device with an
    /// intact copy of what is in them sends it again.
    fn mark_damaged(&self, td: &Teldrive, ids: impl IntoIterator<Item = String>) -> Result<()> {
        let packs = self.hub.packs()?;
        let device = self.hub.device_id()?;
        let now = now_secs();
        for id in ids {
            let row = match packs.get(&id) {
                Some(p) if p.bad.is_some() => continue,
                Some(p) => {
                    if !is_lost(td, &packs, &id, p)? {
                        continue;
                    }
                    PackRow {
                        bad: Some(now),
                        ..p.clone()
                    }
                }
                // Used by a file, but removed: there is nothing left but its name.
                None => PackRow {
                    remote: String::new(),
                    size: 0,
                    hash: String::new(),
                    device: device.clone(),
                    created: now,
                    dropped: None,
                    bad: Some(now),
                },
            };
            self.hub.put_pack(&id, &row)?;
        }
        self.hub.sync()?;
        Ok(())
    }

    /// After reading through `fetch` gave error `e`: whether the pack it was reading is lost. It
    /// is marked for every device then. An error means that the storage server is in trouble.
    fn lost_pack(&self, fetch: &mut Fetcher, e: &Error) -> Result<bool> {
        if !blames_pack(e) || fetch.at.is_empty() {
            return Ok(false);
        }
        let id = fetch.at.clone();
        if let Some(lost) = fetch.judged.get(&id) {
            return Ok(*lost);
        }
        self.mark_damaged(fetch.td, [id.clone()])?;
        let lost = self.hub.packs()?.get(&id).is_none_or(|p| p.bad.is_some());
        fetch.judged.insert(id, lost);
        Ok(lost)
    }

    /// Chunks in packs a clean-up has marked for removal, or found damaged, are not used again.
    fn forget_unusable(&self, local: &mut Local) -> Result<()> {
        let packs = self.hub.packs()?;
        local.retain_packs(&|p| {
            packs
                .get(p)
                .is_some_and(|r| r.dropped.is_none() && r.bad.is_none())
        })?;
        Ok(())
    }

    /// Send this device's own lists again when they were found damaged, from what it knows,
    /// without looking at the folders: another device may be waiting for a list of a folder that
    /// is paused here, or be unable to send its own until it has read this one.
    pub(crate) fn mend_lists(&self) -> Result<()> {
        if self.damaged_lists()?.is_empty() {
            return Ok(());
        }
        let _lock = self.lock()?;
        self.mend_lists_locked()
    }

    fn damaged_lists(&self) -> Result<Vec<HeadRow>> {
        let me = self.hub.device_id()?;
        let local = Local::open(&self.home)?;
        let packs = self.hub.packs()?;
        let mut out = Vec::new();
        for h in self.hub.heads()?.into_values().filter(|h| h.device == me) {
            // Only when what is known here is what the list says.
            let known = local.get(&format!("base:{}", h.root))?;
            if h.base.is_none() || h.base.as_ref().map(|b| &b.hash) != known.as_ref() {
                continue;
            }
            let here = |c: &ChunkRef| packs.get(c.pack()).is_some_and(|p| p.bad.is_none());
            let mut refs = h.base.iter().chain(&h.deltas);
            // Nothing is read from the storage server while no pack is known to be damaged.
            if packs.values().all(|p| p.bad.is_none())
                && refs.all(|s| s.manifest.iter().chain(&s.chunks).all(here))
            {
                continue;
            }
            if self.head_damaged(&self.storage()?, &self.keys()?, &h)? {
                out.push(h);
            }
        }
        Ok(out)
    }

    fn mend_lists_locked(&self) -> Result<()> {
        let heads = self.damaged_lists()?;
        if heads.is_empty() {
            return Ok(());
        }
        let td = self.storage()?;
        let folder = td.folder(PACKS_FOLDER)?;
        let keys = self.keys()?;
        let device = self.hub.device_id()?;
        for h in heads {
            let root = h.root.clone();
            let mut local = Local::open(&self.home)?;
            self.forget_unusable(&mut local)?;
            Pusher {
                kosha: self,
                td: &td,
                folder: &folder,
                keys: &keys,
                device: &device,
                root: &root,
                local,
                pack: PackWriter::default(),
                open: HashMap::new(),
                waiting: Vec::new(),
                ready: Vec::new(),
                versions: Vec::new(),
                published: Instant::now(),
                report: SyncReport::default(),
            }
            .send_list(h, true, &mut |_| true)?;
        }
        Ok(())
    }

    /// Note the files that a sync cut short had already put in place, so that they do not look
    /// like files made or edited here.
    fn settle_placed(
        &self,
        local: &mut Local,
        dir: &Path,
        root: &str,
        progress: Progress,
    ) -> Result<()> {
        let placed = local.placing(root)?;
        if placed.is_empty() {
            return Ok(());
        }
        let mut done = Vec::new();
        for (path, hash) in &placed {
            if !progress(&Event::File { path }) {
                return Err(Error::Stopped);
            }
            if local.baseline(root, path)?.is_some_and(|b| b.hash == *hash) {
                continue;
            }
            let Some(at) = safe_join(dir, path) else {
                continue;
            };
            let Some(d) = OnDisk::of(&at) else {
                continue;
            };
            if hash_file(&at).is_ok_and(|h| h == *hash) && OnDisk::of(&at) == Some(d) {
                done.push((
                    path.clone(),
                    Baseline {
                        size: d.size,
                        mtime_ns: d.mtime,
                        hash: hash.clone(),
                    },
                ));
            }
        }
        local.set_baselines(root, &done)?;
        local.start_placing(root, &[])
    }

    /// Whether another device could not read `head` any more.
    fn head_damaged(&self, td: &Teldrive, keys: &Keys, head: &HeadRow) -> Result<bool> {
        let packs = self.hub.packs()?;
        let lost = |c: &ChunkRef| packs.get(c.pack()).is_none_or(|p| p.bad.is_some());
        let any_bad = packs.values().any(|p| p.bad.is_some());
        let mut fetch = Fetcher::new(td, &packs, HashMap::new());
        for s in head.base.iter().chain(&head.deltas) {
            if s.manifest.iter().chain(&s.chunks).any(lost) {
                return Ok(true);
            }
            // The chunk list is only read when some pack is known to be damaged.
            if any_bad && s.manifest.is_some() {
                match snap_chunks(keys, &mut fetch, s) {
                    Ok(cs) if cs.iter().any(lost) => return Ok(true),
                    Ok(_) => {}
                    // Marked, so that sending the list again does not use that pack again.
                    Err(e) if self.lost_pack(&mut fetch, &e)? => return Ok(true),
                    Err(e) if blames_pack(&e) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(false)
    }

    /// Hold the sync lock: one sync at a time per device, whether from the CLI or the app.
    fn lock(&self) -> Result<File> {
        sync_lock(&self.home, None)
    }

    /// Send folder `dir` as Kosha folder `root`, one way: changes made elsewhere are not taken.
    pub fn push(
        &self,
        root: &str,
        dir: &Path,
        opts: SyncOptions,
        progress: Progress,
    ) -> Result<SyncReport> {
        self.sync(&FolderRow::one_way(root, dir, Mode::Send), opts, progress)
    }

    /// Bring Kosha folder `root` into `dir`, one way: changes made here are not sent.
    pub fn pull(&self, root: &str, dir: &Path, progress: Progress) -> Result<SyncReport> {
        self.sync(
            &FolderRow::one_way(root, dir, Mode::Receive),
            SyncOptions::default(),
            progress,
        )
    }

    /// Bring one folder in step with Kosha, both ways where its rules allow.
    ///
    /// Each file is compared three ways: as it is on disk, as it was when this device last
    /// sent or received it (its baseline), and as it is in the index. Whatever changed on one
    /// side only goes to the other. A file changed on both sides is a conflict: this device's
    /// version stays and the other is written beside it. No file here is ever overwritten or
    /// deleted in place: the old one moves to the folder's `.kosha-trash` first.
    pub fn sync(
        &self,
        folder: &FolderRow,
        opts: SyncOptions,
        progress: Progress,
    ) -> Result<SyncReport> {
        let root = folder.root.as_str();
        check_root(root)?;
        let dir = PathBuf::from(&folder.path);
        if folder.mode.receives() {
            std::fs::create_dir_all(&dir)?;
        }
        if !dir.is_dir() {
            return Err(Error::Message(format!("{} is not a folder", dir.display())));
        }
        let _lock = self.lock()?;
        let keys = self.keys()?;
        self.hub.sync()?;
        let td = self.storage()?;
        let packs_folder = td.folder(PACKS_FOLDER)?;
        let device = self.hub.device_id()?;
        let mut local = Local::open(&self.home)?;
        let mut report = SyncReport::default();
        report.packs += self.finish_spool(&td, &packs_folder, &mut local, progress)?;
        self.forget_unusable(&mut local)?;
        purge_trash(&dir);

        // First, or two devices could each wait for the other's list for ever.
        if let Err(e) = self.mend_lists_locked() {
            if e.is_offline() {
                return Err(e);
            }
            report
                .failed
                .push(format!("a list of files could not be sent again ({e})"));
        }
        self.materialize_index(&mut local, Some(root))?;
        self.settle_placed(&mut local, &dir, root, progress)?;
        let packs = self.hub.packs()?;
        let news = local.get(&format!("news:{root}"))?;
        let index: HashMap<String, IndexSummary> = local.index_summary(root)?;
        let bases = local.baselines(root)?;
        let (disk, unreadable) = scan(&dir, folder, &mut report, progress)?;
        // Files in a part of the folder that could not be read may still be there.
        let hidden = |path: &str| {
            unreadable.iter().any(|u| {
                path.strip_prefix(u.as_str())
                    .is_some_and(|rest| u.is_empty() || rest.is_empty() || rest.starts_with('/'))
            })
        };
        let mut unseen = 0u64;

        // Decide.
        let mut send: Vec<String> = Vec::new();
        let mut delete_there_synced: Vec<String> = Vec::new();
        let mut delete_there_backup: Vec<String> = Vec::new();
        let mut receive_paths: Vec<(String, Get)> = Vec::new();
        let mut trash_here: Vec<(String, OnDisk)> = Vec::new();
        let mut forget: Vec<String> = Vec::new();
        let mut rebase: Vec<(String, Baseline)> = Vec::new();
        let mut paths: Vec<&String> = disk
            .keys()
            .chain(bases.keys())
            .chain(index.keys())
            .collect();
        paths.sort();
        paths.dedup();
        let too_many = |n: usize, of: usize| n > 20 && n * 10 > of && !opts.allow_mass_delete;
        // A file here that was deleted elsewhere is about to go to the trash, so a new name that
        // differs from it only in capitals (a rename there) is no clash. Unless there are so many
        // that they will be held.
        let mut going: HashSet<&String> = HashSet::new();
        if LIMITED_NAMES {
            going.extend(disk.iter().filter_map(|(p, d)| {
                let same = bases
                    .get(p)
                    .is_some_and(|b| b.size == d.size && b.mtime_ns == d.mtime);
                let gone = index.get(p).is_some_and(|r| r.deleted.is_some());
                (same && gone && folder.mode_for(p).receives()).then_some(p)
            }));
            if too_many(going.len(), disk.len()) {
                going.clear();
            }
        }
        // Only files this disk would actually receive and never had: one it had and lost is a
        // deletion or a rename here, and backup-only paths are never written locally.
        let refuse = refused_here(
            disk.keys().filter(|p| !going.contains(p)),
            index
                .iter()
                .filter(|(p, r)| {
                    r.deleted.is_none() && !bases.contains_key(*p) && folder.mode_for(p).receives()
                })
                .map(|(p, _)| p),
        );
        for path in paths {
            let mode = folder.mode_for(path);
            if mode == Mode::Off {
                continue;
            }
            if let Some(why) = refuse.get(path.as_str()) {
                report.refused.push(format!("{path}: {why}"));
                continue;
            }
            let d = disk.get(path);
            let b = bases.get(path);
            let row = index.get(path);
            // "Only from now on": an older file Kosha has never seen stays out.
            if let (Some(since), Some(d), None, None) = (folder.since, d, b, row)
                && d.mtime < since as i64 * 1_000_000_000
            {
                continue;
            }
            let live = row.filter(|r| r.deleted.is_none());
            if d.is_none() && b.is_some() && hidden(path) {
                unseen += u64::from(mode.sends() && live.is_some());
                continue;
            }
            // Files that have to be read to tell whether they changed can take hours, the first
            // time: stop when asked, and keep what was found out so far.
            let mut hash_here = || -> Result<Option<String>> {
                if !progress(&Event::File { path }) {
                    return Err(Error::Stopped);
                }
                Ok(hash_file(&dir.join(path)).ok())
            };
            if rebase.len() >= ROW_BATCH {
                local.set_baselines(root, &rebase)?;
                rebase.clear();
            }
            let here_changed = match (d, b) {
                (Some(d), Some(b)) if d.size == b.size && d.mtime == b.mtime_ns => false,
                (Some(d), Some(b)) if d.size == b.size => {
                    // Touched but maybe not edited: the hash decides.
                    match hash_here()? {
                        Some(h) if h == b.hash => {
                            rebase.push((
                                path.clone(),
                                Baseline {
                                    mtime_ns: d.mtime,
                                    ..b.clone()
                                },
                            ));
                            false
                        }
                        _ => true,
                    }
                }
                (Some(_), _) => true,
                (None, _) => false,
            };
            // Sent before, but in no device's list (another account, or a lost one): send it.
            let here_changed = here_changed || d.is_some() && b.is_some() && row.is_none();
            let here_deleted = d.is_none() && b.is_some();
            let there_changed = match (live, b) {
                (Some(r), Some(b)) => r.hash != b.hash,
                (Some(_), None) => true,
                _ => false,
            };
            let there_deleted = b.is_some() && row.is_some_and(|r| r.deleted.is_some());

            if here_changed && there_changed {
                let (d, r) = (d.unwrap(), live.unwrap());
                if d.size == r.size && hash_here()?.as_deref() == Some(r.hash.as_str()) {
                    rebase.push((
                        path.clone(),
                        Baseline {
                            size: d.size,
                            mtime_ns: d.mtime,
                            hash: r.hash.clone(),
                        },
                    ));
                    report.same += 1;
                    continue;
                }
                if mode.receives() {
                    receive_paths.push((path.clone(), Get::Beside));
                }
                if mode.sends() {
                    send.push(path.clone());
                } else {
                    // Receive only: keep the edit here, and do not raise the conflict again.
                    rebase.push((
                        path.clone(),
                        Baseline {
                            size: d.size,
                            mtime_ns: d.mtime,
                            hash: r.hash.clone(),
                        },
                    ));
                }
            } else if here_changed && there_deleted {
                if mode.sends() {
                    send.push(path.clone());
                } else {
                    forget.push(path.clone());
                }
            } else if here_changed {
                if mode.sends() {
                    send.push(path.clone());
                }
            } else if here_deleted && there_changed {
                if mode.receives() {
                    receive_paths.push((path.clone(), Get::Into(None)));
                } else {
                    forget.push(path.clone());
                }
            } else if here_deleted && live.is_none() {
                forget.push(path.clone());
            } else if here_deleted {
                if mode == Mode::Upload {
                    // Deleting a photo here leaves the copy in Kosha.
                    forget.push(path.clone());
                } else if mode.sends() {
                    if mode.receives() {
                        delete_there_synced.push(path.clone());
                    } else {
                        delete_there_backup.push(path.clone());
                    }
                } else if mode.receives() {
                    receive_paths.push((path.clone(), Get::Into(None)));
                }
            } else if there_changed {
                if mode.receives() {
                    receive_paths.push((path.clone(), Get::Into(d.copied())));
                }
            } else if there_deleted {
                if mode.receives() {
                    trash_here.push((path.clone(), *d.unwrap()));
                }
                // Upload or backup-only (Mode::Send): deleted elsewhere and unchanged here.
                // Keep the local copy and its baseline intact so we do not re-upload it
                // unless this computer actually edits the file later.
            } else if d.is_some() {
                report.same += 1;
            }
        }
        // Files that use a damaged pack are sent again from this device's copy, when that copy
        // is the one in the index (unchanged since the last sync).
        let mut bad: Vec<&str> = packs
            .iter()
            .filter(|(_, p)| p.bad.is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        bad.sort_unstable();
        // Looking for them reads every row and perhaps many chunk lists, so not again in the same
        // week for the same packs. (What others send later does not use packs known to be bad.)
        let asked = format!("{} {bad:?}", now_secs() / (7 * 86_400));
        let asked = blake3::hash(asked.as_bytes()).to_hex().to_string();
        let repair_key = format!("repair:{root}");
        let repair = if bad.is_empty() || local.get(&repair_key)?.as_ref() == Some(&asked) {
            HashSet::new()
        } else {
            let (found, whole) =
                self.to_repair(&keys, &td, &packs, folder, &mut local, &disk, &bases, &send)?;
            if found.is_empty() && whole {
                local.set(&repair_key, &asked)?;
            }
            // More packs may have turned out to be lost.
            self.forget_unusable(&mut local)?;
            found
        };
        send.extend(repair.iter().cloned());
        local.set_baselines(root, &rebase)?;
        local.forget_baselines(root, &forget)?;

        // Hold deletions that look like an accident, in both directions. What a computer makes for
        // itself (`cargo clean` in `target/`) may go from the backup without asking; it stays in
        // the 30-day trash.
        let mut delete_there: Vec<String> = Vec::new();
        if unseen > 0 {
            report.held_deletes += unseen;
            report.held_reason = Some("part of the folder could not be read".to_string());
        }
        // An empty folder that held files is more likely a disk that is not there.
        if disk.is_empty() && bases.len() > 20 && !opts.allow_mass_delete {
            let held = delete_there_synced.len() + delete_there_backup.len();
            if held > 0 {
                report.held_deletes += held as u64;
                report.held_reason =
                    Some("the folder is empty; is its disk connected?".to_string());
            }
        } else {
            let made = crate::skip::default_skip();
            let (made_here, only_there): (Vec<String>, Vec<String>) = delete_there_backup
                .into_iter()
                .partition(|p| crate::skip::matches(&made, p));
            delete_there.extend(made_here);
            for (list, synced) in [(delete_there_synced, true), (only_there, false)] {
                if list.len() <= 20 {
                    delete_there.extend(list);
                    continue;
                }
                let of = index
                    .iter()
                    .filter(|(p, r)| {
                        let mode = folder.mode_for(p);
                        r.deleted.is_none()
                            && mode.sends()
                            && mode != Mode::Upload
                            && mode.receives() == synced
                            && (synced || !crate::skip::matches(&made, p))
                    })
                    .count();
                if too_many(list.len(), of) {
                    report.held_deletes += list.len() as u64;
                    report.held_reason = Some(format!(
                        "{} of {of} files would be deleted at once",
                        list.len()
                    ));
                } else {
                    delete_there.extend(list);
                }
            }
        }
        if too_many(trash_here.len(), disk.len()) {
            report.held_deletes += trash_here.len() as u64;
            report.held_reason = Some(format!(
                "{} of {} files here were deleted elsewhere at once",
                trash_here.len(),
                disk.len()
            ));
            trash_here.clear();
        }

        // Load full FileRows only for files we will actually receive or delete/version.
        let mut receive: Vec<(FileRow, Get)> = Vec::with_capacity(receive_paths.len());
        for (path, get) in receive_paths {
            if let Some(r) = local.index_row(root, &path)? {
                if matches!(get, Get::Beside) {
                    // Once the version here is sent, nothing else tells of this conflict.
                    local.note_collision(&r)?;
                }
                receive.push((r, get));
            }
        }
        let now = now_secs();
        let mut p = Pusher {
            kosha: self,
            td: &td,
            folder: &packs_folder,
            keys: &keys,
            device: &device,
            root,
            local,
            pack: PackWriter::default(),
            open: HashMap::new(),
            waiting: Vec::new(),
            ready: Vec::new(),
            versions: Vec::new(),
            published: Instant::now(),
            report,
        };
        let mut unsent: HashSet<&String> = HashSet::new();
        let of = send.len() as u64;
        for (i, rel) in send.iter().enumerate() {
            if !progress(&Event::Sending {
                no: i as u64 + 1,
                of,
            }) {
                let _ = p.publish(&mut |_| true);
                return Err(Error::Stopped);
            }
            let d = disk[rel];
            let prev = if index.contains_key(rel) {
                p.local.index_row(root, rel)?
            } else {
                None
            };
            // Windows has no exec bit: a script edited there keeps the one it had, so it stays
            // runnable on Linux.
            let exec = if cfg!(unix) {
                d.exec
            } else {
                prev.as_ref().is_some_and(|r| r.exec)
            };
            // The version this one follows is the one known when it was compared with the disk. If
            // a newer one arrived since, this change did not know of it: that is a conflict.
            let prev_updated = index.get(rel).map_or(0, |r| r.updated);
            if repair.contains(rel) && prev.as_ref().is_none_or(|r| r.updated != prev_updated) {
                continue;
            }
            match p.add_file(&dir.join(rel), rel, d, exec, prev_updated, progress) {
                Ok(true) if repair.contains(rel) => p.report.repaired += 1,
                Ok(true) => {
                    if let Some(old) = prev {
                        if old.deleted.is_none() {
                            p.report.sent_changed += 1;
                        } else {
                            p.report.sent_new += 1;
                        }
                        if old.deleted.is_none_or(|t| now < t + RETENTION) {
                            p.keep_version(old, now)?;
                        }
                    } else {
                        p.report.sent_new += 1;
                    }
                    if p.report.changes.len() < 5_000 {
                        p.report.changes.push(Change {
                            kind: ChangeKind::Sent,
                            path: rel.clone(),
                        });
                    }
                }
                Ok(false) => {
                    unsent.insert(rel);
                    p.report
                        .skipped
                        .push(format!("{rel} (changed while being read; next time)"));
                }
                Err(Error::Io(e)) => {
                    unsent.insert(rel);
                    p.report.skipped.push(format!("{rel} ({e})"));
                }
                Err(e) => {
                    if matches!(e, Error::Stopped) {
                        let _ = p.publish(&mut |_| true);
                    }
                    return Err(e);
                }
            }
            if p.published.elapsed() >= PUBLISH_EVERY {
                p.publish(progress)?;
            }
        }
        if !delete_there.is_empty() {
            let mut del_rows: Vec<FileRow> = Vec::with_capacity(delete_there.len());
            // Not if a newer version arrived since the folder was looked at: the next sync settles
            // those.
            let mut settled = Vec::with_capacity(delete_there.len());
            for path in delete_there {
                let old = p.local.index_row(root, &path)?;
                if old.as_ref().map(|r| r.updated) == index.get(&path).map(|r| r.updated) {
                    settled.push((path, old));
                }
            }
            let delete_there: Vec<String> = settled.iter().map(|(p, _)| p.clone()).collect();
            for (_, old) in settled {
                if let Some(old) = old {
                    // Its entry keeps pointing at the contents, so it can be restored.
                    del_rows.push(FileRow {
                        deleted: Some(now),
                        updated: now.max(old.updated + 1),
                        prev: old.updated,
                        device: device.clone(),
                        ..old
                    });
                }
            }
            p.local.put_index_rows(&del_rows)?;
            p.local.forget_baselines(root, &delete_there)?;
            p.report.sent_deleted = del_rows.len() as u64;
            for path in &delete_there {
                if p.report.changes.len() < 5_000 {
                    p.report.changes.push(Change {
                        kind: ChangeKind::Deleted,
                        path: path.clone(),
                    });
                }
            }
        }
        p.publish(progress)?;
        let (mut local, mut report) = (p.local, p.report);
        // Files another device changed as well: theirs goes beside, once this one's is sent.
        receive.retain(|(_, get)| !matches!(get, Get::Beside));
        let theirs = local.collisions(root)?;
        let coming: HashMap<&str, usize> = if theirs.is_empty() {
            HashMap::new()
        } else {
            receive
                .iter()
                .enumerate()
                .map(|(i, (r, _))| (r.path.as_str(), i))
                .collect()
        };
        let mut beside = Vec::new();
        for r in theirs {
            if unsent.contains(&r.path) {
                continue;
            }
            if coming
                .get(r.path.as_str())
                .is_some_and(|i| receive[*i].0.hash == r.hash)
            {
                local.collision_done(&r)?; // It comes as the file itself after all.
            } else if folder.mode_for(&r.path).receives() {
                beside.push((r, Get::Beside));
            } else {
                self.hub.add_versions(&[VersionRow {
                    file: r.clone(),
                    replaced: now,
                }])?;
                local.collision_done(&r)?;
            }
        }
        receive.extend(beside);

        // Deleted elsewhere: move to trash BEFORE receiving so file<->directory swaps and
        // Windows case-only renames succeed on the first sync. Keep trashed paths in `have`
        // so renamed/moved files can still copy locally without re-downloading.
        let mut have: HashMap<&str, PathBuf> = HashMap::new();
        for (path, d) in &disk {
            if let Some(b) = bases
                .get(path)
                .filter(|b| b.size == d.size && b.mtime_ns == d.mtime)
            {
                have.insert(b.hash.as_str(), dir.join(path));
            }
        }
        let mut gone = Vec::new();
        for (path, was) in trash_here {
            let here = dir.join(&path);
            if OnDisk::of(&here) != Some(was) {
                continue;
            }
            match to_trash_path(&dir, &path, now) {
                Ok(trashed) => {
                    if let Some(b) = bases.get(&path)
                        && have.get(b.hash.as_str()).is_some_and(|p| p == &here)
                    {
                        have.insert(b.hash.as_str(), trashed);
                    }
                    report.trashed += 1;
                    if report.changes.len() < 5_000 {
                        report.changes.push(Change {
                            kind: ChangeKind::Trashed,
                            path: path.clone(),
                        });
                    }
                    remove_empty_parents(&dir, &here);
                    gone.push(path);
                }
                Err(e) => report
                    .failed
                    .push(format!("{path} (could not move it to the trash: {e})")),
            }
        }
        local.forget_baselines(root, &gone)?;

        // Receive, in storage order so whole packs are read once. Files already here with the
        // right contents (moved or copied elsewhere) are copied instead of fetched.
        let loc = |r: &FileRow| {
            r.manifest
                .as_ref()
                .or(r.chunks.first())
                .map(|c| (c.pack().to_string(), c.offset()))
                .unwrap_or_default()
        };
        receive.sort_by_key(|(r, _)| loc(r));
        let mut need: HashMap<String, u64> = HashMap::new();
        for (r, _) in receive
            .iter()
            .filter(|(r, _)| !have.contains_key(r.hash.as_str()))
        {
            for c in r.manifest.iter().chain(r.chunks.iter()) {
                *need.entry(c.pack().to_string()).or_default() += c.len() as u64;
            }
            if let Some(m) = &r.manifest {
                // Its chunks are only known once the manifest is read; count the file's size.
                *need.entry(m.pack().to_string()).or_default() += r.size;
            }
        }
        // Publishing may have heard of files in packs that were not there when this began.
        let packs = self.hub.packs()?;
        let mut fetch = Fetcher::new(&td, &packs, need);
        let mut done: Vec<(String, Baseline)> = Vec::new();
        let of = receive.len() as u64;
        // Noted before they are put in place: see `settle_placed`.
        let plan: Vec<(String, String)> = receive
            .iter()
            .filter(|(_, get)| !matches!(get, Get::Beside))
            .map(|(r, _)| (r.path.clone(), r.hash.clone()))
            .collect();
        let mut planned = plan.chunks(ROW_BATCH);
        let mut left = 0usize;
        for (i, (row, get)) in receive.into_iter().enumerate() {
            if !progress(&Event::Receiving {
                no: i as u64 + 1,
                of,
            }) {
                local.set_baselines(root, &done)?;
                return Err(Error::Stopped);
            }
            if !matches!(get, Get::Beside) {
                if left == 0 {
                    local.set_baselines(root, &done)?;
                    done.clear();
                    let next = planned.next().unwrap_or_default();
                    local.start_placing(root, next)?;
                    left = next.len();
                }
                left = left.saturating_sub(1);
            }
            let Some(dest) = safe_join(&dir, &row.path) else {
                report.skipped.push(format!("{} (unsafe path)", row.path));
                continue;
            };
            // The file here changed, or appeared, while this sync ran: the next one compares again.
            let in_the_way = || match &get {
                Get::Beside => false,
                Get::Into(None) => long_path(&dest).symlink_metadata().is_ok(),
                Get::Into(Some(was)) => OnDisk::of(&dest).is_none_or(|now| now != *was),
            };
            let later = format!("{} (changed here meanwhile; next time)", row.path);
            if in_the_way() {
                report.skipped.push(later);
                continue;
            }
            let parent = dest.parent().unwrap_or(&dir);
            if let Err(e) = std::fs::create_dir_all(long_path(parent)) {
                report.failed.push(format!("{} ({e})", row.path));
                continue;
            }
            let tmp = parent.join(format!("{TMP_PREFIX}{}", crate::random_id()));
            let copied = match have.get(row.hash.as_str()) {
                Some(src) => copy_to(src, &row, &tmp).is_ok(),
                None => false,
            };
            let got = if copied {
                Ok(())
            } else {
                fetch_to(&keys, &mut fetch, &row, &tmp)
            };
            if let Err(e) = got {
                let _ = std::fs::remove_file(long_path(&tmp));
                if !blames_pack(&e) && !matches!(e, Error::Io(_)) {
                    local.set_baselines(root, &done)?;
                    return Err(e);
                }
                // Its device sends the files in a lost pack again. The others can still arrive.
                let lost = match self.lost_pack(&mut fetch, &e) {
                    Ok(lost) => lost,
                    Err(e) => {
                        local.set_baselines(root, &done)?;
                        return Err(e);
                    }
                };
                if lost && matches!(get, Get::Beside) {
                    // But nobody sends an older version again: say so once, not for ever.
                    local.collision_done(&row)?;
                    report.failed.push(format!(
                        "{} (the other device's version is no longer stored; look for it on that device)",
                        row.path
                    ));
                } else {
                    report.failed.push(format!("{} ({e})", row.path));
                }
                continue;
            }
            // Put it in place, unless the file here changed while it was being fetched.
            if in_the_way() {
                let _ = std::fs::remove_file(long_path(&tmp));
                report.skipped.push(later);
                continue;
            }
            let beside = matches!(get, Get::Beside);
            if matches!(get, Get::Into(Some(_)))
                && let Err(e) = to_trash(&dir, &row.path, now)
            {
                let _ = std::fs::remove_file(long_path(&tmp));
                report.failed.push(format!(
                    "{} (could not move the old one to the trash: {e})",
                    row.path
                ));
                continue;
            }
            let target = if beside {
                let mut at = row.updated;
                let mut to = conflict_name(&dest, &row.device, at);
                let mut written = false;
                while long_path(&to).symlink_metadata().is_ok() {
                    if hash_file(&to).is_ok_and(|h| h == row.hash) {
                        written = true; // By a sync that was cut short right after.
                        break;
                    }
                    at += 1;
                    to = conflict_name(&dest, &row.device, at);
                }
                if written {
                    let _ = std::fs::remove_file(long_path(&tmp));
                    local.collision_done(&row)?;
                    continue;
                }
                to
            } else {
                dest
            };
            if let Err(e) = std::fs::rename(long_path(&tmp), long_path(&target)) {
                let _ = std::fs::remove_file(long_path(&tmp));
                report.failed.push(format!("{} ({e})", row.path));
                continue;
            }
            if beside {
                local.collision_done(&row)?;
            }
            if copied {
                report.copied_here += 1;
            }
            if beside {
                let copy = target
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if !progress(&Event::Conflict {
                    path: &row.path,
                    copy: &copy,
                }) {
                    local.set_baselines(root, &done)?;
                    return Err(Error::Stopped);
                }
                report.conflicts.push(format!("{} -> {copy}", row.path));
                if report.changes.len() < 5_000 {
                    report.changes.push(Change {
                        kind: ChangeKind::Conflict,
                        path: row.path.clone(),
                    });
                }
            } else {
                report.received += 1;
                if report.changes.len() < 5_000 {
                    report.changes.push(Change {
                        kind: ChangeKind::Received,
                        path: row.path.clone(),
                    });
                }
                // The time the disk kept, not the one asked for: Windows keeps 100 ns steps,
                // so a file from Linux would otherwise look touched and be read again.
                let mtime_ns =
                    std::fs::metadata(long_path(&target)).map_or(row.mtime_ns, |m| mtime_ns(&m));
                done.push((
                    row.path.clone(),
                    Baseline {
                        size: row.size,
                        mtime_ns,
                        hash: row.hash.clone(),
                    },
                ));
                if !progress(&Event::Pulled { path: &row.path }) {
                    local.set_baselines(root, &done)?;
                    return Err(Error::Stopped);
                }
            }
        }
        local.set_baselines(root, &done)?;
        local.start_placing(root, &[])?;
        report.bytes_fetched = fetch.fetched;
        local.log(root, &report.changes, &report.failed)?;
        local.set(&format!("synced:{root}"), &now_secs().to_string())?;
        if let Some(news) = news {
            local.set(&format!("seen:{root}"), &news)?;
        }
        Ok(report)
    }

    /// Check that every pack is stored intact and the index points only at stored packs.
    pub fn verify(&self, opts: VerifyOptions, progress: Progress) -> Result<VerifyReport> {
        let keys = self.keys()?;
        self.hub.sync()?;
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, None)?;
        let td = self.storage()?;
        let packs = self.hub.packs()?;
        let mut report = VerifyReport::default();

        local.for_each_index_row(None, |r| {
            if r.deleted.is_some() {
                return Ok(());
            }
            if let Some(c) = r
                .manifest
                .iter()
                .chain(r.chunks.iter())
                .find(|c| !packs.contains_key(c.pack()))
            {
                report.files_bad.push(format!(
                    "{}/{} (pack {} is not in the index)",
                    r.root,
                    r.path,
                    c.pack()
                ));
            }
            Ok(())
        })?;

        if opts.deep {
            let mut need: HashMap<String, u64> = HashMap::new();
            for p in packs.keys() {
                need.insert(p.clone(), u64::MAX / 8);
            }
            let mut fetch = Fetcher::new(&td, &packs, need);
            let mut files: Vec<FileRow> = Vec::new();
            local.for_each_index_row(None, |r| {
                if r.deleted.is_none() {
                    files.push(r);
                }
                Ok(())
            })?;
            files.sort_by_key(|r| {
                r.manifest
                    .as_ref()
                    .or(r.chunks.first())
                    .map(|c| (c.pack().to_string(), c.offset()))
            });
            for r in &files {
                report.files_checked += 1;
                if let Err(e) = rebuild_hash(&keys, &mut fetch, r).and_then(|h| {
                    if h == r.hash {
                        Ok(())
                    } else {
                        Err(Error::Integrity("contents do not match the hash".into()))
                    }
                }) {
                    report
                        .files_bad
                        .push(format!("{}/{} ({e})", r.root, r.path));
                }
            }
        }

        let mut ids: Vec<&String> = packs
            .iter()
            .filter(|(_, p)| !p.remote.is_empty())
            .map(|(id, _)| id)
            .collect();
        ids.sort();
        if let Some(n) = opts.sample {
            shuffle(&mut ids);
            ids.truncate(n);
        }
        for id in ids {
            let p = &packs[id];
            let ok = !is_lost(&td, &packs, id, p)?;
            report.packs_checked += 1;
            if !ok {
                report.packs_bad.push(id.clone());
                if p.bad.is_none() {
                    let row = PackRow {
                        bad: Some(now_secs()),
                        ..p.clone()
                    };
                    self.hub.put_pack(id, &row)?;
                }
            }
            if !progress(&Event::PackChecked { pack: id, ok }) {
                return Err(Error::Stopped);
            }
        }
        if !report.packs_bad.is_empty() {
            self.hub.sync()?;
        }
        Ok(report)
    }

    /// Paths in `folder` whose live file uses a damaged pack and whose copy here is the one in
    /// the index (unchanged since the last sync), so sending it again repairs the file. And
    /// whether all files were looked at: not when the storage server could not be read.
    #[allow(clippy::too_many_arguments)]
    fn to_repair(
        &self,
        keys: &Keys,
        td: &Teldrive,
        packs: &HashMap<String, PackRow>,
        folder: &FolderRow,
        local: &mut Local,
        disk: &HashMap<String, OnDisk>,
        bases: &HashMap<String, Baseline>,
        send: &[String],
    ) -> Result<(HashSet<String>, bool)> {
        let bad: HashSet<&str> = packs
            .iter()
            .filter(|(_, p)| p.bad.is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        if bad.is_empty() {
            return Ok((HashSet::new(), true));
        }
        let sending: HashSet<&String> = send.iter().collect();
        let mut fetch = Fetcher::new(td, packs, HashMap::new());
        let mut out = HashSet::new();
        let looked = local.for_each_index_row(Some(&folder.root), |r| {
            let path = &r.path;
            if r.deleted.is_some() || folder.mode_for(path) == Mode::Off || sending.contains(path) {
                return Ok(());
            }
            let (Some(d), Some(b)) = (disk.get(path), bases.get(path)) else {
                return Ok(());
            };
            if b.hash != r.hash || d.size != b.size || d.mtime != b.mtime_ns {
                return Ok(());
            }
            if self.uses_bad(keys, &mut fetch, local, &r, &bad)? {
                out.insert(path.clone());
            }
            Ok(())
        });
        local.keep_list_packs(&fetch.lists)?;
        Ok((out, looked.is_ok() && !fetch.unsure))
    }

    /// Whether a file uses a damaged pack.
    fn uses_bad(
        &self,
        keys: &Keys,
        fetch: &mut Fetcher,
        local: &Local,
        r: &FileRow,
        bad: &HashSet<&str>,
    ) -> Result<bool> {
        let Some(m) = &r.manifest else {
            return Ok(r.chunks.iter().any(|c| bad.contains(c.pack())));
        };
        if bad.contains(m.pack()) || !fetch.packs.contains_key(m.pack()) {
            return Ok(true);
        }
        match listed_packs(keys, fetch, local, r, m) {
            Ok(ps) => Ok(ps.iter().any(|p| bad.contains(p.as_str()))),
            Err(e) if self.lost_pack(fetch, &e)? => Ok(true),
            Err(e) if blames_pack(&e) => {
                fetch.unsure |= !e.is_damage();
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Live files that still use a pack found damaged, as `folder/path`. Empty, and cheap,
    /// while no pack is marked damaged.
    pub fn damaged_files(&self) -> Result<Vec<String>> {
        let packs = self.hub.packs()?;
        let bad: HashSet<&str> = packs
            .iter()
            .filter(|(_, p)| p.bad.is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        if bad.is_empty() {
            return Ok(Vec::new());
        }
        let keys = self.keys()?;
        let td = self.storage()?;
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, None)?;
        let mut fetch = Fetcher::new(&td, &packs, HashMap::new());
        let mut out = Vec::new();
        let mut unreachable = false;
        local.for_each_index_row(None, |r| {
            if r.deleted.is_some() {
                return Ok(());
            }
            // Show what is known when the storage server cannot be asked about the rest.
            if let Some(m) = &r.manifest
                && unreachable
                && local.list_packs(m.id())?.is_none()
                && !bad.contains(m.pack())
            {
                return Ok(());
            }
            match self.uses_bad(&keys, &mut fetch, &local, &r, &bad) {
                Ok(true) => out.push(format!("{}/{}", r.root, r.path)),
                Ok(false) => {}
                Err(_) => unreachable = true,
            }
            Ok(())
        })?;
        local.keep_list_packs(&fetch.lists)?;
        out.sort();
        Ok(out)
    }

    fn folder_id(&self, keys: &Keys, device: &str, root: &str) -> String {
        keys.row_id(&format!("folder\0{device}"), root)
    }

    /// Every device's folders, by row id.
    pub fn all_folders(&self) -> Result<HashMap<String, FolderRow>> {
        self.hub.folders()
    }

    /// This device's folders, by name.
    pub fn my_folders(&self) -> Result<Vec<FolderRow>> {
        let device = self.hub.device_id()?;
        let mut v: Vec<FolderRow> = self
            .hub
            .folders()?
            .into_values()
            .filter(|f| f.device == device)
            .collect();
        v.sort_by(|a, b| a.root.cmp(&b.root));
        Ok(v)
    }

    /// Add or change a folder (any device's). An empty `device` means this one.
    pub fn set_folder(&self, mut row: FolderRow) -> Result<()> {
        check_root(&row.root)?;
        if row.device.is_empty() {
            row.device = self.hub.device_id()?;
            let path = Path::new(&row.path);
            if !path.is_absolute() {
                return Err(Error::Message(format!("{} is not a full path", row.path)));
            }
        }
        for r in &row.rules {
            if r.path.split('/').any(|p| p == "..") {
                return Err(Error::Message(format!(
                    "'{}' cannot be a rule path",
                    r.path
                )));
            }
        }
        let keys = self.keys()?;
        self.hub
            .set_folder(&self.folder_id(&keys, &row.device, &row.root), &row)?;
        self.hub.sync()?;
        Ok(())
    }

    /// Stop syncing a folder on a device. Its files stay where they are, here and in Kosha.
    pub fn remove_folder(&self, device: &str, root: &str) -> Result<()> {
        let keys = self.keys()?;
        let device = if device.is_empty() {
            self.hub.device_id()?
        } else {
            device.to_string()
        };
        self.hub
            .remove(crate::hub::FOLDERS, &[self.folder_id(&keys, &device, root)])?;
        self.hub.sync()?;
        Ok(())
    }

    /// The versions of one file, newest first: the current one (if any), then earlier ones.
    pub fn history(&self, root: &str, path: &str) -> Result<Vec<FileRow>> {
        self.hub.sync()?;
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, Some(root))?;
        let mut out: Vec<FileRow> = local.index_row(root, path)?.into_iter().collect();
        let mut old: Vec<VersionRow> = self
            .hub
            .versions()?
            .into_values()
            .filter(|v| v.file.root == root && v.file.path == path)
            .collect();
        old.sort_by_key(|v| std::cmp::Reverse(v.replaced));
        out.extend(old.into_iter().map(|v| v.file));
        // Before each deletion came the file itself, as last edited.
        let mut all = Vec::with_capacity(out.len() + 1);
        for r in out {
            if r.deleted.is_some() && r.has_contents() {
                let edited = (r.mtime_ns.max(0) / 1_000_000_000) as u64;
                all.push(r.clone());
                all.push(FileRow {
                    deleted: None,
                    updated: edited,
                    ..r
                });
            } else {
                all.push(r);
            }
        }
        all.dedup_by(|a, b| a.hash == b.hash && a.deleted.is_some() == b.deleted.is_some());
        Ok(all)
    }

    /// Write one version of a file (from [`Kosha::history`]) to `to`, which must not exist.
    pub fn restore(&self, row: &FileRow, to: &Path) -> Result<()> {
        if to.symlink_metadata().is_ok() {
            return Err(Error::Message(format!("{} already exists", to.display())));
        }
        self.write_rows(&[(row, to.to_path_buf())])
    }

    /// What is in `dir` (`/`-separated, "" for the top) of folder `root`, read from the indexed
    /// local cache (materializing any new snapshot heads first): sub-folders first, then files.
    pub fn list(&self, root: &str, dir: &str) -> Result<Vec<Entry>> {
        let dir = dir.trim_matches('/');
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, Some(root))?;
        let (file_rows, sub_dirs) = local.index_list_dir(root, dir)?;
        let mut dirs: std::collections::BTreeMap<String, Entry> = Default::default();
        for (name, (files, size)) in sub_dirs {
            dirs.insert(
                name.clone(),
                Entry {
                    name,
                    dir: true,
                    size,
                    files,
                    changed: 0,
                    device: String::new(),
                },
            );
        }
        let mut files: Vec<Entry> = file_rows
            .into_iter()
            .map(|r| {
                let name = match r.path.rfind('/') {
                    Some(i) => r.path[i + 1..].to_string(),
                    None => r.path.clone(),
                };
                Entry {
                    name,
                    dir: false,
                    size: r.size,
                    files: 1,
                    changed: (r.mtime_ns.max(0) / 1_000_000_000) as u64,
                    device: r.device,
                }
            })
            .collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(dirs.into_values().chain(files).collect())
    }

    /// Save a copy of one file of folder `root`, or of everything under a sub-folder of it
    /// (`path` "" is the whole folder), from storage. A file goes to `to`; a sub-folder fills
    /// the folder `to`, keeping its layout. A copy already there with the same content is left
    /// alone, and a different file in the way is never replaced: the copy goes beside it under
    /// a free name.
    pub fn fetch(&self, root: &str, path: &str, to: &Path) -> Result<FetchReport> {
        let path = path.trim_matches('/');
        let under = format!("{path}/");
        let mut report = FetchReport::default();
        let mut todo = Vec::new();
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, Some(root))?;
        let rows = local.index_rows_under(root, path)?;
        if rows.is_empty() {
            return Err(Error::Message(format!("{root}/{path} is not in the index")));
        }
        for r in &rows {
            let target = if r.path == path {
                to.to_path_buf()
            } else {
                let rel = if path.is_empty() {
                    &r.path[..]
                } else {
                    &r.path[under.len()..]
                };
                safe_join(to, rel)
                    .ok_or_else(|| Error::Message(format!("{} is not a safe path", r.path)))?
            };
            let target = match target.symlink_metadata() {
                Err(_) => target,
                Ok(m) if m.is_file() && hash_file(&target).is_ok_and(|h| h == r.hash) => {
                    report.already += 1;
                    continue;
                }
                Ok(_) => free_name(&target),
            };
            todo.push((r, target));
        }
        self.write_rows(&todo)?;
        report.written = todo.len();
        Ok(report)
    }

    /// Write each row's contents to its path (which must not exist), sharing one pack cache.
    fn write_rows(&self, rows: &[(&FileRow, PathBuf)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let keys = self.keys()?;
        let td = self.storage()?;
        let packs = self.hub.packs()?;
        let mut ordered: Vec<&(&FileRow, PathBuf)> = rows.iter().collect();
        ordered.sort_by_key(|(r, _)| {
            r.manifest
                .as_ref()
                .or(r.chunks.first())
                .map(|c| (c.pack().to_string(), c.offset()))
                .unwrap_or_default()
        });
        let mut need: HashMap<String, u64> = HashMap::new();
        for (r, _) in &ordered {
            for c in r.manifest.iter().chain(r.chunks.iter()) {
                *need.entry(c.pack().to_string()).or_default() += c.len() as u64;
            }
            if let Some(m) = &r.manifest {
                *need.entry(m.pack().to_string()).or_default() += r.size;
            }
        }
        let mut fetch = Fetcher::new(&td, &packs, need);
        for (row, to) in ordered {
            let parent = to
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            std::fs::create_dir_all(long_path(parent))?;
            let tmp = parent.join(format!("{TMP_PREFIX}{}", crate::random_id()));
            let r = fetch_to(&keys, &mut fetch, row, &tmp)
                .and_then(|()| Ok(std::fs::rename(long_path(&tmp), long_path(to))?));
            if r.is_err() {
                let _ = std::fs::remove_file(long_path(&tmp));
                return r;
            }
        }
        Ok(())
    }

    /// Forget versions and deletions older than the retention window, then remove packs that
    /// nothing needs any more and that are older than the window too (so a pack whose file
    /// rows have not arrived from another device yet is never taken).
    pub fn clean(&self) -> Result<CleanReport> {
        self.clean_at(now_secs())
    }

    /// [`Kosha::clean`] as if the time were `now`, so tests can step past the windows.
    #[doc(hidden)]
    pub fn clean_at(&self, now: u64) -> Result<CleanReport> {
        let _lock = self.lock()?;
        let keys = self.keys()?;
        self.hub.sync()?;
        let td = self.storage()?;
        let mut report = CleanReport::default();
        let expired = |t: u64| now >= t.saturating_add(RETENTION);

        let versions = self.hub.versions()?;
        let legacy_files = self.hub.files()?;
        let mut local = Local::open(&self.home)?;
        self.materialize_index(&mut local, None)?;
        let old_versions: Vec<String> = versions
            .iter()
            .filter(|(_, v)| expired(v.replaced))
            .map(|(id, _)| id.clone())
            .collect();
        let old_legacy_deleted: Vec<String> = legacy_files
            .iter()
            .filter(|(_, r)| r.deleted.is_some_and(expired))
            .map(|(id, _)| id.clone())
            .collect();
        // Versions are stored many to a row, all replaced at the same time.
        let old_rows: Vec<String> = old_versions
            .iter()
            .filter_map(|id| id.split_once('/').map(|(row, _)| row.to_string()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for batch in old_rows.chunks(ROW_BATCH) {
            self.hub.remove(crate::hub::VERSIONS, batch)?;
        }
        for batch in old_legacy_deleted.chunks(ROW_BATCH) {
            self.hub.remove(crate::hub::FILES, batch)?;
        }
        let local_dropped = local.strip_deleted(now.saturating_sub(RETENTION))?;
        report.versions_dropped = old_versions.len() as u64;
        report.deletions_dropped = local_dropped.max(old_legacy_deleted.len() as u64);

        let old_versions: HashSet<String> = old_versions.into_iter().collect();
        let packs = self.hub.packs()?;
        let mut fetch = Fetcher::new(&td, &packs, HashMap::new());
        // (A chunk list in a lost pack cannot protect anything any more. But nothing is removed
        // while one is only refused, not known to be gone or damaged: it may come back. Nor while
        // a device's list was never read here: nobody knows what it needs.)
        let mut sure = true;
        let mut used: HashSet<String> = HashSet::new();
        // Protect packs referenced by active snapshot heads (base + deltas).
        for h in self.hub.heads()?.values() {
            for s in h.base.iter().chain(h.deltas.iter()) {
                sure &= local.get(&format!("unread:{}", s.hash))?.is_none();
                for c in s.chunks.iter().chain(s.manifest.iter()) {
                    used.insert(c.pack().to_string());
                }
                if s.manifest.is_some() {
                    match snap_chunks(&keys, &mut fetch, s) {
                        Ok(cs) => used.extend(cs.iter().map(|c| c.pack().to_string())),
                        Err(e) if self.lost_pack(&mut fetch, &e)? => sure &= e.is_damage(),
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        // Protect packs referenced by live/retained index files.
        let looked = local.for_each_index_row(None, |r| {
            for c in r.chunks.iter().chain(r.manifest.iter()) {
                used.insert(c.pack().to_string());
            }
            if let Some(m) = &r.manifest {
                match listed_packs(&keys, &mut fetch, &local, &r, m) {
                    Ok(ps) => used.extend(ps),
                    Err(e) if self.lost_pack(&mut fetch, &e)? => sure &= e.is_damage(),
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        });
        // Also when it was cut short, so that the next clean-up gets further.
        local.keep_list_packs(&std::mem::take(&mut fetch.lists))?;
        looked?;
        // Protect packs referenced by retained versions, and by those still to be written beside
        // a file here.
        let pending = local.all_collisions()?;
        for r in versions
            .iter()
            .filter(|(id, _)| !old_versions.contains(*id))
            .map(|(_, v)| &v.file)
            .chain(&pending)
        {
            for c in r.chunks.iter().chain(r.manifest.iter()) {
                used.insert(c.pack().to_string());
            }
            if let Some(m) = &r.manifest {
                match listed_packs(&keys, &mut fetch, &local, r, m) {
                    Ok(ps) => used.extend(ps),
                    Err(e) if self.lost_pack(&mut fetch, &e)? => sure &= e.is_damage(),
                    Err(e) => return Err(e),
                }
            }
        }
        local.keep_list_packs(&fetch.lists)?;
        // Two steps, so a device that reused a pack's chunks just as this ran never loses them:
        // first mark the pack (devices stop reusing it once they see the mark), and only on a
        // clean-up at least DROP_GRACE later remove it, if it is still unused.
        let mut gone = Vec::new();
        // As they are now: some may just have been found damaged.
        for (id, p) in &self.hub.packs()? {
            match (used.contains(id), p.dropped) {
                (true, Some(_)) => {
                    let row = PackRow {
                        dropped: None,
                        ..p.clone()
                    };
                    self.hub.put_pack(id, &row)?;
                    report.packs_kept += 1;
                }
                (false, Some(t)) if sure && now >= t.saturating_add(DROP_GRACE) => {
                    if !p.remote.is_empty() {
                        td.trash(&p.remote)?;
                    }
                    gone.push(id.clone());
                    report.packs_dropped += 1;
                    report.bytes_freed += p.size;
                }
                (false, None) if expired(p.created) || p.bad.is_some() => {
                    let row = PackRow {
                        dropped: Some(now),
                        ..p.clone()
                    };
                    self.hub.put_pack(id, &row)?;
                    report.packs_marked += 1;
                }
                _ => {}
            }
        }
        self.hub.remove_packs(&gone)?;
        self.hub.sync()?;
        Ok(report)
    }

    /// Each folder in the index: its name, live files and their total size.
    /// Reads directly from the indexed local SQLite cache in O(folders) time.
    pub fn folders(&self) -> Result<Vec<(String, u64, u64)>> {
        let local = Local::open(&self.home)?;
        let by = local.index_live_counts()?;
        let mut out: Vec<_> = by.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
        out.sort();
        Ok(out)
    }
}

fn pack_ids<'a>(refs: impl Iterator<Item = &'a ChunkRef>) -> HashSet<String> {
    refs.map(|c| c.pack().to_string()).collect()
}

fn snap_chunks(keys: &Keys, fetch: &mut Fetcher, snap: &SnapRef) -> Result<Vec<ChunkRef>> {
    match &snap.manifest {
        Some(m) => {
            let sealed = fetch.get(m)?;
            let plain = keys.open(m.id(), &sealed)?;
            serde_json::from_slice(&plain)
                .map_err(|e| Error::Integrity(format!("snapshot manifest: {e}")))
        }
        None => Ok(snap.chunks.clone()),
    }
}

fn fetch_snap_bytes(keys: &Keys, fetch: &mut Fetcher, snap: &SnapRef) -> Result<Vec<u8>> {
    let chunks = snap_chunks(keys, fetch, snap)?;
    let mut out = Vec::with_capacity(snap.size as usize);
    let mut h = blake3::Hasher::new();
    for c in &chunks {
        let sealed = fetch.get(c)?;
        let plain = keys.open(c.id(), &sealed)?;
        h.update(&plain);
        out.extend_from_slice(&plain);
    }
    if h.finalize().to_hex().as_str() != snap.hash {
        return Err(Error::Integrity(
            "snapshot contents do not match hash".into(),
        ));
    }
    Ok(out)
}

fn shuffle<T>(v: &mut [T]) {
    for i in (1..v.len()).rev() {
        let mut b = [0u8; 8];
        let _ = getrandom::fill(&mut b);
        let j = (u64::from_le_bytes(b) % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The chunk list of a file row, reading its manifest if it has one.
fn chunk_list(keys: &Keys, fetch: &mut Fetcher, row: &FileRow) -> Result<Vec<ChunkRef>> {
    match &row.manifest {
        Some(m) => {
            let plain = fetch.open(keys, m)?;
            serde_json::from_slice(&plain)
                .map_err(|e| Error::Integrity(format!("manifest of {}: {e}", row.path)))
        }
        None => Ok(row.chunks.clone()),
    }
}

/// The packs that hold the contents of a file with chunk list `m`, read from the storage server
/// only the first time.
fn listed_packs(
    keys: &Keys,
    fetch: &mut Fetcher,
    local: &Local,
    r: &FileRow,
    m: &ChunkRef,
) -> Result<Vec<String>> {
    if let Some(ps) = fetch.lists.get(m.id()) {
        return Ok(ps.clone());
    }
    if let Some(ps) = local.list_packs(m.id())? {
        return Ok(ps);
    }
    let ps: Vec<String> = pack_ids(chunk_list(keys, fetch, r)?.iter())
        .into_iter()
        .collect();
    fetch.lists.insert(m.id().to_string(), ps.clone());
    Ok(ps)
}

fn rebuild_hash(keys: &Keys, fetch: &mut Fetcher, row: &FileRow) -> Result<String> {
    let mut h = blake3::Hasher::new();
    for c in chunk_list(keys, fetch, row)? {
        h.update(&fetch.open(keys, &c)?);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// A file as this sync saw it on disk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OnDisk {
    size: u64,
    mtime: i64,
    exec: bool,
}

impl OnDisk {
    /// Whether the file at `path` is as `base` says; with no baseline, whether there is none.
    pub(crate) fn matches(path: &Path, base: Option<&Baseline>) -> bool {
        match (OnDisk::of(path), base) {
            (Some(d), Some(b)) => d.size == b.size && d.mtime == b.mtime_ns,
            (d, b) => d.is_none() && b.is_none(),
        }
    }

    fn of(path: &Path) -> Option<OnDisk> {
        let m = std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.is_file())?;
        Some(OnDisk {
            size: m.len(),
            mtime: mtime_ns(&m),
            exec: is_exec(&m),
        })
    }
}

/// Where a received file goes.
enum Get {
    /// Into its place. If a file was there when the sync looked, it is the one given; it goes
    /// to the trash first.
    Into(Option<OnDisk>),
    /// Beside the file here, as a conflict copy.
    Beside,
}

/// The folder's own trash, inside it so moving there is always a rename.
pub const TRASH: &str = ".kosha-trash";

/// How long an unused pack stays marked before a clean-up removes it (seconds): long enough
/// for every running device to have seen the mark.
pub const DROP_GRACE: u64 = 2 * 24 * 3600;

/// Old versions and files deleted elsewhere are kept this long (seconds), here and in the index.
pub const RETENTION: u64 = 30 * 24 * 3600;

impl FolderRow {
    /// A folder used once, one way, by `kosha push` and `kosha pull`.
    fn one_way(root: &str, dir: &Path, mode: Mode) -> FolderRow {
        FolderRow {
            device: String::new(),
            root: root.to_string(),
            path: dir.to_string_lossy().into_owned(),
            mode,
            rules: Vec::new(),
            paused: false,
            ..Default::default()
        }
    }

    /// True when nothing under `rel` can sync, so the scan need not go in.
    fn all_off_under(&self, rel: &str) -> bool {
        self.mode_for(rel) == Mode::Off
            && !self.rules.iter().any(|r| {
                let p = r.path.trim_matches('/');
                r.mode != Mode::Off
                    && p.strip_prefix(rel)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
    }
}

/// This computer's disk refuses some names and ignores capitals: Windows, and a phone's shared
/// storage.
const LIMITED_NAMES: bool = cfg!(any(windows, target_os = "android"));

/// Paths from elsewhere that this computer cannot hold, with why. Files already on this disk
/// are fine by definition, and win a clash of capitals. (Renaming `Notes.txt` to `notes.txt`
/// here is not a clash: the old name is in the baselines, which the caller leaves out.)
fn refused_here<'a>(
    disk: impl Iterator<Item = &'a String> + Clone,
    others: impl Iterator<Item = &'a String>,
) -> HashMap<String, String> {
    if !LIMITED_NAMES {
        return HashMap::new();
    }
    refused(disk, others)
}

fn refused<'a>(
    disk: impl Iterator<Item = &'a String> + Clone,
    others: impl Iterator<Item = &'a String>,
) -> HashMap<String, String> {
    let mut others: Vec<&String> = others.collect();
    if others.is_empty() {
        return HashMap::new(); // The usual case, without a look at every name on the disk.
    }
    let here: HashSet<&String> = disk.clone().collect();
    others.retain(|p| !here.contains(p));
    let mut out: HashMap<String, String> = others
        .iter()
        .filter_map(|p| crate::skip::windows_refuses(p).map(|why| (p.to_string(), why.to_string())))
        .collect();
    let fine = others.iter().copied().filter(|p| !out.contains_key(*p));
    for (p, with) in crate::skip::case_clashes(disk, fine) {
        out.insert(
            p,
            format!(
                "it differs from {with} only in capitals, and this computer treats them as one name"
            ),
        );
    }
    out
}

/// Every regular file in the folder, leaving out the trash, Kosha's temporary files (removed:
/// they are left over from a sync that was cut short) and parts that are off. Also the paths that
/// could not be read (empty for the whole folder): files missing there are not deletions.
fn scan(
    dir: &Path,
    folder: &FolderRow,
    report: &mut SyncReport,
    progress: Progress,
) -> Result<(HashMap<String, OnDisk>, Vec<String>)> {
    let mut out = HashMap::new();
    let mut unreadable: Vec<String> = Vec::new();
    let walk = walkdir::WalkDir::new(dir)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.depth() == 1 && e.file_name() == TRASH {
                return false;
            }
            !(e.file_type().is_dir()
                && rel_path(dir, e.path()).is_some_and(|r| folder.all_off_under(&r)))
        });
    for entry in walk {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // What it is not known to be in may be anywhere: then no missing file counts.
                let at = e
                    .path()
                    .filter(|p| *p != dir)
                    .map_or(Some(String::new()), |p| rel_path(dir, p));
                // Under a name that is not valid UTF-8 nothing was ever synced.
                unreadable.extend(at);
                report.skipped.push(format!("{e}"));
                continue;
            }
        };
        if entry.depth() == 0 || entry.file_type().is_dir() {
            continue;
        }
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(TMP_PREFIX))
        {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        let Some(rel) = rel_path(dir, entry.path()) else {
            report.skipped.push(format!(
                "{} (name is not valid UTF-8)",
                entry.path().display()
            ));
            continue;
        };
        if folder.mode_for(&rel) == Mode::Off {
            continue;
        }
        if !entry.file_type().is_file() {
            if entry.file_type().is_symlink() {
                report
                    .skipped
                    .push(format!("{rel} (link; links are not synced yet)"));
            }
            continue;
        }
        if !progress(&Event::File { path: &rel }) {
            return Err(Error::Stopped);
        }
        match entry.metadata() {
            Ok(m) => {
                out.insert(
                    rel,
                    OnDisk {
                        size: m.len(),
                        mtime: mtime_ns(&m),
                        exec: is_exec(&m),
                    },
                );
            }
            Err(e) => {
                report.skipped.push(format!("{rel} ({e})"));
                unreadable.push(rel);
            }
        }
    }
    Ok((out, unreadable))
}

/// `YYYY-MM-DD HH.MM.SS` (UTC) for a time in seconds since 1970: the trash's folder names.
fn stamp(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}.{:02}.{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Move `dir/rel` into `dir/.kosha-trash/<time>/rel` and return the new path.
pub(crate) fn to_trash_path(dir: &Path, rel: &str, now: u64) -> std::io::Result<PathBuf> {
    let to = dir.join(TRASH).join(stamp(now)).join(rel);
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(long_path(p))?;
    }
    std::fs::rename(long_path(&dir.join(rel)), long_path(&to))?;
    Ok(to)
}

/// Move `dir/rel` into `dir/.kosha-trash/<time>/rel`.
pub(crate) fn to_trash(dir: &Path, rel: &str, now: u64) -> std::io::Result<()> {
    to_trash_path(dir, rel, now).map(|_| ())
}

/// Empty the trash of anything older than the retention window.
fn purge_trash(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir.join(TRASH)) else {
        return;
    };
    let cutoff = SystemTime::now() - Duration::from_secs(RETENTION);
    for e in entries.filter_map(|e| e.ok()) {
        let p = e.path();
        if std::fs::symlink_metadata(&p)
            .ok()
            .filter(|m| !m.file_type().is_symlink())
            .and_then(|m| m.modified().ok())
            .is_some_and(|t| t < cutoff)
        {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// Remove folders left empty by moving `file` away, up to (not including) `dir`.
pub(crate) fn remove_empty_parents(dir: &Path, file: &Path) {
    let mut p = file.parent();
    while let Some(d) = p {
        if d == dir || !d.starts_with(dir) || std::fs::remove_dir(d).is_err() {
            break;
        }
        p = d.parent();
    }
}

/// Fetch a file's chunks into `tmp`, check its hash, and give it the file's time and exec bit.
fn fetch_to(keys: &Keys, fetch: &mut Fetcher, row: &FileRow, tmp: &Path) -> Result<()> {
    let mut f = File::create(tmp)?;
    let mut h = blake3::Hasher::new();
    for c in chunk_list(keys, fetch, row)? {
        let plain = fetch.open(keys, &c)?;
        h.update(&plain);
        f.write_all(&plain)?;
    }
    if h.finalize().to_hex().as_str() != row.hash {
        return Err(Error::Integrity(format!(
            "{} does not match its hash",
            row.path
        )));
    }
    finish(&f, row)
}

/// Copy a file already here into `tmp`, checking it is still what `row` describes.
fn copy_to(src: &Path, row: &FileRow, tmp: &Path) -> Result<()> {
    let mut from = File::open(src)?;
    let mut f = File::create(tmp)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = from.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        f.write_all(&buf[..n])?;
    }
    if h.finalize().to_hex().as_str() != row.hash {
        let _ = std::fs::remove_file(tmp);
        return Err(Error::Integrity(format!(
            "{} changed while being copied",
            src.display()
        )));
    }
    finish(&f, row)
}

fn finish(f: &File, row: &FileRow) -> Result<()> {
    set_exec(f, row.exec)?;
    f.set_modified(to_time(row.mtime_ns))?;
    f.sync_all()?;
    Ok(())
}

struct Fetcher<'a> {
    td: &'a Teldrive,
    packs: &'a HashMap<String, PackRow>,
    need: HashMap<String, u64>,
    cache: VecDeque<(String, Arc<Vec<u8>>)>,
    fetched: u64,
    /// The pack last asked for.
    at: String,
    /// Packs that were looked at because a file in them did not arrive: whether each is lost.
    judged: HashMap<String, bool>,
    /// Chunk lists read, by id: the packs with the contents. To be kept in the local database.
    lists: HashMap<String, Vec<String>>,
    /// A chunk list could not be read, although its pack is fine.
    unsure: bool,
}

impl<'a> Fetcher<'a> {
    fn new(
        td: &'a Teldrive,
        packs: &'a HashMap<String, PackRow>,
        need: HashMap<String, u64>,
    ) -> Fetcher<'a> {
        Fetcher {
            td,
            packs,
            need,
            cache: VecDeque::new(),
            fetched: 0,
            at: String::new(),
            judged: HashMap::new(),
            lists: HashMap::new(),
            unsure: false,
        }
    }

    /// The plain bytes of a chunk; errors say where the chunk was meant to be.
    fn open(&mut self, keys: &Keys, c: &ChunkRef) -> Result<Vec<u8>> {
        let sealed = self.get(c)?;
        keys.open(c.id(), &sealed).map_err(|e| match e {
            Error::Integrity(m) => Error::Integrity(format!(
                "{m} (pack {}, offset {}, {} bytes)",
                c.pack(),
                c.offset(),
                c.len()
            )),
            e => e,
        })
    }

    fn get(&mut self, c: &ChunkRef) -> Result<Vec<u8>> {
        if self.at != c.pack() {
            self.at = c.pack().to_string();
        }
        // Asking again takes minutes when the server keeps refusing.
        if self.judged.get(c.pack()) == Some(&true) {
            return Err(Error::Integrity(format!(
                "pack {} is damaged on the storage server",
                c.pack()
            )));
        }
        let p = self
            .packs
            .get(c.pack())
            .ok_or_else(|| Error::Integrity(format!("pack {} is not in the index", c.pack())))?;
        let (start, end) = (c.offset(), c.offset() + c.len() as u64);
        if end > p.size {
            return Err(Error::Integrity(format!(
                "chunk {} lies outside pack {}",
                c.id(),
                c.pack()
            )));
        }
        if let Some((_, buf)) = self.cache.iter().find(|(id, _)| id == c.pack()) {
            return Ok(buf[start as usize..end as usize].to_vec());
        }
        let wanted = self.need.get(c.pack()).copied().unwrap_or(0);
        if wanted.saturating_mul(4) >= p.size {
            let buf = self.td.read_all(&p.remote, p.size)?;
            self.fetched += buf.len() as u64;
            if blake3::hash(&buf).to_hex().as_str() != p.hash {
                return Err(Error::Integrity(format!(
                    "pack {} does not match its hash",
                    c.pack()
                )));
            }
            let out = buf[start as usize..end as usize].to_vec();
            if self.cache.len() >= PACK_CACHE {
                self.cache.pop_front();
            }
            self.cache.push_back((c.pack().to_string(), Arc::new(buf)));
            return Ok(out);
        }
        let out = self.td.read_range(&p.remote, start, c.len() as u64)?;
        self.fetched += out.len() as u64;
        Ok(out)
    }
}

/// One push in progress.
struct Pusher<'a> {
    kosha: &'a Kosha,
    td: &'a Teldrive,
    folder: &'a str,
    keys: &'a Keys,
    device: &'a str,
    root: &'a str,
    local: Local,
    pack: PackWriter,
    /// Chunks in the open pack.
    open: HashMap<String, ChunkRef>,
    /// File rows that need the open pack.
    waiting: Vec<(FileRow, Baseline)>,
    /// File rows whose chunks are all stored.
    ready: Vec<(FileRow, Baseline)>,
    /// Versions replaced in this sync, still to be recorded.
    versions: Vec<VersionRow>,
    /// When this device last published its list.
    published: Instant,
    report: SyncReport,
}

impl Pusher<'_> {
    /// Keep the version a new one just replaced, for the retention window.
    fn keep_version(&mut self, file: FileRow, replaced: u64) -> Result<()> {
        self.versions.push(VersionRow { file, replaced });
        if self.versions.len() >= VERSION_BATCH {
            self.save_versions()?;
        }
        Ok(())
    }

    fn save_versions(&mut self) -> Result<()> {
        if !self.versions.is_empty() {
            self.kosha.hub.add_versions(&self.versions)?;
            self.versions.clear();
            self.kosha.hub.sync()?;
        }
        Ok(())
    }

    fn add_snap(&mut self, zstd_bytes: &[u8], entries: u64, progress: Progress) -> Result<SnapRef> {
        let hash = blake3::hash(zstd_bytes).to_hex().to_string();
        let size = zstd_bytes.len() as u64;
        let mut refs = Vec::new();
        for piece in zstd_bytes.chunks(crate::snap::SNAP_CHUNK) {
            refs.push(self.chunk(piece, progress)?);
        }
        let (chunks, manifest) = if refs.len() > INLINE_CHUNKS {
            let list = serde_json::to_vec(&refs).map_err(|e| Error::Message(e.to_string()))?;
            (Vec::new(), Some(self.chunk(&list, progress)?))
        } else {
            (refs, None)
        };
        Ok(SnapRef {
            chunks,
            manifest,
            hash,
            size,
            entries,
        })
    }

    /// Tell the other devices what this one changed: send its changed rows (or now and then its
    /// full list) to the storage server, then point its head row in Brahma at them.
    ///
    /// Rows stay marked as unpublished in `local.db` until that is done, so whatever cuts this
    /// short, the next sync publishes them.
    fn publish(&mut self, progress: Progress) -> Result<()> {
        self.published = Instant::now();
        self.write_ready()?;
        self.save_versions()?;
        let hub = &self.kosha.hub;
        let root = self.root;
        // Hear first what changed elsewhere since this sync began, which may be hours ago.
        hub.sync()?;
        self.kosha.forget_unusable(&mut self.local)?;
        if !self.kosha.unapplied(&self.local, Some(root))?.is_empty() {
            self.flush(progress)?;
            self.kosha.materialize_index(&mut self.local, Some(root))?;
        }
        let head_id = self.kosha.head_id(self.keys, self.device, root);
        let head = hub.heads()?.remove(&head_id).unwrap_or_else(|| HeadRow {
            root: root.to_string(),
            device: self.device.to_string(),
            base: None,
            deltas: Vec::new(),
            updated: 0,
        });
        let damaged = self.kosha.head_damaged(self.td, self.keys, &head)?;
        if damaged {
            self.kosha.forget_unusable(&mut self.local)?;
        }
        if self.waiting.is_empty() && self.local.unpublished(root)? == 0 && !damaged {
            return self.flush(progress);
        }
        // A change that was waiting to be published before this sync, and is changed again by it,
        // gets its final version number only when it is recorded. So does one that meets another
        // device's newer version, heard of since (the window looks at the lists as well).
        for (r, _) in &self.waiting {
            let newer = |now: FileRow| now.updated > r.prev;
            if self.local.is_unpublished(root, &r.path)?
                || self.local.index_row(root, &r.path)?.is_some_and(newer)
            {
                self.flush(progress)?;
                break;
            }
        }
        let base_key = format!("base:{root}");
        let base_known = head.base.is_some()
            && head.base.as_ref().map(|b| b.hash.clone()) == self.local.get(&base_key)?;
        let since_base = self.local.changed_since_base(root)? + self.waiting.len() as u64;
        let entries = head.base.as_ref().map_or(0, |b| b.entries);
        let full =
            damaged || !base_known || since_base >= crate::snap::COMPACT_ENTRIES.max(entries / 4);
        self.send_list(head, full, progress)
    }

    /// Put this device's full list, or what changed since its last one, on the storage server and
    /// point `head` at it.
    fn send_list(&mut self, mut head: HeadRow, full: bool, progress: Progress) -> Result<()> {
        let hub = &self.kosha.hub;
        let root = self.root;
        let head_id = self.kosha.head_id(self.keys, self.device, root);
        let snap = if full {
            self.flush(progress)?;
            self.local.start_publish(root)?;
            let (bytes, count) = crate::snap::encode_base(&self.local, root)?;
            let s = self.add_snap(&bytes, count, progress)?;
            head.base = Some(s.clone());
            head.deltas.clear();
            s
        } else {
            let merge = head.deltas.len() >= crate::snap::MERGE_DELTAS;
            self.local.start_publish(root)?;
            let mut rows = self.local.changed_rows(root, merge)?;
            // These need the open pack, and so does this list: they go up together.
            rows.extend(self.waiting.iter().map(|(r, _)| r.clone()));
            let bytes = crate::snap::encode_delta(&rows)?;
            let s = self.add_snap(&bytes, rows.len() as u64, progress)?;
            if merge {
                head.deltas.clear();
            }
            head.deltas.push(s.clone());
            s
        };
        head.updated = now_secs();
        // Everything the list needs is stored before the head points at it.
        self.flush(progress)?;
        self.local.mark_snap_applied(&snap.hash, head.updated)?;
        self.local.start_telling(root, full, &snap.hash)?;
        hub.put_head(None, &head_id, &head)?;
        // Only once the server has it are the others told.
        hub.sync()?;
        self.local.told(root, full, &snap.hash)?;
        if full {
            // This list holds all that this device's lists did under its earlier names.
            let mut old = Vec::new();
            let heads = hub.heads()?;
            for device in self.local.old_devices()? {
                let id = self.kosha.head_id(self.keys, &device, root);
                if device != self.device && heads.contains_key(&id) {
                    old.push(id);
                }
            }
            if !old.is_empty() {
                hub.remove(crate::hub::HEADS, &old)?;
                hub.sync()?;
            }
        }
        Ok(())
    }

    /// Where the chunk with these plain bytes is, sealing it into the open pack if it is new.
    fn chunk(&mut self, plain: &[u8], progress: Progress) -> Result<ChunkRef> {
        let id = self.keys.chunk_id(plain);
        if let Some(r) = self.open.get(&id) {
            return Ok(r.clone());
        }
        if let Some(r) = self.local.chunk(&id)? {
            return Ok(r);
        }
        let sealed = self.keys.seal(&id, plain)?;
        let r = self.pack.add(&id, &sealed);
        self.open.insert(id, r.clone());
        if self.pack.is_full() {
            self.flush(progress)?;
        }
        Ok(r)
    }

    /// Chunk one file. `Ok(false)`: it changed while being read, so it is left for next time.
    fn add_file(
        &mut self,
        path: &Path,
        rel: &str,
        d: OnDisk,
        exec: bool,
        prev: u64,
        progress: Progress,
    ) -> Result<bool> {
        let (size, mtime) = (d.size, d.mtime);
        let mut f = File::open(path)?;
        let mut h = blake3::Hasher::new();
        let mut refs = Vec::new();
        let mut read = 0u64;
        if size < MIN_CHUNK as u64 {
            let mut buf = Vec::with_capacity(size as usize);
            f.read_to_end(&mut buf)?;
            if !buf.is_empty() {
                h.update(&buf);
                read = buf.len() as u64;
                refs.push(self.chunk(&buf, progress)?);
            }
        } else {
            for c in fastcdc::v2020::StreamCDC::new(f, MIN_CHUNK, AVG_CHUNK, MAX_CHUNK) {
                let c = c.map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
                h.update(&c.data);
                read += c.data.len() as u64;
                refs.push(self.chunk(&c.data, progress)?);
            }
        }
        self.report.bytes_read += read;
        let after = std::fs::metadata(path)?;
        if read != size || after.len() != size || mtime_ns(&after) != mtime {
            return Ok(false);
        }
        let hash = h.finalize().to_hex().to_string();
        let (chunks, manifest) = if refs.len() > INLINE_CHUNKS {
            let list = serde_json::to_vec(&refs).map_err(|e| Error::Message(e.to_string()))?;
            let m = self.chunk(&list, progress)?;
            let packs: Vec<String> = pack_ids(refs.iter()).into_iter().collect();
            self.local
                .keep_list_packs(&HashMap::from([(m.id().to_string(), packs)]))?;
            (Vec::new(), Some(m))
        } else {
            (refs, None)
        };
        let row = FileRow {
            root: self.root.to_string(),
            path: rel.to_string(),
            size,
            mtime_ns: mtime,
            exec,
            hash: hash.clone(),
            chunks,
            manifest,
            device: self.device.to_string(),
            updated: now_secs().max(prev + 1),
            prev,
            deleted: None,
        };
        let base = Baseline {
            size,
            mtime_ns: mtime,
            hash,
        };
        let needs_open = row
            .manifest
            .iter()
            .chain(row.chunks.iter())
            .any(|c| c.pack() == self.pack.id);
        if needs_open {
            self.waiting.push((row, base));
        } else {
            self.ready.push((row, base));
            if self.ready.len() >= ROW_BATCH {
                self.write_ready()?;
            }
        }
        Ok(true)
    }

    fn write_ready(&mut self) -> Result<()> {
        if self.ready.is_empty() {
            return Ok(());
        }
        let rows: Vec<FileRow> = self.ready.iter().map(|(r, _)| r.clone()).collect();
        self.local.put_index_rows(&rows)?;
        let bases: Vec<(String, Baseline)> =
            self.ready.drain(..).map(|(r, b)| (r.path, b)).collect();
        self.local.set_baselines(self.root, &bases)?;
        Ok(())
    }

    /// Spool the open pack, send it, then record it and the files waiting for it.
    fn flush(&mut self, progress: Progress) -> Result<()> {
        if self.pack.is_empty() {
            return Ok(());
        }
        // Taken out first: if this fails, nothing may be told about files whose contents are not
        // stored. The next sync finds them changed, as before.
        let pack = std::mem::take(&mut self.pack);
        let waiting = std::mem::take(&mut self.waiting);
        self.open.clear();
        // An error of the disk here is not about the file being read just now, so it must not be
        // taken for one and skipped.
        self.flush_pack(pack, waiting, progress)
            .map_err(|e| match e {
                Error::Io(e) => Error::Message(format!("could not store a pack: {e}")),
                e => e,
            })
    }

    fn flush_pack(
        &mut self,
        pack: PackWriter,
        waiting: Vec<(FileRow, Baseline)>,
        progress: Progress,
    ) -> Result<()> {
        let dir = self.kosha.spool();
        std::fs::create_dir_all(&dir)?;
        let meta = SpoolMeta {
            hash: pack.hash(),
            size: pack.buf.len() as u64,
            refs: pack.refs.clone(),
            session: None,
        };
        write_atomic(&dir.join(format!("{}.kp", pack.id)), &pack.buf)?;
        write_atomic(
            &dir.join(format!("{}.json", pack.id)),
            &serde_json::to_vec(&meta).map_err(|e| Error::Message(e.to_string()))?,
        )?;
        let (remote, meta) = self
            .kosha
            .send_spooled(self.td, self.folder, &pack.id, progress)?;
        let row = PackRow {
            remote,
            size: meta.size,
            hash: meta.hash,
            device: self.device.to_string(),
            created: now_secs(),
            dropped: None,
            bad: None,
        };
        self.kosha.hub.put_pack(&pack.id, &row)?;
        let rows: Vec<FileRow> = waiting.iter().map(|(r, _)| r.clone()).collect();
        self.local.put_index_rows(&rows)?;
        self.local.add_chunks(&pack.refs)?;
        let bases: Vec<(String, Baseline)> =
            waiting.into_iter().map(|(r, b)| (r.path, b)).collect();
        self.local.set_baselines(self.root, &bases)?;
        self.kosha.drop_spooled(&pack.id);
        self.report.packs += 1;
        self.report.bytes_sent += row.size;
        if !progress(&Event::PackSent {
            pack: &pack.id,
            bytes: row.size,
        }) {
            return Err(Error::Stopped);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_this_computer_cannot_hold() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let disk = s(&["Notes.txt", "a:b.txt"]);
        let index = s(&["notes.txt", "Notes.txt", "x/c:d.txt", "ok.txt", "a:b.txt"]);
        let r = refused(disk.iter(), index.iter());
        assert!(r["notes.txt"].contains("capitals"));
        assert!(r["x/c:d.txt"].contains("Windows"));
        // Already on this disk: fine, whatever its name.
        assert!(
            !r.contains_key("Notes.txt") && !r.contains_key("a:b.txt") && !r.contains_key("ok.txt")
        );
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn paths_cannot_escape_the_folder() {
        let d = Path::new("/base");
        assert_eq!(
            safe_join(d, "a/b.txt"),
            Some(PathBuf::from("/base/a/b.txt"))
        );
        for bad in [
            "",
            "/etc/passwd",
            "\\Windows\\evil",
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a\\..\\b",
            "a/\0",
        ] {
            assert_eq!(safe_join(d, bad), None, "{bad:?}");
        }
        #[cfg(windows)]
        for bad in ["CON", "a/NUL.txt", "trail.", "trail "] {
            assert_eq!(safe_join(d, bad), None, "{bad:?}");
        }
        assert!(check_root("work").is_ok());
        assert!(check_root("a/b").is_err() && check_root("..").is_err() && check_root("").is_err());
    }

    #[test]
    fn times_round_trip() {
        // In 100 ns steps, the finest Windows keeps.
        for ns in [0i64, 100, 1_700_000_000_123_456_700, -5_000_000_000] {
            let t = to_time(ns);
            let back = match t.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i64,
                Err(e) => -(e.duration().as_nanos() as i64),
            };
            assert_eq!(back, ns);
        }
    }
}
