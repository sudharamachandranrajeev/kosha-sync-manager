//! A real kill of the `kosha` command in the middle of a push, then a rerun that must finish
//! the job, and a pull that must match byte for byte. Uses this computer's keyring (one test
//! account, signed out at the end). Same needs as `round_trip.rs`, after `cargo build --release`:
//! `cargo test --release -p kosha-core --test kill_resume -- --ignored --nocapture`.

use std::io::BufRead;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kosha_core::engine::Kosha;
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

fn kosha(home: &Path) -> Command {
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/release/kosha");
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
