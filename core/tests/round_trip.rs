//! End to end: two devices that have never met, one Brahma account, one storage server.
//!
//! Needs:
//! - a test teldrive: `scripts/test-teldrive.sh up` prints `KOSHA_TEST_TELDRIVE_URL` and
//!   `KOSHA_TEST_TELDRIVE_KEY`; export both.
//! - Node 24+ and brahma's server (`$BRAHMA_SERVER_TS`, else brahma checked out beside this
//!   repository's parent folder).
//!
//! Ignored by default: `cargo test -p kosha-core --test round_trip -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use brahma_sync::MemorySecretStore;
use kosha_core::Error;
use kosha_core::engine::{Event, Kosha, PushOptions, VerifyOptions};
use kosha_core::hub::Hub;

struct Server {
    child: Child,
    url: String,
    setup: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn server_script() -> Option<PathBuf> {
    let p = std::env::var_os("BRAHMA_SERVER_TS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../brahma/server/src/home.ts")
        });
    let v = Command::new("node").arg("--version").output().ok()?;
    let major: u32 = String::from_utf8_lossy(&v.stdout)
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()?;
    (major >= 24 && p.exists()).then_some(p)
}

fn start_server(script: &Path) -> Server {
    let dir = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ok = Command::new("node")
        .args([script.to_str().unwrap(), "init", &port.to_string()])
        .env("BRAHMA_SERVER_HOME", dir.path())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success());
    let env_file = dir.path().join("server.env");
    let text: String = std::fs::read_to_string(&env_file)
        .unwrap()
        .lines()
        .map(|l| {
            if l.starts_with("HOST=") {
                "HOST=127.0.0.1".to_string()
            } else if l.starts_with("PORT=") {
                format!("PORT={port}")
            } else {
                l.to_string()
            }
        })
        .filter(|l| !l.starts_with("RATE_LIMIT_SCALE="))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text + "\nRATE_LIMIT_SCALE=1000";
    std::fs::write(&env_file, text.clone() + "\n").unwrap();
    let setup = text
        .lines()
        .find_map(|l| l.strip_prefix("SETUP_CODE="))
        .unwrap_or("")
        .to_string();
    let mut child = Command::new("node")
        .args([script.to_str().unwrap(), "serve"])
        .env("BRAHMA_SERVER_HOME", dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let started = Instant::now();
    let mut line = String::new();
    while !line.contains("listening") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the server stopped");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the server did not start"
        );
    }
    std::thread::spawn(move || for _ in out.lines() {});
    Server {
        child,
        url: format!("http://127.0.0.1:{port}"),
        setup,
        _dir: dir,
    }
}

fn device(home: &Path) -> Kosha {
    Kosha::new(home, Hub::with_secrets(home, MemorySecretStore::default()))
}

/// Pseudo-random bytes that do not compress (a simple xorshift, seeded).
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

/// Every file under `root`: path -> (contents hash, mtime, exec bit).
fn snapshot(root: &Path) -> BTreeMap<String, (String, std::time::SystemTime, bool)> {
    let mut out = BTreeMap::new();
    for e in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        let rel = e
            .path()
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let m = e.metadata().unwrap();
        #[cfg(unix)]
        let exec = std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0;
        #[cfg(not(unix))]
        let exec = false;
        let h = blake3::hash(&std::fs::read(e.path()).unwrap())
            .to_hex()
            .to_string();
        out.insert(rel, (h, m.modified().unwrap(), exec));
    }
    out
}

fn quiet() -> impl FnMut(&Event) -> bool {
    |_| true
}

#[test]
#[ignore]
fn two_devices_push_pull_edit_conflict_delete_resume_verify() {
    let (Ok(td_url), Ok(td_key)) = (
        std::env::var("KOSHA_TEST_TELDRIVE_URL"),
        std::env::var("KOSHA_TEST_TELDRIVE_KEY"),
    ) else {
        panic!(
            "start the test teldrive first: eval \"$(scripts/test-teldrive.sh up | sed 's/^/export /')\""
        );
    };
    let Some(script) = server_script() else {
        panic!("Node 24+ or brahma's server not found (set BRAHMA_SERVER_TS)");
    };
    unsafe {
        std::env::remove_var("KOSHA_TELDRIVE_URL");
        std::env::remove_var("KOSHA_TELDRIVE_KEY");
    }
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
        .push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!(r.new, 7, "{r:?}");
    assert!(r.bytes_sent < (45 << 20), "the copy is stored once: {r:?}");

    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.pulled, 7, "{p:?}");
    assert!(p.failed.is_empty() && p.conflicts.is_empty(), "{p:?}");
    assert_eq!(
        snapshot(&da),
        snapshot(&db),
        "B has A's tree, byte for byte, times and exec bits too"
    );

    // Nothing changed: nothing sent, nothing fetched.
    let r = a
        .push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!((r.new, r.changed, r.packs), (0, 0, 0), "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!((p.pulled, p.same), (0, 7), "{p:?}");

    // An edit on A reaches B, which had not touched the file.
    std::thread::sleep(Duration::from_millis(20));
    write(&da, "notes/a.txt", b"second version of a");
    let r = a
        .push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!((r.changed, r.packs), (1, 1), "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.pulled, 1, "{p:?}");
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
    a.push(&root, &da, PushOptions::default(), &mut quiet())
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

    // A deletion is recorded (and kept on B for now).
    std::fs::remove_file(da.join("deep/a/b/c/d/e.txt")).unwrap();
    let r = a
        .push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    assert_eq!(r.deleted, 1, "{r:?}");
    let p = b.pull(&root, &db, &mut quiet()).unwrap();
    assert_eq!(p.deleted_elsewhere, 1, "{p:?}");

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
    a.push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    let r = a
        .push(&root, &gone, PushOptions::default(), &mut quiet())
        .unwrap();
    assert!(r.held_deletes > 20 && r.deleted == 0, "{r:?}");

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
    let killed = a.push(&root, &da, PushOptions::default(), &mut stop);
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
        .push(&root, &da, PushOptions::default(), &mut quiet())
        .unwrap();
    assert!(r.new >= 1, "{r:?}");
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
