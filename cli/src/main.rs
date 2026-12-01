//! `kosha`: the command-line way in to Kosha.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use kosha_core::Error;
use kosha_core::engine::{Event, Kosha, PushOptions, VerifyOptions};

const HELP: &str =
    "kosha — sync folders through your own server, with Telegram holding the encrypted bytes

Usage:
  kosha signin <brahma-server> <email>   sign in to your Brahma account (asks for the password)
  kosha unlock                           enter your recovery key after a password reset
  kosha signout
  kosha connect <storage-url>            save the storage server (asks for its API key)
  kosha status
  kosha push <name> <folder> [--allow-mass-delete]
  kosha pull <name> <folder>
  kosha verify [--deep] [--sample N]

The password, recovery key and API key can also come from KOSHA_PASSWORD,
KOSHA_RECOVERY_KEY and KOSHA_API_KEY. KOSHA_HOME moves Kosha's state folder.";

fn secret(var: &str, prompt: &str) -> Result<String, Error> {
    if let Ok(v) = std::env::var(var) {
        return Ok(v);
    }
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password(prompt).map_err(Error::Io);
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

fn size(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn printer(verbose: bool) -> impl FnMut(&Event) -> bool {
    let mut files = 0u64;
    move |e| {
        match e {
            Event::File { .. } => {
                files += 1;
                if verbose && files.is_multiple_of(1000) {
                    eprintln!("  {files} files looked at");
                }
            }
            Event::Part { pack, no, of } if *of > 1 => {
                eprintln!("  pack {}: part {no} of {of}", &pack[..8])
            }
            Event::PackSent { pack, bytes } => {
                eprintln!("  sent pack {} ({})", &pack[..8], size(*bytes))
            }
            Event::Conflict { path, copy } => {
                eprintln!("  conflict: {path} changed here too; theirs saved as {copy}")
            }
            Event::PackChecked { pack, ok: false } => {
                eprintln!("  pack {pack} is DAMAGED or missing")
            }
            _ => {}
        }
        true
    }
}

fn list(title: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    println!("{title} ({}):", items.len());
    for i in items.iter().take(20) {
        println!("  {i}");
    }
    if items.len() > 20 {
        println!("  … and {} more", items.len() - 20);
    }
}

fn run(args: &[String]) -> Result<bool, Error> {
    let kosha = Kosha::open(&kosha_core::default_home());
    let flag = |f: &str| args.iter().any(|a| a == f);
    let plain: Vec<&String> = args
        .iter()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .collect();
    let need = |n: usize| -> Result<(), Error> {
        if plain.len() < n {
            Err(Error::Message(format!("missing arguments\n\n{HELP}")))
        } else {
            Ok(())
        }
    };
    match args.first().map(String::as_str) {
        Some("signin") => {
            need(2)?;
            let pw = secret("KOSHA_PASSWORD", "Brahma password: ")?;
            match kosha.hub.sign_in(plain[0], plain[1], &pw) {
                Err(Error::RecoveryKeyNeeded) => {
                    println!(
                        "Signed in, but your password was reset: run `kosha unlock` with your recovery key."
                    );
                    return Ok(false);
                }
                r => r?,
            }
            kosha.hub.sync()?;
            println!("Signed in to Brahma as {}.", plain[1]);
        }
        Some("unlock") => {
            let key = secret("KOSHA_RECOVERY_KEY", "Recovery key: ")?;
            kosha.hub.unlock_with_recovery_key(&key)?;
            kosha.hub.sync()?;
            println!("Unlocked.");
        }
        Some("signout") => {
            kosha.hub.sign_out()?;
            println!("Signed out on this device. Your files and index stay on the server.");
        }
        Some("connect") => {
            need(1)?;
            let key = secret("KOSHA_API_KEY", "Storage API key: ")?;
            kosha.connect(plain[0], &key)?;
            println!(
                "Storage server saved in your Brahma account; your other devices will use it."
            );
        }
        Some("status") => {
            match kosha.hub.account() {
                Some(a) => println!("Brahma: signed in as {} ({})", a.email, a.server),
                None => {
                    println!("Brahma: not signed in. Run `kosha signin <server> <email>`.");
                    return Ok(true);
                }
            }
            let _ = kosha.hub.sync();
            match kosha.hub.storage()? {
                Some(s) => println!("Storage: {}", s.url),
                None => println!("Storage: not set. Run `kosha connect <url>` on one device."),
            }
            for (name, files, bytes) in kosha.folders()? {
                println!("  {name}: {files} files, {}", size(bytes));
            }
            let pending = kosha.hub.pending()?;
            if pending > 0 {
                println!("{pending} index changes not yet on the Brahma server.");
            }
        }
        Some("push") => {
            need(2)?;
            let opts = PushOptions {
                allow_mass_delete: flag("--allow-mass-delete"),
            };
            let mut p = printer(true);
            let r = kosha.push(plain[0], &PathBuf::from(plain[1]), opts, &mut p)?;
            println!(
                "Pushed '{}': {} new, {} changed, {} unchanged, {} deleted; {} packs, {} sent, {} read.",
                plain[0],
                r.new,
                r.changed,
                r.same,
                r.deleted,
                r.packs,
                size(r.bytes_sent),
                size(r.bytes_read)
            );
            if let Some(why) = &r.held_reason {
                println!(
                    "Held {} deletions: {why}. Check the folder; push with --allow-mass-delete to send them.",
                    r.held_deletes
                );
            }
            list("Skipped", &r.skipped);
        }
        Some("pull") => {
            need(2)?;
            let mut p = printer(false);
            let r = kosha.pull(plain[0], &PathBuf::from(plain[1]), &mut p)?;
            println!(
                "Pulled '{}': {} written, {} already here, {} fetched.",
                plain[0],
                r.pulled,
                r.same,
                size(r.bytes_fetched)
            );
            if r.deleted_elsewhere > 0 {
                println!(
                    "{} files were deleted on another device and are kept here.",
                    r.deleted_elsewhere
                );
            }
            list("Conflicts (both versions kept)", &r.conflicts);
            list("Skipped", &r.skipped);
            list("FAILED", &r.failed);
            return Ok(r.failed.is_empty());
        }
        Some("verify") => {
            let sample = args
                .iter()
                .position(|a| a == "--sample")
                .and_then(|i| args.get(i + 1))
                .and_then(|v| v.parse().ok());
            let opts = VerifyOptions {
                deep: flag("--deep"),
                sample,
            };
            let mut p = printer(false);
            let r = kosha.verify(opts, &mut p)?;
            println!(
                "Checked {} packs and {} files.",
                r.packs_checked, r.files_checked
            );
            list("Damaged or missing packs", &r.packs_bad);
            list("Files that cannot be rebuilt", &r.files_bad);
            let ok = r.packs_bad.is_empty() && r.files_bad.is_empty();
            if ok {
                println!("Everything checked is intact.");
            }
            return Ok(ok);
        }
        Some("version" | "--version" | "-V") => println!("kosha {}", env!("CARGO_PKG_VERSION")),
        _ => {
            println!("{HELP}");
        }
    }
    std::io::stdout().flush()?;
    Ok(true)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("kosha: {e}");
            ExitCode::from(2)
        }
    }
}
