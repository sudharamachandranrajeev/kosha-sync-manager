//! The Brahma link: Kosha's index lives in the person's Brahma account as end-to-end encrypted
//! rows on their own Brahma sync server. The server only ever sees ciphertext.
//!
//! Tables:
//! - `kosha_heads`: one row per device and folder: where that device's list of files is stored
//!   (a full list and the changes since; see `snap`). A file's entry holds its size, time,
//!   BLAKE3 and where its chunks are (or its sealed manifest). A deleted file keeps its entry,
//!   marked `deleted`, so it can be restored.
//! - `kosha_files`: before alpha.7, one row per file. Still read, never written.
//! - `kosha_packs`: one row per pack: its teldrive file id, size and BLAKE3.
//! - `kosha_settings`: the storage server's address and API key, so a new device signed in to
//!   Brahma never has to see a Telegram code.
//! - `kosha_folders`: which folder each device syncs, where it is on that device, and which way
//!   each part of it goes. Any device can change any device's choices.
//! - `kosha_versions`: earlier versions of files, kept for the retention window so they can be
//!   restored. Each holds a copy of the file row it replaced.
//! - `kosha_devices`: each device's name, keyed by its Brahma device id, so the others can say
//!   which device made a change.
//!
//! The CLI and the app share one `brahma.db`. Every operation takes a file lock and opens the
//! store afresh.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use brahma_sync::{Account, SecretStore, SyncError, SyncStore, Tables};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use zeroize::Zeroizing;

use crate::pack::ChunkRef;
use crate::{Error, Result};

pub const FILES: &str = "kosha_files";
pub const PACKS: &str = "kosha_packs";
/// Packs written since alpha.7. Their own table, because an alpha.6 device's clean-up knows only
/// its own lists of files and would remove packs that only the new lists use.
pub const NEW_PACKS: &str = "kosha_packs2";
pub const SETTINGS: &str = "kosha_settings";
pub const FOLDERS: &str = "kosha_folders";
pub const VERSIONS: &str = "kosha_versions";
pub const DEVICES: &str = "kosha_devices";
pub const HEADS: &str = "kosha_heads";
const STORAGE_ROW: &str = "storage";
/// Prefix of Kosha's secrets in the keyring.
const APP: &str = "kosha";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileRow {
    /// The synced folder's name, the same on every device.
    pub root: String,
    /// Path inside the folder, `/`-separated.
    pub path: String,
    pub size: u64,
    pub mtime_ns: i64,
    #[serde(default)]
    pub exec: bool,
    /// BLAKE3 of the plain contents.
    pub hash: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkRef>,
    /// For files of many chunks: a sealed chunk holding the chunk list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ChunkRef>,
    /// Brahma device id of the device that wrote this version.
    pub device: String,
    /// When this version was made: seconds since 1970, and always later than the version it
    /// replaced, even if this device's clock is behind the other's.
    pub updated: u64,
    /// `updated` of the version this one replaced; 0 for none. Shows when two devices changed a
    /// file without having heard of each other.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub prev: u64,
    /// When it was deleted (seconds since 1970), for the trash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted: Option<u64>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl FileRow {
    /// Whether its contents are still stored (an old deletion's are not).
    pub fn has_contents(&self) -> bool {
        self.manifest.is_some()
            || !self.chunks.is_empty()
            || self.size == 0 && self.deleted.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackRow {
    /// teldrive's file id.
    pub remote: String,
    pub size: u64,
    pub hash: String,
    pub device: String,
    pub created: u64,
    /// Set by a clean-up that found nothing using this pack. Devices stop reusing its chunks
    /// from then on, and a later clean-up removes it if it is still unused (or clears this if
    /// a file started using it in the meantime).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    /// Set when a check read this pack back and it did not match its hash (seconds since 1970).
    /// Devices stop reusing its chunks, and each sends again the files that use it from its own
    /// intact copy; once nothing uses it, the clean-up removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bad: Option<u64>,
}

/// Which way changes go for a part of a folder, seen from one device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Send changes made here and take changes made elsewhere.
    #[default]
    Both,
    /// Only send changes made here.
    Send,
    /// Only take changes made elsewhere.
    Receive,
    /// A camera roll: send new and changed files, and nothing else. Deleting here leaves the
    /// copy in Kosha, and a file deleted elsewhere is not sent again.
    Upload,
    /// Leave this part alone. A mode from a newer Kosha reads as this.
    #[serde(other)]
    Off,
}

impl Mode {
    /// The same, minus taking changes made elsewhere: the part is backed up from here but not
    /// synced here.
    pub fn backup_only(self) -> Mode {
        match self {
            Mode::Both => Mode::Send,
            Mode::Receive => Mode::Off,
            m => m,
        }
    }
    pub fn sends(self) -> bool {
        matches!(self, Mode::Both | Mode::Send | Mode::Upload)
    }
    pub fn receives(self) -> bool {
        matches!(self, Mode::Both | Mode::Receive)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    /// A path inside the folder, `/`-separated: the rule covers it and everything under it.
    pub path: String,
    pub mode: Mode,
}

/// One folder on one device.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderRow {
    pub device: String,
    /// The folder's name in Kosha, the same on every device.
    pub root: String,
    /// Where it is on that device.
    pub path: String,
    /// The way changes go, unless a rule says otherwise.
    #[serde(default)]
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub paused: bool,
    /// Files changed before this time (seconds since 1970) that Kosha has never seen are left
    /// out: "only photos from now on".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
    /// Sync only on an unmetered network (Wi-Fi).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wifi_only: bool,
    /// Sync only while the device is charging.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub charging_only: bool,
    /// Patterns not synced to this device, wherever they are (see `skip::matches`): build
    /// output, packages and the like. They are still backed up from here. A rule on a path
    /// inside one brings that path back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skip: Vec<String>,
}

/// Pointer to an encrypted, zstd-compressed file-index snapshot (full base or incremental delta)
/// stored inside Kosha's packs on teldrive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapRef {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<ChunkRef>,
    pub hash: String,
    pub size: u64,
    #[serde(default)]
    pub entries: u64,
}

