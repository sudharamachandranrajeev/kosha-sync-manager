//! The background loop behind `kosha run` and the app.
//!
//! It syncs each of this device's folders when something in it changes (a file watcher), when
//! another device changed the index (checked every `poll`), and at least every `rescan` in case
//! the watcher missed something. Once a day it cleans up; once a week it checks a sample of
//! packs on the storage server.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::engine::{
    CleanReport, Event, Kosha, OnDisk, SyncOptions, SyncReport, TMP_PREFIX, TRASH, VerifyOptions,
    VerifyReport, rel_path,
};
use crate::hub::{Conditions, FolderRow, Mode};
use crate::local::Local;
use crate::{Error, Result, now_secs};

const DAY: u64 = 24 * 3600;
/// A folder that never goes quiet (a program keeps writing a log in it) is synced anyway after
/// this long.
const LONGEST_QUIET: Duration = Duration::from_secs(60);
/// A folder that could not be synced, or not completely, is tried again after these.
const RETRY_FAILED: Duration = Duration::from_secs(60);
const RETRY_PARTS: Duration = Duration::from_secs(5 * 60);
/// Packs read back by the weekly check.
const CHECK_SAMPLE: usize = 8;

pub enum RunEvent<'a> {
    /// A folder's sync is starting.
    Syncing {
        root: &'a str,
    },
    Synced {
        root: &'a str,
        report: &'a SyncReport,
    },
    Failed {
        root: &'a str,
        error: &'a Error,
    },
    Cleaned(&'a CleanReport),
    Checked(&'a VerifyReport),
    /// Syncing waits, and why; `None` when it starts again.
    Paused(Option<&'a str>),
    /// This folder is skipped for now by its own rule, such as "only on Wi-Fi".
    Waiting {
        root: &'a str,
        why: &'static str,
    },
    /// A folder's sync is working on the `no`th of `of` files to send (`sending`) or receive.
    Moving {
        root: &'a str,
        sending: bool,
        no: u64,
        of: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct RunOptions {
    /// How often to ask the Brahma server whether another device changed something.
    pub poll: Duration,
    /// How long a folder must be quiet after a change before it is synced.
    pub quiet: Duration,
    /// Sync every folder at least this often, changed or not.
    pub rescan: Duration,
    /// Wait while the computer runs on battery.
    pub pause_on_battery: bool,
    /// Wait while the connection is metered (a phone hotspot, a capped plan).
    pub pause_on_metered: bool,
    /// Sync every folder once at the start even if syncing would wait: you asked for it now.
    pub now: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            poll: Duration::from_secs(30),
            quiet: Duration::from_secs(3),
            rescan: Duration::from_secs(30 * 60),
            pause_on_battery: false,
            pause_on_metered: true,
            now: false,
        }
    }
}

/// The folder a change the watcher reported belongs to, and the path inside it, if a sync
/// should look at it: not Kosha's own trash or temporary files, nor a part that is off.
fn interesting<'a>(folders: &'a [FolderRow], path: &Path) -> Option<(&'a FolderRow, String)> {
    let f = folders.iter().find(|f| path.starts_with(&f.path))?;
    let rel = rel_path(Path::new(&f.path), path)?;
    let trash = rel == TRASH || rel.starts_with(&format!("{TRASH}/"));
    let temporary = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(TMP_PREFIX));
    (!trash && !temporary && f.mode_for(&rel) != Mode::Off).then_some((f, rel))
}

/// How syncing one folder went.
enum Outcome {
    Done,
    /// Some files could not be received.
    Partly,
    Failed,
    Stopped,
}

impl Kosha {
    /// Pause syncing on this device until `until` (seconds since 1970); 0 resumes it.
    pub fn pause_until(&self, until: u64) -> Result<()> {
        Local::open(self.home())?.set("pause_until", &until.to_string())
    }

    /// Until when syncing is paused by hand, if it is.
    pub fn paused_until(&self) -> Option<u64> {
        let t: u64 = Local::open(self.home())
            .ok()?
            .get("pause_until")
            .ok()??
            .parse()
            .ok()?;
        (t > now_secs()).then_some(t)
    }

