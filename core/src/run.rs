//! The background loop behind `kosha run` and the app.
//!
//! It syncs each of this device's folders when something in it changes (a file watcher), when
//! another device changed the index (checked every `poll`), and at least every `rescan` in case
//! the watcher missed something. Once a day it cleans up; once a week it checks a sample of
//! packs on the storage server.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};

use crate::engine::{
    CleanReport, Event, Kosha, SyncOptions, SyncReport, TRASH, VerifyOptions, VerifyReport,
};
use crate::hub::Conditions;
use crate::local::Local;
use crate::{Error, Result, now_secs};

const DAY: u64 = 24 * 3600;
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
            poll: Duration::from_secs(120),
            quiet: Duration::from_secs(3),
            rescan: Duration::from_secs(30 * 60),
            pause_on_battery: false,
            pause_on_metered: true,
            now: false,
        }
    }
}

/// A change the watcher reported that a sync should look at (not Kosha's own trash or
/// temporary files).
fn interesting(dir: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(dir) else {
        return false;
    };
    let mut parts = rel.components();
    if parts.next().is_some_and(|c| c.as_os_str() == TRASH) {
        return false;
    }
    !path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(".kosha-tmp-"))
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
                if !watched.contains(p)
                    && p.is_dir()
                    && watcher.watch(p, RecursiveMode::Recursive).is_ok()
                {
                    watched.push(p.clone());
                    dirty.insert(String::new()); // first look at a newly watched folder
                }
            }

            // Did another device change something?
            if last_poll.is_none_or(|t| t.elapsed() >= opts.poll) {
                last_poll = Some(Instant::now());
                if self.poll(on).is_some_and(|n| n > 0) {
                    dirty.insert(String::new());
                }
            }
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
                if !self.sync_folder(f, stop, on) {
                    break;
                }
            }
            dirty.clear();
            dirty.extend(waiting);
            // What the sync itself just wrote is not news.
            while rx.try_recv().is_ok() {}

            self.jobs(on);

            // Wait for a change, a poll, or a stop.
            let deadline = Instant::now()
                + opts
                    .poll
                    .saturating_sub(last_poll.map_or(opts.poll, |t| t.elapsed()));
            let mut quiet_until: Option<Instant> = None;
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                if quiet_until.is_some_and(|t| now >= t)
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
                        if let Some(f) = folders.iter().find(|f| path.starts_with(&f.path))
                            && interesting(Path::new(&f.path), &path)
                        {
                            dirty.insert(f.root.clone());
                            quiet_until = Some(Instant::now() + opts.quiet);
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
                    if stop.load(Ordering::Relaxed) || !self.sync_folder(f, stop, on) {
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

    /// Ask the server what other devices changed. Returns how many rows came in, or `None` if
    /// it could not be reached (reported as a failure).
    fn poll(&self, on: &mut dyn FnMut(RunEvent)) -> Option<usize> {
        match self.hub.sync() {
            Ok(n) => {
                self.reached_server();
                if let Err(e) = self.announce() {
                    on(RunEvent::Failed {
                        root: "",
                        error: &e,
                    });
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

    /// Sync one folder and report it. Returns false if `stop` interrupted it.
    fn sync_folder(
        &self,
        f: &crate::hub::FolderRow,
        stop: &AtomicBool,
        on: &mut dyn FnMut(RunEvent),
    ) -> bool {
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
                true
            }
            Err(Error::Stopped) => false,
            Err(e) => {
                on(RunEvent::Failed {
                    root: &f.root,
                    error: &e,
                });
                true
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
                Err(e) => on(RunEvent::Failed {
                    root: "",
                    error: &e,
                }),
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
                Err(e) => on(RunEvent::Failed {
                    root: "",
                    error: &e,
                }),
            }
        }
    }
}
