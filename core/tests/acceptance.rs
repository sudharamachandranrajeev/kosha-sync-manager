//! K1 acceptance: a real mixed tree (set `KOSHA_TEST_TREE`, e.g. a reflinked copy of ~/Work)
//! goes up from one device with the push stopped part-way through a pack, resumes, comes down
//! on a second device, and must match byte for byte.
//!
//! Same needs as `round_trip.rs`, plus `KOSHA_TEST_TREE` and `KOSHA_TEST_OUT` (an empty folder
//! with room for the tree). Run in release mode:
//! `cargo test --release -p kosha-core --test acceptance -- --ignored --nocapture`.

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

/// Regular files only: path -> (size, BLAKE3, mtime in ns).
fn files(root: &Path) -> BTreeMap<String, (u64, String, i128)> {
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
        let mut h = blake3::Hasher::new();
        h.update_reader(std::fs::File::open(e.path()).unwrap())
            .unwrap();
        let t = m
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        out.insert(rel, (m.len(), h.finalize().to_hex().to_string(), t));
    }
    out
}

#[test]
#[ignore]
fn a_real_tree_round_trips_after_an_interrupted_push() {
    let need = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let (td_url, td_key) = (
        need("KOSHA_TEST_TELDRIVE_URL"),
        need("KOSHA_TEST_TELDRIVE_KEY"),
    );
    let tree = PathBuf::from(need("KOSHA_TEST_TREE"));
    let out = PathBuf::from(need("KOSHA_TEST_OUT"));
    let server = start_server(&server_script().expect("Node 24+ and brahma's server"));
    let homes = tempfile::tempdir().unwrap();
    let a = device(&homes.path().join("a"));
    let b = device(&homes.path().join("b"));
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
    a.connect(&td_url, &td_key).unwrap();

    let t = Instant::now();
    let mut packs = 0;
    let mut stop = |e: &Event| -> bool {
        match e {
            Event::PackSent { .. } => {
                packs += 1;
                true
            }
            Event::Part { no, .. } => !(packs >= 3 && *no >= 2),
            _ => true,
        }
    };
    let first = a.push("work", &tree, PushOptions::default(), &mut stop);
    assert!(matches!(first, Err(Error::Stopped)), "{first:?}");
    eprintln!("stopped after {packs} packs, {:?}", t.elapsed());
    let r = a
        .push("work", &tree, PushOptions::default(), &mut |_: &Event| true)
        .unwrap();
    let push_time = t.elapsed();
    eprintln!("push: {r:?} in {push_time:?}");
    assert!(
        r.skipped.iter().all(|s| s.contains("(link;")),
        "only links are skipped: {:?}",
        r.skipped
    );

    let t = Instant::now();
    let p = b.pull("work", &out, &mut |_: &Event| true).unwrap();
    eprintln!(
        "pull: pulled {} same {} fetched {} failed {:?} in {:?}",
        p.pulled,
        p.same,
        p.bytes_fetched,
        p.failed,
        t.elapsed()
    );
    assert!(
        p.failed.is_empty() && p.conflicts.is_empty() && p.skipped.is_empty(),
        "{p:?}"
    );

    let (src, dst) = (files(&tree), files(&out));
    let total: u64 = src.values().map(|v| v.0).sum();
    eprintln!("{} files, {} bytes", src.len(), total);
    let differ: Vec<_> = src
        .iter()
        .filter(|(k, v)| dst.get(*k) != Some(v))
        .map(|(k, _)| k.clone())
        .take(20)
        .collect();
    let extra: Vec<_> = dst
        .keys()
        .filter(|k| !src.contains_key(*k))
        .take(20)
        .collect();
    assert!(
        differ.is_empty() && extra.is_empty(),
        "differ {differ:?} extra {extra:?}"
    );

    let v = b
        .verify(
            VerifyOptions {
                deep: false,
                sample: Some(5),
            },
            &mut |_: &Event| true,
        )
        .unwrap();
    assert!(v.packs_bad.is_empty() && v.files_bad.is_empty(), "{v:?}");
    let _ = Duration::ZERO;
}
