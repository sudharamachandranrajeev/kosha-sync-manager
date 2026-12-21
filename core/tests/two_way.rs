//! Two devices syncing one folder both ways: edits, renames, deletions, conflicts, rules,
//! held mass deletions, old versions, clean-up, and the background loop.
//!
//! Same needs as `round_trip.rs`:
//! `cargo test -p kosha-core --test two_way -- --ignored --nocapture`.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::*;
use kosha_core::engine::{
    DROP_GRACE, Event, Kosha, RETENTION, SyncOptions, SyncReport, TRASH, VerifyOptions,
};
use kosha_core::hub::{Conditions, FolderRow, Mode, Rule};
use kosha_core::run::{RunEvent, RunOptions};

fn quiet() -> impl FnMut(&Event) -> bool {
    |_| true
}

fn sync_with(k: &Kosha, opts: SyncOptions) -> SyncReport {
    let f = k.my_folders().unwrap().remove(0);
    let r = k.sync(&f, opts, &mut quiet()).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    r
}

fn sync(k: &Kosha) -> SyncReport {
    sync_with(k, SyncOptions::default())
}

/// The folder without Kosha's trash.
fn files(dir: &Path) -> Vec<(String, String)> {
    snapshot(dir)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(&format!("{TRASH}/")))
        .map(|(p, (h, _, _))| (p, h))
        .collect()
}

/// Contents of every file in the folder's trash.
fn trashed(dir: &Path) -> Vec<Vec<u8>> {
    walkdir::WalkDir::new(dir.join(TRASH))
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| std::fs::read(e.path()).unwrap())
        .collect()
}

fn set_rules(k: &Kosha, rules: Vec<Rule>) {
    let mut f = k.my_folders().unwrap().remove(0);
    f.rules = rules;
    k.set_folder(f).unwrap();
}