/// One device's current file-index head for a folder (`kosha_heads`).
/// Keeps Brahma O(devices * folders) instead of O(files).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadRow {
    pub root: String,
    pub device: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<SnapRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deltas: Vec<SnapRef>,
    pub updated: u64,
}

/// The network and power right now, for folders that sync only on Wi-Fi or a charger.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Conditions {
    pub metered: bool,
    pub on_battery: bool,
}

impl Conditions {
    /// As this computer sees them (a phone's background job is told them by Android instead).
    pub fn now() -> Conditions {
        Conditions {
            metered: crate::power::metered(),
            on_battery: crate::power::on_battery(),
        }
    }
}

impl FolderRow {
    /// Why this folder waits under `now`, if it does.
    pub fn waits(&self, now: Conditions) -> Option<&'static str> {
        if self.wifi_only && now.metered {
            Some("waiting for Wi-Fi")
        } else if self.charging_only && now.on_battery {
            Some("waiting for a charger")
        } else {
            None
        }
    }

    /// The mode for `path`: off for files that only exist while a program runs; else the rule
    /// for the longest matching path; else backed up only if a skip pattern covers it; else the
    /// folder's mode. (A rule on the whole folder does not undo a pattern.)
    pub fn mode_for(&self, path: &str) -> Mode {
        if crate::skip::transient(path) {
            return Mode::Off;
        }
        let rule = self
            .rules
            .iter()
            .filter(|r| {
                let p = r.path.trim_matches('/');
                p.is_empty()
                    || path == p
                    || path
                        .strip_prefix(p)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .max_by_key(|r| r.path.trim_matches('/').len());
        let mode = rule.map_or(self.mode, |r| r.mode);
        match crate::skip::depth(&self.skip, path) {
            // A rule at or inside the part a pattern covers brings that part back.
            Some(d) if rule.is_some_and(|r| rule_depth(r) >= d) => mode,
            Some(_) => mode.backup_only(),
            None => mode,
        }
    }

    /// Whether `path` syncs to this device (it may still be backed up from here when not).
    pub fn synced_here(&self, path: &str) -> bool {
        self.mode_for(path).receives()
    }

    /// Tick or untick a part for syncing here. `pattern` is the part as the checkbox screen
    /// names it (`/Project/models`, `/Project/**/*.mkv`), `sample` one path inside it.
    pub fn set_synced(&mut self, pattern: &str, sample: &str, on: bool) {
        let rule_path = pattern.trim_start_matches('/').to_string();
        let plain = !pattern.contains(['*', '?']);
        self.skip.retain(|p| p != pattern);
        if plain {
            self.rules.retain(|r| r.path.trim_matches('/') != rule_path);
        }
        if on {
            // Still covered by a wider pattern: a rule on its path brings it back.
            if !self.synced_here(sample) && plain && self.mode.receives() {
                self.rules.push(Rule {
                    path: rule_path,
                    mode: self.mode,
                });
            }
        } else if self.synced_here(sample) {
            self.skip.push(pattern.to_string());
        }
    }
}

fn rule_depth(r: &Rule) -> usize {
    r.path.split('/').filter(|n| !n.is_empty()).count()
}

/// Versions stored together in one Brahma row, so a rebuild that replaces 100,000 files does not
/// make 100,000 rows.
const VERSIONS_PER_ROW: usize = 100;

/// What a `kosha_versions` row holds: many versions, or one (before alpha.7).
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum VersionsRow {
    Many { versions: Vec<VersionRow> },
    One(Box<VersionRow>),
}

/// An earlier version of a file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionRow {
    pub file: FileRow,
    /// When it stopped being the current version (seconds since 1970).
    pub replaced: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Storage {
    pub url: String,
    pub api_key: String,
}

/// A device on the account.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRow {
    pub name: String,
    /// `linux`, `windows`, `android`, …
    pub platform: String,
    /// When it last synced (seconds since 1970), updated at most once a day.
    pub seen: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountInfo {
    pub server: String,
    pub email: String,
}

/// The OS keyring: Secret Service on Linux, Credential Manager on Windows, and on Android the
/// app's preferences encrypted with a key in Android's Keystore.
pub struct Keyring;

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
static KEYRING: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();

/// Android: use this store, made from the caller's own Android context. A background job that
/// runs without the app's window calls this first, because the window is what normally sets up
/// the context the default store needs. Does nothing if a store is already in use.
#[cfg(target_os = "android")]
pub fn use_android_keyring(store: std::sync::Arc<android_native_keyring_store::Store>) {
    KEYRING.get_or_init(|| {
        keyring_core::set_default_store(store);
        Ok(())
    });
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn keyring_ready() -> std::result::Result<(), SyncError> {
    KEYRING
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            let store =
                zbus_secret_service_keyring_store::Store::new().map_err(|e| e.to_string())?;
            #[cfg(windows)]
            let store = windows_native_keyring_store::Store::new().map_err(|e| e.to_string())?;
            #[cfg(target_os = "android")]
            let store = android_native_keyring_store::Store::new().map_err(|e| e.to_string())?;
            keyring_core::set_default_store(store);
            Ok(())
        })
        .clone()
        .map_err(|e| SyncError::Message(format!("the system keyring is not available: {e}")))
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
fn entry(key: &str) -> std::result::Result<keyring_core::Entry, SyncError> {
    keyring_core::Entry::new("Kosha", key).map_err(|e| SyncError::Message(format!("keyring: {e}")))
}

#[cfg(any(target_os = "linux", windows, target_os = "android"))]
impl SecretStore for Keyring {
    fn read(&self, key: &str) -> std::result::Result<Option<String>, SyncError> {
        keyring_ready()?;
        match entry(key)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(SyncError::Message(format!("keyring: {e}"))),
        }
    }
    fn write(&self, key: &str, value: &str) -> std::result::Result<(), SyncError> {
        keyring_ready()?;
        entry(key)?
            .set_password(value)
            .map_err(|e| SyncError::Message(format!("keyring: {e}")))
    }
    fn delete(&self, key: &str) -> std::result::Result<(), SyncError> {
        keyring_ready()?;
        match entry(key)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(SyncError::Message(format!("keyring: {e}"))),
        }
    }
}

