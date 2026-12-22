//! What goes wrong between two laptops in real life: a crash halfway, clocks that disagree,
//! both changing a file at once, an edit while a sync runs, a damaged list of files.
//!
//! Same needs as `round_trip.rs`:
//! `cargo test -p kosha-core --test two_laptops -- --ignored --nocapture`.

mod common;

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::*;
use kosha_core::engine::{Event, Kosha, SyncOptions, SyncReport, TRASH};
use kosha_core::hub::{FolderRow, Mode, PackRow};
use kosha_core::run::{RunEvent, RunOptions};

struct Pair {
    a: Kosha,
    b: Kosha,
    da: PathBuf,
    db: PathBuf,
    _tmp: tempfile::TempDir,
    _server: Server,
}

fn pair(tag: &str) -> Pair {
    pair_with(tag, |url| url)
}

/// With another address for the storage server, made from its own.
fn pair_with(tag: &str, storage: impl Fn(String) -> String) -> Pair {
    let (td_url, td_key, script) = needs();
    let td_url = storage(td_url);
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
    for (k, d) in [(&a, &da), (&b, &db)] {
        std::fs::create_dir_all(d).unwrap();
        k.set_folder(FolderRow {
            root: format!("{tag}{}", std::process::id()),
            path: d.to_string_lossy().into_owned(),
            mode: Mode::Both,
            ..Default::default()
        })
        .unwrap();
    }
    Pair {
        a,
        b,
        da,
        db,
        _tmp: tmp,
        _server: server,
    }
}

fn sync_with(k: &Kosha, on: &mut dyn FnMut(&Event) -> bool) -> SyncReport {
    let f = k.my_folders().unwrap().remove(0);
    let r = k.sync(&f, SyncOptions::default(), on).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    r
}

fn sync(k: &Kosha) -> SyncReport {
    sync_with(k, &mut |_| true)
}

/// Name and contents of every file, without the trash.
fn files(dir: &Path) -> Vec<(String, String)> {
    snapshot(dir)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(&format!("{TRASH}/")))
        .map(|(p, (h, _, _))| (p, h))
        .collect()
}

fn has(dir: &Path, contents: &[u8]) -> bool {
    let h = blake3::hash(contents).to_hex().to_string();
    files(dir).iter().any(|(_, x)| *x == h)
}

/// Remote ids of packs the storage server refuses to give out. After `cut:`, those it begins to
/// give out and then breaks off. `trouble`: it refuses all but small parts. `slow`: anything big
/// breaks off.
type Refused = Arc<Mutex<Vec<String>>>;

/// Stands in front of the storage server at `to`, and keeps back the contents of `refused`.
fn refusing(to: &str, refused: Refused) -> String {
    let to = to
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let (to, refused) = (to.clone(), refused.clone());
            std::thread::spawn(move || relay(conn, &to, &refused));
        }
    });
    url
}

/// One request and its answer.
fn relay(mut conn: TcpStream, to: &str, refused: &Refused) -> Option<()> {
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        conn.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let what = head.lines().next()?;
    let lower = head.to_ascii_lowercase();
    let part = lower.lines().find_map(|l| {
        let (from, to) = l.strip_prefix("range: bytes=")?.split_once('-')?;
        Some(to.trim().parse::<u64>().ok()? + 1 - from.parse::<u64>().ok()?)
    });
    let asked = part.unwrap_or(u64::MAX);
    let why = refused.lock().unwrap().iter().find_map(|r| {
        let hit = match r.as_str() {
            "trouble" => asked > 64 << 10,
            "slow" => asked > 20 << 20,
            id => what.contains(id.trim_start_matches("cut:")),
        };
        hit.then(|| r.clone())
    });
    if let Some(why) = why
        && what.starts_with("GET")
        && what.contains("/content")
    {
        let answer = if why.starts_with("cut:") || why == "slow" {
            "HTTP/1.1 200 OK\r\ncontent-length: 1000\r\nconnection: close\r\n\r\nbroken off"
        } else {
            "HTTP/1.1 500 Internal Server Error\r\nretry-after: 0\r\n\
             content-length: 0\r\nconnection: close\r\n\r\n"
        };
        return conn.write_all(answer.as_bytes()).ok();
    }
    let mut up = TcpStream::connect(to).ok()?;
    let lines = head
        .trim_end()
        .split("\r\n")
        .filter(|l| !l.to_ascii_lowercase().starts_with("connection:"));
    let mut ask: String = lines.map(|l| format!("{l}\r\n")).collect();
    ask.push_str("connection: close\r\n\r\n");
    up.write_all(ask.as_bytes()).ok()?;
    let (mut from, mut into) = (conn.try_clone().ok()?, up.try_clone().ok()?);
    std::thread::spawn(move || std::io::copy(&mut from, &mut into));
    let _ = std::io::copy(&mut up, &mut conn);
    conn.shutdown(Shutdown::Both).ok()
}