/// Kernel file times tick coarsely: wait so an edit gets a new time.
fn tick() {
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
#[ignore]
fn two_devices_sync_both_ways() {
    let (td_url, td_key, script) = needs();
    let server = start_server(&script);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (da, db) = (tmp.path().join("tree-a"), tmp.path().join("tree-b"));
    let a = device(&tmp.path().join("home-a"));
    let b = device(&tmp.path().join("home-b"));
    a.hub
        .sign_up(&server.url, EMAIL, PASSWORD, &server.setup)
        .unwrap();
    b.hub.sign_in(&server.url, EMAIL, PASSWORD).unwrap();
    a.connect(&td_url, &td_key).unwrap();
    let root = format!("w{}", std::process::id());
    for (k, d) in [(&a, &da), (&b, &db)] {
        std::fs::create_dir_all(d).unwrap();
        k.set_folder(FolderRow {
            device: String::new(),
            root: root.clone(),
            path: d.to_string_lossy().into_owned(),
            mode: Mode::Both,
            rules: Vec::new(),
            paused: false,
            ..Default::default()
        })
        .unwrap();
    }
    b.hub.sync().unwrap();
    assert_eq!(
        b.all_folders().unwrap().len(),
        2,
        "each device sees both folders"
    );

    // New files on A reach B.
    write(&da, "docs/a.txt", b"a1");
    write(&da, "docs/b.txt", b"b1");
    write(&da, "media/pic.bin", &noise(3 << 20, 5));
    for i in 0..25 {
        write(
            &da,
            &format!("many/{i}.txt"),
            format!("file {i}").as_bytes(),
        );
    }
    assert_eq!(sync(&a).sent_new, 28);
    assert_eq!(sync(&b).received, 28);
    let log = b.activity(Some(&root), 100).unwrap();
    assert_eq!(log.len(), 28, "B's activity log lists each received file");
    assert!(
        log.iter()
            .all(|e| e.kind == kosha_core::engine::ChangeKind::Received)
    );
    assert!(b.last_synced(&root).unwrap().is_some());
    assert_eq!(files(&da), files(&db));
    let r = sync(&a);
    assert_eq!(
        (r.sent_new, r.received, r.same),
        (0, 0, 28),
        "nothing to do: {r:?}"
    );

    // An edit on B reaches A; A's old copy goes to its trash and stays in Kosha's history.
    tick();
    write(&db, "docs/a.txt", b"a2 from B");
    assert_eq!(sync(&b).sent_changed, 1);
    let r = sync(&a);
    assert_eq!(r.received, 1, "{r:?}");
    assert_eq!(std::fs::read(da.join("docs/a.txt")).unwrap(), b"a2 from B");
    assert_eq!(trashed(&da), vec![b"a1".to_vec()]);
    let h = a.history(&root, "docs/a.txt").unwrap();
    assert_eq!(h.len(), 2, "{h:?}");
    let back = tmp.path().join("a-old.txt");
    a.restore(&h[1], &back).unwrap();
    assert_eq!(std::fs::read(&back).unwrap(), b"a1");
    assert!(a.restore(&h[1], &back).is_err(), "restore never overwrites");

    // A rename on A: nothing is uploaded again, and B copies the file it already has.
    std::fs::create_dir_all(da.join("archive")).unwrap();
    std::fs::rename(da.join("media/pic.bin"), da.join("archive/pic.bin")).unwrap();
    let r = sync(&a);
    assert_eq!((r.sent_new, r.sent_deleted), (1, 1), "{r:?}");
    assert!(
        r.bytes_sent < (64 << 10),
        "the moved file's chunks are already stored: {r:?}"
    );
    let r = sync(&b);
    assert_eq!((r.received, r.copied_here, r.trashed), (1, 1, 1), "{r:?}");
    assert!(r.bytes_fetched < (64 << 10), "{r:?}");
    assert!(!db.join("media").exists(), "the emptied folder is removed");
    assert_eq!(files(&da), files(&db));

    // A deletion on B: A's copy goes to its trash.
    std::fs::remove_file(db.join("docs/b.txt")).unwrap();
    assert_eq!(sync(&b).sent_deleted, 1);
    assert_eq!(sync(&a).trashed, 1);
    assert!(!da.join("docs/b.txt").exists());
    assert!(trashed(&da).contains(&b"b1".to_vec()));

    // Both edit one file: B keeps its own and A's goes beside it; then both devices agree.
    tick();
    write(&da, "docs/a.txt", b"a3 from A");
    sync(&a);
    write(&db, "docs/a.txt", b"a3 from B, longer");
    let r = sync(&b);
    assert_eq!((r.conflicts.len(), r.sent_changed), (1, 1), "{r:?}");
    assert_eq!(
        std::fs::read(db.join("docs/a.txt")).unwrap(),
        b"a3 from B, longer"
    );
    // The copy is a new file here, sent on the next sync (the watcher starts it in `run`).
    assert_eq!(sync(&b).sent_new, 1);
    let r = sync(&a);
    assert_eq!(r.received, 2, "B's version and the copy of A's: {r:?}");
    assert_eq!(files(&da), files(&db));
    let copy: Vec<_> = files(&da)
        .into_iter()
        .filter(|(p, _)| p.contains("kosha-conflict"))
        .collect();
    assert_eq!(copy.len(), 1);
    assert_eq!(std::fs::read(da.join(&copy[0].0)).unwrap(), b"a3 from A");
    let r = sync(&b);
    assert_eq!(
        (r.sent_new, r.sent_changed, r.received, r.conflicts.len()),
        (0, 0, 0, 0),
        "settled: {r:?}"
    );

    // Rules on B: `private` stays here, `inbox` only comes in.
    set_rules(
        &b,
        vec![
            Rule {
                path: "private".into(),
                mode: Mode::Off,
            },
            Rule {
                path: "inbox".into(),
                mode: Mode::Receive,
            },
        ],
    );
    write(&db, "private/secret.txt", b"mine");
    write(&db, "inbox/from-b.txt", b"not sent");
    write(&da, "inbox/from-a.txt", b"comes in");
    write(&da, "private/from-a.txt", b"not taken");
    sync(&a);
    let r = sync(&b);
    assert_eq!((r.sent_new, r.received), (0, 1), "{r:?}");
    assert_eq!(
        std::fs::read(db.join("inbox/from-a.txt")).unwrap(),
        b"comes in"
    );
    assert!(!db.join("private/from-a.txt").exists());
    sync(&a);
    assert!(!da.join("private/secret.txt").exists() && !da.join("inbox/from-b.txt").exists());
    set_rules(&b, Vec::new());
    // B drops its private file (never sent) and, with the rules gone, takes A's.
    std::fs::remove_dir_all(db.join("private")).unwrap();
    assert_eq!(sync(&b).received, 1);

    // A wiped folder is held on the way out, and again on the way in.
    std::fs::remove_dir_all(da.join("many")).unwrap();
    let r = sync(&a);
    assert_eq!((r.held_deletes, r.sent_deleted), (25, 0), "{r:?}");
    let r = sync_with(
        &a,
        SyncOptions {
            allow_mass_delete: true,
        },
    );
    assert_eq!(r.sent_deleted, 25, "{r:?}");
    let r = sync(&b);
    assert_eq!((r.held_deletes, r.trashed), (25, 0), "{r:?}");
    assert!(db.join("many/0.txt").exists());
    let r = sync_with(
        &b,
        SyncOptions {
            allow_mass_delete: true,
        },
    );
    assert_eq!(r.trashed, 25, "{r:?}");
    assert_eq!(files(&da), files(&db));

    // Clean-up keeps everything younger than the retention window.
    let c = a.clean().unwrap();
    assert_eq!(
        (c.versions_dropped, c.deletions_dropped, c.packs_dropped),
        (0, 0, 0),
        "{c:?}"
    );
    let v = b
        .verify(
            VerifyOptions {
                deep: true,
                sample: None,
            },
            &mut quiet(),
        )
        .unwrap();
    assert!(v.packs_bad.is_empty() && v.files_bad.is_empty(), "{v:?}");

    // The background loop on A picks up a change by itself; B's loop brings it in.
    let stop = AtomicBool::new(false);
    let opts = RunOptions {
        poll: Duration::from_secs(1),
        quiet: Duration::from_millis(300),
        rescan: Duration::from_secs(60),
        pause_on_battery: false,
        pause_on_metered: false,
        now: false,
    };
    std::thread::scope(|s| {
        for k in [&a, &b] {
            let stop = &stop;
            s.spawn(move || {
                k.run(stop, opts, &mut |e| {
                    if let RunEvent::Failed { root, error } = e {
                        eprintln!("run: {root}: {error}");
                    }
                })
                .unwrap()
            });
        }
        std::thread::sleep(Duration::from_secs(2));
        write(&da, "live/new.txt", b"written while running");
        let t = Instant::now();
        while !db.join("live/new.txt").exists() && t.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(200));
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(
        std::fs::read(db.join("live/new.txt")).unwrap(),
        b"written while running"
    );
    assert_eq!(files(&da), files(&db));

    // Each running device recorded its name; a rename made on one reaches the other.
    let (ida, idb) = (a.hub.device_id().unwrap(), b.hub.device_id().unwrap());
    let seen = b.hub.devices().unwrap();
    assert!(
        seen.contains_key(&ida) && seen.contains_key(&idb),
        "{seen:?}"
    );
    assert_eq!(b.device_name(), kosha_core::device::this_device_name());
    a.rename_device("laptop A").unwrap();
    a.hub.sync().unwrap();
    b.hub.sync().unwrap();
    let names = b.hub.devices().unwrap();
    assert_eq!(
        kosha_core::device::name_for(&names, &idb, &ida[..6]),
        "laptop A"
    );

    // Paused, the loop waits; asked to sync now, it syncs once first and then waits again.
    a.pause_until(kosha_core::now_secs() + 3600).unwrap();
    write(&da, "live/asked.txt", b"sent on request");
    let mut seen = Vec::new();
    let stop = AtomicBool::new(false);
    a.run(&stop, RunOptions { now: true, ..opts }, &mut |e| match e {
        RunEvent::Synced { root, .. } => seen.push(format!("synced {root}")),
        RunEvent::Paused(Some(_)) => {
            seen.push("paused".into());
            stop.store(true, Ordering::Relaxed);
        }
        _ => {}
    })
    .unwrap();
    assert_eq!(seen.last().map(String::as_str), Some("paused"), "{seen:?}");
    assert!(seen.iter().any(|s| s.starts_with("synced")), "{seen:?}");
    a.pause_until(0).unwrap();
    sync(&b);
    assert_eq!(
        std::fs::read(db.join("live/asked.txt")).unwrap(),
        b"sent on request"
    );

    // A phone's background job: one pass each, then return.
    write(&da, "live/once.txt", b"one pass");
    let stop = AtomicBool::new(false);
    assert!(a.sync_once(Conditions::default(), &stop, &mut |_| {}));
    let mut synced = 0;
    assert!(b.sync_once(Conditions::default(), &stop, &mut |e| {
        if let RunEvent::Synced { .. } = e {
            synced += 1
        }
    }));
    assert_eq!(synced, 1);
    assert_eq!(
        std::fs::read(db.join("live/once.txt")).unwrap(),
        b"one pass"
    );
    // Paused by hand, a pass does nothing.
    b.pause_until(kosha_core::now_secs() + 60).unwrap();
    let mut events = Vec::new();
    assert!(b.sync_once(Conditions::default(), &stop, &mut |e| {
        events.push(matches!(e, RunEvent::Paused(Some(_))))
    }));
    assert_eq!(events, [true]);
    b.pause_until(0).unwrap();
    // "Only on Wi-Fi": on mobile data the folder waits, and syncs once on Wi-Fi.
    let mut f = b.my_folders().unwrap().remove(0);
    f.wifi_only = true;
    b.set_folder(f.clone()).unwrap();
    write(&da, "live/later.txt", b"on wi-fi");
    sync(&a);
    let data = Conditions {
        metered: true,
        on_battery: false,
    };
    let mut why = None;
    assert!(b.sync_once(data, &stop, &mut |e| {
        if let RunEvent::Waiting { why: w, .. } = e {
            why = Some(w)
        }
    }));
    assert_eq!(why, Some("waiting for Wi-Fi"));
    assert!(!db.join("live/later.txt").exists());
    assert!(b.sync_once(Conditions::default(), &stop, &mut |_| {}));
    assert!(db.join("live/later.txt").exists());
    f.wifi_only = false;
    b.set_folder(f).unwrap();

    // Browsing reads the index; a file or a whole sub-folder can be saved anywhere.
    let top = b.list(&root, "").unwrap();
    assert!(top.iter().any(|e| e.dir && e.name == "live"), "{top:?}");
    let live = b.list(&root, "live/").unwrap();
    assert!(
        live.iter()
            .any(|e| !e.dir && e.name == "once.txt" && e.size == 8 && !e.device.is_empty()),
        "{live:?}"
    );
    let kept = tmp.path().join("kept");
    let r = b
        .fetch(&root, "live/once.txt", &kept.join("one.txt"))
        .unwrap();
    assert_eq!(r.written, 1);
    assert_eq!(std::fs::read(kept.join("one.txt")).unwrap(), b"one pass");
    let n = live.iter().filter(|e| !e.dir).count();
    let r = b.fetch(&root, "live", &kept.join("live")).unwrap();
    assert_eq!((r.written, r.already), (n, 0));
    assert_eq!(
        std::fs::read(kept.join("live/once.txt")).unwrap(),
        b"one pass"
    );
    // Again: nothing to do. A different file in the way is kept; the copy goes beside it.
    let r = b.fetch(&root, "live", &kept.join("live")).unwrap();
    assert_eq!((r.written, r.already), (0, n));
    std::fs::write(kept.join("one.txt"), b"mine").unwrap();
    b.fetch(&root, "live/once.txt", &kept.join("one.txt"))
        .unwrap();
    assert_eq!(std::fs::read(kept.join("one.txt")).unwrap(), b"mine");
    assert_eq!(
        std::fs::read(kept.join("one (2).txt")).unwrap(),
        b"one pass"
    );
    assert!(b.fetch(&root, "no/such", &kept.join("x")).is_err());

    // Past the retention window, old versions and deletions go; unused packs are marked first
    // and removed only by a later clean-up. Everything live still comes down intact.
    let later = kosha_core::now_secs() + RETENTION + 1;
    let c = a.clean_at(later).unwrap();
    assert!(
        c.versions_dropped >= 3 && c.deletions_dropped >= 27,
        "{c:?}"
    );
    assert!(c.packs_marked >= 1 && c.packs_dropped == 0, "{c:?}");
    assert_eq!(a.history(&root, "docs/a.txt").unwrap().len(), 1);
    let c = b.clean_at(later + DROP_GRACE).unwrap();
    assert!(
        c.packs_dropped >= 1 && c.packs_kept == 0 && c.bytes_freed > 0,
        "{c:?}"
    );
    let v = b
        .verify(
            VerifyOptions {
                deep: true,
                sample: None,
            },
            &mut quiet(),
        )
        .unwrap();
    assert!(v.packs_bad.is_empty() && v.files_bad.is_empty(), "{v:?}");
    let dc = tmp.path().join("tree-c");
    let r = b.pull(&root, &dc, &mut quiet()).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(
        files(&dc),
        files(&da),
        "a fresh copy from what is left matches"
    );
    drop(server);
}

/// A small seeded random source (xorshift), so a failing soak can be replayed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// One random change in `dir`: a new file, an edit, a deletion or a rename. Names come from a
/// small set both devices share, so they often collide. Returns the hash of what it wrote.
fn random_change(rng: &mut Rng, dir: &Path, tag: &str, n: usize) -> String {
    let have: Vec<String> = files(dir).into_iter().map(|(p, _)| p).collect();
    let body = format!("{tag} change {n} {}", "x".repeat(rng.below(200)));
    match (rng.below(4), have.is_empty()) {
        (0, _) | (_, true) => {
            let name = format!("d{}/f{}.txt", rng.below(3), rng.below(8));
            write(dir, &name, body.as_bytes());
        }
        (1, false) => write(dir, &have[rng.below(have.len())], body.as_bytes()),
        (2, false) => std::fs::remove_file(dir.join(&have[rng.below(have.len())])).unwrap(),
        _ => {
            let from = &have[rng.below(have.len())];
            let to = dir.join(format!("d{}/m{}.txt", rng.below(3), rng.below(8)));
            if !to.exists() {
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::rename(dir.join(from), to).unwrap();
            }
        }
    }
    blake3::hash(body.as_bytes()).to_hex().to_string()
}

/// Everything findable for a folder: its files, its trash.
fn all_contents(dir: &Path) -> std::collections::HashSet<String> {
    snapshot(dir).into_values().map(|(h, _, _)| h).collect()
}

/// Random edits, renames, deletions and conflicts on two devices, synced in random order.
/// Nothing a device held when it synced may be lost (it stays in a folder, a trash, or
/// Kosha's history), and no file may hold anything nobody wrote. `KOSHA_SOAK_ROUNDS` and
/// `KOSHA_SOAK_SEED` make it longer or replay one run.
#[test]
#[ignore]
fn two_devices_random_soak() {
    let rounds: usize = std::env::var("KOSHA_SOAK_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let seed: u64 = std::env::var("KOSHA_SOAK_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(kosha_core::now_secs);
    eprintln!("soak: {rounds} rounds, KOSHA_SOAK_SEED={seed}");
    let mut rng = Rng(seed | 1);
    let (td_url, td_key, script) = needs();
    let server = start_server(&script);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (da, db) = (tmp.path().join("tree-a"), tmp.path().join("tree-b"));
    let a = device(&tmp.path().join("home-a"));
    let b = device(&tmp.path().join("home-b"));
    a.hub
        .sign_up(&server.url, EMAIL, PASSWORD, &server.setup)
        .unwrap();
    b.hub.sign_in(&server.url, EMAIL, PASSWORD).unwrap();
    a.connect(&td_url, &td_key).unwrap();
    let root = format!("s{}", std::process::id());
    for (k, d) in [(&a, &da), (&b, &db)] {
        std::fs::create_dir_all(d).unwrap();
        k.set_folder(FolderRow {
            device: String::new(),
            root: root.clone(),
            path: d.to_string_lossy().into_owned(),
            mode: Mode::Both,
            rules: Vec::new(),
            paused: false,
            ..Default::default()
        })
        .unwrap();
    }
    let devices = [(&a, &da, "A"), (&b, &db, "B")];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut written: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut conflicts = 0;
    let mut n = 0;
    for _ in 0..rounds {
        tick();
        for (_, dir, tag) in devices {
            for _ in 0..rng.below(4) {
                n += 1;
                written.insert(random_change(&mut rng, dir, tag, n));
            }
        }
        // Now and then both edit the same file before either syncs.
        let shared: Vec<String> = files(&da)
            .into_iter()
            .map(|(p, _)| p)
            .filter(|p| db.join(p).is_file())
            .collect();
        if !shared.is_empty() && rng.below(4) == 0 {
            let p = &shared[rng.below(shared.len())];
            for (_, dir, tag) in devices {
                n += 1;
                let body = format!("{tag} both edit {n}");
                write(dir, p, body.as_bytes());
                written.insert(blake3::hash(body.as_bytes()).to_hex().to_string());
            }
        }
        let first = rng.below(2);
        for i in [first, 1 - first] {
            let (k, dir, _) = devices[i];
            seen.extend(files(dir).into_iter().map(|(_, h)| h));
            let r = sync(k);
            assert_eq!(r.held_deletes, 0, "{r:?}");
            conflicts += r.conflicts.len();
        }
    }
    // Settle: conflict copies made in the last round still have to travel.
    for _ in 0..4 {
        let (ra, rb) = (sync(&a), sync(&b));
        let moved =
            |r: &SyncReport| r.sent_new + r.sent_changed + r.sent_deleted + r.received + r.trashed;
        if moved(&ra) + moved(&rb) == 0 {
            break;
        }
    }
    assert_eq!(files(&da), files(&db), "both devices end the same");

    let mut kept = all_contents(&da);
    kept.extend(all_contents(&db));
    kosha_core::local::Local::open(a.home())
        .unwrap()
        .for_each_index_row(None, |r| {
            kept.insert(r.hash);
            Ok(())
        })
        .unwrap();
    kept.extend(a.hub.versions().unwrap().into_values().map(|v| v.file.hash));
    let lost: Vec<_> = seen.iter().filter(|h| !kept.contains(*h)).collect();
    assert!(
        lost.is_empty(),
        "{} contents lost (seed {seed})",
        lost.len()
    );
    let strange = kept.iter().filter(|h| !written.contains(*h)).count();
    assert_eq!(
        strange, 0,
        "a file holds something nobody wrote (seed {seed})"
    );
    let v = a
        .verify(
            VerifyOptions {
                deep: true,
                sample: None,
            },
            &mut quiet(),
        )
        .unwrap();
    assert!(v.packs_bad.is_empty() && v.files_bad.is_empty(), "{v:?}");
    eprintln!(
        "soak: {n} changes, {conflicts} conflicts, {} contents kept, none lost",
        seen.len()
    );
    drop(server);
}

/// A phone's camera folder in Upload mode, beside a laptop syncing both ways: a burst of photos
/// all arrive once; photos from before "from now on" stay out; deleting on either side sends
/// nothing; the laptop's own files never land on the phone.
#[test]
#[ignore]
fn camera_folder_uploads_only() {
    let (td_url, td_key, script) = needs();
    let server = start_server(&script);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (cam, lap) = (tmp.path().join("camera"), tmp.path().join("laptop"));
    let phone = device(&tmp.path().join("home-phone"));
    let laptop = device(&tmp.path().join("home-laptop"));
    phone
        .hub
        .sign_up(&server.url, EMAIL, PASSWORD, &server.setup)
        .unwrap();
    laptop.hub.sign_in(&server.url, EMAIL, PASSWORD).unwrap();
    phone.connect(&td_url, &td_key).unwrap();
    let root = format!("c{}", std::process::id());
    std::fs::create_dir_all(&cam).unwrap();
    std::fs::create_dir_all(&lap).unwrap();

    // A photo taken last year, before the folder was added.
    write(&cam, "DCIM/old.jpg", b"last year");
    let year_ago = std::time::SystemTime::now() - Duration::from_secs(365 * 86400);
    std::fs::File::options()
        .write(true)
        .open(cam.join("DCIM/old.jpg"))
        .unwrap()
        .set_modified(year_ago)
        .unwrap();
    let since = kosha_core::now_secs() - 60;
    phone
        .set_folder(FolderRow {
            root: root.clone(),
            path: cam.to_string_lossy().into_owned(),
            mode: Mode::Upload,
            since: Some(since),
            ..Default::default()
        })
        .unwrap();
    laptop
        .set_folder(FolderRow {
            root: root.clone(),
            path: lap.to_string_lossy().into_owned(),
            mode: Mode::Both,
            ..Default::default()
        })
        .unwrap();

    // A burst of 200 photos all arrive, and a second pass sends none of them again.
    for i in 0..200 {
        write(&cam, &format!("DCIM/IMG_{i:04}.jpg"), &noise(2000, i));
    }
    let r = sync(&phone);
    assert_eq!(r.sent_new, 200, "{r:?}");
    let r = sync(&phone);
    assert_eq!((r.sent_new, r.sent_changed), (0, 0), "{r:?}");
    // The laptop hears how far the big transfer has got: each file once, out of 200.
    let mut moving = Vec::new();
    assert!(
        laptop.sync_once(Conditions::default(), &AtomicBool::new(false), &mut |e| {
            if let RunEvent::Moving {
                sending, no, of, ..
            } = e
            {
                moving.push((sending, no, of));
            }
        })
    );
    assert_eq!(
        moving,
        (1..=200).map(|no| (false, no, 200)).collect::<Vec<_>>()
    );
    assert_eq!(files(&lap).len(), 200, "the burst, and not the old photo");
    assert!(!lap.join("DCIM/old.jpg").exists());

    // Deleting a photo on the phone leaves it in Kosha.
    std::fs::remove_file(cam.join("DCIM/IMG_0000.jpg")).unwrap();
    let r = sync(&phone);
    assert_eq!(r.sent_deleted, 0, "{r:?}");
    sync(&laptop);
    assert!(lap.join("DCIM/IMG_0000.jpg").exists());

    // A photo deleted on the laptop stays on the phone and is not sent again.
    std::fs::remove_file(lap.join("DCIM/IMG_0001.jpg")).unwrap();
    sync(&laptop);
    let r = sync(&phone);
    assert_eq!((r.sent_new, r.sent_changed, r.trashed), (0, 0, 0), "{r:?}");
    assert!(cam.join("DCIM/IMG_0001.jpg").exists());
    sync(&laptop);
    assert!(!lap.join("DCIM/IMG_0001.jpg").exists());

    // The laptop's own files never land on the phone.
    write(&lap, "notes.txt", b"laptop only");
    sync(&laptop);
    let r = sync(&phone);
    assert_eq!(r.received, 0, "{r:?}");
    assert!(!cam.join("notes.txt").exists());

    // An older photo the phone has never sent stays out; a new one goes.
    write(&cam, "DCIM/new.jpg", b"just taken");
    let r = sync(&phone);
    assert_eq!(r.sent_new, 1, "{r:?}");
    sync(&laptop);
    assert!(lap.join("DCIM/new.jpg").exists() && !lap.join("DCIM/old.jpg").exists());
}

#[test]
#[ignore]
fn backup_everything_sync_selected() {
    let (td_url, td_key, script) = needs();
    let server = start_server(&script);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (da, db) = (tmp.path().join("tree-a"), tmp.path().join("tree-b"));
    let a = device(&tmp.path().join("home-a"));
    let b = device(&tmp.path().join("home-b"));
    a.hub
        .sign_up(&server.url, EMAIL, PASSWORD, &server.setup)
        .unwrap();
    b.hub.sign_in(&server.url, EMAIL, PASSWORD).unwrap();
    a.connect(&td_url, &td_key).unwrap();
    let root = format!("s{}", std::process::id());
    for (k, d) in [(&a, &da), (&b, &db)] {
        std::fs::create_dir_all(d).unwrap();
        k.set_folder(FolderRow {
            root: root.clone(),
            path: d.to_string_lossy().into_owned(),
            mode: Mode::Both,
            ..Default::default()
        })
        .unwrap();
    }
    b.hub.sync().unwrap();

    // Everything is backed up, except files that only exist while a program runs. What syncs
    // to each device is that device's choice: packages and build output stay unticked.
    for k in [&a, &b] {
        let mut f = k.my_folders().unwrap().remove(0);
        f.skip = kosha_core::skip::default_skip();
        k.set_folder(f).unwrap();
    }
    write(&da, "code/app/node_modules/x/index.js", b"dep");
    write(&da, "code/target/debug/app", b"build a");
    write(&da, "code/.env", b"TOKEN=1");
    write(&da, "code/.git/HEAD", b"ref: refs/heads/main");
    write(&da, "code/.git/index.lock", b"busy");
    write(&da, "code/src/main.rs", b"fn main() {}");
    let r = sync(&a);
    assert_eq!(r.sent_new, 5, "all but the git lock: {r:?}");
    let r = sync(&b);
    assert_eq!(r.received, 3, "HEAD, main.rs and the secret: {r:?}");
    assert!(db.join("code/.git/HEAD").exists() && db.join("code/.env").exists());
    for left in [
        "code/app/node_modules",
        "code/target",
        "code/.git/index.lock",
    ] {
        assert!(!db.join(left).exists(), "{left} is not synced to B");
    }

    // B's own build output at the same path: the last one sent is the one in the backup, and
    // neither device's copy is touched.
    write(&db, "code/target/debug/app", b"build b");
    let r = sync(&b);
    assert_eq!((r.sent_changed + r.sent_new, r.received), (1, 0), "{r:?}");
    assert_eq!(sync(&a).received, 0);
    assert_eq!(
        std::fs::read(da.join("code/target/debug/app")).unwrap(),
        b"build a"
    );

    // B ticks A's packages: they come over, and from then on follow A.
    let mut f = b.my_folders().unwrap().remove(0);
    f.set_synced(
        "/code/app/node_modules",
        "code/app/node_modules/x/index.js",
        true,
    );
    b.set_folder(f).unwrap();
    assert_eq!(sync(&b).received, 1);
    std::fs::remove_dir_all(da.join("code/app")).unwrap();
    assert_eq!(sync(&a).sent_deleted, 1, "a delete leaves the backup too");
    assert_eq!(sync(&b).trashed, 1);
    assert!(!db.join("code/app/node_modules/x/index.js").exists());

    // A deletes its build output: B's newer copy stays in the backup. Once B deletes its own,
    // the backup lets it go.
    std::fs::remove_dir_all(da.join("code/target")).unwrap();
    assert_eq!(sync(&a).sent_deleted, 0);
    std::fs::remove_dir_all(db.join("code/target")).unwrap();
    assert_eq!(sync(&b).sent_deleted, 1);
    drop(server);
}
