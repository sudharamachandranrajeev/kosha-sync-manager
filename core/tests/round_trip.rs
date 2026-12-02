//! End to end: two devices that have never met, one Brahma account, one storage server.
//!
//! Needs:
//! - a test teldrive: `scripts/test-teldrive.sh up` prints `KOSHA_TEST_TELDRIVE_URL` and
//!   `KOSHA_TEST_TELDRIVE_KEY`; export both.
//! - Node 24+ and brahma's server (`$BRAHMA_SERVER_TS`, else brahma checked out beside this
//!   repository's parent folder).
//!
//! Ignored by default: `cargo test -p kosha-core --test round_trip -- --ignored --nocapture`.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::*;
use kosha_core::Error;
use kosha_core::engine::{Event, SyncOptions, VerifyOptions};

fn quiet() -> impl FnMut(&Event) -> bool {
    |_| true
}

#[test]
#[ignore]
fn two_devices_push_pull_edit_conflict_delete_resume_verify() {
    let (td_url, td_key, script) = needs();
    let server = start_server(&script);
    let tmp = tempfile::tempdir().unwrap();
    let (ha, hb) = (tmp.path().join("home-a"), tmp.path().join("home-b"));
    let (da, db) = (tmp.path().join("tree-a"), tmp.path().join("tree-b"));
    let a = device(&ha);
    let b = device(&hb);
    a.hub
        .sign_up(
            &server.url,
            "person@example.com",
            "correct horse battery staple",
            &server.setup,
        )
        .unwrap();
    b.hub
        .sign_in(
            &server.url,
            "person@example.com",
            "correct horse battery staple",
        )
        .unwrap();
    // One device saves the storage server; the other learns it through Brahma.
    a.connect(&td_url, &td_key).unwrap();
    let root = format!("t{}", std::process::id());

    // A mixed tree: text, an empty file, an executable, a copy (dedupe), and a 40 MB file
    // (more than 8 chunks, so its chunk list goes in a manifest).
    write(&da, "notes/a.txt", b"first version of a");
    write(&da, "notes/empty", b"");
    write(
        &da,
        "code/src/main.rs",
        &b"fn main() { println!(\"hi\"); }\n".repeat(2000),
    );
    write(&da, "code/run.sh", b"#!/bin/sh\necho ok\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            da.join("code/run.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let big = noise(40 << 20, 7);
    write(&da, "media/big.bin", &big);
    write(&da, "media/big-copy.bin", &big);
    write(&da, "deep/a/b/c/d/e.txt", "unicode: नमस्ते".as_bytes());

    let r = a
        .push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!(r.sent_new, 7, "{r:?}");
    assert!(r.bytes_sent < (45 << 20), "the copy is stored once: {r:?}");

    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.received, 7, "{p:?}");
    assert!(p.failed.is_empty() && p.conflicts.is_empty(), "{p:?}");
    assert_eq!(
        snapshot(&da),
        snapshot(&db),
        "B has A's tree, byte for byte, times and exec bits too"
    );

    // Nothing changed: nothing sent, nothing fetched.
    let r = a
        .push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!((r.sent_new, r.sent_changed, r.packs), (0, 0, 0), "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!((p.received, p.same), (0, 7), "{p:?}");

    // An edit on A reaches B, which had not touched the file.
    std::thread::sleep(Duration::from_millis(20));
    write(&da, "notes/a.txt", b"second version of a");
    let r = a
        .push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!((r.sent_changed, r.packs), (1, 1), "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.received, 1, "{p:?}");
    assert_eq!(
        std::fs::read(db.join("notes/a.txt")).unwrap(),
        b"second version of a"
    );

    // Both edit the same file: B keeps its own and gets A's beside it.
    std::thread::sleep(Duration::from_millis(20));
    write(&da, "notes/a.txt", b"third, from A");
    // Kernel file times tick coarsely; same size and same time would read as "unchanged".
    std::thread::sleep(Duration::from_millis(20));
    write(&db, "notes/a.txt", b"third, from B");
    a.push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.conflicts.len(), 1, "{p:?}");
    assert_eq!(
        std::fs::read(db.join("notes/a.txt")).unwrap(),
        b"third, from B"
    );
    let copies: Vec<_> = std::fs::read_dir(db.join("notes"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("kosha-conflict"))
        .collect();
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read(copies[0].path()).unwrap(), b"third, from A");

    // A deletion reaches B, where the file goes to the folder's trash.
    std::fs::remove_file(da.join("deep/a/b/c/d/e.txt")).unwrap();
    let r = a
        .push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!(r.sent_deleted, 1, "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.trashed, 1, "{p:?}");
    assert!(!db.join("deep/a/b/c/d/e.txt").exists());
    let trash: Vec<_> = walkdir::WalkDir::new(db.join(".kosha-trash"))
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .map(|e| std::fs::read(e.path()).unwrap())
        .collect();
    assert!(
        trash.contains(&"unicode: नमस्ते".as_bytes().to_vec()),
        "the deleted file waits in B's trash (beside the version the edit replaced)"
    );

    // A wiped folder is held, not deleted everywhere.
    let gone = tmp.path().join("tree-empty");
    std::fs::create_dir_all(&gone).unwrap();
    for i in 0..30 {
        write(
            &da,
            &format!("many/{i}.txt"),
            format!("file {i}").as_bytes(),
        );
    }
    a.push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    let r = a
        .push(&root, &gone, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert!(r.held_deletes > 20 && r.sent_deleted == 0, "{r:?}");

    // A push killed in the middle of a pack resumes it on the next run.
    write(&da, "media/huge.bin", &noise(150 << 20, 99));
    let mut packs_sent = 0;
    let mut stop = |e: &Event| -> bool {
        match e {
            Event::PackSent { .. } => {
                packs_sent += 1;
                true
            }
            // Stop after the second part of the second pack.
            Event::Part { no, .. } => !(packs_sent >= 1 && *no >= 2),
            _ => true,
        }
    };
    let killed = a.push(&root, &da, SyncOptions::default(), &mut stop);
    assert!(matches!(killed, Err(Error::Stopped)), "{killed:?}");
    let spooled: Vec<_> = std::fs::read_dir(ha.join("spool"))
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(
        spooled.len(),
        2,
        "one pack and its session wait in the spool"
    );
    let r = a
        .push(&root, &da, SyncOptions::default(), &mut quiet())
        .unwrap();
    assert!(r.sent_new >= 1, "{r:?}");
    assert_eq!(
        std::fs::read_dir(ha.join("spool")).unwrap().count(),
        0,
        "spool emptied"
    );
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert!(p.failed.is_empty(), "{p:?}");
    assert_eq!(
        blake3::hash(&std::fs::read(db.join("media/huge.bin")).unwrap()),
        blake3::hash(&std::fs::read(da.join("media/huge.bin")).unwrap())
    );

    // Everything stored checks out, shallow and deep.
    let v = b.verify(VerifyOptions::default(), &mut quiet()).unwrap();
    assert!(
        v.packs_checked >= 4 && v.packs_bad.is_empty() && v.files_bad.is_empty(),
        "{v:?}"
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
    assert!(v.files_checked >= 37 && v.files_bad.is_empty(), "{v:?}");

    // Damage one stored part behind Kosha's back: both checks must notice.
    if let Some(store) = std::env::var_os("KOSHA_TEST_TELEGRAM_ROOT") {
        let newest = std::fs::read_dir(PathBuf::from(store).join("documents"))
            .unwrap()
            .filter_map(|e| e.ok())
            .max_by_key(|e| e.metadata().unwrap().modified().unwrap())
            .unwrap()
            .path();
        let mut bytes = std::fs::read(&newest).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        std::fs::write(&newest, bytes).unwrap();
        let v = b.verify(VerifyOptions::default(), &mut quiet()).unwrap();
        assert_eq!(v.packs_bad.len(), 1, "{v:?}");
        let v = b
            .verify(
                VerifyOptions {
                    deep: true,
                    sample: Some(0),
                },
                &mut quiet(),
            )
            .unwrap();
        assert!(!v.files_bad.is_empty(), "{v:?}");
    }
    drop(server);
}