/// Where the contents of a small file, or the chunk list of a big one, are stored.
fn pack_of(k: &Kosha, path: &str) -> String {
    let root = k.my_folders().unwrap().remove(0).root;
    let local = kosha_core::local::Local::open(k.home()).unwrap();
    let row = local.index_row(&root, path).unwrap().unwrap();
    let c = row.manifest.as_ref().or(row.chunks.first()).unwrap();
    c.pack().to_string()
}

fn tick() {
    std::thread::sleep(Duration::from_millis(20));
}

/// Kosha dies right after a pack is stored, before the other laptop was told. The next sync
/// tells it, although by then nothing on this laptop looks changed.
#[test]
#[ignore]
fn a_crash_before_telling_the_other_laptop() {
    let p = pair("crash");
    write(&p.da, "first.txt", b"first");
    sync(&p.a);
    write(&p.da, "a-big.bin", &noise(66 << 20, 7));
    write(&p.da, "b-small.txt", b"small");
    let f = p.a.my_folders().unwrap().remove(0);
    let died = catch_unwind(AssertUnwindSafe(|| {
        p.a.sync(&f, SyncOptions::default(), &mut |e| {
            assert!(!matches!(e, Event::PackSent { .. }), "died here");
            true
        })
    }));
    assert!(died.is_err());
    sync(&p.b);
    sync(&p.a);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 3);
}

/// Laptop A's clock runs an hour ahead. Edits and deletions made on B after A's still win.
#[test]
#[ignore]
fn clocks_that_disagree() {
    let p = pair("clock");
    let ahead = |f: &dyn Fn()| {
        kosha_core::set_test_clock(3600);
        f();
        kosha_core::set_test_clock(0);
    };
    write(&p.da, "f.txt", b"one");
    write(&p.da, "g.txt", b"stays or goes");
    ahead(&|| drop(sync(&p.a)));
    assert_eq!(sync(&p.b).received, 2);
    tick();
    write(&p.db, "f.txt", b"two, from B");
    std::fs::remove_file(p.db.join("g.txt")).unwrap();
    sync(&p.b);
    ahead(&|| {
        let r = sync(&p.a);
        assert_eq!((r.received, r.trashed), (1, 1), "{r:?}");
    });
    assert_eq!(std::fs::read(p.da.join("f.txt")).unwrap(), b"two, from B");
    assert_eq!(files(&p.da), files(&p.db));
}