#[cfg(not(any(target_os = "linux", windows, target_os = "android")))]
impl SecretStore for Keyring {
    fn read(&self, _: &str) -> std::result::Result<Option<String>, SyncError> {
        Err(SyncError::Message(
            "no supported keyring on this system".into(),
        ))
    }
    fn write(&self, _: &str, _: &str) -> std::result::Result<(), SyncError> {
        Err(SyncError::Message(
            "no supported keyring on this system".into(),
        ))
    }
    fn delete(&self, _: &str) -> std::result::Result<(), SyncError> {
        Ok(())
    }
}

fn err(e: SyncError) -> Error {
    match e {
        SyncError::RecoveryKeyNeeded => Error::RecoveryKeyNeeded,
        e => Error::Hub(e.to_string()),
    }
}

/// Any secret store: the keyring in the app, memory in tests.
pub struct Secrets(Box<dyn SecretStore + Send>);

impl SecretStore for Secrets {
    fn read(&self, key: &str) -> std::result::Result<Option<String>, SyncError> {
        self.0.read(key)
    }
    fn write(&self, key: &str, value: &str) -> std::result::Result<(), SyncError> {
        self.0.write(key, value)
    }
    fn delete(&self, key: &str) -> std::result::Result<(), SyncError> {
        self.0.delete(key)
    }
}

