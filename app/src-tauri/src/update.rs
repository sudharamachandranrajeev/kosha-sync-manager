//! New versions. Kosha asks GitHub once soon after it starts and then once a day (never when
//! turned off in Settings), and shows what it found on the home screen with Update, Later and
//! Skip this version. Nothing is installed without a yes, and never while a sync is running.
//! Only the Windows installer and the AppImage replace themselves, from update files signed by
//! the release key (checked by the updater); every other copy (Arch package, tarball, portable
//! zip, Android) opens the release page instead.

use std::time::Duration;

use kosha_core::local::Local;
use kosha_core::releases::{self, REPO, Release};
use serde::Serialize;
use tauri::{AppHandle, Manager};
use tauri_plugin_opener::OpenerExt;

use crate::{Res, Shared, St, publish};

const CHECK: &str = "app.update_check";
const TESTS: &str = "app.update_tests";
const SKIP: &str = "app.update_skip";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// How this copy was installed, which decides whether it can replace itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(target_os = "android", allow(dead_code))]
pub enum InstallKind {
    /// Windows installer (NSIS).
    Installer,
    AppImage,
    /// Arch Linux package: pacman updates it.
    Pacman,
    /// Windows portable zip.
    Portable,
    #[cfg_attr(desktop, allow(dead_code))]
    Android,
    /// The tarball, or built from source.
    Other,
}

impl InstallKind {
    fn can_install(self) -> bool {
        matches!(self, InstallKind::Installer | InstallKind::AppImage)
    }
}

pub fn install_kind() -> InstallKind {
    #[cfg(target_os = "android")]
    return InstallKind::Android;
    #[cfg(not(target_os = "android"))]
    {
        use tauri::utils::config::BundleType;
        use tauri::utils::platform::bundle_type;
        let exe = std::env::current_exe().ok();
        if cfg!(windows) {
            // The portable zip ships a file named "portable" next to the program.
            if exe.as_ref().and_then(|e| e.parent()).is_some_and(|d| d.join("portable").is_file()) {
                return InstallKind::Portable;
            }
            if bundle_type() == Some(BundleType::Nsis) {
                return InstallKind::Installer;
            }
        }
        if cfg!(target_os = "linux") {
            // The Arch package marks itself: its program is the same file the other Linux
            // bundles start from, so it cannot tell by itself.
            let marked = std::fs::read_to_string("/usr/lib/kosha/install-type").is_ok_and(|t| t.trim() == "pacman");
            if marked && exe.as_deref() == Some(std::path::Path::new("/usr/bin/kosha-app")) {
                return InstallKind::Pacman;
            }
            if std::env::var_os("APPIMAGE").is_some() && bundle_type() == Some(BundleType::AppImage) {
                return InstallKind::AppImage;
            }
        }
        InstallKind::Other
    }
}

/// A newer version, as the home screen shows it.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateView {
    #[serde(flatten)]
    release: Release,
    /// This copy can install it itself; otherwise Update opens the release page.
    can_install: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSettings {
    /// Look for new versions at all.
    check: bool,
    /// Offer test versions too.
    tests: bool,
    current: String,
    kind: InstallKind,
    can_install: bool,
}

fn get(app: &AppHandle, key: &str) -> Option<String> {
    let s = app.state::<Shared>();
    Local::open(s.kosha.home()).ok()?.get(key).ok().flatten()
}

fn set(app: &AppHandle, key: &str, value: &str) -> Res<()> {
    let s = app.state::<Shared>();
    Local::open(s.kosha.home()).and_then(|l| l.set(key, value)).map_err(crate::msg)
}