/// While A's sync runs, B changes the same files and finishes first. Nobody's edit is lost:
/// both versions end up on both laptops, and an edit beats a deletion.
#[test]
#[ignore]
fn both_change_a_file_at_once() {
    let p = pair("race");
    for f in ["edited.txt", "a-deletes.txt", "b-deletes.txt"] {
        write(&p.da, f, format!("old {f}").as_bytes());
    }
    sync(&p.a);
    assert_eq!(sync(&p.b).received, 3);
    tick();
    write(&p.da, "edited.txt", b"A's edit");
    write(&p.da, "b-deletes.txt", b"A's edit of what B deletes");
    std::fs::remove_file(p.da.join("a-deletes.txt")).unwrap();
    write(&p.db, "edited.txt", b"B's edit");
    write(&p.db, "a-deletes.txt", b"B's edit of what A deletes");
    std::fs::remove_file(p.db.join("b-deletes.txt")).unwrap();
    let mut once = false;
    let r = sync_with(&p.a, &mut |e| {
        if matches!(e, Event::Sending { .. }) && !once {
            once = true;
            sync(&p.b);
        }
        true
    });
    assert!(once);
    assert_eq!(r.conflicts.len(), 1, "{r:?}");
    for _ in 0..3 {
        sync(&p.b);
        sync(&p.a);
    }
    assert_eq!(files(&p.da), files(&p.db));
    for kept in [
        &b"A's edit"[..],
        b"B's edit",
        b"A's edit of what B deletes",
        b"B's edit of what A deletes",
    ] {
        assert!(has(&p.da, kept), "{}", String::from_utf8_lossy(kept));
    }
    assert_eq!(files(&p.da).len(), 4, "{:?}", files(&p.da));
    // And it stays settled.
    let r = sync(&p.a);
    assert_eq!(
        (r.sent_new, r.sent_changed, r.received, r.conflicts.len()),
        (0, 0, 0, 0),
        "{r:?}"
    );
}

/// `Notes.txt` becomes `notes.txt` on one laptop: one sync brings it over, on Windows too.
#[test]
#[ignore]
fn a_rename_that_only_changes_capitals() {
    let p = pair("caps");
    write(&p.da, "Notes.txt", b"text");
    sync(&p.a);
    sync(&p.b);
    std::fs::rename(p.db.join("Notes.txt"), p.db.join("notes.txt")).unwrap();
    sync(&p.b);
    let r = sync(&p.a);
    assert!(r.refused.is_empty(), "{r:?}");
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.da)[0].0, "notes.txt");
}

/// A file saved while a sync is running is sent soon after, not at the next full look.
#[test]
#[ignore]
fn an_edit_while_a_sync_runs() {
    let p = pair("busy");
    write(&p.da, "one.txt", b"one");
    let stop = AtomicBool::new(false);
    let opts = RunOptions {
        poll: Duration::from_secs(1),
        quiet: Duration::from_millis(200),
        rescan: Duration::from_secs(3600),
        pause_on_metered: false,
        ..Default::default()
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut wrote = false;
            p.a.run(&stop, opts, &mut |e| {
                if matches!(e, RunEvent::Moving { .. }) && !wrote {
                    wrote = true;
                    write(&p.da, "two.txt", b"saved meanwhile");
                }
            })
            .unwrap()
        });
        s.spawn(|| p.b.run(&stop, opts, &mut |_| ()).unwrap());
        let t = Instant::now();
        while !p.db.join("two.txt").exists() && t.elapsed() < Duration::from_secs(40) {
            std::thread::sleep(Duration::from_millis(100));
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 2);
}

/// The pack holding A's list of files is found damaged: A sends a new list by itself, and a
/// folder whose disk has gone is not taken for a deletion.
#[test]
#[ignore]
fn a_damaged_list_is_sent_again() {
    let p = pair("list");
    for i in 0..30 {
        write(&p.da, &format!("f{i}.txt"), format!("file {i}").as_bytes());
    }
    sync(&p.a);
    let (id, head) = p.a.hub.heads().unwrap().into_iter().next().unwrap();
    let pack = head.base.unwrap().chunks[0].pack().to_string();
    let row = p.a.hub.packs().unwrap()[&pack].clone();
    let bad = Some(kosha_core::now_secs());
    p.b.hub.sync().unwrap();
    p.b.hub.put_pack(&pack, &PackRow { bad, ..row }).unwrap();
    p.b.hub.sync().unwrap();
    sync(&p.a);
    let head = p.a.hub.heads().unwrap().remove(&id).unwrap();
    assert!(
        head.base
            .iter()
            .chain(&head.deltas)
            .all(|s| s.chunks.iter().all(|c| c.pack() != pack))
    );
    assert_eq!(sync(&p.b).received, 30);
    assert_eq!(files(&p.da), files(&p.db));

    std::fs::remove_dir_all(&p.db).unwrap();
    std::fs::create_dir_all(&p.db).unwrap();
    let r = sync(&p.b);
    assert_eq!((r.sent_deleted, r.held_deletes), (0, 30), "{r:?}");
}

