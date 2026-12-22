//! Kosha's desktop app: the window, the tray, and the background sync loop, in one process.
//! The window's commands are thin calls into `kosha-core`, so the app and the `kosha` command
//! always agree.
//!
//! The app speaks up only when you need to act: a conflict, held deletions, a folder that
//! failed, damaged storage, or no contact with your server for a day. Everything else is a
//! quiet state in the tray.

#[cfg(target_os = "android")]
mod phone;
#[cfg(desktop)]
mod tray;
mod update;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kosha_core::device::name_for;
use kosha_core::engine::{Entry, FetchReport, Kosha, SyncOptions, VerifyOptions};
use kosha_core::hub::{DeviceRow, FileRow, FolderRow, Mode, Rule};
use kosha_core::local::{Activity, Local};
use kosha_core::manage::{self, Conflict, Keep, Trashed};
use kosha_core::run::{RunEvent, RunOptions};
use kosha_core::select::{self, Project, Totals};
use kosha_core::teldrive::{Login, TelegramLogin};
use kosha_core::{Error, now_secs};
use serde::{Deserialize, Serialize};
use tauri::{App, AppHandle, Emitter, Manager};
#[cfg(desktop)]
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
#[cfg(desktop)]
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;

/// Being offline is a state, not something to act on, until it has lasted this long.
const QUIET_TOO_LONG: u64 = 24 * 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Look {
    Ok,
    Syncing,
    Paused,
    Needs,
}

/// What the background loop last told us.
#[derive(Default)]
struct Live {
    syncing: Option<String>,
    /// A big transfer in the folder syncing now ("sending 3 of 40"), and when it was last shown.
    moving: Option<(String, std::time::Instant)>,
    paused: Option<String>,
    /// Folder name (or "" for the server) → what went wrong.
    failures: BTreeMap<String, Failure>,
    /// Folder name → (deletions held, why).
    held: BTreeMap<String, (u64, String)>,
    /// Folder name → files this computer cannot hold under their names (`path: why`).
    refused: BTreeMap<String, Vec<String>>,
    damaged: Vec<String>,
    /// Folder name → why it waits by its own rule ("waiting for Wi-Fi").
    waiting: BTreeMap<String, &'static str>,
    /// Folder name → conflict copies in it, counted after each sync.
    conflicts: BTreeMap<String, usize>,
    /// What has already been notified, so nothing is said twice.
    notified: BTreeSet<String>,
    /// A newer version on offer, from the last check.
    update: Option<update::UpdateView>,
}

struct Failure {
    text: String,
    /// The server or storage could not be reached at all.
    offline: bool,
    /// When this run of failures began.
    since: u64,
}

impl Live {
    fn fail(&mut self, root: &str, text: String, offline: bool) {
        let since = self.failures.get(root).map_or_else(now_secs, |f| f.since);
        self.failures.insert(root.to_string(), Failure { text, offline, since });
    }
}

/// Whether a failure needs you yet: at once, or after a day of being offline (counted from the
/// last success, when there was one).
fn serious(f: &Failure, last_ok: Option<u64>) -> bool {
    !f.offline || now_secs() > last_ok.unwrap_or(f.since) + QUIET_TOO_LONG
}

struct Shared {
    kosha: Arc<Kosha>,
    live: Mutex<Live>,
    run: Mutex<Option<(Arc<AtomicBool>, JoinHandle<()>)>>,
    /// The checkbox screen's list for the folder it shows, kept while it is open.
    choices: Mutex<Option<Vec<Project>>>,
}

type St<'a> = tauri::State<'a, Shared>;
type Res<T> = Result<T, String>;

/// Run a command's work off the async threads. The engine is blocking (disk, and reqwest's
/// blocking client, which must never be made or dropped on an async thread).
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    tokio::task::block_in_place(f)
}

