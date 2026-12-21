//! `kosha`: the command-line way in to Kosha.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use kosha_core::Error;
use kosha_core::engine::{Event, Kosha, SyncOptions, SyncReport, VerifyOptions};
use kosha_core::hub::{FolderRow, Mode, Rule};
use kosha_core::run::{RunEvent, RunOptions};

const HELP: &str =
    "kosha — sync folders through your own server, with Telegram holding the encrypted bytes

Account and storage:
  kosha signin <brahma-server> <email>   sign in to your Brahma account (asks for the password)
  kosha unlock                           enter your recovery key after a password reset
  kosha signout
  kosha connect <storage-url>            save the storage server (asks for its API key)
  kosha status

Folders on this device:
  kosha folder add <name> <path> [both|send|receive|upload]
  kosha folder look <path> [<name>]      what is in a folder, and what would sync here
  kosha folder rule <name> <path-in-folder> both|send|receive|upload|off
  kosha folder unrule <name> <path-in-folder>
  kosha folder pause <name> | resume <name> | remove <name>
  kosha folder list                      every device's folders
  kosha sync [<name>] [--allow-mass-delete]   sync now (all folders, or one)
  kosha run [--on-metered] [--not-on-battery]
                                         keep syncing: watch for changes until stopped.
                                         Waits on metered connections unless --on-metered.
  kosha pause <minutes> | kosha resume   pause syncing on this device

One-off copies:
  kosha push <name> <folder> [--allow-mass-delete]   send a folder, one way
  kosha pull <name> <folder>                         bring a folder down, one way

Old versions and upkeep:
  kosha history <name> <path-in-folder>  list a file's versions
  kosha restore <name> <path-in-folder> <n> <save-as>   save version n (from history)
  kosha clean                            forget versions older than 30 days, free their space
  kosha verify [--deep] [--sample N]

Files deleted or replaced by a sync are moved to the folder's .kosha-trash for 30 days.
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

/// One line saying what a sync did, or nothing if it did nothing.
fn summary(r: &SyncReport) -> Option<String> {
    let mut parts = Vec::new();
    let mut add = |n: u64, what: &str| {
        if n > 0 {
            parts.push(format!("{n} {what}"));
        }
    };
    add(r.sent_new, "new sent");
    add(r.repaired, "damaged ones sent again");
    add(r.sent_changed, "changed sent");
    add(r.sent_deleted, "deletions sent");
    add(r.received, "received");
    add(r.trashed, "moved to .kosha-trash");
    add(r.conflicts.len() as u64, "conflicts");
    add(r.failed.len() as u64, "FAILED");
    if parts.is_empty() && r.held_reason.is_none() {
        return None;
    }
    if r.bytes_sent + r.bytes_fetched > 0 {
        parts.push(format!(
            "{} up, {} down",
            size(r.bytes_sent),
            size(r.bytes_fetched)
        ));
    }
    Some(parts.join(", "))
}

fn report(name: &str, r: &SyncReport) {
    println!(
        "{name}: {}",
        summary(r).unwrap_or_else(|| format!("in step ({} files)", r.same))
    );
    if let Some(why) = &r.held_reason {
        println!(
            "Held {} deletions: {why}. Check the folder; run with --allow-mass-delete to carry them out.",
            r.held_deletes
        );
    }
    list("Conflicts (both versions kept)", &r.conflicts);
    list("Skipped", &r.skipped);
    list(
        "Not kept here (rename on the device that has them)",
        &r.refused,
    );
    list("FAILED", &r.failed);
}

fn mode(s: &str) -> Result<Mode, Error> {
    match s {
        "both" => Ok(Mode::Both),
        "send" => Ok(Mode::Send),
        "receive" => Ok(Mode::Receive),
        "upload" => Ok(Mode::Upload),
        "off" => Ok(Mode::Off),
        _ => Err(Error::Message(format!(
            "'{s}' is not one of both, send, receive, upload, off"
        ))),
    }
}

fn mode_name(m: Mode) -> &'static str {
    match m {
        Mode::Both => "both ways",
        Mode::Send => "send only",
        Mode::Receive => "receive only",
        Mode::Upload => "upload (camera)",
        Mode::Off => "off",
    }
}

fn my_folder(kosha: &Kosha, name: &str) -> Result<FolderRow, Error> {
    kosha
        .my_folders()?
        .into_iter()
        .find(|f| f.root == name)
        .ok_or_else(|| {
            Error::Message(format!(
                "no folder '{name}' on this device (see `kosha folder list`)"
            ))
        })
}

fn when(secs: u64) -> String {
    let ago = kosha_core::now_secs().saturating_sub(secs);
    match ago {
        0..3600 => format!("{} min ago", ago / 60),
        3600..86400 => format!("{} h ago", ago / 3600),
        _ => format!("{} days ago", ago / 86400),
    }
}