/// Many small rounds: the lists stay few, and a third device sees exactly what is there.
#[test]
#[ignore]
fn many_small_changes_stay_compact() {
    let p = pair("many");
    for i in 0..40 {
        write(&p.da, &format!("f{}.txt", i % 7), format!("{i}").as_bytes());
        tick();
        sync(&p.a);
    }
    let head = p.a.hub.heads().unwrap().into_values().next().unwrap();
    assert!(head.deltas.len() <= 32, "{}", head.deltas.len());
    assert_eq!(sync(&p.b).received, 7);
    assert_eq!(files(&p.da), files(&p.db));
}

/// A's upload takes hours. Meanwhile B changes files A has edited and deleted but not got to yet,
/// and A even looks at the new list (its window is open). Nobody's edit is lost.
#[test]
#[ignore]
fn a_long_upload_does_not_overwrite_what_arrives() {
    let mut p = pair("long");
    if p.a.hub.device_id().unwrap() > p.b.hub.device_id().unwrap() {
        std::mem::swap(&mut p.a, &mut p.b);
        std::mem::swap(&mut p.da, &mut p.db);
    }
    write(&p.da, "n-deleted.txt", b"old");
    // Many versions within a second put the numbers ahead of the clock. So both edits below get
    // the same number, and B's wins until A has settled it.
    for i in 0..9 {
        write(&p.da, "m-edited.txt", format!("draft {i}").as_bytes());
        tick();
        sync(&p.a);
    }
    sync(&p.b);
    tick();
    write(&p.da, "a-first.txt", b"first in the queue");
    write(&p.da, "m-edited.txt", b"A's edit");
    std::fs::remove_file(p.da.join("n-deleted.txt")).unwrap();
    write(&p.db, "m-edited.txt", b"B's edit");
    write(&p.db, "n-deleted.txt", b"B's edit of what A deleted");
    let root = p.a.my_folders().unwrap()[0].root.clone();
    let mut once = false;
    sync_with(&p.a, &mut |e| {
        if matches!(e, Event::Sending { .. }) && !once {
            once = true;
            sync(&p.b);
            p.a.history(&root, "m-edited.txt").unwrap();
        }
        true
    });
    for _ in 0..3 {
        sync(&p.b);
        sync(&p.a);
    }
    assert_eq!(files(&p.da), files(&p.db));
    for kept in [&b"A's edit"[..], b"B's edit", b"B's edit of what A deleted"] {
        assert!(has(&p.da, kept), "{}", String::from_utf8_lossy(kept));
    }
    assert_eq!(files(&p.da).len(), 4, "{:?}", files(&p.da));
}

/// Both edited a file; A sends its version and is closed before B's is written beside it.
#[test]
#[ignore]
fn a_conflict_survives_an_interruption() {
    let p = pair("cut");
    write(&p.da, "f.txt", b"old");
    sync(&p.a);
    sync(&p.b);
    tick();
    write(&p.da, "f.txt", b"A's edit");
    write(&p.db, "f.txt", b"B's edit");
    sync(&p.b);
    let f = p.a.my_folders().unwrap().remove(0);
    let r = p.a.sync(&f, SyncOptions::default(), &mut |e| {
        !matches!(e, Event::Receiving { .. })
    });
    assert!(matches!(r, Err(kosha_core::Error::Stopped)), "{r:?}");
    for _ in 0..2 {
        sync(&p.a); // Writes B's version beside its own, and sends that the next time.
        sync(&p.b);
    }
    assert_eq!(files(&p.da), files(&p.db));
    assert!(has(&p.db, b"A's edit") && has(&p.db, b"B's edit"));
    assert_eq!(files(&p.da).len(), 2, "{:?}", files(&p.da));
}

