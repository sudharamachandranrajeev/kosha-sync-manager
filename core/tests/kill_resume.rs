//! A real kill of the `kosha` command in the middle of a push, then a rerun that must finish
//! the job, and a pull that must match byte for byte. Uses this computer's keyring (one test
//! account, signed out at the end). Same needs as `round_trip.rs`, after `cargo build --release`:
//! `cargo test --release -p kosha-core --test kill_resume -- --ignored --nocapture`.

mod common;

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::*;
use kosha_core::engine::Kosha;
use kosha_core::hub::Hub;

fn kosha(home: &Path) -> Command {
    // KOSHA_BIN for a target folder elsewhere (CI); else the one beside the repo.
    let bin = std::env::var_os("KOSHA_BIN").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release/kosha"),
        PathBuf::from,
    );
    assert!(bin.exists(), "build first: cargo build --release");
    let mut c = Command::new(bin);
    c.env("KOSHA_HOME", home);
    c
}

#[test]
#[ignore]
fn killed_push_resumes() {
    let need = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("set {k}"));
    let (td_url, td_key) = (
        need("KOSHA_TEST_TELDRIVE_URL"),
        need("KOSHA_TEST_TELDRIVE_KEY"),
    );
    let server = start_server(&server_script().expect("Node 24+ and brahma's server"));
    let work = tempfile::Builder::new()
        .prefix("kosha-kill-")
        .disable_cleanup(true)
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .unwrap();
    eprintln!(
        "work folder {} (kept if the test fails)",
        work.path().display()
    );
    let (home, src, dst) = (
        work.path().join("home"),
        work.path().join("src"),
        work.path().join("dst"),
    );
    std::fs::create_dir_all(&src).unwrap();
    let mut x: u64 = 0x9e3779b97f4a7c15;
    let data: Vec<u8> = (0..300u64 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    std::fs::write(src.join("big.bin"), &data).unwrap();
    std::fs::write(src.join("small.txt"), b"hello").unwrap();

    let dev = Kosha::new(&home, Hub::open(&home));
    dev.hub
        .sign_up(
            &server.url,
            "person@example.com",
            "correct horse battery staple",
            &server.setup,
        )
        .unwrap();
    dev.connect(&td_url, &td_key).unwrap();
    drop(dev);

    let mut child = kosha(&home)
        .args(["push", "t", src.to_str().unwrap()])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut sent = 0;
    for line in err.lines() {
        let line = line.unwrap();
        if line.contains("sent pack") {
            sent += 1;
        }
        if sent >= 2 && line.contains(": part 2 of") {
            child.kill().unwrap(); // SIGKILL: no clean-up runs
            break;
        }
    }
    let _ = child.wait();
    assert!(sent >= 2, "push finished before it could be killed");
    let spooled = std::fs::read_dir(home.join("spool"))
        .map(|d| d.count())
        .unwrap_or(0);
    eprintln!("killed after {sent} packs; {spooled} spool files");
    assert!(spooled > 0);

    let run = |args: &[&str]| {
        let out = kosha(&home).args(args).output().unwrap();
        eprintln!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["push", "t", src.to_str().unwrap()]);
    run(&["verify"]);
    run(&["pull", "t", dst.to_str().unwrap()]);
    assert!(std::fs::read(dst.join("big.bin")).unwrap() == data);
    assert_eq!(std::fs::read(dst.join("small.txt")).unwrap(), b"hello");
    run(&["verify", "--deep"]);
    run(&["signout"]);
    std::fs::remove_dir_all(work.path()).unwrap();
}