pub struct Hub {
    dir: PathBuf,
    account: Mutex<Account<Secrets>>,
}

/// Tells accounts apart without keeping the address.
fn account_id(server: &str, email: &str) -> String {
    let server = server.trim().trim_end_matches('/');
    let of = format!("{server}\0{}", email.trim().to_lowercase());
    blake3::hash(of.as_bytes()).to_hex().to_string()
}

fn platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

fn with_store<T>(dir: &Path, f: impl FnOnce(&mut SyncStore) -> Result<T>) -> Result<T> {
    std::fs::create_dir_all(dir)?;
    crate::local::restrict_dir(dir);
    let lock_path = dir.join("brahma.lock");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    crate::local::restrict_file(&lock_path);
    lock.lock()?;
    let db_path = dir.join("brahma.db");
    let conn = rusqlite::Connection::open(&db_path)?;
    crate::local::restrict_file(&db_path);
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let _ = conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;",
    );
    let mut store = SyncStore::open(
        conn,
        Tables::new(
            &[],
            &[
                FILES, PACKS, NEW_PACKS, SETTINGS, FOLDERS, VERSIONS, DEVICES, HEADS,
            ],
        ),
    )
    .map_err(err)?;
    let out = f(&mut store);
    drop(store);
    drop(lock);
    out
}

fn data<T: for<'de> Deserialize<'de>>(
    store: &SyncStore,
    table: &str,
    id: &str,
) -> Result<Option<T>> {
    match store.get(table, id).map_err(err)?.filter(|r| !r.deleted) {
        Some(r) => Ok(Some(
            serde_json::from_str(r.text("data"))
                .map_err(|e| Error::Hub(format!("{table}/{id}: {e}")))?,
        )),
        None => Ok(None),
    }
}

fn put<T: Serialize>(store: &mut SyncStore, table: &str, id: &str, value: &T) -> Result<()> {
    let mut values = Map::new();
    values.insert(
        "data".into(),
        Value::String(serde_json::to_string(value).map_err(|e| Error::Hub(e.to_string()))?),
    );
    store.put(table, id, values).map_err(err)
}

