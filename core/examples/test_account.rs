//! A test account for trying an app build by hand, such as the phone app against the test
//! servers on this computer (`scripts/test-phone.sh` runs this). It signs up on a fresh test
//! Brahma server, connects the test teldrive and syncs a folder of sample files, as a device
//! called "test laptop". That device's secrets stay in a plain file in its test home, so this
//! computer's own Kosha and keyring are never touched, and the "laptop" can sync again later.
//!
//! cargo run -p kosha-core --example test_account -- setup <server> <setup-code> \
//!     <teldrive-url> <teldrive-key> <folder-name> <folder-path>
//! cargo run -p kosha-core --example test_account -- join <server> <folder-name> <folder-path>
//! cargo run -p kosha-core --example test_account -- sync <folder-path>
//!
//! `join` is a second laptop on the same account, to try two systems against each other.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use brahma_sync::{SecretStore, SyncError};
use kosha_core::engine::{Kosha, SyncOptions};
use kosha_core::hub::{FolderRow, Hub, Mode};

pub const EMAIL: &str = "person@example.com";
pub const PASSWORD: &str = "correct horse battery staple";

/// Secrets in a JSON file. For a throwaway test account only.
struct FileSecrets(PathBuf);

impl FileSecrets {
    fn all(&self) -> HashMap<String, String> {
        std::fs::read(&self.0)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    fn save(&self, all: &HashMap<String, String>) -> Result<(), SyncError> {
        std::fs::write(&self.0, serde_json::to_vec(all).unwrap_or_default())
            .map_err(|e| SyncError::Message(e.to_string()))
    }
}

impl SecretStore for FileSecrets {
    fn read(&self, key: &str) -> Result<Option<String>, SyncError> {
        Ok(self.all().remove(key))
    }
    fn write(&self, key: &str, value: &str) -> Result<(), SyncError> {
        let mut all = self.all();
        all.insert(key.into(), value.into());
        self.save(&all)
    }
    fn delete(&self, key: &str) -> Result<(), SyncError> {
        let mut all = self.all();
        all.remove(key);
        self.save(&all)
    }
}

fn laptop(path: &str) -> Kosha {
    let home = Path::new(path).with_extension("kosha-home");
    std::fs::create_dir_all(&home).expect("test home");
    Kosha::new(
        &home,
        Hub::with_secrets(&home, FileSecrets(home.join("test-secrets.json"))),
    )
}

/// One sync of the test laptop's folder; `allow_mass_delete` carries out a large deletion
/// that would otherwise be held, as the app does when the person says so.
fn sync(k: &Kosha, allow_mass_delete: bool) -> kosha_core::Result<()> {
    let f = k.my_folders()?.remove(0);
    let r = k.sync(&f, SyncOptions { allow_mass_delete }, &mut |_| true)?;
    println!(
        "test laptop: sent {} new, {} changed, {} deleted; received {}, trashed {}; {} the same.",
        r.sent_new, r.sent_changed, r.sent_deleted, r.received, r.trashed, r.same
    );
    for x in r.failed.iter().chain(&r.refused).chain(&r.conflicts) {
        println!("test laptop: {x}");
    }
    if let Some(why) = &r.held_reason {
        println!("test laptop: held {} deletions: {why}", r.held_deletes);
    }
    Ok(())
}

fn main() -> kosha_core::Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    match &a[..] {
        [cmd, server, setup, td_url, td_key, root, path] if cmd == "setup" => {
            let k = laptop(path);
            k.hub.sign_up(server, EMAIL, PASSWORD, setup)?;
            k.connect(td_url, td_key)?;
            k.set_folder(FolderRow {
                root: root.clone(),
                path: path.clone(),
                mode: Mode::Both,
                ..Default::default()
            })?;
            k.rename_device("test laptop")?;
            println!("Signed up {EMAIL}.");
            sync(&k, false)
        }
        [cmd, server, root, path] if cmd == "join" => {
            let k = laptop(path);
            k.hub.sign_in(server, EMAIL, PASSWORD)?;
            k.set_folder(FolderRow {
                root: root.clone(),
                path: path.clone(),
                mode: Mode::Both,
                ..Default::default()
            })?;
            k.rename_device("second laptop")?;
            sync(&k, false)
        }
        [cmd, path] if cmd == "sync" => sync(&laptop(path), false),
        [cmd, flag, path] if cmd == "sync" && flag == "--delete" => sync(&laptop(path), true),
        _ => {
            eprintln!(
                "usage: test_account setup <server> <setup-code> <teldrive-url> <teldrive-key> <folder-name> <folder-path>\n       test_account join <server> <folder-name> <folder-path>\n       test_account sync [--delete] <folder-path>"
            );
            std::process::exit(2);
        }
    }
}
