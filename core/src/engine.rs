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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::crypto::Keys;
use crate::hub::{FileRow, FolderRow, Hub, Mode, PackRow, Storage, VersionRow};
use crate::local::{Baseline, Local};
use crate::pack::{AVG_CHUNK, ChunkRef, INLINE_CHUNKS, MAX_CHUNK, MIN_CHUNK, PackWriter};
use crate::teldrive::Teldrive;
use crate::{Error, Result, now_secs};

/// The storage server folder that holds every pack.
pub const PACKS_FOLDER: &str = "/kosha/packs";
const TMP_PREFIX: &str = ".kosha-tmp-";
/// File rows are written in groups of this many.
const ROW_BATCH: usize = 500;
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
fn check_root(root: &str) -> Result<()> {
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

/// `dir` joined with an index path, refusing anything that could step outside `dir`.
pub(crate) fn safe_join(dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains(['\0', '\\']) || rel.starts_with('/') {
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

fn conflict_name(target: &Path, device: &str) -> PathBuf {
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
    target.with_file_name(format!("{stem}.kosha-conflict-{short}-{}{ext}", now_secs()))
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
        loop {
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
            session = None;
            name = format!("{id}.{}.kp", &crate::random_id()[..8]);
        }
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
            if !dir.join(format!("{id}.kp")).exists() || self.hub.has_pack(id)? {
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
            self.hub.record(Some((id, &row)), &[])?;
            local.add_chunks(&meta.refs)?;
            self.drop_spooled(id);
            sent += 1;
        }
        Ok(sent)
    }

    /// Hold the sync lock: one sync at a time per device, whether from the CLI or the app.
    fn lock(&self) -> Result<File> {
        std::fs::create_dir_all(&self.home)?;
        let f = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.home.join("sync.lock"))?;
        f.lock()?;
        Ok(f)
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
        let packs = self.hub.packs()?;
        // Chunks in packs a clean-up has marked for removal, or found damaged, are not reused.
        local.retain_packs(&|p| {
            packs
                .get(p)
                .is_some_and(|r| r.dropped.is_none() && r.bad.is_none())
        })?;
        purge_trash(&dir);

        let index: HashMap<String, (String, FileRow)> = self
            .hub
            .files()?
            .into_iter()
            .filter(|(_, r)| r.root == root)
            .map(|(id, r)| (r.path.clone(), (id, r)))
            .collect();
        let bases = local.baselines(root)?;
        let (disk, unreadable) = scan(&dir, folder, &mut report, progress)?;

        // Decide.
        let mut send: Vec<String> = Vec::new();
        let mut delete_there: Vec<String> = Vec::new();
        let mut receive: Vec<(FileRow, Get)> = Vec::new();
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
        // Only files this disk never had: one it had and lost is a deletion or a rename here.
        let refuse = refused_here(
            &disk,
            index
                .iter()
                .filter(|(p, (_, r))| r.deleted.is_none() && !bases.contains_key(*p))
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
            let row = index.get(path).map(|(_, r)| r);
            // "Only from now on": an older file Kosha has never seen stays out.
            if let (Some(since), Some(d), None, None) = (folder.since, d, b, row)
                && d.mtime < since as i64 * 1_000_000_000
            {
                continue;
            }
            let live = row.filter(|r| r.deleted.is_none());
            let here_changed = match (d, b) {
                (Some(d), Some(b)) if d.size == b.size && d.mtime == b.mtime_ns => false,
                (Some(d), Some(b)) if d.size == b.size => {
                    // Touched but maybe not edited: the hash decides.
                    match hash_file(&dir.join(path)) {
                        Ok(h) if h == b.hash => {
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
            let here_deleted = d.is_none() && b.is_some();
            let there_changed = match (live, b) {
                (Some(r), Some(b)) => r.hash != b.hash,
                (Some(_), None) => true,
                _ => false,
            };
            let there_deleted = b.is_some() && row.is_some_and(|r| r.deleted.is_some());

            if here_changed && there_changed {
                let (d, r) = (d.unwrap(), live.unwrap());
                if hash_file(&dir.join(path)).ok().as_deref() == Some(r.hash.as_str()) {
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
                    receive.push((r.clone(), Get::Beside));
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
                    receive.push((live.unwrap().clone(), Get::Into(None)));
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
                    delete_there.push(path.clone());
                } else if mode.receives() {
                    receive.push((live.unwrap().clone(), Get::Into(None)));
                }
            } else if there_changed {
                if mode.receives() {
                    receive.push((live.unwrap().clone(), Get::Into(d.copied())));
                }
            } else if there_deleted {
                if mode.receives() {
                    trash_here.push((path.clone(), *d.unwrap()));
                } else if mode == Mode::Upload {
                    // Deleted elsewhere and unchanged here: not sent again, and kept here.
                } else if mode.sends() {
                    send.push(path.clone());
                }
            } else if d.is_some() {
                report.same += 1;
            }
        }
        // Files that use a damaged pack are sent again from this device's copy, when that copy
        // is the one in the index (unchanged since the last sync).
        let repair = self.to_repair(&keys, &td, &packs, folder, &index, &disk, &bases, &send);
        send.extend(repair.iter().cloned());
        local.set_baselines(root, &rebase)?;
        local.forget_baselines(root, &forget)?;

        // Hold deletions that look like an accident, in both directions.
        let live_count = index.values().filter(|(_, r)| r.deleted.is_none()).count();
        let too_many = |n: usize, of: usize| n > 20 && n * 10 > of && !opts.allow_mass_delete;
        if !delete_there.is_empty() {
            let why = if unreadable {
                Some("part of the folder could not be read".to_string())
            } else if too_many(delete_there.len(), live_count) {
                Some(format!(
                    "{} of {live_count} files would be deleted at once",
                    delete_there.len()
                ))
            } else {
                None
            };
            if why.is_some() {
                report.held_deletes += delete_there.len() as u64;
                report.held_reason = why;
                delete_there.clear();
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

        // Send. Versions being replaced are kept first, so a crash never loses one.
        let now = now_secs();
        let replaced: Vec<VersionRow> = send
            .iter()
            .filter(|p| !repair.contains(*p))
            .chain(delete_there.iter())
            .filter_map(|p| index.get(p))
            .filter(|(_, r)| r.deleted.is_none() || r.deleted.is_some_and(|t| now < t + RETENTION))
            .map(|(_, r)| VersionRow {
                file: r.clone(),
                replaced: now,
            })
            .collect();
        for batch in replaced.chunks(ROW_BATCH) {
            self.hub.add_versions(batch)?;
        }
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
            report,
        };
        let of = send.len() as u64;
        for (i, rel) in send.iter().enumerate() {
            if !progress(&Event::Sending {
                no: i as u64 + 1,
                of,
            }) {
                return Err(Error::Stopped);
            }
            let d = disk[rel];
            // Windows has no exec bit: a script edited there keeps the one it had, so it stays
            // runnable on Linux.
            let exec = if cfg!(unix) {
                d.exec
            } else {
                index.get(rel).is_some_and(|(_, r)| r.exec)
            };
            match p.add_file(&dir.join(rel), rel, d.size, d.mtime, exec, progress) {
                Ok(true) if repair.contains(rel) => p.report.repaired += 1,
                Ok(true) => {
                    if index.get(rel).is_some_and(|(_, r)| r.deleted.is_none()) {
                        p.report.sent_changed += 1
                    } else {
                        p.report.sent_new += 1
                    }
                    p.report.changes.push(Change {
                        kind: ChangeKind::Sent,
                        path: rel.clone(),
                    });
                }
                Ok(false) => p
                    .report
                    .skipped
                    .push(format!("{rel} (changed while being read; next time)")),
                Err(Error::Io(e)) => p.report.skipped.push(format!("{rel} ({e})")),
                Err(e) => return Err(e),
            }
        }
        p.flush(progress)?;
        p.write_ready()?;
        let (mut local, mut report) = (p.local, p.report);
        if !delete_there.is_empty() {
            let rows: Vec<(String, FileRow)> = delete_there
                .iter()
                .map(|path| {
                    let (id, r) = &index[path];
                    (
                        id.clone(),
                        FileRow {
                            deleted: Some(now),
                            updated: now,
                            device: device.clone(),
                            ..r.clone()
                        },
                    )
                })
                .collect();
            for batch in rows.chunks(ROW_BATCH) {
                self.hub.record(None, batch)?;
            }
            local.forget_baselines(root, &delete_there)?;
            report.sent_deleted = rows.len() as u64;
            report.changes.extend(delete_there.iter().map(|p| Change {
                kind: ChangeKind::Deleted,
                path: p.clone(),
            }));
        }

        // Receive, in storage order so whole packs are read once. Files already here with the
        // right contents (moved or copied elsewhere) are copied instead of fetched.
        let mut have: HashMap<&str, &str> = HashMap::new();
        for (path, d) in &disk {
            if let Some(b) = bases
                .get(path)
                .filter(|b| b.size == d.size && b.mtime_ns == d.mtime)
            {
                have.insert(b.hash.as_str(), path.as_str());
            }
        }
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
        let mut fetch = Fetcher {
            td: &td,
            packs: &packs,
            need,
            cache: VecDeque::new(),
            fetched: 0,
        };
        let mut done: Vec<(String, Baseline)> = Vec::new();
        let of = receive.len() as u64;
        for (i, (row, get)) in receive.into_iter().enumerate() {
            if !progress(&Event::Receiving {
                no: i as u64 + 1,
                of,
            }) {
                local.set_baselines(root, &done)?;
                return Err(Error::Stopped);
            }
            let Some(dest) = safe_join(&dir, &row.path) else {
                report.skipped.push(format!("{} (unsafe path)", row.path));
                continue;
            };
            let parent = dest.parent().unwrap_or(&dir);
            if let Err(e) = std::fs::create_dir_all(parent) {
                report.failed.push(format!("{} ({e})", row.path));
                continue;
            }
            let tmp = parent.join(format!("{TMP_PREFIX}{}", crate::random_id()));
            let copied = match have.get(row.hash.as_str()) {
                Some(src) => copy_to(&dir.join(src), &row, &tmp).is_ok(),
                None => false,
            };
            let got = if copied {
                Ok(())
            } else {
                fetch_to(&keys, &mut fetch, &row, &tmp)
            };
            if let Err(e) = got {
                let _ = std::fs::remove_file(&tmp);
                match e {
                    Error::Integrity(_) | Error::Io(_) => {
                        report.failed.push(format!("{} ({e})", row.path));
                        continue;
                    }
                    e => {
                        local.set_baselines(root, &done)?;
                        return Err(e);
                    }
                }
            }
            // Put it in place, unless the file here changed while this sync ran.
            let beside = match get {
                Get::Beside => true,
                Get::Into(None) => dest.symlink_metadata().is_ok(),
                Get::Into(Some(was)) => {
                    if OnDisk::of(&dest).is_some_and(|now| now == was) {
                        match to_trash(&dir, &row.path, now) {
                            Ok(()) => false,
                            Err(e) => {
                                let _ = std::fs::remove_file(&tmp);
                                report.failed.push(format!(
                                    "{} (could not move the old one to the trash: {e})",
                                    row.path
                                ));
                                continue;
                            }
                        }
                    } else {
                        true
                    }
                }
            };
            let target = if beside {
                conflict_name(&dest, &row.device)
            } else {
                dest
            };
            if let Err(e) = std::fs::rename(&tmp, &target) {
                let _ = std::fs::remove_file(&tmp);
                report.failed.push(format!("{} ({e})", row.path));
                continue;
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
                report.changes.push(Change {
                    kind: ChangeKind::Conflict,
                    path: row.path.clone(),
                });
            } else {
                report.received += 1;
                report.changes.push(Change {
                    kind: ChangeKind::Received,
                    path: row.path.clone(),
                });
                // The time the disk kept, not the one asked for: Windows keeps 100 ns steps,
                // so a file from Linux would otherwise look touched and be read again.
                let mtime_ns = std::fs::metadata(&target).map_or(row.mtime_ns, |m| mtime_ns(&m));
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
            if done.len() >= ROW_BATCH {
                local.set_baselines(root, &done)?;
                done.clear();
            }
        }
        local.set_baselines(root, &done)?;
        report.bytes_fetched = fetch.fetched;

        // Deleted elsewhere: into the trash, unless it changed here while this sync ran.
        let mut gone = Vec::new();
        for (path, was) in trash_here {
            let here = dir.join(&path);
            if OnDisk::of(&here) != Some(was) {
                continue;
            }
            match to_trash(&dir, &path, now) {
                Ok(()) => {
                    report.trashed += 1;
                    report.changes.push(Change {
                        kind: ChangeKind::Trashed,
                        path: path.clone(),
                    });
                    remove_empty_parents(&dir, &here);
                    gone.push(path);
                }
                Err(e) => report
                    .failed
                    .push(format!("{path} (could not move it to the trash: {e})")),
            }
        }
        local.forget_baselines(root, &gone)?;
        self.hub.sync()?;
        local.log(root, &report.changes, &report.failed)?;
        local.set(&format!("synced:{root}"), &now_secs().to_string())?;
        Ok(report)
    }

    /// Check that every pack is stored intact and the index points only at stored packs.
    pub fn verify(&self, opts: VerifyOptions, progress: Progress) -> Result<VerifyReport> {
        let keys = self.keys()?;
        self.hub.sync()?;
        let td = self.storage()?;
        let packs = self.hub.packs()?;
        let files: Vec<FileRow> = self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.deleted.is_none())
            .collect();
        let mut report = VerifyReport::default();

        for r in &files {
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
        }

        if opts.deep {
            let mut need: HashMap<String, u64> = HashMap::new();
            for p in packs.keys() {
                need.insert(p.clone(), u64::MAX / 8);
            }
            let mut fetch = Fetcher {
                td: &td,
                packs: &packs,
                need,
                cache: VecDeque::new(),
                fetched: 0,
            };
            let mut sorted: Vec<&FileRow> = files.iter().collect();
            sorted.sort_by_key(|r| {
                r.manifest
                    .as_ref()
                    .or(r.chunks.first())
                    .map(|c| (c.pack().to_string(), c.offset()))
            });
            for r in sorted {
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

        let mut ids: Vec<&String> = packs.keys().collect();
        ids.sort();
        if let Some(n) = opts.sample {
            shuffle(&mut ids);
            ids.truncate(n);
        }
        for id in ids {
            let p = &packs[id];
            let ok = match td.read_all(&p.remote, p.size) {
                Ok(b) => blake3::hash(&b).to_hex().as_str() == p.hash,
                // Not reaching the server says nothing about the pack.
                Err(e) if e.is_offline() => return Err(e),
                Err(_) => false,
            };
            report.packs_checked += 1;
            if !ok {
                report.packs_bad.push(id.clone());
                if p.bad.is_none() {
                    let row = PackRow {
                        bad: Some(now_secs()),
                        ..p.clone()
                    };
                    self.hub.record(Some((id, &row)), &[])?;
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
    /// the index (unchanged since the last sync), so sending it again repairs the file.
    #[allow(clippy::too_many_arguments)]
    fn to_repair(
        &self,
        keys: &Keys,
        td: &Teldrive,
        packs: &HashMap<String, PackRow>,
        folder: &FolderRow,
        index: &HashMap<String, (String, FileRow)>,
        disk: &HashMap<String, OnDisk>,
        bases: &HashMap<String, Baseline>,
        send: &[String],
    ) -> HashSet<String> {
        let bad: HashSet<&str> = packs
            .iter()
            .filter(|(_, p)| p.bad.is_some())
            .map(|(id, _)| id.as_str())
            .collect();
        if bad.is_empty() {
            return HashSet::new();
        }
        let sending: HashSet<&String> = send.iter().collect();
        let mut fetch = Fetcher {
            td,
            packs,
            need: HashMap::new(),
            cache: VecDeque::new(),
            fetched: 0,
        };
        let mut out = HashSet::new();
        for (path, (_, r)) in index {
            if r.deleted.is_some() || folder.mode_for(path) == Mode::Off || sending.contains(path) {
                continue;
            }
            let (Some(d), Some(b)) = (disk.get(path), bases.get(path)) else {
                continue;
            };
            if b.hash != r.hash || d.size != b.size || d.mtime != b.mtime_ns {
                continue;
            }
            if uses_bad(keys, &mut fetch, r, &bad) {
                out.insert(path.clone());
            }
        }
        out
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
        let mut fetch = Fetcher {
            td: &td,
            packs: &packs,
            need: HashMap::new(),
            cache: VecDeque::new(),
            fetched: 0,
        };
        let mut out: Vec<String> = self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.deleted.is_none() && uses_bad(&keys, &mut fetch, r, &bad))
            .map(|r| format!("{}/{}", r.root, r.path))
            .collect();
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
        let mut out: Vec<FileRow> = self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.root == root && r.path == path)
            .collect();
        let mut old: Vec<VersionRow> = self
            .hub
            .versions()?
            .into_values()
            .filter(|v| v.file.root == root && v.file.path == path)
            .collect();
        old.sort_by_key(|v| std::cmp::Reverse(v.replaced));
        out.extend(old.into_iter().map(|v| v.file));
        out.dedup_by(|a, b| a.hash == b.hash && a.deleted == b.deleted);
        Ok(out)
    }

    /// Write one version of a file (from [`Kosha::history`]) to `to`, which must not exist.
    pub fn restore(&self, row: &FileRow, to: &Path) -> Result<()> {
        if to.symlink_metadata().is_ok() {
            return Err(Error::Message(format!("{} already exists", to.display())));
        }
        self.write_rows(&[(row, to.to_path_buf())])
    }

    /// What is in `dir` (`/`-separated, "" for the top) of folder `root`, read from the index
    /// without downloading anything: sub-folders first, then files, each by name.
    pub fn list(&self, root: &str, dir: &str) -> Result<Vec<Entry>> {
        let dir = dir.trim_matches('/');
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut dirs: std::collections::BTreeMap<String, Entry> = Default::default();
        let mut files = Vec::new();
        for r in self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.root == root && r.deleted.is_none())
        {
            let Some(rest) = r.path.strip_prefix(&prefix) else {
                continue;
            };
            let changed = (r.mtime_ns.max(0) / 1_000_000_000) as u64;
            match rest.split_once('/') {
                Some((sub, _)) => {
                    let e = dirs.entry(sub.to_string()).or_insert_with(|| Entry {
                        name: sub.into(),
                        dir: true,
                        size: 0,
                        files: 0,
                        changed: 0,
                        device: String::new(),
                    });
                    e.size += r.size;
                    e.files += 1;
                    e.changed = e.changed.max(changed);
                }
                None => files.push(Entry {
                    name: rest.into(),
                    dir: false,
                    size: r.size,
                    files: 1,
                    changed,
                    device: r.device,
                }),
            }
        }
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
        let rows: Vec<FileRow> = self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.root == root && r.deleted.is_none())
            .filter(|r| path.is_empty() || r.path == path || r.path.starts_with(&under))
            .collect();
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
        let mut fetch = Fetcher {
            td: &td,
            packs: &packs,
            need: HashMap::new(),
            cache: VecDeque::new(),
            fetched: 0,
        };
        for (row, to) in rows {
            let parent = to
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            std::fs::create_dir_all(parent)?;
            let tmp = parent.join(format!("{TMP_PREFIX}{}", crate::random_id()));
            let r = fetch_to(&keys, &mut fetch, row, &tmp)
                .and_then(|()| Ok(std::fs::rename(&tmp, to)?));
            if r.is_err() {
                let _ = std::fs::remove_file(&tmp);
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
        let files = self.hub.files()?;
        let old_versions: Vec<String> = versions
            .iter()
            .filter(|(_, v)| expired(v.replaced))
            .map(|(id, _)| id.clone())
            .collect();
        let old_deleted: Vec<String> = files
            .iter()
            .filter(|(_, r)| r.deleted.is_some_and(expired))
            .map(|(id, _)| id.clone())
            .collect();
        for batch in old_versions.chunks(ROW_BATCH) {
            self.hub.remove(crate::hub::VERSIONS, batch)?;
        }
        for batch in old_deleted.chunks(ROW_BATCH) {
            self.hub.remove(crate::hub::FILES, batch)?;
        }
        report.versions_dropped = old_versions.len() as u64;
        report.deletions_dropped = old_deleted.len() as u64;

        let old_versions: HashSet<String> = old_versions.into_iter().collect();
        let old_deleted: HashSet<String> = old_deleted.into_iter().collect();
        let keep = files
            .iter()
            .filter(|(id, _)| !old_deleted.contains(*id))
            .map(|(_, r)| r)
            .chain(
                versions
                    .iter()
                    .filter(|(id, _)| !old_versions.contains(*id))
                    .map(|(_, v)| &v.file),
            );
        let packs = self.hub.packs()?;
        let mut fetch = Fetcher {
            td: &td,
            packs: &packs,
            need: HashMap::new(),
            cache: VecDeque::new(),
            fetched: 0,
        };
        let mut used: HashSet<String> = HashSet::new();
        for r in keep {
            for c in r.chunks.iter().chain(r.manifest.iter()) {
                used.insert(c.pack().to_string());
            }
            if let Some(m) = &r.manifest {
                // A manifest that cannot be read stops the clean-up: nothing is removed blind.
                // The exception is a manifest in a pack known to be damaged: the chunks it
                // listed cannot be found anyway, and waiting would block the clean-up for good.
                match chunk_list(&keys, &mut fetch, r) {
                    Ok(cs) => used.extend(cs.iter().map(|c| c.pack().to_string())),
                    Err(Error::Integrity(_))
                        if packs.get(m.pack()).is_some_and(|p| p.bad.is_some()) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        // Two steps, so a device that reused a pack's chunks just as this ran never loses them:
        // first mark the pack (devices stop reusing it once they see the mark), and only on a
        // clean-up at least DROP_GRACE later remove it, if it is still unused.
        let mut gone = Vec::new();
        for (id, p) in &packs {
            match (used.contains(id), p.dropped) {
                (true, Some(_)) => {
                    self.hub.record(
                        Some((
                            id,
                            &PackRow {
                                dropped: None,
                                ..p.clone()
                            },
                        )),
                        &[],
                    )?;
                    report.packs_kept += 1;
                }
                (false, Some(t)) if now >= t.saturating_add(DROP_GRACE) => {
                    td.trash(&p.remote)?;
                    gone.push(id.clone());
                    report.packs_dropped += 1;
                    report.bytes_freed += p.size;
                }
                (false, None) if expired(p.created) || p.bad.is_some() => {
                    self.hub.record(
                        Some((
                            id,
                            &PackRow {
                                dropped: Some(now),
                                ..p.clone()
                            },
                        )),
                        &[],
                    )?;
                    report.packs_marked += 1;
                }
                _ => {}
            }
        }
        self.hub.remove(crate::hub::PACKS, &gone)?;
        self.hub.sync()?;
        Ok(report)
    }

    /// Each folder in the index: its name, live files and their total size.
    pub fn folders(&self) -> Result<Vec<(String, u64, u64)>> {
        let mut by: HashMap<String, (u64, u64)> = HashMap::new();
        for r in self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.deleted.is_none())
        {
            let e = by.entry(r.root).or_default();
            e.0 += 1;
            e.1 += r.size;
        }
        let mut out: Vec<_> = by.into_iter().map(|(k, (n, b))| (k, n, b)).collect();
        out.sort();
        Ok(out)
    }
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

/// Remove temporary files a killed pull left behind.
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

/// Whether a file uses a damaged pack (a chunk list that does not read back counts as damaged).
fn uses_bad(keys: &Keys, fetch: &mut Fetcher, r: &FileRow, bad: &HashSet<&str>) -> bool {
    match &r.manifest {
        Some(m) if bad.contains(m.pack()) => true,
        Some(_) => match chunk_list(keys, fetch, r) {
            Ok(cs) => cs.iter().any(|c| bad.contains(c.pack())),
            Err(Error::Integrity(_)) => true,
            // Not reached (offline): not known to be damaged.
            Err(_) => false,
        },
        None => r.chunks.iter().any(|c| bad.contains(c.pack())),
    }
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
struct OnDisk {
    size: u64,
    mtime: i64,
    exec: bool,
}

impl OnDisk {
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
    disk: &'a HashMap<String, OnDisk>,
    others: impl Iterator<Item = &'a String>,
) -> HashMap<String, String> {
    if !LIMITED_NAMES {
        return HashMap::new();
    }
    refused(disk.keys(), others)
}

fn refused<'a>(
    disk: impl Iterator<Item = &'a String> + Clone,
    others: impl Iterator<Item = &'a String>,
) -> HashMap<String, String> {
    let here: HashSet<&String> = disk.clone().collect();
    let others: Vec<&String> = others.filter(|p| !here.contains(p)).collect();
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
/// they are left over from a sync that was cut short) and parts that are off. The flag is set
/// when part of the folder could not be read, so missing files there are not deletions.
fn scan(
    dir: &Path,
    folder: &FolderRow,
    report: &mut SyncReport,
    progress: Progress,
) -> Result<(HashMap<String, OnDisk>, bool)> {
    let mut out = HashMap::new();
    let mut unreadable = false;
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
                unreadable = true;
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
            unreadable = true;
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
                unreadable = true;
                report.skipped.push(format!("{rel} ({e})"));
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

/// Move `dir/rel` into `dir/.kosha-trash/<time>/rel`.
pub(crate) fn to_trash(dir: &Path, rel: &str, now: u64) -> std::io::Result<()> {
    let to = dir.join(TRASH).join(stamp(now)).join(rel);
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::rename(dir.join(rel), to)
}

/// Empty the trash of anything older than the retention window.
fn purge_trash(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir.join(TRASH)) else {
        return;
    };
    let cutoff = SystemTime::now() - Duration::from_secs(RETENTION);
    for e in entries.filter_map(|e| e.ok()) {
        if e.metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff)
        {
            let _ = std::fs::remove_dir_all(e.path());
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
}

impl Fetcher<'_> {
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
    waiting: Vec<(String, FileRow, Baseline)>,
    /// File rows whose chunks are all stored.
    ready: Vec<(String, FileRow, Baseline)>,
    report: SyncReport,
}

impl Pusher<'_> {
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
        size: u64,
        mtime: i64,
        exec: bool,
        progress: Progress,
    ) -> Result<bool> {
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
            (Vec::new(), Some(self.chunk(&list, progress)?))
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
            updated: crate::now_secs(),
            deleted: None,
        };
        let id = self.keys.row_id(self.root, rel);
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
            self.waiting.push((id, row, base));
        } else {
            self.ready.push((id, row, base));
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
        let rows: Vec<(String, FileRow)> = self
            .ready
            .iter()
            .map(|(i, r, _)| (i.clone(), r.clone()))
            .collect();
        self.kosha.hub.record(None, &rows)?;
        let bases: Vec<(String, Baseline)> =
            self.ready.drain(..).map(|(_, r, b)| (r.path, b)).collect();
        self.local.set_baselines(self.root, &bases)?;
        Ok(())
    }

    /// Spool the open pack, send it, then record it and the files waiting for it.
    fn flush(&mut self, progress: Progress) -> Result<()> {
        if self.pack.is_empty() {
            return Ok(());
        }
        let pack = std::mem::take(&mut self.pack);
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
        let rows: Vec<(String, FileRow)> = self
            .waiting
            .iter()
            .map(|(i, r, _)| (i.clone(), r.clone()))
            .collect();
        self.kosha.hub.record(Some((&pack.id, &row)), &rows)?;
        self.local.add_chunks(&pack.refs)?;
        let bases: Vec<(String, Baseline)> = self
            .waiting
            .drain(..)
            .map(|(_, r, b)| (r.path, b))
            .collect();
        self.local.set_baselines(self.root, &bases)?;
        self.open.clear();
        self.kosha.drop_spooled(&pack.id);
        self.report.packs += 1;
        self.report.bytes_sent += row.size;
        // Make the progress durable on the server as well.
        self.kosha.hub.sync()?;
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
            "../x",
            "a/../../x",
            "a//b",
            "./a",
            "a\\..\\b",
            "a/\0",
        ] {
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