fn all<T: for<'de> Deserialize<'de>>(store: &SyncStore, table: &str) -> Result<HashMap<String, T>> {
    let mut out = HashMap::new();
    for r in store.rows(table).map_err(err)? {
        // A row this version cannot read is skipped, not fatal (a newer device may add fields).
        if let Ok(v) = serde_json::from_str(r.text("data")) {
            out.insert(r.id, v);
        }
    }
    Ok(out)
}

impl Hub {
    /// The link for this device, its store in `dir`, its secrets in the system keyring.
    pub fn open(dir: &Path) -> Hub {
        Hub::with_secrets(dir, Keyring)
    }

    pub fn with_secrets(dir: &Path, secrets: impl SecretStore + Send + 'static) -> Hub {
        Hub {
            dir: dir.to_path_buf(),
            account: Mutex::new(Account::new(Secrets(Box::new(secrets)), APP, platform())),
        }
    }

    fn with_store<T>(&self, f: impl FnOnce(&mut SyncStore) -> Result<T>) -> Result<T> {
        with_store(&self.dir, f)
    }

    fn acct(&self) -> std::sync::MutexGuard<'_, Account<Secrets>> {
        self.account.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn signed_in(&self) -> bool {
        self.acct().signed_in().unwrap_or(false)
    }

    pub fn account(&self) -> Option<AccountInfo> {
        let s = self.acct().session().ok().flatten()?;
        self.signed_in().then_some(AccountInfo {
            server: s.server,
            email: s.email,
        })
    }

    pub fn device_id(&self) -> Result<String> {
        self.with_store(|s| Ok(s.device_id().to_string()))
    }

    /// Sign in to the Brahma account the other Brahma apps use.
    pub fn sign_in(&self, server: &str, email: &str, password: &str) -> Result<()> {
        let device = self.device_id()?;
        crate::local::Local::open(&self.dir)?.expect_account(&account_id(server, email))?;
        self.acct()
            .sign_in(server.trim(), email, password, &device)
            .map_err(err)
    }

    pub fn unlock_with_recovery_key(&self, key: &str) -> Result<()> {
        let device = self.device_id()?;
        self.acct()
            .unlock_with_recovery_key(key, &device)
            .map_err(err)
    }

    /// For tests: make the account (people normally make it in a Brahma app).
    pub fn sign_up(
        &self,
        server: &str,
        email: &str,
        password: &str,
        invite: &str,
    ) -> Result<String> {
        let device = self.device_id()?;
        crate::local::Local::open(&self.dir)?.expect_account(&account_id(server, email))?;
        self.acct()
            .sign_up(server, email, password, invite, &device)
            .map_err(err)
    }

    /// Forget the account on this device; the rows stay on the server and other devices.
    pub fn sign_out(&self) -> Result<()> {
        let account = self
            .acct()
            .session()
            .ok()
            .flatten()
            .map(|a| account_id(&a.server, &a.email))
            .unwrap_or_default();
        // A sync under way would go on writing this account's files into the next one's.
        let _lock = crate::engine::sync_lock(&self.dir, Some(std::time::Duration::from_secs(30)))?;
        let device = self.device_id()?;
        // In this order, so that being cut short leaves this device signed in and in good order.
        crate::local::Local::open(&self.dir)?.forget_account(&device, &account)?;
        // A device never asks the server for its own rows, so after forgetting them it would miss
        // them for good, and take older versions from elsewhere for newer. Under a new name it
        // gets everything back.
        // Both at once: a new name with the old counters would send lists that nobody reads, and
        // the old name with nothing in the store would never get its own rows back.
        self.with_store(|_| {
            let mut conn = rusqlite::Connection::open(self.dir.join("brahma.db"))?;
            conn.busy_timeout(std::time::Duration::from_secs(10))?;
            let tx = conn.transaction()?;
            tx.execute_batch(
                "DELETE FROM brahma_rows; DELETE FROM brahma_outbox; DELETE FROM brahma_cursors;
                 DELETE FROM brahma_local WHERE key <> 'tables.read';",
            )?;
            tx.execute(
                "INSERT INTO brahma_local (key, value) VALUES ('device.id', ?)",
                [crate::random_id()],
            )?;
            Ok(tx.commit()?)
        })?;
        self.acct().sign_out().map_err(err)
    }

