//! Damaged storage is mended from a device that still has the files.
//!
//! Needs the test teldrive (`scripts/test-teldrive.sh up`) and brahma's server, like
//! round_trip.rs. Run with `cargo test -p kosha-core --test repair -- --ignored`.

mod common;

use std::path::PathBuf;
use std::time::SystemTime;

use common::*;
use kosha_core::engine::{Event, Kosha, SyncOptions, SyncReport, TRASH, VerifyOptions};
use kosha_core::hub::{FolderRow, Mode};

fn quiet() -> impl FnMut(&Event) -> bool {
    |_| true
}

fn sync(k: &Kosha) -> SyncReport {
    let f = k.my_folders().unwrap().remove(0);
    k.sync(&f, SyncOptions::default(), &mut quiet()).unwrap()
}

fn files(dir: &std::path::Path) -> Vec<(String, String)> {
    snapshot(dir)
        .into_iter()
        .filter(|(p, _)| !p.starts_with(&format!("{TRASH}/")))
        .map(|(p, (h, _, _))| (p, h))
        .collect()
}

#[test]
#[ignore]
fn damaged_packs_are_mended_from_an_intact_copy() {
    let (td_url, td_key, script) = needs();
    let Some(store) = std::env::var_os("KOSHA_TEST_TELEGRAM_ROOT") else {
        panic!("needs the test teldrive's local Telegram store (KOSHA_TEST_TELEGRAM_ROOT)");
    };
    let documents = PathBuf::from(store).join("documents");
    let server = start_server(&script);
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (da, db) = (tmp.path().join("tree-a"), tmp.path().join("tree-b"));
    let a = device(&tmp.path().join("home-a"));
    a.hub
        .sign_up(&server.url, EMAIL, PASSWORD, &server.setup)
        .unwrap();
    a.connect(&td_url, &td_key).unwrap();
    let root = format!("r{}", std::process::id());
    let folder = |d: &PathBuf| FolderRow {
        device: String::new(),
        root: root.clone(),
        path: d.to_string_lossy().into_owned(),
        mode: Mode::Both,
        rules: Vec::new(),
        paused: false,
        ..Default::default()
    };
    std::fs::create_dir_all(&da).unwrap();
    a.set_folder(folder(&da)).unwrap();

    // Small files share a pack; the big one has a chunk list of its own (a manifest).
    let started = SystemTime::now();
    write(&da, "notes/a.txt", b"first note");
    write(&da, "notes/b.txt", b"second note");
    write(&da, "big.bin", &noise(40 << 20, 7));
    let sent = sync(&a);
    assert_eq!(sent.sent_new, 3, "{sent:?}");
    assert!(
        kosha_core::local::Local::open(a.home())
            .unwrap()
            .index_row(&root, "big.bin")
            .unwrap()
            .is_some_and(|r| r.manifest.is_some()),
        "the big file should use a chunk list"
    );
    assert!(a.damaged_files().unwrap().is_empty());

    // Damage every part this test stored, behind Kosha's back.
    let mut damaged = 0;
    for e in std::fs::read_dir(&documents)
        .unwrap()
        .filter_map(|e| e.ok())
    {
        if e.metadata().unwrap().modified().unwrap() >= started {
            let mut bytes = std::fs::read(e.path()).unwrap();
            let mid = bytes.len() / 2;
            bytes[mid] ^= 0xff;
            std::fs::write(e.path(), bytes).unwrap();
            damaged += 1;
        }
    }
    assert!(damaged > 0);

    // A check finds it and marks the packs; every file is now listed as damaged.
    let v = a.verify(VerifyOptions::default(), &mut quiet()).unwrap();
    assert!(!v.packs_bad.is_empty(), "{v:?}");
    let listed = a.damaged_files().unwrap();
    assert_eq!(listed.len(), 3, "{listed:?}");

    // A still has intact copies: its next sync sends them again, into new packs.
    let r = sync(&a);
    assert_eq!(r.repaired, 3, "{r:?}");
    assert_eq!(
        r.sent_new + r.sent_changed,
        0,
        "a repair is not an edit: {r:?}"
    );
    assert!(a.damaged_files().unwrap().is_empty());
    assert_eq!(sync(&a).repaired, 0, "nothing left to mend");

    // A new device gets every file intact.
    let b = device(&tmp.path().join("home-b"));
    b.hub.sign_in(&server.url, EMAIL, PASSWORD).unwrap();
    std::fs::create_dir_all(&db).unwrap();
    b.set_folder(folder(&db)).unwrap();
    let got = sync(&b);
    assert!(got.failed.is_empty(), "{got:?}");
    assert_eq!(files(&da), files(&db));

    // Nothing uses the damaged packs now: a clean-up marks them, and a later one removes them.
    let c = a.clean().unwrap();
    assert!(c.packs_marked >= 1, "{c:?}");
    let later = kosha_core::now_secs() + 3 * 24 * 3600;
    let c = a.clean_at(later).unwrap();
    assert!(c.packs_dropped >= 1, "{c:?}");
    assert!(a.damaged_files().unwrap().is_empty());
    drop(server);
}