/// Signing out and in again brings back nothing old, and loses nothing not sent yet.
#[test]
#[ignore]
fn signing_out_and_in_again() {
    let p = pair("again");
    write(&p.da, "f.txt", b"one");
    sync(&p.a);
    sync(&p.b);
    // B's full list says "one"; A's says "two".
    write(&p.db, "b.txt", b"b");
    sync(&p.b);
    tick();
    write(&p.da, "f.txt", b"two");
    sync(&p.a);
    let row = p.a.my_folders().unwrap().remove(0);
    p.a.hub.sign_out().unwrap();
    p.a.hub.sign_in(&p._server.url, EMAIL, PASSWORD).unwrap();
    p.a.hub.sync().unwrap();
    p.a.set_folder(FolderRow {
        device: String::new(),
        ..row
    })
    .unwrap();
    let r = sync(&p.a);
    assert_eq!((r.trashed, r.conflicts.len()), (0, 0), "{r:?}");
    assert_eq!(std::fs::read(p.da.join("f.txt")).unwrap(), b"two");
    tick();
    write(&p.da, "f.txt", b"three");
    sync(&p.a);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(std::fs::read(p.db.join("f.txt")).unwrap(), b"three");
    // The list under A's earlier name is gone.
    assert_eq!(p.a.hub.heads().unwrap().len(), 2);
}

/// A whole folder renamed only in capitals is held on Windows, like any large deletion, and does
/// not leave a copy of everything at each sync.
#[test]
#[ignore]
fn a_folder_renamed_in_capitals_only() {
    let p = pair("dirs");
    for i in 0..30 {
        write(&p.da, &format!("Docs/{i}.txt"), format!("{i}").as_bytes());
    }
    sync(&p.a);
    sync(&p.b);
    std::fs::rename(p.da.join("Docs"), p.da.join("tmp")).unwrap();
    std::fs::rename(p.da.join("tmp"), p.da.join("docs")).unwrap();
    let all = SyncOptions {
        allow_mass_delete: true,
    };
    let fa = p.a.my_folders().unwrap().remove(0);
    p.a.sync(&fa, all, &mut |_| true).unwrap();
    for _ in 0..3 {
        let r = sync(&p.b);
        assert!(r.conflicts.is_empty(), "{r:?}");
        assert_eq!(r.held_deletes, 30, "{r:?}");
    }
    let fb = p.b.my_folders().unwrap().remove(0);
    p.b.sync(&fb, all, &mut |_| true).unwrap();
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 30);
}

/// A pack another laptop needs is gone altogether: it says so, and the laptop that still has the
/// file sends it again.
#[test]
#[ignore]
fn a_missing_pack_is_replaced() {
    let p = pair("lost");
    write(&p.da, "keep.txt", b"in the first pack");
    sync(&p.a);
    let first: Vec<String> = p.a.hub.packs().unwrap().into_keys().collect();
    write(&p.da, "other.txt", b"in the second pack");
    // A full list, so that the first pack holds only the file.
    let id = p.a.hub.heads().unwrap().into_keys().next().unwrap();
    p.a.hub.remove(kosha_core::hub::HEADS, &[id]).unwrap();
    sync(&p.a);
    p.a.hub.remove_packs(&first).unwrap();
    p.a.hub.sync().unwrap();
    let f = p.b.my_folders().unwrap().remove(0);
    let r = p.b.sync(&f, SyncOptions::default(), &mut |_| true).unwrap();
    assert_eq!((r.received, r.failed.len()), (1, 1), "{r:?}");
    assert_eq!(sync(&p.a).repaired, 1);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 2);
}

/// The disk has no room for a pack just as it fills up. Nothing in it may be told to anyone.
#[test]
#[ignore]
fn a_pack_that_cannot_be_kept_stops_the_sync() {
    let p = pair("spool");
    write(&p.da, "a.txt", b"in the pack that is lost");
    write(&p.da, "b.bin", &noise(66 << 20, 3));
    write(&p.da, "c.txt", b"after it");
    let spool = p.a.home().join("spool");
    std::fs::write(&spool, b"in the way").unwrap();
    let f = p.a.my_folders().unwrap().remove(0);
    let r = p.a.sync(&f, SyncOptions::default(), &mut |e| {
        if matches!(e, Event::Sending { no: 3, .. }) {
            std::fs::remove_file(&spool).unwrap(); // Room again, for the next pack.
        }
        true
    });
    assert!(r.is_err(), "{r:?}");
    assert!(p.a.hub.heads().unwrap().is_empty(), "nothing was told");
    let _ = std::fs::remove_file(&spool);
    assert_eq!(sync(&p.a).sent_new, 3);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
}

