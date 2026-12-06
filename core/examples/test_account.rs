//! A test account for trying an app build by hand, such as the phone app against the test
//! servers on this computer (`scripts/test-phone.sh` runs this). It signs up on a fresh test
//! Brahma server, connects the test teldrive and syncs a folder of sample files. Secrets stay in
//! memory, so this computer's own Kosha and keyring are never touched.
//!
//! cargo run -p kosha-core --example test_account -- <server> <setup-code> <teldrive-url> \
//!     <teldrive-key> <folder-name> <folder-path>

use kosha_core::engine::{Kosha, SyncOptions};
use kosha_core::hub::{FolderRow, Hub, Mode};

pub const EMAIL: &str = "person@example.com";
pub const PASSWORD: &str = "correct horse battery staple";

fn main() -> kosha_core::Result<()> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [server, setup, td_url, td_key, root, path] = &a[..] else {
        eprintln!(
            "usage: test_account <server> <setup-code> <teldrive-url> <teldrive-key> <folder-name> <folder-path>"
        );
        std::process::exit(2);
    };
    let home = std::path::Path::new(path).with_extension("kosha-home");
    let k = Kosha::new(
        &home,
        Hub::with_secrets(&home, brahma_sync::MemorySecretStore::default()),
    );
    k.hub.sign_up(server, EMAIL, PASSWORD, setup)?;
    k.connect(td_url, td_key)?;
    k.set_folder(FolderRow {
        device: String::new(),
        root: root.clone(),
        path: path.clone(),
        mode: Mode::Both,
        rules: Vec::new(),
        paused: false,
        ..Default::default()
    })?;
    k.rename_device("test laptop")?;
    let f = k.my_folders()?.remove(0);
    let r = k.sync(&f, SyncOptions::default(), &mut |_| true)?;
    println!("Signed up {EMAIL} and sent {} files.", r.sent_new);
    Ok(())
}
