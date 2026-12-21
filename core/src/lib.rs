//! Kosha's engine.
//!
//! - File contents are cut into chunks (content-defined, so an edit only changes the chunks it
//!   touches), compressed when that helps, and encrypted on this device.
//! - Chunks are collected into packs of about 64 MB. A pack is one file in teldrive, which keeps
//!   its bytes in Telegram. Packs are only ever added: never renamed, moved or overwritten.
//! - The index (which file is made of which chunks, in which pack) is published by each device as
//!   an encrypted list, stored in packs like the files; a small encrypted row in the person's
//!   Brahma account says which lists are current. Neither teldrive nor Telegram ever sees a file
//!   name or a plain byte.

pub mod crypto;
pub mod device;
pub mod engine;
pub mod hub;
pub mod local;
pub mod manage;
pub mod pack;
pub mod power;
pub mod releases;
pub mod run;
pub mod select;
pub mod skip;
pub mod snap;
pub mod teldrive;

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("Brahma: {0}")]
    Hub(String),
    #[error("Your Brahma password was reset. Enter your recovery key to unlock this device.")]
    RecoveryKeyNeeded,
    #[error("storage server: {what} failed ({status} {code}: {message})")]
    Remote {
        what: String,
        status: u16,
        code: String,
        message: String,
    },
    #[error("storage server: {0}")]
    Network(String),
    /// The server began to answer and broke off, again and again: a bad connection, or something
    /// wrong with just what was asked for.
    #[error("storage server: {0}")]
    BrokenOff(String),
    /// Bytes that do not match their hash, or an index that points nowhere.
    #[error("integrity: {0}")]
    Integrity(String),
    #[error("local state: {0}")]
    Local(#[from] rusqlite::Error),
    #[error("stopped")]
    Stopped,
    #[error("{0}")]
    Message(String),
}

impl Error {
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Remote { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// What was asked for is damaged, or no longer stored: asking again will not help.
    pub fn is_damage(&self) -> bool {
        matches!(self, Error::Integrity(_)) || matches!(self.status(), Some(404 | 410))
    }

    /// The server or the storage could not be reached at all: this device is offline, or the
    /// server is down. Worth waiting out, unlike an error the server answered with.
    pub fn is_offline(&self) -> bool {
        match self {
            Error::Network(_) | Error::BrokenOff(_) => true,
            // A proxy in front of a storage server that is down.
            Error::Remote { status, .. } => matches!(status, 502..=504),
            // brahma-sync reports every failed request with this one message.
            Error::Hub(m) => m == "Sync server unreachable",
            _ => false,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where Kosha keeps its state on this device: `KOSHA_HOME` if set, else the platform's
/// per-user data folder.
pub fn default_home() -> PathBuf {
    if let Some(p) = std::env::var_os("KOSHA_HOME") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    if let Some(p) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(p).join("Kosha");
    }
    #[cfg(target_os = "macos")]
    if let Some(p) = std::env::var_os("HOME") {
        return PathBuf::from(p).join("Library/Application Support/Kosha");
    }
    if let Some(p) = std::env::var_os("XDG_DATA_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(p).join("kosha");
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/kosha")
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

thread_local! {
    static TEST_CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// For tests: run this thread's clock `ahead` seconds fast, like a laptop set wrong.
#[doc(hidden)]
pub fn set_test_clock(ahead: u64) {
    TEST_CLOCK.set(ahead);
}

pub fn now_secs() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now + TEST_CLOCK.get()
}

pub(crate) fn random_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the system random source works");
    hex(&b)
}

#[cfg(test)]
mod tests {
    use super::Error;

    #[test]
    fn offline_is_told_apart() {
        let remote = |status| Error::Remote {
            what: "upload".into(),
            status,
            code: String::new(),
            message: String::new(),
        };
        assert!(Error::Network("connect refused".into()).is_offline());
        assert!(Error::Hub("Sync server unreachable".into()).is_offline());
        assert!(remote(502).is_offline() && remote(504).is_offline());
        assert!(!remote(401).is_offline() && !remote(500).is_offline());
        assert!(!Error::Hub("Wrong password".into()).is_offline());
        assert!(!Error::Integrity("bad hash".into()).is_offline());
    }
}