fn short(device: &str) -> &str {
    &device[..device.len().min(8)]
}

fn folder_cmd(kosha: &Kosha, plain: &[&String]) -> Result<bool, Error> {
    if kosha.hub.account().is_none() {
        return Err(Error::Message(
            "not signed in. Run `kosha signin <server> <email>` first.".into(),
        ));
    }
    let arg = |i: usize| -> Result<&str, Error> {
        plain
            .get(i)
            .map(|s| s.as_str())
            .ok_or_else(|| Error::Message(format!("missing arguments\n\n{HELP}")))
    };
    match arg(0)? {
        "look" => {
            let path = std::path::absolute(arg(1)?)?;
            let name = plain.get(2).map_or("", |s| s.as_str());
            if name.is_empty() && !path.is_dir() {
                return Err(Error::Message(format!(
                    "{} is not a folder",
                    path.display()
                )));
            }
            let entries = kosha_core::select::entries(kosha, &path, name, |files, bytes| {
                if files > 0 && files.is_multiple_of(50_000) {
                    eprint!("\rScanning… {files} files ({})   ", size(bytes));
                    let _ = std::io::stderr().flush();
                }
                true
            })?;
            if entries.len() >= 50_000 {
                eprintln!();
            }
            let mut projects = kosha_core::select::classify(&entries, None);
            let folder = match my_folder(kosha, name) {
                Ok(f) => f,
                Err(_) => FolderRow {
                    skip: kosha_core::select::recommended_skip(&projects),
                    ..Default::default()
                },
            };
            kosha_core::select::refresh(&mut projects, &folder);
            let tick = |on: bool| if on { "[x]" } else { "[ ]" };
            for p in &projects {
                let name = if p.name.is_empty() {
                    "(files at the top)"
                } else {
                    &p.name
                };
                println!(
                    "{} {name}  {} in {} files",
                    tick(p.synced),
                    size(p.size),
                    p.files
                );
                for g in &p.groups {
                    let on = p.synced && (g.items.is_empty() || g.items.iter().all(|i| i.synced));
                    println!(
                        "    {} {}  {}, {} files. {}",
                        tick(on),
                        g.label,
                        size(g.size),
                        g.files,
                        g.reason
                    );
                    for i in g.items.iter().take(5) {
                        println!("          {}  {}", i.pattern, size(i.size));
                    }
                    if g.items.len() > 5 {
                        println!("          … and {} more", g.items.len() - 5);
                    }
                }
            }
            let t = kosha_core::select::totals(&projects);
            println!(
                "\nBacked up: everything, {} in {} files. Syncs to this computer: {} in {} files.",
                size(t.bytes),
                t.files,
                size(t.synced_bytes),
                t.synced_files
            );
        }
        "add" => {
            let name = arg(1)?;
            if my_folder(kosha, name).is_ok() {
                return Err(Error::Message(format!(
                    "folder '{name}' already exists on this device"
                )));
            }
            let path = std::path::absolute(arg(2)?)?;
            if !path.is_dir() {
                return Err(Error::Message(format!(
                    "{} is not a folder",
                    path.display()
                )));
            }
            let m = plain
                .get(3)
                .map(|s| mode(s))
                .transpose()?
                .unwrap_or(Mode::Both);
            if m == Mode::Off {
                return Err(Error::Message(
                    "a folder is both, send, receive or upload; pause it to stop it".into(),
                ));
            }
            // Everything is backed up; Kosha's picks decide what syncs to this computer.
            let entries = kosha_core::select::entries(kosha, &path, name, |files, bytes| {
                if files > 0 && files.is_multiple_of(50_000) {
                    eprint!("\rScanning… {files} files ({})   ", size(bytes));
                    let _ = std::io::stderr().flush();
                }
                true
            })?;
            if entries.len() >= 50_000 {
                eprintln!();
            }
            let projects = kosha_core::select::classify(&entries, None);
            let mut folder = FolderRow {
                device: String::new(),
                root: arg(1)?.to_string(),
                path: path.to_string_lossy().into_owned(),
                mode: m,
                rules: Vec::new(),
                paused: false,
                skip: kosha_core::select::recommended_skip(&projects),
                ..Default::default()
            };
            let mut shown = projects.clone();
            kosha_core::select::refresh(&mut shown, &folder);
            let t = kosha_core::select::totals(&shown);
            kosha.set_folder(folder.clone())?;
            folder
                .skip
                .retain(|p| !kosha_core::skip::DEFAULT_SKIP.contains(&p.as_str()));
            println!(
                "Added '{}' at {} ({}). `kosha sync` or `kosha run` to start.",
                arg(1)?,
                path.display(),
                mode_name(m)
            );
            println!(
                "Backed up: everything, {} in {} files. Syncs to this computer: {} in {} files.",
                size(t.bytes),
                t.files,
                size(t.synced_bytes),
                t.synced_files
            );
            println!(
                "Not synced here, wherever they are (change this in the app): {}",
                kosha_core::skip::DEFAULT_SKIP.join(" ")
            );
            if !folder.skip.is_empty() {
                println!("Also not synced here: {}", folder.skip.join("  "));
            }
        }
        "rule" | "unrule" => {
            let mut f = my_folder(kosha, arg(1)?)?;
            let p = arg(2)?.trim_matches('/').to_string();
            f.rules.retain(|r| r.path.trim_matches('/') != p);
            if arg(0)? == "rule" {
                f.rules.push(Rule {
                    path: p.clone(),
                    mode: mode(arg(3)?)?,
                });
            }
            f.rules.sort_by(|a, b| a.path.cmp(&b.path));
            let now = f.mode_for(&p);
            kosha.set_folder(f)?;
            println!("Saved. '{p}' is now {}.", mode_name(now));
        }
        "pause" | "resume" => {
            let mut f = my_folder(kosha, arg(1)?)?;
            f.paused = arg(0)? == "pause";
            kosha.set_folder(f)?;
            println!(
                "{} '{}'.",
                if arg(0)? == "pause" {
                    "Paused"
                } else {
                    "Resumed"
                },
                arg(1)?
            );
        }
        "remove" => {
            my_folder(kosha, arg(1)?)?;
            kosha.remove_folder("", arg(1)?)?;
            println!(
                "'{}' no longer syncs on this device. Its files stay where they are.",
                arg(1)?
            );
        }
        "list" => {
            let _ = kosha.hub.sync();
            let me = kosha.hub.device_id()?;
            let mut all: Vec<FolderRow> = kosha.all_folders()?.into_values().collect();
            all.sort_by(|a, b| {
                (a.root.as_str(), a.device != me).cmp(&(b.root.as_str(), b.device != me))
            });
            if all.is_empty() {
                println!("No folders yet. Add one with `kosha folder add <name> <path>`.");
            }
            for f in all {
                let who = if f.device == me {
                    "this device".to_string()
                } else {
                    format!("device {}", short(&f.device))
                };
                let paused = if f.paused { ", paused" } else { "" };
                println!(
                    "{} on {who}: {} ({}{paused})",
                    f.root,
                    f.path,
                    mode_name(f.mode)
                );
                for r in &f.rules {
                    println!("    {}: {}", r.path, mode_name(r.mode));
                }
            }
        }
        other => {
            return Err(Error::Message(format!(
                "unknown folder command '{other}'\n\n{HELP}"
            )));
        }
    }
    Ok(true)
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
    let opts = SyncOptions {
        allow_mass_delete: flag("--allow-mass-delete"),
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
            let mine = kosha.my_folders()?;
            for (name, files, bytes) in kosha.folders()? {
                let here = mine
                    .iter()
                    .find(|f| f.root == name)
                    .map(|f| format!(" — here at {}", f.path))
                    .unwrap_or_default();
                println!("  {name}: {files} files, {}{here}", size(bytes));
            }
            let pending = kosha.hub.pending()?;
            if pending > 0 {
                println!("{pending} index changes not yet on the Brahma server.");
            }
        }
        Some("folder") => return folder_cmd(&kosha, &plain),
        Some("sync") => {
            let mut folders = kosha.my_folders()?;
            if let Some(name) = plain.first() {
                folders.retain(|f| &f.root == *name);
                if folders.is_empty() {
                    return Err(Error::Message(format!("no folder '{name}' on this device")));
                }
            } else {
                folders.retain(|f| !f.paused);
            }
            if folders.is_empty() {
                println!(
                    "No folders on this device yet. Add one with `kosha folder add <name> <path>`."
                );
            }
            let mut ok = true;
            for f in folders {
                let mut p = printer(true);
                match kosha.sync(&f, opts, &mut p) {
                    Ok(r) => {
                        ok &= r.failed.is_empty();
                        report(&f.root, &r);
                    }
                    Err(e) => {
                        ok = false;
                        println!("{}: {e}", f.root);
                    }
                }
            }
            return Ok(ok);
        }
        Some("run") => {
            println!("Kosha is syncing this device's folders. Stop with Ctrl+C.");
            let stop = AtomicBool::new(false);
            let ropts = RunOptions {
                pause_on_metered: !flag("--on-metered"),
                pause_on_battery: flag("--not-on-battery"),
                ..RunOptions::default()
            };
            kosha.run(&stop, ropts, &mut |e| match e {
                RunEvent::Synced { root, report: r } => {
                    if let Some(s) = summary(r) {
                        println!("{root}: {s}");
                        for c in &r.conflicts {
                            println!("  conflict: {c}");
                        }
                        for f in &r.failed {
                            println!("  FAILED: {f}");
                        }
                    }
                }
                RunEvent::Failed { root: "", error } => println!("{error}"),
                RunEvent::Failed { root, error } => println!("{root}: {error}"),
                RunEvent::Cleaned(r)
                    if r.packs_dropped + r.versions_dropped + r.deletions_dropped > 0 =>
                {
                    println!(
                        "Cleaned up: {} old versions, {} packs ({} freed).",
                        r.versions_dropped,
                        r.packs_dropped,
                        size(r.bytes_freed)
                    )
                }
                RunEvent::Paused(Some(why)) => println!("Waiting: {why}."),
                RunEvent::Paused(None) => println!("Syncing again."),
                RunEvent::Checked(r) if !r.packs_bad.is_empty() => println!(
                    "Weekly check: {} DAMAGED packs: {:?}. Devices with intact copies send the files again; `kosha verify --deep` lists what is still damaged.",
                    r.packs_bad.len(),
                    r.packs_bad
                ),
                _ => {}
            })?;
        }
        Some("push") => {
            need(2)?;
            let mut p = printer(true);
            let r = kosha.push(plain[0], &PathBuf::from(plain[1]), opts, &mut p)?;
            report(plain[0], &r);
            return Ok(r.failed.is_empty());
        }
        Some("pull") => {
            need(2)?;
            let mut p = printer(false);
            let r = kosha.pull(plain[0], &PathBuf::from(plain[1]), &mut p)?;
            report(plain[0], &r);
            return Ok(r.failed.is_empty());
        }
        Some("pause") => {
            need(1)?;
            let mins: u64 = plain[0].parse().map_err(|_| {
                Error::Message(format!("'{}' is not a number of minutes", plain[0]))
            })?;
            kosha.pause_until(kosha_core::now_secs() + mins * 60)?;
            println!("Paused for {mins} minutes. `kosha resume` starts again sooner.");
        }
        Some("resume") => {
            kosha.pause_until(0)?;
            println!("Syncing is no longer paused.");
        }
        Some("history") => {
            need(2)?;
            let versions = kosha.history(plain[0], plain[1])?;
            if versions.is_empty() {
                println!("Kosha has no versions of {} in '{}'.", plain[1], plain[0]);
            }
            for (i, v) in versions.iter().enumerate() {
                let state = match v.deleted {
                    Some(t) => format!("deleted {}", when(t)),
                    None if i == 0 => "current".to_string(),
                    None => format!("saved {}", when(v.updated)),
                };
                println!(
                    "  {i}: {}, {state}, from device {}",
                    size(v.size),
                    short(&v.device)
                );
            }
        }
        Some("restore") => {
            need(4)?;
            let versions = kosha.history(plain[0], plain[1])?;
            let n: usize = plain[2]
                .parse()
                .map_err(|_| Error::Message(format!("'{}' is not a version number", plain[2])))?;
            let v = versions
                .get(n)
                .ok_or_else(|| Error::Message(format!("there is no version {n}")))?;
            kosha.restore(v, &PathBuf::from(plain[3]))?;
            println!("Saved version {n} of {} as {}.", plain[1], plain[3]);
        }
        Some("clean") => {
            let r = kosha.clean()?;
            println!(
                "Forgot {} old versions and {} old deletions; removed {} packs ({} freed).",
                r.versions_dropped,
                r.deletions_dropped,
                r.packs_dropped,
                size(r.bytes_freed)
            );
            if r.packs_marked > 0 {
                println!(
                    "{} unused packs are marked and go in a clean-up two or more days from now.",
                    r.packs_marked
                );
            }
        }
        Some("verify") => {
            let sample = args
                .iter()
                .position(|a| a == "--sample")
                .and_then(|i| args.get(i + 1))
                .and_then(|v| v.parse().ok());
            let vopts = VerifyOptions {
                deep: flag("--deep"),
                sample,
            };
            let mut p = printer(false);
            let r = kosha.verify(vopts, &mut p)?;
            println!(
                "Checked {} packs and {} files.",
                r.packs_checked, r.files_checked
            );
            list("Damaged or missing packs", &r.packs_bad);
            list("Files that cannot be rebuilt", &r.files_bad);
            if !r.packs_bad.is_empty() {
                println!(
                    "Damaged packs are marked. Each device that has an intact copy of an affected file sends it again on its next sync."
                );
            }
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