/// Stopped in the middle of an upload: the list sent then names only what is stored.
#[test]
#[ignore]
fn stopping_in_the_middle_of_an_upload() {
    let p = pair("stop");
    write(&p.da, "a.txt", b"waits for the pack");
    write(&p.da, "b.bin", &noise(66 << 20, 4));
    let f = p.a.my_folders().unwrap().remove(0);
    let r = p.a.sync(&f, SyncOptions::default(), &mut |e| {
        !matches!(e, Event::Part { .. })
    });
    assert!(matches!(r, Err(kosha_core::Error::Stopped)), "{r:?}");
    sync(&p.b); // Hears of nothing it could not fetch.
    sync(&p.a);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 2);
    assert!(p.a.hub.packs().unwrap().values().all(|p| p.bad.is_none()));
}

/// The server got A's list but A never heard so, and B acted on it: B's deletion and edit stand.
#[test]
#[ignore]
fn an_answer_that_got_lost() {
    let p = pair("answer");
    write(&p.da, "first.txt", b"first");
    sync(&p.a);
    write(&p.da, "deleted.txt", b"from A");
    write(&p.da, "edited.txt", b"from A too");
    sync(&p.a);
    // As it is when the connection breaks after the list was sent.
    let head = p.a.hub.heads().unwrap().into_values().next().unwrap();
    let told = head.deltas.last().expect("a list of changes").hash.clone();
    let local = kosha_core::local::Local::open(p.a.home()).unwrap();
    local.start_telling(&head.root, false, &told).unwrap();
    let db = rusqlite::Connection::open(p.a.home().join("local.db")).unwrap();
    let n = db.execute("UPDATE changed SET published = 0", []).unwrap();
    assert_eq!(n, 2);
    drop((db, local));
    sync(&p.b);
    tick();
    std::fs::remove_file(p.db.join("deleted.txt")).unwrap();
    write(&p.db, "edited.txt", b"B's edit");
    sync(&p.b);
    let r = sync(&p.a);
    assert_eq!(
        (r.trashed, r.received, r.conflicts.len()),
        (1, 1, 0),
        "{r:?}"
    );
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(std::fs::read(p.db.join("edited.txt")).unwrap(), b"B's edit");
    assert!(!p.db.join("deleted.txt").exists());
}

/// A dies while files come in. B then deletes one of them and edits another: A must not take the
/// copies it already has for its own work.
#[test]
#[ignore]
fn a_crash_while_receiving() {
    let p = pair("recv");
    for f in ["1.txt", "2.txt", "3.txt", "4.txt"] {
        write(&p.db, f, format!("{f} from B").as_bytes());
    }
    sync(&p.b);
    let f = p.a.my_folders().unwrap().remove(0);
    let died = catch_unwind(AssertUnwindSafe(|| {
        p.a.sync(&f, SyncOptions::default(), &mut |e| {
            assert!(!matches!(e, Event::Receiving { no: 3, .. }), "died here");
            true
        })
    }));
    assert!(died.is_err());
    assert_eq!(files(&p.da).len(), 2);
    tick();
    std::fs::remove_file(p.db.join("1.txt")).unwrap();
    write(&p.db, "2.txt", b"edited on B");
    sync(&p.b);
    let r = sync(&p.a);
    assert_eq!((r.sent_new, r.sent_changed), (0, 0), "{r:?}");
    assert!(r.conflicts.is_empty(), "{r:?}");
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 3);
    assert_eq!(std::fs::read(p.db.join("2.txt")).unwrap(), b"edited on B");
}