    /// When this device last reached the Brahma server from the background loop.
    pub fn last_contact(&self) -> Option<u64> {
        Local::open(self.home())
            .ok()?
            .get("contact")
            .ok()??
            .parse()
            .ok()
    }

    fn reached_server(&self) {
        if let Ok(l) = Local::open(self.home()) {
            let _ = l.set("contact", &now_secs().to_string());
        }
    }

    /// Why the background loop is waiting right now, if it is.
    pub fn pause_reason(&self, opts: &RunOptions) -> Option<String> {
        if self.paused_until().is_some() {
            Some("paused".into())
        } else if opts.pause_on_metered && crate::power::metered() {
            Some("on a metered connection".into())
        } else if opts.pause_on_battery && crate::power::on_battery() {
            Some("on battery".into())
        } else {
            None
        }
    }

    /// Run until `stop` is set. Errors in one folder are reported and retried later; only a
    /// failure to start the file watcher ends the loop.
    pub fn run(
        &self,
        stop: &AtomicBool,
        opts: RunOptions,
        on: &mut dyn FnMut(RunEvent),
    ) -> Result<()> {
        let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(e) = res {
                let _ = tx.send(e.paths);
            }
        })
        .map_err(|e| Error::Message(format!("could not watch for changes: {e}")))?;
        let mut watched: Vec<PathBuf> = Vec::new();
        let mut dirty: HashSet<String> = HashSet::new();
        let mut last_poll: Option<Instant> = None;
        let mut last_full: Option<Instant> = None;
        let mut paused: Option<String> = None;
        let mut now = opts.now;
        // The folders as last looked at, to notice when another device changes their settings.
        let mut known: Vec<FolderRow> = Vec::new();
        let mut retry: HashMap<String, Instant> = HashMap::new();

        while !stop.load(Ordering::Relaxed) {
            let why = if std::mem::take(&mut now) {
                None
            } else {
                self.pause_reason(&opts)
            };
            if why != paused {
                on(RunEvent::Paused(why.as_deref()));
                if why.is_none() {
                    last_poll = None; // catch up at once
                }
                paused = why;
            }
            if paused.is_some() {
                let until = Instant::now() + opts.poll.min(Duration::from_secs(60));
                while !stop.load(Ordering::Relaxed) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(500));
                }
                // Changes seen meanwhile are picked up by the full sync after the pause.
                while rx.try_recv().is_ok() {}
                dirty.insert(String::new());
                continue;
            }
            let folders = match self.my_folders() {
                Ok(f) => f.into_iter().filter(|f| !f.paused).collect::<Vec<_>>(),
                Err(e) => {
                    on(RunEvent::Failed {
                        root: "",
                        error: &e,
                    });
                    Vec::new()
                }
            };

            // Watch exactly the folders there are now.
            let want: Vec<PathBuf> = folders.iter().map(|f| PathBuf::from(&f.path)).collect();
            for p in watched.iter().filter(|p| !want.contains(p)) {
                let _ = watcher.unwatch(p);
            }
            watched.retain(|p| want.contains(p));
            for p in &want {
                if !watched.contains(p) && p.is_dir() {
                    match watcher.watch(p, RecursiveMode::Recursive) {
                        Ok(()) => {
                            watched.push(p.clone());
                            dirty.insert(String::new()); // first look at a newly watched folder
                        }
                        Err(e) => {
                            let root = folders
                                .iter()
                                .find(|f| Path::new(&f.path) == p.as_path())
                                .map_or("", |f| f.root.as_str());
                            let err = crate::Error::Message(format!(
                                "live watching unavailable ({e}); Kosha will still sync on schedule"
                            ));
                            on(RunEvent::Failed { root, error: &err });
                            // Avoid repeating the same error every loop tick.
                            watched.push(p.clone());
                        }
                    }
                }
            }

            // Did another device change something?
            if last_poll.is_none_or(|t| t.elapsed() >= opts.poll) {
                last_poll = Some(Instant::now());
                self.poll(on);
            }
            // Not only right after asking: a sync of one folder hears about the others too.
            // Most rows that arrive (a long upload elsewhere) are no reason to scan everything.
            let mut behind = self.behind().unwrap_or_default();
            behind.retain(|r| !retry.contains_key(r));
            dirty.extend(behind);
            let due = |t: &Instant| *t <= Instant::now();
            dirty.extend(retry.iter().filter(|(_, t)| due(t)).map(|(r, _)| r.clone()));
            dirty.extend(
                folders
                    .iter()
                    .filter(|f| !known.contains(f))
                    .map(|f| f.root.clone()),
            );
            known.clone_from(&folders);
            let began = Instant::now();
            let full = dirty.contains("") || last_full.is_none_or(|t| t.elapsed() >= opts.rescan);
            if full {
                last_full = Some(Instant::now());
            }
            let now = Conditions::now();
            let mut waiting: Vec<String> = Vec::new();
            for f in &folders {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if !full && !dirty.contains(&f.root) {
                    continue;
                }
                if let Some(why) = f.waits(now) {
                    on(RunEvent::Waiting { root: &f.root, why });
                    waiting.push(f.root.clone()); // still to do once it may
                    continue;
                }
                let looked = Instant::now();
                let again = match self.sync_folder(f, stop, on) {
                    Outcome::Stopped => break,
                    Outcome::Done => None,
                    Outcome::Partly => Some(RETRY_PARTS),
                    Outcome::Failed => Some(RETRY_FAILED),
                };
                retry.remove(&f.root);
                if let Some(wait) = again {
                    let wait = wait.max(looked.elapsed() * 4);
                    retry.insert(f.root.clone(), Instant::now() + wait);
                }
            }
            dirty.clear();
            // What the sync itself just wrote is not news, but what was edited meanwhile is.
            let meanwhile: HashSet<PathBuf> = rx.try_iter().flatten().collect();
            dirty.extend(self.edited(&folders, &meanwhile));
            let edits = !dirty.is_empty();
            dirty.extend(waiting);

            self.jobs(on);
            // Looking through a huge folder takes a while: rest between looks in proportion.
            let took = began.elapsed();
            let quiet = opts.quiet.max(took / 2);
            let longest = LONGEST_QUIET.max(took * 2);

            // Wait for a change, a poll, or a stop.
            let deadline = Instant::now()
                + opts
                    .poll
                    .saturating_sub(last_poll.map_or(opts.poll, |t| t.elapsed()))
                    .max(took / 2);
            let mut quiet_until: Option<Instant> = edits.then(|| Instant::now() + quiet);
            let sync_by = Instant::now() + longest;
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if quiet_until.is_some_and(|t| now >= t.min(sync_by))
                    || (quiet_until.is_none() && now >= deadline)
                {
                    break;
                }
                let wait = quiet_until
                    .unwrap_or(deadline)
                    .saturating_duration_since(now)
                    .min(Duration::from_secs(1));
                if let Ok(paths) = rx.recv_timeout(wait) {
                    for path in paths {
                        if let Some((f, _)) = interesting(&folders, &path) {
                            dirty.insert(f.root.clone());
                            quiet_until = Some(Instant::now() + quiet);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// One full pass, for a phone's background job: ask the server what changed, sync every
    /// folder that is not paused, run the clean-up and check when they are due, then return.
    /// Waiting for Wi-Fi or a charger is the job scheduler's business, not this pass's; only a
    /// pause set by hand is honoured here. Returns false if the server could not be reached, so
    /// the job can be retried sooner.
    pub fn sync_once(
        &self,
        now: Conditions,
        stop: &AtomicBool,
        on: &mut dyn FnMut(RunEvent),
    ) -> bool {
        if self.paused_until().is_some() {
            on(RunEvent::Paused(Some("paused")));
            return true;
        }
        if self.poll(on).is_none() {
            return false;
        }
        match self.my_folders() {
            Ok(folders) => {
                for f in folders.iter().filter(|f| !f.paused) {
                    if let Some(why) = f.waits(now) {
                        on(RunEvent::Waiting { root: &f.root, why });
                        continue;
                    }
                    if stop.load(Ordering::Relaxed)
                        || matches!(self.sync_folder(f, stop, on), Outcome::Stopped)
                    {
                        return true;
                    }
                }
            }
            Err(e) => on(RunEvent::Failed {
                root: "",
                error: &e,
            }),
        }
        self.jobs(on);
        true
    }

    /// Folders with a file among `paths` that is not as this device last synced it.
    fn edited(&self, folders: &[FolderRow], paths: &HashSet<PathBuf>) -> HashSet<String> {
        let mut out = HashSet::new();
        let Ok(local) = Local::open(self.home()) else {
            return out;
        };
        for path in paths {
            let Some((f, rel)) = interesting(folders, path) else {
                continue;
            };
            if out.contains(&f.root) {
                continue;
            }
            let base = local.baseline(&f.root, &rel).ok().flatten();
            let holds = || local.has_baselines_under(&f.root, &rel).unwrap_or(true);
            // A folder moved in or away is reported by itself, without the files in it.
            let differs = if path.is_dir() {
                !holds()
            } else {
                !OnDisk::matches(path, base.as_ref()) || (!path.exists() && holds())
            };
            if differs {
                out.insert(f.root.clone());
            }
        }
        out
    }

    /// Ask the server what other devices changed. Returns how many rows came in, or `None` if
    /// it could not be reached (reported as a failure).
    fn poll(&self, on: &mut dyn FnMut(RunEvent)) -> Option<usize> {
        match self.hub.sync() {
            Ok(n) => {
                self.reached_server();
                for r in [self.announce(), self.mend_lists()] {
                    if let Err(e) = r {
                        on(RunEvent::Failed {
                            root: "",
                            error: &e,
                        });
                    }
                }
                Some(n)
            }
            Err(e) => {
                on(RunEvent::Failed {
                    root: "",
                    error: &e,
                });
                None
            }
        }
    }

    /// Sync one folder and report it.
    fn sync_folder(
        &self,
        f: &crate::hub::FolderRow,
        stop: &AtomicBool,
        on: &mut dyn FnMut(RunEvent),
    ) -> Outcome {
        on(RunEvent::Syncing { root: &f.root });
        match self.sync(f, SyncOptions::default(), &mut |e| {
            let moving = match *e {
                Event::Sending { no, of } => Some((true, no, of)),
                Event::Receiving { no, of } => Some((false, no, of)),
                _ => None,
            };
            if let Some((sending, no, of)) = moving {
                on(RunEvent::Moving {
                    root: &f.root,
                    sending,
                    no,
                    of,
                });
            }
            !stop.load(Ordering::Relaxed)
        }) {
            Ok(r) => {
                // A sync talks to the server too.
                self.reached_server();
                on(RunEvent::Synced {
                    root: &f.root,
                    report: &r,
                });
                if r.failed.is_empty() {
                    Outcome::Done
                } else {
                    Outcome::Partly
                }
            }
            Err(Error::Stopped) => Outcome::Stopped,
            Err(e) => {
                on(RunEvent::Failed {
                    root: &f.root,
                    error: &e,
                });
                Outcome::Failed
            }
        }
    }

    /// The daily clean-up and the weekly check, when they are due.
    fn jobs(&self, on: &mut dyn FnMut(RunEvent)) {
        let Ok(local) = Local::open(self.home()) else {
            return;
        };
        let due = |key: &str, every: u64| {
            local
                .get(key)
                .ok()
                .flatten()
                .and_then(|v| v.parse::<u64>().ok())
                .is_none_or(|t| now_secs() >= t + every)
        };
        if due("clean", DAY) {
            match self.clean() {
                Ok(r) => {
                    let _ = local.set("clean", &now_secs().to_string());
                    on(RunEvent::Cleaned(&r));
                }
                Err(e) => {
                    // Again in an hour, not at every turn.
                    let _ = local.set("clean", &(now_secs() - DAY + 3600).to_string());
                    on(RunEvent::Failed {
                        root: "",
                        error: &e,
                    });
                }
            }
        }
        if due("check", 7 * DAY) {
            match self.verify(
                VerifyOptions {
                    deep: false,
                    sample: Some(CHECK_SAMPLE),
                },
                &mut |_| true,
            ) {
                Ok(r) => {
                    let _ = local.set("check", &now_secs().to_string());
                    on(RunEvent::Checked(&r));
                }
                Err(e) => {
                    let _ = local.set("check", &(now_secs() - 7 * DAY + 3600).to_string());
                    on(RunEvent::Failed {
                        root: "",
                        error: &e,
                    });
                }
            }
        }
    }
}