    /// The account's data key, from which every Kosha key is derived.
    pub fn data_key(&self) -> Result<Zeroizing<[u8; 32]>> {
        self.acct()
            .data_key()
            .map_err(err)?
            .ok_or_else(|| Error::Hub("not signed in to Brahma".into()))
    }

    /// Send what changed here and fetch what changed elsewhere. Returns how many rows came in.
    pub fn sync(&self) -> Result<usize> {
        let mut account = self.acct();
        with_store(&self.dir, |store| {
            // `run` stays signed in for the next sync: the server allows only a few sign-ins a
            // minute per account, and Kosha syncs once per folder and per poll.
            match account.run(store).map_err(err)? {
                Some(r) => Ok(r.pulled),
                None => Err(Error::Hub("not signed in to Brahma".into())),
            }
        })
    }

    pub fn pending(&self) -> Result<i64> {
        self.with_store(|s| s.pending().map_err(err))
    }

    pub fn storage(&self) -> Result<Option<Storage>> {
        self.with_store(|s| data(s, SETTINGS, STORAGE_ROW))
    }

    pub fn set_storage(&self, v: &Storage) -> Result<()> {
        self.with_store(|s| put(s, SETTINGS, STORAGE_ROW, v))
    }

    pub fn packs(&self) -> Result<HashMap<String, PackRow>> {
        self.with_store(|s| {
            let mut packs = all(s, PACKS)?;
            packs.extend(all(s, NEW_PACKS)?);
            Ok(packs)
        })
    }

    pub fn has_pack(&self, id: &str) -> Result<bool> {
        self.with_store(|s| {
            Ok(data::<PackRow>(s, NEW_PACKS, id)?.is_some()
                || data::<PackRow>(s, PACKS, id)?.is_some())
        })
    }

    /// Every file row, keyed by row id (deleted ones included, marked).
    pub fn files(&self) -> Result<HashMap<String, FileRow>> {
        self.with_store(|s| all(s, FILES))
    }

    /// Write a pack row and then the file rows that need it, in one go.
    pub fn record(
        &self,
        pack: Option<(&str, &PackRow)>,
        files: &[(String, FileRow)],
    ) -> Result<()> {
        self.with_store(|s| {
            if let Some((id, row)) = pack {
                put(s, NEW_PACKS, id, row)?;
            }
            for (id, row) in files {
                put(s, FILES, id, row)?;
            }
            Ok(())
        })
    }

    pub fn folders(&self) -> Result<HashMap<String, FolderRow>> {
        self.with_store(|s| all(s, FOLDERS))
    }

    pub fn set_folder(&self, id: &str, row: &FolderRow) -> Result<()> {
        self.with_store(|s| put(s, FOLDERS, id, row))
    }

    /// Every kept version. The key is its row's id, `/`, and its number in that row.
    pub fn versions(&self) -> Result<HashMap<String, VersionRow>> {
        let rows: HashMap<String, VersionsRow> = self.with_store(|s| all(s, VERSIONS))?;
        let mut out = HashMap::new();
        for (id, row) in rows {
            let many = match row {
                VersionsRow::Many { versions } => versions,
                VersionsRow::One(v) => vec![*v],
            };
            for (n, v) in many.into_iter().enumerate() {
                out.insert(format!("{id}/{n}"), v);
            }
        }
        Ok(out)
    }

    /// Keep versions that were replaced at the same time.
    pub fn add_versions(&self, rows: &[VersionRow]) -> Result<()> {
        self.with_store(|s| {
            for some in rows.chunks(VERSIONS_PER_ROW) {
                let row = VersionsRow::Many {
                    versions: some.to_vec(),
                };
                put(s, VERSIONS, &crate::random_id(), &row)?;
            }
            Ok(())
        })
    }

    /// Every folder-index head, keyed by row id (`head\0<device>`, root).
    pub fn heads(&self) -> Result<HashMap<String, HeadRow>> {
        self.with_store(|s| all(s, HEADS))
    }