/// B's list is lost while the folder is paused on B. B still sends it again, so A is not stuck.
#[test]
#[ignore]
fn a_paused_laptop_mends_its_list() {
    let p = pair("paused");
    write(&p.db, "f.txt", b"f");
    sync(&p.b);
    let packs: Vec<String> = p.b.hub.packs().unwrap().into_keys().collect();
    p.b.hub.remove_packs(&packs).unwrap();
    p.b.hub.sync().unwrap();
    let mut row = p.b.my_folders().unwrap().remove(0);
    row.paused = true;
    p.b.set_folder(row).unwrap();
    let fa = p.a.my_folders().unwrap().remove(0);
    let stuck = p.a.sync(&fa, SyncOptions::default(), &mut |_| true);
    assert!(
        matches!(stuck, Err(kosha_core::Error::Integrity(_))),
        "{stuck:?}"
    );
    p.b.sync_once(
        kosha_core::hub::Conditions::now(),
        &AtomicBool::new(false),
        &mut |_| {},
    );
    let r =
        p.a.sync(&fa, SyncOptions::default(), &mut |_| true)
            .unwrap();
    assert_eq!(r.failed.len(), 1, "the file itself is still lost: {r:?}");
    // Going on, B sends the file as well.
    let mut row = p.b.my_folders().unwrap().remove(0);
    row.paused = false;
    p.b.set_folder(row).unwrap();
    assert_eq!(sync(&p.b).repaired, 1);
    sync(&p.a);
    assert_eq!(files(&p.da), files(&p.db));
}

/// In a one-way folder too, many files gone at once are held; build output is not.
#[test]
#[ignore]
fn many_deletions_in_a_backup_are_held() {
    let p = pair("backup");
    for i in 0..30 {
        write(
            &p.da,
            &format!("recordings/{i}.txt"),
            format!("r{i}").as_bytes(),
        );
    }
    // So much build output must not make the recordings look like a few files among many.
    for i in 0..400 {
        write(
            &p.da,
            &format!("target/{i}.txt"),
            format!("t{i}").as_bytes(),
        );
    }
    write(&p.da, "keep.txt", b"keep");
    let mut f = p.a.my_folders().unwrap().remove(0);
    f.mode = Mode::Send;
    p.a.set_folder(f).unwrap();
    sync(&p.a);
    std::fs::remove_dir_all(p.da.join("recordings")).unwrap();
    std::fs::remove_dir_all(p.da.join("target")).unwrap();
    let r = sync(&p.a);
    assert_eq!((r.held_deletes, r.sent_deleted), (30, 400), "{r:?}");
    let f = p.a.my_folders().unwrap().remove(0);
    let all = SyncOptions {
        allow_mass_delete: true,
    };
    let r = p.a.sync(&f, all, &mut |_| true).unwrap();
    assert_eq!((r.held_deletes, r.sent_deleted), (0, 30), "{r:?}");
}

/// A name that is not valid text, or a folder that may not be read, holds back only itself.
#[cfg(unix)]
#[test]
#[ignore]
fn what_cannot_be_read_holds_back_only_itself() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let p = pair("closed");
    write(&p.da, "gone.txt", b"gone");
    write(&p.da, "closed/kept.txt", b"kept");
    sync(&p.a);
    sync(&p.b);
    let odd = p.da.join(std::ffi::OsStr::from_bytes(b"caf\xe9.txt"));
    std::fs::write(odd, b"old zip").unwrap();
    let closed = p.da.join("closed");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&closed).is_ok() {
        return; // Root reads everything.
    }
    std::fs::remove_file(p.da.join("gone.txt")).unwrap();
    let r = sync(&p.a);
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!((r.sent_deleted, r.held_deletes), (1, 1), "{r:?}");
    sync(&p.b);
    assert!(!p.db.join("gone.txt").exists());
    assert!(p.db.join("closed/kept.txt").exists());
}

/// The storage server refuses one pack for good. Files in other packs still arrive, and the
/// laptop that has the files sends them again.
#[test]
#[ignore]
fn one_refused_pack_does_not_stop_the_rest() {
    one_bad_pack("refused", "");
}

/// The same when it begins to send that pack and breaks off, every time.
#[test]
#[ignore]
fn one_pack_that_breaks_off_does_not_stop_the_rest() {
    one_bad_pack("cut", "cut:");
}