fn current(app: &AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Ask GitHub now, and put what it says (or nothing) on the home screen. Quiet on failure:
/// a missed check is tried again tomorrow and is not something that needs the person.
fn check(app: &AppHandle) {
    if get(app, CHECK).as_deref() == Some("0") {
        return;
    }
    let tests = get(app, TESTS).as_deref() == Some("1");
    let Ok(found) = releases::newest(&current(app), tests) else { return };
    let skip = get(app, SKIP);
    let found = found.filter(|r| Some(&r.version) != skip.as_ref());
    let view = found.map(|release| UpdateView { release, can_install: install_kind().can_install() });
    app.state::<Shared>().live.lock().unwrap().update = view;
    publish(app);
}

/// Look soon after starting, then once a day.
pub fn start(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        loop {
            check(&app);
            std::thread::sleep(DAY);
        }
    });
}

#[tauri::command]
pub fn update_settings(app: AppHandle) -> UpdateSettings {
    let kind = install_kind();
    UpdateSettings {
        check: get(&app, CHECK).as_deref() != Some("0"),
        tests: get(&app, TESTS).as_deref() == Some("1"),
        current: current(&app),
        kind,
        can_install: kind.can_install(),
    }
}

#[tauri::command]
pub async fn save_update_settings(app: AppHandle, check_updates: bool, tests: bool) -> Res<()> {
    let b = |v: bool| if v { "1" } else { "0" };
    set(&app, CHECK, b(check_updates))?;
    set(&app, TESTS, b(tests))?;
    if !check_updates {
        app.state::<Shared>().live.lock().unwrap().update = None;
        publish(&app);
        return Ok(());
    }
    std::thread::spawn(move || check(&app));
    Ok(())
}

/// Later: hidden until the next check. Skip: not offered again; a newer one still is.
#[tauri::command]
pub fn dismiss_update(app: AppHandle, s: St, skip: bool) -> Res<()> {
    let found = s.live.lock().unwrap().update.take();
    if skip && let Some(u) = found {
        set(&app, SKIP, &u.release.version)?;
    }
    publish(&app);
    Ok(())
}

/// Open the release page of the version on offer (only ever a page of Kosha's own repository).
#[tauri::command]
pub fn open_release(app: AppHandle, s: St) -> Res<()> {
    let page = s
        .live
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .update
        .as_ref()
        .map_or(format!("{REPO}/releases"), |u| u.release.page.clone());
    if page != format!("{REPO}/releases") && !page.starts_with(&format!("{REPO}/")) {
        return Err("That is not one of Kosha's pages.".into());
    }
    app.opener().open_url(page, None::<&str>).map_err(|e| e.to_string())
}

/// Download the version on offer, check its signature, install it and start again.
#[tauri::command]
pub async fn install_update(app: AppHandle) -> Res<()> {
    let found =
        app.state::<Shared>().live.lock().unwrap().update.clone().ok_or("There is no new version to install.")?;
    if !found.can_install {
        return Err("This copy of Kosha cannot update itself: download the new version from its release page.".into());
    }
    #[cfg(desktop)]
    {
        use tauri_plugin_updater::UpdaterExt;
        let s = app.state::<Shared>();
        if s.live.lock().unwrap().syncing.is_some() {
            return Err("Kosha is syncing right now. Update once it has finished.".into());
        }
        let version = found.release.version.clone();
        let manifest = found.release.manifest.parse().map_err(|e| format!("{e}"))?;
        let update = app
            .updater_builder()
            .timeout(Duration::from_secs(60))
            .endpoints(vec![manifest])
            .map_err(|e| e.to_string())?
            .version_comparator(move |_, r| r.version.to_string() == version)
            .build()
            .map_err(|e| e.to_string())?
            .check()
            .await
            .map_err(|e| format!("Could not reach the update files ({e})."))?
            .ok_or("That version's update files are missing.")?;
        let bytes = update
            .download(|_, _| {}, || {})
            .await
            .map_err(|e| format!("The download failed or did not pass the signature check ({e})."))?;
        // Nothing may start syncing while the program is replaced.
        crate::stop_loop(&s);
        update.install(&bytes).map_err(|e| format!("The update could not be installed ({e})."))?;
        app.restart();
    }
    #[cfg(mobile)]
    Err("This copy of Kosha cannot update itself.".into())
}