    /// Write a pack row (if any) and a folder head row in one go.
    pub fn put_head(
        &self,
        pack: Option<(&str, &PackRow)>,
        head_id: &str,
        head: &HeadRow,
    ) -> Result<()> {
        self.with_store(|s| {
            if let Some((id, row)) = pack {
                put(s, NEW_PACKS, id, row)?;
            }
            put(s, HEADS, head_id, head)?;
            Ok(())
        })
    }

    /// Record a pack row without writing per-file Brahma rows.
    pub fn put_pack(&self, id: &str, row: &PackRow) -> Result<()> {
        self.with_store(|s| put(s, NEW_PACKS, id, row))
    }

    /// Forget packs that are no longer stored.
    pub fn remove_packs(&self, ids: &[String]) -> Result<()> {
        for table in [PACKS, NEW_PACKS] {
            let here: HashMap<String, serde_json::Value> = self.with_store(|s| all(s, table))?;
            let some: Vec<String> = ids
                .iter()
                .filter(|id| here.contains_key(*id))
                .cloned()
                .collect();
            self.remove(table, &some)?;
        }
        Ok(())
    }

    /// Whether the server has this device's latest version of a row.
    pub fn is_sent(&self, table: &str, id: &str) -> Result<bool> {
        self.device_id()?; // makes the tables
        let conn = rusqlite::Connection::open(self.dir.join("brahma.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let waiting: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM brahma_outbox WHERE tbl = ? AND id = ?)",
            [table, id],
            |r| r.get(0),
        )?;
        Ok(!waiting)
    }

    /// Changes whenever a file row from before alpha.7 arrives, without reading them all.
    pub fn files_stamp(&self) -> Result<String> {
        self.device_id()?; // makes the tables
        let conn = rusqlite::Connection::open(self.dir.join("brahma.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(conn.query_row(
            "SELECT COUNT(*) || ' ' || COALESCE(MAX(hlc), '') FROM brahma_rows WHERE tbl = ?",
            [FILES],
            |r| r.get(0),
        )?)
    }

    /// Every device on the account, keyed by device id.
    pub fn devices(&self) -> Result<HashMap<String, DeviceRow>> {
        self.with_store(|s| all(s, DEVICES))
    }

    pub fn set_device(&self, id: &str, row: &DeviceRow) -> Result<()> {
        self.with_store(|s| put(s, DEVICES, id, row))
    }

    /// Delete rows for good. Their contents are cleared first, so the tombstones are small.
    pub fn remove(&self, table: &str, ids: &[String]) -> Result<()> {
        self.with_store(|s| {
            for id in ids {
                s.put(table, id, Map::new()).map_err(err)?;
                s.remove(table, id).map_err(err)?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brahma_sync::MemorySecretStore;

    #[test]
    fn rows_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let hub = Hub::with_secrets(dir.path(), MemorySecretStore::default());
        assert!(!hub.signed_in());
        let p = PackRow {
            remote: "r".into(),
            size: 3,
            hash: "h".into(),
            device: "d".into(),
            created: 1,
            dropped: None,
            bad: None,
        };
        let f = FileRow {
            root: "work".into(),
            path: "a.txt".into(),
            size: 3,
            mtime_ns: 5,
            exec: false,
            hash: "x".into(),
            chunks: vec![ChunkRef("c".into(), "p1".into(), 0, 3)],
            manifest: None,
            device: "d".into(),
            updated: 1,
            prev: 0,
            deleted: None,
        };
        hub.record(Some(("p1", &p)), &[("f1".into(), f.clone())])
            .unwrap();
        assert_eq!(hub.packs().unwrap()["p1"], p);
        assert_eq!(hub.files().unwrap()["f1"], f);
        assert!(hub.has_pack("p1").unwrap());

        let folder = FolderRow {
            device: "d".into(),
            root: "work".into(),
            path: "/w".into(),
            mode: Mode::Both,
            rules: vec![
                Rule {
                    path: "build".into(),
                    mode: Mode::Off,
                },
                Rule {
                    path: "build/keep".into(),
                    mode: Mode::Send,
                },
            ],
            ..Default::default()
        };
        assert_eq!(folder.mode_for("src/a.rs"), Mode::Both);
        // Rules about the network and power.
        let phone = FolderRow {
            wifi_only: true,
            charging_only: true,
            ..Default::default()
        };
        let wifi = Conditions::default();
        assert_eq!(phone.waits(wifi), None);
        let data = Conditions {
            metered: true,
            on_battery: false,
        };
        assert_eq!(phone.waits(data), Some("waiting for Wi-Fi"));
        let battery = Conditions {
            metered: false,
            on_battery: true,
        };
        assert_eq!(phone.waits(battery), Some("waiting for a charger"));
        // A mode from a newer Kosha reads as Off; the new fields are optional when read.
        let old: FolderRow =
            serde_json::from_str(r#"{"device":"d","root":"r","path":"/p","mode":"sideways"}"#)
                .unwrap();
        assert_eq!(
            (old.mode, old.since, old.wifi_only),
            (Mode::Off, None, false)
        );
        assert_eq!(folder.mode_for("build"), Mode::Off);
        assert_eq!(folder.mode_for("build/x.o"), Mode::Off);
        assert_eq!(folder.mode_for("build/keep/a"), Mode::Send);
        assert_eq!(folder.mode_for("builder/a"), Mode::Both);
        // Skip patterns: backed up but not synced here wherever they match, unless a rule at or
        // inside the matched part brings it back. Files that only exist while a program runs
        // are never sent.
        let mut work = FolderRow {
            skip: crate::skip::default_skip(),
            rules: vec![
                Rule {
                    path: String::new(),
                    mode: Mode::Receive,
                },
                Rule {
                    path: "site/node_modules/keep".into(),
                    mode: Mode::Both,
                },
                Rule {
                    path: "big".into(),
                    mode: Mode::Both,
                },
            ],
            ..Default::default()
        };
        assert_eq!(work.mode_for("app/node_modules/x.js"), Mode::Off);
        assert_eq!(work.mode_for("site/node_modules/keep/a"), Mode::Both);
        assert_eq!(work.mode_for("src/main.rs"), Mode::Receive);
        assert_eq!(work.mode_for("src/.git/index.lock"), Mode::Off);
        work.rules.remove(0);
        assert_eq!(work.mode_for("app/node_modules/x.js"), Mode::Send);
        assert_eq!(work.mode_for("src/main.rs"), Mode::Both);
        assert!(work.synced_here("big/models/m.bin"));
        // Unticking a part inside a folder that has its own rule still takes it out.
        work.set_synced("/big/models", "big/models/m.bin", false);
        assert_eq!(work.mode_for("big/models/m.bin"), Mode::Send);
        assert!(work.synced_here("big/notes.md"));
        work.set_synced("/big/models", "big/models/m.bin", true);
        assert!(work.synced_here("big/models/m.bin"));
        assert!(!work.skip.iter().any(|p| p == "/big/models"));
        // Ticking a part a wider pattern covers adds a rule for it.
        work.set_synced("/app/node_modules", "app/node_modules/x.js", true);
        assert!(work.synced_here("app/node_modules/x.js"));
        assert!(!work.synced_here("web/node_modules/y.js"));
        work.set_synced("/app/node_modules", "app/node_modules/x.js", false);
        assert!(!work.synced_here("app/node_modules/x.js"));
        assert!(!work.rules.iter().any(|r| r.path == "app/node_modules"));
        hub.set_folder("f", &folder).unwrap();
        hub.remove_packs(&["p1".into()]).unwrap();
        assert!(!hub.has_pack("p1").unwrap());
        assert_eq!(hub.folders().unwrap()["f"], folder);
        let row = serde_json::to_string(&f).unwrap();
        assert!(row.len() < 400, "a small file's row stays small: {row}");
    }
}