fn msg(e: Error) -> String {
    e.to_string()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Need {
    /// failed, held, conflicts, damaged, missing, refused
    kind: &'static str,
    root: String,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderView {
    #[serde(flatten)]
    row: FolderRow,
    files: u64,
    bytes: u64,
    last_synced: Option<u64>,
    conflicts: usize,
    exists: bool,
    waiting: Option<&'static str>,
    /// Where it is, in words, when its path means nothing to a person (Kosha's own folders).
    place: Option<&'static str>,
    /// Files this computer cannot hold under their names (`path: why`).
    refused: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Overview {
    signed_in: bool,
    email: Option<String>,
    server: Option<String>,
    storage: Option<String>,
    look: Look,
    sentence: String,
    needs: Vec<Need>,
    folders: Vec<FolderView>,
    paused: Option<String>,
    paused_until: Option<u64>,
    last_contact: Option<u64>,
    /// Running on a phone: no tray or start-at-login, and syncing folders is optional.
    phone: bool,
    /// A newer version on offer.
    update: Option<update::UpdateView>,
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn overview(s: &Shared) -> Overview {
    let k = &s.kosha;
    let account = k.hub.account();
    let storage = k.hub.storage().ok().flatten().map(|s| s.url);
    let mine = if account.is_some() { k.my_folders().unwrap_or_default() } else { Vec::new() };
    let sizes: BTreeMap<String, (u64, u64)> =
        k.folders().unwrap_or_default().into_iter().map(|(r, f, b)| (r, (f, b))).collect();
    let last_contact = k.last_contact();
    let mut live = s.live.lock().unwrap();
    let mut needs = Vec::new();
    let mut offline = false;
    let mut folders = Vec::new();
    for f in mine {
        let dir = Path::new(&f.path);
        let exists = dir.is_dir();
        let conflicts = *live.conflicts.entry(f.root.clone()).or_insert_with(|| manage::conflicts(dir).len());
        if !exists && !f.mode.receives() && !f.paused {
            needs.push(Need {
                kind: "missing",
                root: f.root.clone(),
                text: format!("{} is missing at {}.", f.root, f.path),
            });
        }
        if let Some((n, why)) = live.held.get(&f.root) {
            needs.push(Need {
                kind: "held",
                root: f.root.clone(),
                text: format!("Kosha held {} in {}: {why}.", plural(*n, "deletion", "deletions"), f.root),
            });
        }
        let refused = live.refused.get(&f.root).cloned().unwrap_or_default();
        if !refused.is_empty() {
            needs.push(Need {
                kind: "refused",
                root: f.root.clone(),
                text: format!(
                    "{} in {} cannot be kept on this {}. Rename {} on the device that has {}.",
                    plural(refused.len() as u64, "file", "files"),
                    f.root,
                    if cfg!(mobile) { "phone" } else { "computer" },
                    if refused.len() == 1 { "it" } else { "them" },
                    if refused.len() == 1 { "it" } else { "them" },
                ),
            });
        }
        let last_synced = k.last_synced(&f.root).ok().flatten();
        if let Some(e) = live.failures.get(&f.root) {
            if serious(e, last_synced) {
                let text = if e.offline {
                    format!("{} has not synced for over a day: {}", f.root, e.text)
                } else {
                    format!("{} could not sync: {}", f.root, e.text)
                };
                needs.push(Need { kind: "failed", root: f.root.clone(), text });
            } else {
                offline = true;
            }
        }
        if conflicts > 0 {
            needs.push(Need {
                kind: "conflicts",
                root: f.root.clone(),
                text: format!("{} in {} changed on two devices.", plural(conflicts as u64, "file", "files"), f.root),
            });
        }
        let (files, bytes) = sizes.get(&f.root).copied().unwrap_or_default();
        let waiting = live.waiting.get(&f.root).copied();
        let place = dir.starts_with(k.home()).then_some("Files you shared to Kosha from other apps");
        folders.push(FolderView { row: f, files, bytes, last_synced, conflicts, exists, waiting, place, refused });
    }
    if let Some(e) = live.failures.get("") {
        if serious(e, last_contact) {
            let text = if e.offline {
                format!("Kosha has not reached your server for over a day: {}", e.text)
            } else {
                format!("Kosha ran into a problem: {}", e.text)
            };
            needs.push(Need { kind: "failed", root: String::new(), text });
        } else {
            offline = true;
        }
    }
    if !live.damaged.is_empty() {
        needs.push(Need {
            kind: "damaged",
            root: String::new(),
            text: format!(
                "{} damaged in storage. Each device that has an intact copy sends it again when it syncs; open Kosha on a device that has {}.",
                plural(live.damaged.len() as u64, "file is", "files are"),
                if live.damaged.len() == 1 { "it" } else { "them" }
            ),
        });
    }
    let (look, sentence) = if let Some(n) = needs.first() {
        let text = if needs.len() == 1 { n.text.clone() } else { format!("{} things need you.", needs.len()) };
        (Look::Needs, text)
    } else if let Some(why) = &live.paused {
        (Look::Paused, format!("Waiting: {why}."))
    } else if offline {
        (Look::Paused, "Offline: Kosha cannot reach your server right now and keeps trying.".into())
    } else if let Some(root) = &live.syncing {
        match &live.moving {
            Some((m, _)) => (Look::Syncing, format!("Syncing {root}: {m}…")),
            None => (Look::Syncing, format!("Syncing {root}…")),
        }
    } else if let Some(f) = folders.iter().find(|f| f.waiting.is_some()) {
        let why = f.waiting.unwrap_or_default();
        (Look::Paused, format!("{} is {why}.", f.row.root))
    } else if account.is_some() && storage.is_some() && folders.is_empty() && cfg!(mobile) {
        (Look::Ok, "No folder syncs on this phone yet. Browse shows everything in your account.".into())
    } else if account.is_none() || storage.is_none() || folders.is_empty() {
        (Look::Paused, "Not set up yet.".into())
    } else {
        (Look::Ok, "Everything is up to date.".into())
    };
    Overview {
        signed_in: account.is_some(),
        email: account.as_ref().map(|a| a.email.clone()),
        server: account.map(|a| a.server),
        storage,
        look,
        sentence,
        needs,
        folders,
        paused: live.paused.clone(),
        paused_until: k.paused_until(),
        last_contact,
        phone: cfg!(mobile),
        update: live.update.clone(),
    }
}

/// Tell the window and the tray, and notify about anything new that needs you.
fn publish(app: &AppHandle) {
    let s = app.state::<Shared>();
    let o = overview(&s);
    #[cfg(desktop)]
    tray::show(app, o.look, &o.sentence);
    let fresh: Vec<String> = {
        let mut live = s.live.lock().unwrap();
        let before = live.notified.clone();
        live.notified.retain(|t| o.needs.iter().any(|n| &n.text == t));
        let fresh: Vec<String> =
            o.needs.iter().map(|n| n.text.clone()).filter(|t| live.notified.insert(t.clone())).collect();
        // Kept on disk, so starting the app again does not repeat what was already said.
        if live.notified != before
            && let Ok(l) = Local::open(s.kosha.home())
        {
            let _ = l.set(NOTIFIED, &serde_json::to_string(&live.notified).unwrap_or_default());
        }
        fresh
    };
    for text in fresh {
        let _ = app.notification().builder().title("Kosha needs you").body(text).show();
    }
    let _ = app.emit("status", &o);
}

const NOTIFIED: &str = "app.notified";

fn notified_before(k: &Kosha) -> BTreeSet<String> {
    Local::open(k.home())
        .ok()
        .and_then(|l| l.get(NOTIFIED).ok().flatten())
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

fn setting(k: &Kosha, key: &str, default: bool) -> bool {
    Local::open(k.home()).ok().and_then(|l| l.get(&format!("app.{key}")).ok().flatten()).map_or(default, |v| v == "1")
}

fn run_options(k: &Kosha) -> RunOptions {
    RunOptions {
        pause_on_battery: setting(k, "battery", false),
        pause_on_metered: setting(k, "metered", true),
        ..RunOptions::default()
    }
}

fn stop_loop(s: &Shared) {
    if let Some((stop, h)) = s.run.lock().unwrap().take() {
        stop.store(true, Ordering::Relaxed);
        // A sync stops at its next step; do not hold the window for a slow upload.
        let t = Instant::now();
        while !h.is_finished() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// (Re)start the background loop, if Kosha is set up on this computer.
/// `now`: sync once at the start even if syncing would wait, because you asked for it.
fn restart(app: &AppHandle, now: bool) {
    let s = app.state::<Shared>();
    stop_loop(&s);
    let k = s.kosha.clone();
    let ready = k.hub.account().is_some()
        && k.hub.storage().ok().flatten().is_some()
        && !k.my_folders().unwrap_or_default().is_empty();
    if ready {
        let stop = Arc::new(AtomicBool::new(false));
        let (app2, stop2) = (app.clone(), stop.clone());
        let opts = RunOptions { now, ..run_options(&k) };
        let h = std::thread::spawn(move || {
            let r = k.run(&stop2, opts, &mut |e| on_event(&app2, e));
            if let Err(e) = r {
                let offline = e.is_offline();
                app2.state::<Shared>().live.lock().unwrap_or_else(|p| p.into_inner()).fail("", e.to_string(), offline);
            }
            publish(&app2);
        });
        *s.run.lock().unwrap() = Some((stop, h));
    }
    publish(app);
}

/// A transfer this big shows how far it has got ("sending 3 of 40"); smaller ones just sync.
const BIG_TRANSFER: u64 = 10;

/// "sending 3 of 40" for a big transfer, `None` for a small one.
pub(crate) fn moving_text(sending: bool, no: u64, of: u64) -> Option<String> {
    (of >= BIG_TRANSFER).then(|| format!("{} {no} of {of}", if sending { "sending" } else { "receiving" }))
}

fn on_event(app: &AppHandle, e: RunEvent) {
    let s = app.state::<Shared>();
    if let RunEvent::Moving { sending, no, of, .. } = e {
        let Some(text) = moving_text(sending, no, of) else { return };
        let mut live = s.live.lock().unwrap();
        // Shown at most once a second, and always the last file, so a big folder does not
        // redraw the window and tray for every file.
        let due = no == of || live.moving.as_ref().is_none_or(|(_, at)| at.elapsed().as_secs() >= 1);
        if !due {
            return;
        }
        live.moving = Some((text, std::time::Instant::now()));
        drop(live);
        publish(app);
        return;
    }
    // Damage is read from the index (packs a check marked), so it outlasts a restart and clears
    // once every affected file has been sent again.
    let recount = matches!(e, RunEvent::Synced { .. } | RunEvent::Checked(_));
    {
        let mut live = s.live.lock().unwrap();
        match e {
            RunEvent::Syncing { root } => {
                live.syncing = Some(root.to_string());
                live.moving = None;
            }
            RunEvent::Synced { root, report } => {
                live.syncing = None;
                live.moving = None;
                live.waiting.remove(root);
                live.failures.remove(root);
                live.failures.remove("");
                if !report.failed.is_empty() {
                    let first = &report.failed[0];
                    let more = report.failed.len() - 1;
                    let text = if more > 0 { format!("{first} and {more} more") } else { first.clone() };
                    live.fail(root, text, false);
                }
                match &report.held_reason {
                    Some(why) => live.held.insert(root.to_string(), (report.held_deletes, why.clone())),
                    None => live.held.remove(root),
                };
                if report.refused.is_empty() {
                    live.refused.remove(root);
                } else {
                    live.refused.insert(root.to_string(), report.refused.clone());
                }
                if let Some(f) = s.kosha.my_folders().ok().and_then(|v| v.into_iter().find(|f| f.root == root)) {
                    let n = manage::conflicts(Path::new(&f.path)).len();
                    live.conflicts.insert(root.to_string(), n);
                }
            }
            RunEvent::Failed { root, error } => {
                live.syncing = None;
                live.moving = None;
                live.fail(root, error.to_string(), error.is_offline());
            }
            RunEvent::Paused(why) => live.paused = why.map(str::to_string),
            RunEvent::Waiting { root, why } => {
                live.waiting.insert(root.to_string(), why);
            }
            RunEvent::Cleaned(_) | RunEvent::Checked(_) | RunEvent::Moving { .. } => {}
        }
    }
    if recount && let Ok(d) = s.kosha.damaged_files() {
        s.live.lock().unwrap().damaged = d;
    }
    publish(app);
}

pub(crate) fn sync_soon(app: &AppHandle) {
    restart_soon(app, false);
}

/// Sync now, even while paused for battery, a metered network or a set time.
pub(crate) fn sync_now_anyway(app: &AppHandle) {
    restart_soon(app, true);
}

fn restart_soon(app: &AppHandle, now: bool) {
    let app = app.clone();
    std::thread::spawn(move || restart(&app, now));
}

pub(crate) fn pause_for(app: &AppHandle, minutes: u64) {
    let s = app.state::<Shared>();
    let until = if minutes == 0 { 0 } else { now_secs() + minutes * 60 };
    let _ = s.kosha.pause_until(until);
    sync_soon(app);
}

pub(crate) fn quit(app: &AppHandle) {
    stop_loop(&app.state::<Shared>());
    app.exit(0);
}

/// `rel` inside folder `f`, or an error if it would lead out of it.
fn inside(f: &FolderRow, rel: &str) -> Res<PathBuf> {
    under(Path::new(&f.path), rel)
}

/// `rel` inside `base`, or an error if it would lead out of it.
fn under(base: &Path, rel: &str) -> Res<PathBuf> {
    let rel = rel.trim_matches('/');
    if rel.is_empty() {
        return Ok(base.to_path_buf());
    }
    kosha_core::engine::safe_join(base, rel).ok_or_else(|| "that is not a path inside the folder".into())
}

fn my_folder(k: &Kosha, root: &str) -> Res<FolderRow> {
    k.my_folders().map_err(msg)?.into_iter().find(|f| f.root == root).ok_or_else(|| format!("no folder '{root}' here"))
}

// ---- Commands: status and account ----

#[tauri::command]
async fn status(s: St<'_>) -> Res<Overview> {
    blocking(|| Ok(overview(&s)))
}

#[tauri::command]
async fn sign_in(app: AppHandle, s: St<'_>, server: String, email: String, password: String) -> Res<&'static str> {
    blocking(|| {
        match s.kosha.hub.sign_in(server.trim(), email.trim(), &password) {
            Err(Error::RecoveryKeyNeeded) => return Ok("recovery"),
            r => r.map_err(msg)?,
        }
        s.kosha.hub.sync().map_err(msg)?;
        restart(&app, false);
        Ok("ok")
    })
}

#[tauri::command]
async fn unlock(app: AppHandle, s: St<'_>, key: String) -> Res<()> {
    blocking(|| {
        s.kosha.hub.unlock_with_recovery_key(key.trim()).map_err(msg)?;
        s.kosha.hub.sync().map_err(msg)?;
        restart(&app, false);
        Ok(())
    })
}

#[tauri::command]
async fn sign_out(app: AppHandle, s: St<'_>) -> Res<()> {
    blocking(|| {
        stop_loop(&s);
        if let Err(e) = s.kosha.hub.sign_out() {
            restart(&app, false); // Still signed in, so go on syncing.
            return Err(msg(e));
        }
        *s.live.lock().unwrap() = Live::default();
        publish(&app);
        Ok(())
    })
}

#[tauri::command]
async fn connect_key(app: AppHandle, s: St<'_>, url: String, key: String) -> Res<()> {
    blocking(|| {
        s.kosha.connect(url.trim(), key.trim()).map_err(msg)?;
        restart(&app, false);
        Ok(())
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QrView {
    /// scan, password or done
    state: &'static str,
    flow: String,
    /// The QR code to scan, as SVG.
    svg: Option<String>,
}

fn qr_svg(link: &str) -> Res<String> {
    let code = qrcode::QrCode::new(link.as_bytes()).map_err(|e| e.to_string())?;
    Ok(code.render::<qrcode::render::svg::Color>().min_dimensions(240, 240).quiet_zone(true).build())
}

/// Turn a sign-in step into what the window shows; once signed in, make this computer's API
/// key and save the storage server in the Brahma account.
fn qr_step(app: &AppHandle, s: &Shared, url: &str, login: &TelegramLogin, step: Login) -> Res<QrView> {
    Ok(match step {
        Login::Scan { flow, qr } => QrView { state: "scan", flow, svg: Some(qr_svg(&qr)?) },
        Login::Password { flow } => QrView { state: "password", flow, svg: None },
        Login::Done { token } => {
            let key = login.make_key(&token, "Kosha").map_err(msg)?;
            s.kosha.connect(url, &key).map_err(msg)?;
            restart(app, false);
            QrView { state: "done", flow: String::new(), svg: None }
        }
    })
}

#[tauri::command]
async fn qr_start(app: AppHandle, s: St<'_>, url: String) -> Res<QrView> {
    blocking(|| {
        let login = TelegramLogin::new(url.trim()).map_err(msg)?;
        let step = login.start().map_err(msg)?;
        qr_step(&app, &s, url.trim(), &login, step)
    })
}

#[tauri::command]
async fn qr_poll(app: AppHandle, s: St<'_>, url: String, flow: String) -> Res<QrView> {
    blocking(|| {
        let login = TelegramLogin::new(url.trim()).map_err(msg)?;
        match login.poll(&flow) {
            Err(e) if e.status() == Some(410) => Ok(QrView { state: "expired", flow, svg: None }),
            r => qr_step(&app, &s, url.trim(), &login, r.map_err(msg)?),
        }
    })
}

#[tauri::command]
async fn qr_password(app: AppHandle, s: St<'_>, url: String, flow: String, password: String) -> Res<QrView> {
    blocking(|| {
        let login = TelegramLogin::new(url.trim()).map_err(msg)?;
        let step = login.password(&flow, &password).map_err(msg)?;
        qr_step(&app, &s, url.trim(), &login, step)
    })
}

// ---- Folders and rules ----

#[cfg(desktop)]
#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    blocking(|| {
        let p = app.dialog().file().blocking_pick_folder()?;
        p.into_path().ok().map(|p| p.to_string_lossy().into_owned())
    })
}

/// On a phone, folders are chosen inside the window (see `list_dirs`).
#[cfg(mobile)]
#[tauri::command]
async fn pick_folder() -> Option<String> {
    blocking(|| None)
}

/// The top of the phone's shared storage (the folder holding DCIM and Download), once Kosha
/// may read it.
#[cfg(target_os = "android")]
fn phone_storage(app: &AppHandle) -> Res<PathBuf> {
    let st = phone::storage(app)?;
    if !st.granted {
        return Err("Kosha needs \"All files access\" to sync a folder on this phone. Turn it on first.".into());
    }
    st.downloads.parent().map(Path::to_path_buf).ok_or_else(|| "no shared storage on this phone".into())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Dirs {
    path: String,
    /// `None` at the top: the chooser goes no higher.
    parent: Option<String>,
    dirs: Vec<String>,
    /// The phone's camera folder, if it has one.
    camera: Option<String>,
}

/// The sub-folders of `path` (or of the top), for choosing a folder inside the window.
#[tauri::command]
async fn list_dirs(app: AppHandle, path: Option<String>) -> Res<Dirs> {
    blocking(|| {
        #[cfg(target_os = "android")]
        let top = phone_storage(&app)?;
        #[cfg(not(target_os = "android"))]
        let top = app.path().home_dir().map_err(|e| e.to_string())?;
        let here = match path {
            Some(p) if Path::new(&p).starts_with(&top) && !p.split(['/', '\\']).any(|c| c == "..") => PathBuf::from(p),
            _ => top.clone(),
        };
        let mut dirs: Vec<String> = std::fs::read_dir(&here)
            .map_err(|e| format!("cannot open {}: {e}", here.display()))?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| !n.starts_with('.'))
            .collect();
        dirs.sort_by_key(|n| n.to_lowercase());
        let parent = (here != top).then(|| here.parent().map(|p| p.to_string_lossy().into_owned())).flatten();
        let camera =
            Some(top.join("DCIM").join("Camera")).filter(|c| c.is_dir()).map(|c| c.to_string_lossy().into_owned());
        Ok(Dirs { path: here.to_string_lossy().into_owned(), parent, dirs, camera })
    })
}

/// Rules a folder can have besides its direction.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct FolderOptions {
    /// Leave out files from before now ("only new photos").
    from_now: bool,
    wifi_only: bool,
    charging_only: bool,
}

/// The checkbox screen: what is in a folder by project and kind, and what syncs here.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Choices {
    skip: Vec<String>,
    rules: Vec<Rule>,
    projects: Vec<Project>,
    totals: Totals,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Counted {
    files: u64,
    bytes: u64,
}

fn choices_from(s: &Shared, folder: &FolderRow) -> Res<Choices> {
    let mut cached = s.choices.lock().unwrap();
    let projects = cached.as_mut().ok_or("look through the folder first")?;
    select::refresh(projects, folder);
    Ok(Choices {
        skip: folder.skip.clone(),
        rules: folder.rules.clone(),
        totals: select::totals(projects),
        projects: projects.clone(),
    })
}

/// Look through a folder for the checkbox screen. For a folder this computer already syncs the
/// ticks are its own; for a new one they are the recommended ones. Tells the window how far it
/// has got with `choose-progress`.
#[tauri::command]
async fn choose_scan(app: AppHandle, s: St<'_>, path: String, root: String) -> Res<Choices> {
    blocking(|| {
        let _ = s.kosha.hub.sync();
        let dir = PathBuf::from(&path);
        let entries = select::entries(&s.kosha, &dir, root.trim(), |files, bytes| {
            let _ = app.emit("choose-progress", Counted { files, bytes });
            true
        })
        .map_err(msg)?;
        let projects = select::classify(&entries, None);
        let folder = match my_folder(&s.kosha, root.trim()) {
            Ok(f) => f,
            Err(_) => FolderRow { mode: Mode::Both, skip: select::recommended_skip(&projects), ..Default::default() },
        };
        *s.choices.lock().unwrap() = Some(projects);
        choices_from(&s, &folder)
    })
}

/// Tick or untick parts (pattern and a path inside it) on the checkbox screen. Nothing is saved
/// until the folder is.
#[tauri::command]
async fn choose_set(
    s: St<'_>,
    mode: Mode,
    skip: Vec<String>,
    rules: Vec<Rule>,
    parts: Vec<(String, String)>,
    on: bool,
) -> Res<Choices> {
    blocking(|| {
        let mut f = FolderRow { mode, skip, rules, ..Default::default() };
        for (pattern, sample) in &parts {
            f.set_synced(pattern, sample, on);
        }
        choices_from(&s, &f)
    })
}

/// Back to the recommended ticks. Rules that only brought parts back go; rules that send a
/// sub-folder another way stay.
#[tauri::command]
async fn choose_recommended(s: St<'_>, mode: Mode, rules: Vec<Rule>) -> Res<Choices> {
    blocking(|| {
        let skip = select::recommended_skip(s.choices.lock().unwrap().as_ref().ok_or("look through the folder first")?);
        let rules = rules.into_iter().filter(|r| r.mode != mode).collect();
        choices_from(&s, &FolderRow { mode, skip, rules, ..Default::default() })
    })
}

#[tauri::command]
fn choose_close(s: St) {
    *s.choices.lock().unwrap() = None;
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn folder_add(
    app: AppHandle,
    s: St<'_>,
    root: String,
    path: String,
    mode: Mode,
    options: Option<FolderOptions>,
    skip: Option<Vec<String>>,
    rules: Option<Vec<Rule>>,
) -> Res<()> {
    blocking(|| {
        let root = root.trim().to_string();
        if root.is_empty() {
            return Err("give the folder a name".into());
        }
        if s.kosha.my_folders().map_err(msg)?.iter().any(|f| f.root == root) {
            return Err(format!("this computer already has a folder named '{root}'"));
        }
        #[cfg(target_os = "android")]
        phone_storage(&app)?;
        let o = options.unwrap_or_default();
        s.kosha
            .set_folder(FolderRow {
                device: String::new(),
                root,
                path,
                mode,
                since: o.from_now.then(now_secs),
                wifi_only: o.wifi_only,
                charging_only: o.charging_only,
                skip: skip.unwrap_or_else(kosha_core::skip::default_skip),
                rules: rules.unwrap_or_default(),
                ..Default::default()
            })
            .map_err(msg)?;
        *s.choices.lock().unwrap() = None;
        restart(&app, false);
        Ok(())
    })
}

/// Save a folder's direction, rules or pause.
#[tauri::command]
async fn folder_save(app: AppHandle, s: St<'_>, folder: FolderRow) -> Res<()> {
    blocking(|| {
        let mut f = my_folder(&s.kosha, &folder.root)?;
        f.mode = folder.mode;
        f.rules = folder.rules;
        f.paused = folder.paused;
        f.since = folder.since;
        f.wifi_only = folder.wifi_only;
        f.charging_only = folder.charging_only;
        f.skip = folder.skip.into_iter().map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect();
        s.kosha.set_folder(f).map_err(msg)?;
        restart(&app, false);
        Ok(())
    })
}

#[tauri::command]
async fn folder_remove(app: AppHandle, s: St<'_>, root: String) -> Res<()> {
    blocking(|| {
        my_folder(&s.kosha, &root)?;
        s.kosha.remove_folder("", &root).map_err(msg)?;
        s.live.lock().unwrap().conflicts.remove(&root);
        restart(&app, false);
        Ok(())
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Sub {
    name: String,
    /// Path inside the folder.
    path: String,
    mode: Mode,
    /// Has a rule of its own.
    ruled: bool,
}

/// The sub-folders of `rel` in a folder on this computer, with the way each one syncs.
#[tauri::command]
async fn subfolders(s: St<'_>, root: String, rel: String) -> Res<Vec<Sub>> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        let dir = inside(&f, &rel)?;
        let rel = rel.trim_matches('/');
        let mut out: Vec<Sub> = std::fs::read_dir(&dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n != kosha_core::engine::TRASH)
            .map(|name| {
                let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                let ruled = f.rules.iter().any(|r| r.path.trim_matches('/') == path);
                Sub { mode: f.mode_for(&path), name, path, ruled }
            })
            .collect();
        out.sort_by_key(|s| s.name.to_lowercase());
        Ok(out)
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Preview {
    files: u64,
    bytes: u64,
    /// Counting stopped early; there are more.
    more: bool,
}

/// How many files a rule on `rel` would cover, for the rule editor's live preview.
#[tauri::command]
async fn preview(s: St<'_>, root: String, rel: String) -> Res<Preview> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        Ok(count(&inside(&f, &rel)?))
    })
}

/// Files and bytes under `dir`, stopping at 2,000,000 files (above the 1.5M target).
fn count(dir: &Path) -> Preview {
    let mut p = Preview { files: 0, bytes: 0, more: false };
    for e in
        walkdir::WalkDir::new(dir).into_iter().filter_entry(|e| e.file_name() != ".kosha-trash").filter_map(|e| e.ok())
    {
        if e.file_type().is_file() {
            p.files += 1;
            p.bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            if p.files >= 2_000_000 {
                p.more = true;
                break;
            }
        }
    }
    p
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NewFolder {
    /// This device's name, for the default folder name ("Work (Dell)").
    device: String,
    /// Names of folders other devices have and this one does not, to share on purpose.
    shared: Vec<String>,
}

/// What the add-folder form needs before a folder is chosen.
#[tauri::command]
async fn new_folder_info(s: St<'_>) -> Res<NewFolder> {
    blocking(|| {
        let mine: HashSet<String> = s.kosha.my_folders().map_err(msg)?.into_iter().map(|f| f.root).collect();
        let mut shared: Vec<String> = s
            .kosha
            .all_folders()
            .map_err(msg)?
            .into_values()
            .map(|f| f.root)
            .filter(|r| !mine.contains(r))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        shared.sort_by_key(|n| n.to_lowercase());
        Ok(NewFolder { device: s.kosha.device_name(), shared })
    })
}

/// How much a chosen folder holds, shown before its first sync.
#[tauri::command]
async fn folder_size(path: String) -> Res<Preview> {
    blocking(|| {
        let dir = PathBuf::from(&path);
        if !dir.is_dir() {
            return Err(format!("cannot open {path}"));
        }
        Ok(count(&dir))
    })
}

/// Sync one folder now, and carry out deletions Kosha held there.
#[tauri::command]
async fn allow_deletions(app: AppHandle, s: St<'_>, root: String) -> Res<()> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        let r = s.kosha.sync(&f, SyncOptions { allow_mass_delete: true }, &mut |_| true).map_err(msg)?;
        on_event(&app, RunEvent::Synced { root: &root, report: &r });
        Ok(())
    })
}

#[tauri::command]
fn sync_now(app: AppHandle) {
    sync_now_anyway(&app);
}

// ---- Conflicts, trash, versions, activity ----

/// The account's devices and this device's id, for naming who made a change.
fn devices(k: &Kosha) -> (HashMap<String, DeviceRow>, String) {
    (k.hub.devices().unwrap_or_default(), k.hub.device_id().unwrap_or_default())
}

#[derive(Serialize)]
struct ConflictView {
    root: String,
    #[serde(flatten)]
    c: Conflict,
}

#[tauri::command]
async fn conflicts(s: St<'_>) -> Res<Vec<ConflictView>> {
    blocking(|| {
        let (devices, me) = devices(&s.kosha);
        let mut out = Vec::new();
        for f in s.kosha.my_folders().map_err(msg)? {
            out.extend(manage::conflicts(Path::new(&f.path)).into_iter().map(|mut c| {
                c.device = name_for(&devices, &me, &c.device);
                ConflictView { root: f.root.clone(), c }
            }));
        }
        Ok(out)
    })
}

#[tauri::command]
async fn resolve(app: AppHandle, s: St<'_>, root: String, conflict: ConflictIn, keep: Keep) -> Res<()> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        let dir = PathBuf::from(&f.path);
        let c = manage::conflicts(&dir)
            .into_iter()
            .find(|c| c.copy == conflict.copy)
            .ok_or("that conflict is already settled")?;
        manage::resolve(&dir, &c, keep).map_err(msg)?;
        s.live.lock().unwrap().conflicts.insert(root, manage::conflicts(&dir).len());
        sync_soon(&app);
        Ok(())
    })
}

#[derive(serde::Deserialize)]
struct ConflictIn {
    copy: String,
}

#[derive(Serialize)]
struct TrashView {
    root: String,
    #[serde(flatten)]
    t: Trashed,
}

#[tauri::command]
async fn trash(s: St<'_>) -> Res<Vec<TrashView>> {
    blocking(|| {
        let mut out = Vec::new();
        for f in s.kosha.my_folders().map_err(msg)? {
            out.extend(manage::trash(Path::new(&f.path)).into_iter().map(|t| TrashView { root: f.root.clone(), t }));
        }
        out.sort_by(|a, b| b.t.when.cmp(&a.t.when));
        Ok(out)
    })
}

#[tauri::command]
async fn untrash(app: AppHandle, s: St<'_>, root: String, when: String, path: String) -> Res<String> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        let dir = PathBuf::from(&f.path);
        let t = manage::trash(&dir)
            .into_iter()
            .find(|t| t.when == when && t.path == path)
            .ok_or("that file is no longer in the trash")?;
        let to = manage::untrash(&dir, &t, None).map_err(msg)?;
        sync_soon(&app);
        Ok(to)
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionView {
    n: usize,
    size: u64,
    /// When this version was saved, or deleted.
    at: u64,
    deleted: bool,
    current: bool,
    device: String,
}

#[tauri::command]
async fn history(s: St<'_>, root: String, path: String) -> Res<Vec<VersionView>> {
    blocking(|| {
        let v: Vec<FileRow> = s.kosha.history(&root, path.trim_matches('/')).map_err(msg)?;
        let (devices, me) = devices(&s.kosha);
        Ok(v.iter()
            .enumerate()
            .map(|(n, r)| VersionView {
                n,
                size: r.size,
                at: r.deleted.unwrap_or(r.updated),
                deleted: r.deleted.is_some(),
                current: n == 0 && r.deleted.is_none(),
                device: name_for(&devices, &me, &r.device),
            })
            .collect())
    })
}

/// Save version `n` of a file beside it, under a name of its own. Returns that name.
#[tauri::command]
async fn restore_version(app: AppHandle, s: St<'_>, root: String, path: String, n: usize) -> Res<String> {
    blocking(|| {
        let f = my_folder(&s.kosha, &root)?;
        let path = path.trim_matches('/').to_string();
        let v = s.kosha.history(&root, &path).map_err(msg)?;
        let row = v.get(n).ok_or("there is no such version")?;
        let at = inside(&f, &path)?;
        let stem = at.file_stem().and_then(|s| s.to_str()).unwrap_or("file").to_string();
        let ext = at.extension().and_then(|s| s.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
        let to = (1..)
            .map(|i| {
                let tail = if i == 1 { String::new() } else { format!(" {i}") };
                at.with_file_name(format!("{stem} (version {n}{tail}){ext}"))
            })
            .find(|p| p.symlink_metadata().is_err())
            .expect("some name is free");
        s.kosha.restore(row, &to).map_err(msg)?;
        sync_soon(&app);
        Ok(to.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string())
    })
}

#[tauri::command]
async fn activity(s: St<'_>, root: Option<String>) -> Res<Vec<Activity>> {
    blocking(|| s.kosha.activity(root.as_deref(), 200).map_err(msg))
}

// ---- Browse: every folder in the account, read from the index ----

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowseFolder {
    root: String,
    files: u64,
    size: u64,
    /// Synced on this device.
    here: bool,
}

#[tauri::command]
async fn browse_folders(s: St<'_>) -> Res<Vec<BrowseFolder>> {
    blocking(|| {
        // Best effort: a fresh listing if the server can be reached, the last one if not.
        let _ = s.kosha.hub.sync();
        let mine: HashSet<String> = s.kosha.my_folders().map_err(msg)?.into_iter().map(|f| f.root).collect();
        Ok(s.kosha
            .folders()
            .map_err(msg)?
            .into_iter()
            .map(|(root, files, size)| BrowseFolder { here: mine.contains(&root), root, files, size })
            .collect())
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EntryView {
    #[serde(flatten)]
    e: Entry,
    /// The device that made this version (files only).
    from: String,
}

#[tauri::command]
async fn browse(s: St<'_>, root: String, dir: String) -> Res<Vec<EntryView>> {
    blocking(|| {
        let (devices, me) = devices(&s.kosha);
        Ok(s.kosha
            .list(&root, &dir)
            .map_err(msg)?
            .into_iter()
            .map(|e| EntryView { from: if e.dir { String::new() } else { name_for(&devices, &me, &e.device) }, e })
            .collect())
    })
}

/// Where kept copies go: `Download/Kosha` (on a phone, the one other apps see).
fn keep_dir(app: &AppHandle) -> Res<PathBuf> {
    #[cfg(target_os = "android")]
    {
        let st = phone::storage(app)?;
        if !st.granted {
            return Err("Kosha needs \"All files access\" to save into Download. Turn it on in Settings.".into());
        }
        Ok(st.downloads.join("Kosha"))
    }
    #[cfg(not(target_os = "android"))]
    app.path().download_dir().map(|d| d.join("Kosha")).map_err(|e| format!("no Downloads folder: {e}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KeepView {
    #[serde(flatten)]
    r: FetchReport,
    /// Where the copy went.
    place: String,
}

/// Save a copy of a file, or a whole sub-folder (`path` "" for the whole folder), into
/// `Download/Kosha/<folder>/…`.
#[tauri::command]
async fn keep(app: AppHandle, s: St<'_>, root: String, path: String) -> Res<KeepView> {
    blocking(|| {
        kosha_core::engine::check_root(&root).map_err(msg)?;
        let to = under(&under(&keep_dir(&app)?, &root)?, &path)?;
        let r = s.kosha.fetch(&root, &path, &to).map_err(msg)?;
        Ok(KeepView { r, place: to.to_string_lossy().into_owned() })
    })
}

/// Fetch one file into the app's cache and hand it to another app to open.
#[cfg(target_os = "android")]
#[tauri::command]
async fn open_file(app: AppHandle, s: St<'_>, root: String, path: String) -> Res<()> {
    blocking(|| {
        let dir = app.path().app_cache_dir().map_err(|e| e.to_string())?.join("open");
        // Only the latest opened file is kept.
        let _ = std::fs::remove_dir_all(&dir);
        let name = path.rsplit('/').next().unwrap_or("file");
        let to = under(&dir, name)?;
        s.kosha.fetch(&root, &path, &to).map_err(msg)?;
        phone::open(&app, &to)
    })
}

#[cfg(not(target_os = "android"))]
#[tauri::command]
async fn open_file() -> Res<()> {
    blocking(|| Err("Opening from storage is for phones. Use Keep instead.".into()))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageView {
    /// Kosha may use ordinary folders (always so off Android).
    granted: bool,
}

#[tauri::command]
async fn storage_access(app: AppHandle) -> Res<StorageView> {
    #[cfg(target_os = "android")]
    return Ok(StorageView { granted: phone::storage(&app)?.granted });
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(StorageView { granted: true })
    }
}

#[tauri::command]
async fn ask_storage_access(app: AppHandle) -> Res<()> {
    #[cfg(target_os = "android")]
    return phone::ask_storage(&app);
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(())
    }
}

// ---- Settings ----

#[derive(Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    pause_on_battery: bool,
    pause_on_metered: bool,
    autostart: bool,
    /// This device's name in the account; read only here, changed with `rename_device`.
    #[serde(default)]
    device_name: String,
}

#[tauri::command]
fn settings(app: AppHandle, s: St) -> Settings {
    #[cfg(mobile)]
    let _ = app;
    Settings {
        pause_on_battery: setting(&s.kosha, "battery", false),
        pause_on_metered: setting(&s.kosha, "metered", true),
        #[cfg(desktop)]
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        // A phone's background job is always on; nothing starts "at login".
        #[cfg(mobile)]
        autostart: false,
        device_name: s.kosha.device_name(),
    }
}

#[tauri::command]
async fn save_settings(app: AppHandle, s: St<'_>, settings: Settings) -> Res<()> {
    blocking(|| {
        let l = Local::open(s.kosha.home()).map_err(msg)?;
        let b = |v: bool| if v { "1" } else { "0" };
        l.set("app.battery", b(settings.pause_on_battery)).map_err(msg)?;
        l.set("app.metered", b(settings.pause_on_metered)).map_err(msg)?;
        #[cfg(desktop)]
        {
            let al = app.autolaunch();
            let r = if settings.autostart { al.enable() } else { al.disable() };
            r.map_err(|e| format!("could not change starting at login: {e}"))?;
        }
        #[cfg(target_os = "android")]
        background_job(&app, false);
        restart(&app, false);
        Ok(())
    })
}

/// Android: (re)schedule the background job with the waiting rules from Settings, and the first
/// time, ask to show "Kosha needs you" notifications.
#[cfg(target_os = "android")]
fn background_job(app: &AppHandle, starting: bool) {
    let k = &app.state::<Shared>().kosha;
    if let Err(e) = phone::schedule(app, setting(k, "metered", true), setting(k, "battery", false)) {
        app.state::<Shared>().live.lock().unwrap().fail(
            "",
            format!("could not schedule background syncing: {e}"),
            false,
        );
    }
    if starting {
        use tauri_plugin_notification::PermissionState;
        let n = app.notification();
        if matches!(n.permission_state(), Ok(PermissionState::Prompt | PermissionState::PromptWithRationale)) {
            let _ = n.request_permission();
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BackgroundView {
    /// Background syncing exists here (a phone).
    phone: bool,
    /// Android's battery saving leaves it alone.
    exempt: bool,
    last_pass: Option<u64>,
}

#[tauri::command]
async fn background(app: AppHandle) -> Res<BackgroundView> {
    blocking(|| {
        #[cfg(target_os = "android")]
        {
            let b = phone::background(&app)?;
            Ok(BackgroundView { phone: true, exempt: b.exempt, last_pass: b.last_pass })
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = &app;
            Ok(BackgroundView { phone: false, exempt: true, last_pass: None })
        }
    })
}

#[tauri::command]
async fn ask_background(app: AppHandle) -> Res<()> {
    blocking(|| {
        #[cfg(target_os = "android")]
        return phone::ask_background(&app);
        #[cfg(not(target_os = "android"))]
        {
            let _ = &app;
            Ok(())
        }
    })
}

#[tauri::command]
async fn rename_device(s: St<'_>, name: String) -> Res<()> {
    blocking(|| {
        s.kosha.rename_device(&name).map_err(msg)?;
        // Best effort: the new name reaches other devices with the next sync anyway.
        let _ = s.kosha.hub.sync();
        Ok(())
    })
}

#[tauri::command]
fn pause(app: AppHandle, minutes: u64) {
    pause_for(&app, minutes);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckView {
    packs_checked: u64,
    packs_bad: Vec<String>,
}

/// Read back a sample of stored packs now.
#[tauri::command]
async fn check_now(app: AppHandle, s: St<'_>) -> Res<CheckView> {
    blocking(|| {
        let r = s.kosha.verify(VerifyOptions { deep: false, sample: Some(16) }, &mut |_| true).map_err(msg)?;
        let damaged = s.kosha.damaged_files().unwrap_or_default();
        s.live.lock().unwrap().damaged = damaged;
        publish(&app);
        Ok(CheckView { packs_checked: r.packs_checked, packs_bad: r.packs_bad })
    })
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    quit(&app);
}

/// The engine, one per process: on a phone the window and the background job may run in the
/// same process, and they share it.
static ENGINE: std::sync::OnceLock<Arc<Kosha>> = std::sync::OnceLock::new();

fn engine(home: &Path) -> Arc<Kosha> {
    ENGINE.get_or_init(|| Arc::new(Kosha::open(home))).clone()
}

/// Where Kosha keeps its state: the platform's data folder, or the app's private folder on a
/// phone.
fn home(app: &App) -> PathBuf {
    // On Android this is the app's data folder, the same one the background job opens
    // (SyncWorker.kt passes `dataDir`).
    #[cfg(mobile)]
    if let Ok(p) = app.path().app_data_dir() {
        return p;
    }
    let _ = app;
    kosha_core::default_home()
}

/// Open the window declared in tauri.conf.json (with `create: false` there). It is made here so
/// the window's browser cache lives with the rest of Kosha's state, not in a per-user app
/// folder: a test copy with its own KOSHA_HOME then leaves nothing behind elsewhere.
fn main_window(app: &App, home: &Path) -> tauri::Result<()> {
    let conf = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .expect("main window is declared in tauri.conf.json")
        .clone();
    let b = tauri::WebviewWindowBuilder::from_config(app.handle(), &conf)?;
    #[cfg(desktop)]
    let b = b.data_directory(home.join("webview"));
    #[cfg(mobile)]
    let _ = home;
    b.build()?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // For scripts and release checks: answers without opening a window.
    if std::env::args().any(|a| a == "--version") {
        println!("Kosha {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let builder = tauri::Builder::default();
    #[cfg(desktop)]
    let builder = builder
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| tray::show_main(app)))
        .plugin(tauri_plugin_autostart::init(MacosLauncher::LaunchAgent, Some(vec!["--hidden"])));
    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());
    #[cfg(target_os = "android")]
    let builder = builder.plugin(phone::init());
    builder
        .setup(move |app| {
            let kosha = engine(&home(app));
            main_window(app, kosha.home())?;
            app.manage(Shared {
                live: Mutex::new(Live { notified: notified_before(&kosha), ..Live::default() }),
                kosha,
                run: Mutex::new(None),
                choices: Mutex::new(None),
            });
            #[cfg(desktop)]
            {
                tray::setup(app)?;
                if !std::env::args().any(|a| a == "--hidden") {
                    tray::show_main(app.handle());
                }
            }
            #[cfg(target_os = "android")]
            {
                phone::answer_power(app.handle());
                // Not on the main thread: these wait for answers from Android's side.
                let app = app.handle().clone();
                std::thread::spawn(move || background_job(&app, true));
            }
            sync_soon(app.handle());
            update::start(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            status,
            sign_in,
            unlock,
            sign_out,
            connect_key,
            qr_start,
            qr_poll,
            qr_password,
            pick_folder,
            list_dirs,
            browse_folders,
            browse,
            keep,
            open_file,
            storage_access,
            ask_storage_access,
            background,
            ask_background,
            folder_add,
            choose_scan,
            choose_set,
            choose_recommended,
            choose_close,
            new_folder_info,
            folder_size,
            folder_save,
            folder_remove,
            subfolders,
            preview,
            allow_deletions,
            sync_now,
            conflicts,
            resolve,
            trash,
            untrash,
            history,
            restore_version,
            activity,
            settings,
            rename_device,
            save_settings,
            pause,
            check_now,
            quit_app,
            update::update_settings,
            update::save_update_settings,
            update::dismiss_update,
            update::open_release,
            update::install_update,
        ])
        .run(tauri::generate_context!())
        .expect("Kosha's window could not start");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_waits_a_day_other_failures_do_not() {
        let now = now_secs();
        let f = |offline, since| Failure { text: String::new(), offline, since };
        // A real error needs you at once.
        assert!(serious(&f(false, now), Some(now)));
        // Offline since a recent success: a state, not a need.
        assert!(!serious(&f(true, now), Some(now - 3600)));
        // Offline, and the last success was over a day ago: now it needs you.
        assert!(serious(&f(true, now), Some(now - QUIET_TOO_LONG - 60)));
        // Never succeeded: counted from when the failures began.
        assert!(!serious(&f(true, now - 60), None));
        assert!(serious(&f(true, now - QUIET_TOO_LONG - 60), None));
    }

    #[test]
    fn rule_paths_stay_inside_the_folder() {
        let f = FolderRow {
            device: String::new(),
            root: "docs".into(),
            path: "/home/user/Docs".into(),
            mode: Mode::Both,
            rules: Vec::new(),
            paused: false,
            ..Default::default()
        };
        assert_eq!(inside(&f, "").unwrap(), PathBuf::from("/home/user/Docs"));
        assert_eq!(inside(&f, "/a/b/").unwrap(), PathBuf::from("/home/user/Docs/a/b"));
        for bad in ["..", "a/../../x", "a\\..\\x", "\\Windows\\evil", "C:\\Windows"] {
            assert!(inside(&f, bad).is_err(), "{bad}");
        }
        // Another drive on Windows, a plain file name on Linux.
        assert_eq!(inside(&f, "C:x").is_err(), cfg!(windows));
    }

    #[test]
    fn app_identifier_is_unique_and_valid() {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).expect("valid tauri.conf.json");
        let id = conf["identifier"].as_str().expect("identifier present");
        assert_eq!(id, "dev.kosha.app");
        assert!(id.split('.').count() >= 3);
    }
}
