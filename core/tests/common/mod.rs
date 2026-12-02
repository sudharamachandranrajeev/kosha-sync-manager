//! What the end-to-end tests share: a throwaway Brahma server, devices, and file helpers.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::BufRead;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use brahma_sync::MemorySecretStore;
use kosha_core::engine::Kosha;
use kosha_core::hub::Hub;

pub struct Server {
    child: Child,
    pub url: String,
    pub setup: String,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn server_script() -> Option<PathBuf> {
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

pub fn start_server(script: &Path) -> Server {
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

pub fn device(home: &Path) -> Kosha {
    Kosha::new(home, Hub::with_secrets(home, MemorySecretStore::default()))
}

/// Pseudo-random bytes that do not compress (a simple xorshift, seeded).
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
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

pub fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

/// Every file under `root`: path -> (contents hash, mtime, exec bit).
pub fn snapshot(root: &Path) -> BTreeMap<String, (String, std::time::SystemTime, bool)> {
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

pub const EMAIL: &str = "person@example.com";
pub const PASSWORD: &str = "correct horse battery staple";

/// The test teldrive from `scripts/test-teldrive.sh up`, and brahma's server script.
pub fn needs() -> (String, String, PathBuf) {
    let (Ok(url), Ok(key)) = (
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
    (url, key, script)
}
