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
use crate::hub::{FileRow, Hub, PackRow, Storage};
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
    File { path: &'a str },
    Part { pack: &'a str, no: u64, of: u64 },
    PackSent { pack: &'a str, bytes: u64 },
    Pulled { path: &'a str },
    Conflict { path: &'a str, copy: &'a str },
    PackChecked { pack: &'a str, ok: bool },
}

pub type Progress<'a> = &'a mut dyn FnMut(&Event) -> bool;

#[derive(Debug, Default, Serialize)]
pub struct PushReport {
    pub new: u64,
    pub changed: u64,
    pub same: u64,
    pub deleted: u64,
    /// Deletions not sent: too many at once, or part of the folder could not be read.
    pub held_deletes: u64,
    pub held_reason: Option<String>,
    pub packs: u64,
    pub bytes_sent: u64,
    pub bytes_read: u64,
    pub skipped: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct PullReport {
    pub pulled: u64,
    pub same: u64,
    pub conflicts: Vec<String>,
    /// Deleted on another device, still here (sync of deletions comes with two-way sync).
    pub deleted_elsewhere: u64,
    pub bytes_fetched: u64,
    pub failed: Vec<String>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct VerifyReport {
    pub packs_checked: u64,
    pub packs_bad: Vec<String>,
    pub files_checked: u64,
    pub files_bad: Vec<String>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PushOptions {
    /// Send a large deletion (more than 20 files and more than a tenth of the folder) anyway.
    pub allow_mass_delete: bool,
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
fn safe_join(dir: &Path, rel: &str) -> Option<PathBuf> {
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

fn rel_path(dir: &Path, path: &Path) -> Option<String> {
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
            };
            self.hub.record(Some((id, &row)), &[])?;
            local.add_chunks(&meta.refs)?;
            self.drop_spooled(id);
            sent += 1;
        }
        Ok(sent)
    }

    /// Send the folder `dir` as Kosha folder `root`.
    pub fn push(
        &self,
        root: &str,
        dir: &Path,
        opts: PushOptions,
        progress: Progress,
    ) -> Result<PushReport> {
        check_root(root)?;
        if !dir.is_dir() {
            return Err(Error::Message(format!("{} is not a folder", dir.display())));
        }
        let keys = self.keys()?;
        self.hub.sync()?;
        let td = self.storage()?;
        let folder = td.folder(PACKS_FOLDER)?;
        let device = self.hub.device_id()?;
        let mut local = Local::open(&self.home)?;
        let mut report = PushReport::default();
        report.packs += self.finish_spool(&td, &folder, &mut local, progress)?;
        let packs = self.hub.packs()?;
        local.retain_packs(&|p| packs.contains_key(p))?;
        let existing: HashMap<String, (String, FileRow)> = self
            .hub
            .files()?
            .into_iter()
            .filter(|(_, r)| r.root == root)
            .map(|(id, r)| (r.path.clone(), (id, r)))
            .collect();

        let mut p = Pusher {
            kosha: self,
            td: &td,
            folder: &folder,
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
        let mut seen: HashSet<String> = HashSet::new();
        let mut unreadable = false;
        for entry in walkdir::WalkDir::new(dir)
            .follow_links(false)
            .sort_by_file_name()
        {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    unreadable = true;
                    p.report.skipped.push(format!("{e}"));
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
                continue;
            }
            let Some(rel) = rel_path(dir, entry.path()) else {
                p.report.skipped.push(format!(
                    "{} (name is not valid UTF-8)",
                    entry.path().display()
                ));
                unreadable = true;
                continue;
            };
            if !entry.file_type().is_file() {
                if entry.file_type().is_symlink() {
                    p.report
                        .skipped
                        .push(format!("{rel} (link; links are not synced yet)"));
                }
                continue;
            }
            seen.insert(rel.clone());
            if !progress(&Event::File { path: &rel }) {
                return Err(Error::Stopped);
            }
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(e) => {
                    p.report.skipped.push(format!("{rel} ({e})"));
                    continue;
                }
            };
            let (size, mtime, exec) = (meta.len(), mtime_ns(&meta), is_exec(&meta));
            let old = existing.get(&rel).filter(|(_, r)| r.deleted.is_none());
            if old.is_some_and(|(_, r)| r.size == size && r.mtime_ns == mtime && r.exec == exec) {
                p.report.same += 1;
                continue;
            }
            match p.add_file(entry.path(), &rel, size, mtime, exec, progress) {
                Ok(true) => {
                    if old.is_some() {
                        p.report.changed += 1
                    } else {
                        p.report.new += 1
                    }
                }
                Ok(false) => p
                    .report
                    .skipped
                    .push(format!("{rel} (changed while being read; next run)")),
                Err(Error::Io(e)) => p.report.skipped.push(format!("{rel} ({e})")),
                Err(e) => return Err(e),
            }
        }
        p.flush(progress)?;
        p.write_ready()?;

        // Deletions.
        let gone: Vec<&(String, FileRow)> = existing
            .iter()
            .filter(|(path, (_, r))| r.deleted.is_none() && !seen.contains(*path))
            .map(|(_, v)| v)
            .collect();
        let live = existing
            .values()
            .filter(|(_, r)| r.deleted.is_none())
            .count();
        if !gone.is_empty() {
            let reason = if unreadable {
                Some("part of the folder could not be read".to_string())
            } else if gone.len() > 20 && gone.len() * 10 > live && !opts.allow_mass_delete {
                Some(format!(
                    "{} of {live} files would be deleted at once",
                    gone.len()
                ))
            } else {
                None
            };
            if reason.is_some() {
                p.report.held_deletes = gone.len() as u64;
                p.report.held_reason = reason;
            } else {
                let now = now_secs();
                let rows: Vec<(String, FileRow)> = gone
                    .iter()
                    .map(|(id, r)| {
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
                let paths: Vec<String> = rows.iter().map(|(_, r)| r.path.clone()).collect();
                p.local.forget_baselines(root, &paths)?;
                p.report.deleted = rows.len() as u64;
            }
        }
        self.hub.sync()?;
        Ok(p.report)
    }

    /// Bring Kosha folder `root` into `dir`.
    pub fn pull(&self, root: &str, dir: &Path, progress: Progress) -> Result<PullReport> {
        check_root(root)?;
        let keys = self.keys()?;
        self.hub.sync()?;
        let td = self.storage()?;
        std::fs::create_dir_all(dir)?;
        let mut local = Local::open(&self.home)?;
        let packs = self.hub.packs()?;
        let mut report = PullReport::default();
        clean_tmp(dir);

        let mut rows: Vec<FileRow> = self
            .hub
            .files()?
            .into_values()
            .filter(|r| r.root == root)
            .collect();
        report.deleted_elsewhere = rows
            .iter()
            .filter(|r| r.deleted.is_some() && safe_join(dir, &r.path).is_some_and(|p| p.exists()))
            .count() as u64;
        rows.retain(|r| r.deleted.is_none());

        // Decide what each file needs.
        let mut todo: Vec<(FileRow, PathBuf, bool)> = Vec::new(); // row, destination, is a conflict copy
        let mut same: Vec<(String, Baseline)> = Vec::new();
        for row in rows {
            let Some(target) = safe_join(dir, &row.path) else {
                report.skipped.push(format!("{} (unsafe path)", row.path));
                continue;
            };
            match std::fs::symlink_metadata(&target) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    todo.push((row, target, false))
                }
                Err(e) => report.skipped.push(format!("{} ({e})", row.path)),
                Ok(m) if !m.is_file() => report
                    .skipped
                    .push(format!("{} (a folder or link is in the way)", row.path)),
                Ok(m) => {
                    let (size, mtime) = (m.len(), mtime_ns(&m));
                    let base = Baseline {
                        size: row.size,
                        mtime_ns: row.mtime_ns,
                        hash: row.hash.clone(),
                    };
                    if size == row.size && mtime == row.mtime_ns {
                        report.same += 1;
                        same.push((row.path.clone(), base));
                        continue;
                    }
                    if size == row.size
                        && hash_file(&target).ok().as_deref() == Some(row.hash.as_str())
                    {
                        report.same += 1;
                        same.push((
                            row.path.clone(),
                            Baseline {
                                mtime_ns: mtime,
                                ..base
                            },
                        ));
                        continue;
                    }
                    let unchanged_here = local
                        .baseline(root, &row.path)?
                        .is_some_and(|b| b.size == size && b.mtime_ns == mtime);
                    if unchanged_here {
                        todo.push((row, target, false));
                    } else {
                        let copy = conflict_name(&target, &row.device);
                        todo.push((row, copy, true));
                    }
                }
            }
        }
        local.set_baselines(root, &same)?;

        // Fetch in storage order, so whole packs are read once.
        let loc = |r: &FileRow| -> (String, u64) {
            let first = r.manifest.as_ref().or(r.chunks.first());
            first
                .map(|c| (c.pack().to_string(), c.offset()))
                .unwrap_or_default()
        };
        todo.sort_by_key(|(r, _, _)| loc(r));
        let mut need: HashMap<String, u64> = HashMap::new();
        for (r, _, _) in &todo {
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
        for (row, dest, conflict) in todo {
            match write_file(&keys, &mut fetch, &row, &dest) {
                Ok(()) => {
                    if conflict {
                        let copy = dest
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        if !progress(&Event::Conflict {
                            path: &row.path,
                            copy: &copy,
                        }) {
                            return Err(Error::Stopped);
                        }
                        report.conflicts.push(format!("{} -> {copy}", row.path));
                    } else {
                        report.pulled += 1;
                        done.push((
                            row.path.clone(),
                            Baseline {
                                size: row.size,
                                mtime_ns: row.mtime_ns,
                                hash: row.hash.clone(),
                            },
                        ));
                        if !progress(&Event::Pulled { path: &row.path }) {
                            local.set_baselines(root, &done)?;
                            return Err(Error::Stopped);
                        }
                    }
                }
                Err(e @ (Error::Integrity(_) | Error::Io(_))) => {
                    report.failed.push(format!("{} ({e})", row.path))
                }
                Err(e) => {
                    local.set_baselines(root, &done)?;
                    return Err(e);
                }
            }
            if done.len() >= ROW_BATCH {
                local.set_baselines(root, &done)?;
                done.clear();
            }
        }
        local.set_baselines(root, &done)?;
        report.bytes_fetched = fetch.fetched;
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
                Err(_) => false,
            };
            report.packs_checked += 1;
            if !ok {
                report.packs_bad.push(id.clone());
            }
            if !progress(&Event::PackChecked { pack: id, ok }) {
                return Err(Error::Stopped);
            }
        }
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
fn clean_tmp(dir: &Path) {
    for e in walkdir::WalkDir::new(dir)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if e.file_type().is_file()
            && e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(TMP_PREFIX))
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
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

fn rebuild_hash(keys: &Keys, fetch: &mut Fetcher, row: &FileRow) -> Result<String> {
    let mut h = blake3::Hasher::new();
    for c in chunk_list(keys, fetch, row)? {
        h.update(&fetch.open(keys, &c)?);
    }
    Ok(h.finalize().to_hex().to_string())
}

fn write_file(keys: &Keys, fetch: &mut Fetcher, row: &FileRow, dest: &Path) -> Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| Error::Message("no parent folder".into()))?;
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!("{TMP_PREFIX}{}", crate::random_id()));
    let result = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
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
        set_exec(&f, row.exec)?;
        f.set_modified(to_time(row.mtime_ns))?;
        f.sync_all()?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            std::fs::rename(&tmp, dest)?;
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Reads sealed chunks, fetching whole packs when much of a pack is wanted and ranges otherwise.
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
    report: PushReport,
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
        for ns in [0i64, 1, 1_700_000_000_123_456_789, -5_000_000_000] {
            let t = to_time(ns);
            let back = match t.duration_since(UNIX_EPOCH) {
                Ok(d) => d.as_nanos() as i64,
                Err(e) => -(e.duration().as_nanos() as i64),
            };
            assert_eq!(back, ns);
        }
    }
}