fn one_bad_pack(tag: &str, how: &str) {
    let refused = Refused::default();
    let p = pair_with(tag, |url| refusing(&url, refused.clone()));
    for i in 1..=6 {
        write(&p.da, &format!("a{i}.txt"), format!("small {i}").as_bytes());
    }
    write(&p.da, "b.bin", &noise(66 << 20, 5));
    write(&p.da, "z.txt", b"in the next pack");
    sync(&p.a);
    let first = pack_of(&p.a, "a1.txt");
    assert_ne!(first, pack_of(&p.a, "z.txt"));
    let remote = p.a.hub.packs().unwrap()[&first].remote.clone();
    refused.lock().unwrap().push(format!("{how}{remote}"));

    let fb = p.b.my_folders().unwrap().remove(0);
    let r =
        p.b.sync(&fb, SyncOptions::default(), &mut |_| true)
            .unwrap();
    assert_eq!((r.received, r.failed.len()), (1, 7), "{r:?}");
    p.b.hub.sync().unwrap();
    assert!(p.b.hub.packs().unwrap()[&first].bad.is_some());
    assert_eq!(sync(&p.a).repaired, 7);
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    assert_eq!(files(&p.db).len(), 8);
}

/// Both made the same big file, and the contents of A's are lost. B says so once.
#[test]
#[ignore]
fn a_lost_conflict_version_is_reported_once() {
    let refused = Refused::default();
    let p = pair_with("lostcopy", |url| refusing(&url, refused.clone()));
    write(&p.da, "a.txt", b"stored first");
    write(&p.da, "b.bin", &noise(66 << 20, 11));
    write(&p.db, "b.bin", &noise(66 << 20, 9));
    sync(&p.a);
    let contents = pack_of(&p.a, "a.txt");
    assert_ne!(
        contents,
        pack_of(&p.a, "b.bin"),
        "its chunk list is elsewhere"
    );
    let remote = p.a.hub.packs().unwrap()[&contents].remote.clone();
    refused.lock().unwrap().push(remote);

    let fb = p.b.my_folders().unwrap().remove(0);
    let r =
        p.b.sync(&fb, SyncOptions::default(), &mut |_| true)
            .unwrap();
    assert!(
        r.failed.iter().any(|f| f.contains("no longer stored")),
        "{r:?}"
    );
    sync(&p.a); // Sends a.txt again.
    sync(&p.b); // Nothing left to complain about.
    assert!(p.db.join("a.txt").exists());
}

/// A storage server in trouble gives out small parts but no whole pack. That says nothing about
/// the packs: none is marked as lost, and all arrives once the server is well.
#[test]
#[ignore]
fn a_server_in_trouble_does_not_make_packs_look_lost() {
    let refused = Refused::default();
    let p = pair_with("trouble", |url| refusing(&url, refused.clone()));
    write(&p.da, "a.txt", b"first pack");
    write(&p.da, "b.bin", &noise(66 << 20, 13));
    write(&p.da, "z.txt", b"second pack");
    sync(&p.a);
    refused.lock().unwrap().push("trouble".into());
    let fb = p.b.my_folders().unwrap().remove(0);
    let r = p.b.sync(&fb, SyncOptions::default(), &mut |_| true);
    assert!(r.is_err(), "{r:?}");
    refused.lock().unwrap().clear();
    sync(&p.b);
    assert_eq!(files(&p.da), files(&p.db));
    let packs = p.b.hub.packs().unwrap();
    assert!(packs.len() > 1 && packs.values().all(|p| p.bad.is_none()));
}

/// A connection too slow for a whole pack in one go still gets everything, and no pack is blamed.
#[test]
#[ignore]
fn a_slow_connection_gets_there_in_pieces() {
    let refused = Refused::default();
    let p = pair_with("slow", |url| refusing(&url, refused.clone()));
    write(&p.da, "a.txt", b"small pack");
    sync(&p.a);
    write(&p.da, "b.bin", &noise(66 << 20, 17));
    sync(&p.a);
    refused.lock().unwrap().push("slow".into());
    let r = sync(&p.b);
    assert!(r.failed.is_empty(), "{r:?}");
    assert_eq!(files(&p.da), files(&p.db));
    assert!(p.b.hub.packs().unwrap().values().all(|p| p.bad.is_none()));
}
