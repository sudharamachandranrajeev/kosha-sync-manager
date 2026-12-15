//! Android-only parts, done in Kotlin (`gen/android/.../KoshaPlugin.kt`) and called from here.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::plugin::{Builder, PluginHandle, TauriPlugin};
use tauri::{AppHandle, Manager, Runtime};

struct Phone<R: Runtime>(PluginHandle<R>);

pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("kosha")
        .setup(|app, api| {
            let h = api.register_android_plugin("dev.kosha.app", "KoshaPlugin")?;
            app.manage(Phone(h));
            Ok(())
        })
        .build()
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Storage {
    /// "All files access" is on, so ordinary folders can be read and written.
    pub granted: bool,
    /// The phone's Download folder.
    pub downloads: PathBuf,
}

fn handle<R: Runtime>(app: &AppHandle<R>) -> &PluginHandle<R> {
    &app.state::<Phone<R>>().inner().0
}

pub fn storage<R: Runtime>(app: &AppHandle<R>) -> Result<Storage, String> {
    handle(app).run_mobile_plugin("storage", ()).map_err(|e| e.to_string())
}

pub fn ask_storage<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    handle(app).run_mobile_plugin::<()>("askStorage", ()).map_err(|e| e.to_string())
}

pub fn open<R: Runtime>(app: &AppHandle<R>, path: &Path) -> Result<(), String> {
    #[derive(Serialize)]
    struct Args<'a> {
        path: &'a Path,
    }
    handle(app).run_mobile_plugin::<()>("open", Args { path }).map_err(|e| e.to_string())
}

/// Start, or change the rules of, the background job: every 15 minutes, on any network or
/// only unmetered ones, any time or only while charging.
pub fn schedule<R: Runtime>(app: &AppHandle<R>, unmetered: bool, charging: bool) -> Result<(), String> {
    #[derive(Serialize)]
    struct Args {
        unmetered: bool,
        charging: bool,
    }
    handle(app).run_mobile_plugin::<()>("schedule", Args { unmetered, charging }).map_err(|e| e.to_string())
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Background {
    /// Android's battery saving leaves the job alone.
    pub exempt: bool,
    /// When the background job last finished a pass (seconds since 1970).
    #[serde(default)]
    pub last_pass: Option<u64>,
}

pub fn background<R: Runtime>(app: &AppHandle<R>) -> Result<Background, String> {
    handle(app).run_mobile_plugin("background", ()).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
struct Now {
    metered: bool,
    charging: bool,
}

/// Let the engine ask Android about the network and power while the app is open (the
/// background job is told them directly). A failed question counts as Wi-Fi and a charger.
pub fn answer_power<R: Runtime>(app: &AppHandle<R>) {
    let app = app.clone();
    kosha_core::power::set_source(move || {
        handle(&app).run_mobile_plugin::<Now>("conditions", ()).map_or((false, false), |n| (!n.charging, n.metered))
    });
}

pub fn ask_background<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    handle(app).run_mobile_plugin::<()>("askBackground", ()).map_err(|e| e.to_string())
}

// ---- The background job's way in (KoshaNative.kt) ----

use std::sync::atomic::{AtomicBool, Ordering};

use jni::JNIEnv;
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jstring};
use kosha_core::engine::Kosha;
use kosha_core::hub::{Conditions, FolderRow, Mode};
use kosha_core::run::RunEvent;

/// Set when Android ends the job; the pass stops at the next file.
static STOP: AtomicBool = AtomicBool::new(false);

#[derive(Serialize)]
struct Pass {
    /// The server was reached.
    reached: bool,
    /// What needs the person, for a notification.
    needs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// Why the big-transfer notification could not be shown, for the job's log.
    #[serde(skip_serializing_if = "Option::is_none")]
    moving_error: Option<String>,
}

/// Where "Share to Kosha" puts what is shared (ShareActivity.kt), and its name in Kosha.
const SHARED_DIR: &str = "shared";
const SHARED_NAME: &str = "Shared to Kosha";

/// Once something has been shared, sync that folder: Upload mode, so clearing it on the phone
/// later leaves everything in Kosha.
fn share_folder(k: &Kosha) -> kosha_core::Result<()> {
    let dir = k.home().join(SHARED_DIR);
    let used = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
    let path = dir.to_string_lossy().into_owned();
    let mine = k.my_folders()?;
    if !used || mine.iter().any(|f| f.path == path) {
        return Ok(());
    }
    // Keep clear of a folder of the same name this phone already syncs.
    let root = (1..)
        .map(|n| if n == 1 { SHARED_NAME.to_string() } else { format!("{SHARED_NAME} {n}") })
        .find(|r| !mine.iter().any(|f| &f.root == r))
        .unwrap_or_default();
    k.set_folder(FolderRow { root, path, mode: Mode::Upload, ..Default::default() })
}

/// One sync pass over every folder, then what needs the person. `moving` hears how far a big
/// transfer has got (folder, "sending 3 of 40", no, of), at most once a second.
fn pass(k: &Kosha, now: Conditions, moving: &mut dyn FnMut(&str, &str, u64, u64)) -> Pass {
    STOP.store(false, Ordering::Relaxed);
    let mut needs = Vec::new();
    let mut shown: Option<std::time::Instant> = None;
    if let Err(e) = share_folder(k) {
        needs.push(format!("Kosha could not set up the folder for shared files: {e}"));
    }
    let reached = k.sync_once(now, &STOP, &mut |e| match e {
        RunEvent::Failed { root, error } if !error.is_offline() => needs.push(if root.is_empty() {
            format!("Kosha could not sync: {error}")
        } else {
            format!("{root} could not sync: {error}")
        }),
        RunEvent::Synced { root, report } => {
            if report.held_deletes > 0 {
                needs.push(format!(
                    "Kosha held {} in {root}: {}.",
                    crate::plural(report.held_deletes, "deletion", "deletions"),
                    report.held_reason.as_deref().unwrap_or("too many at once")
                ));
            }
            if !report.refused.is_empty() {
                needs.push(format!(
                    "{} in {root} cannot be kept on this phone under {} name.",
                    crate::plural(report.refused.len() as u64, "file", "files"),
                    if report.refused.len() == 1 { "its" } else { "their" }
                ));
            }
        }
        RunEvent::Moving { root, sending, no, of } => {
            if let Some(text) = crate::moving_text(sending, no, of)
                && (no == of || shown.is_none_or(|at| at.elapsed().as_secs() >= 1))
            {
                shown = Some(std::time::Instant::now());
                moving(root, &text, no, of);
            }
        }
        _ => {}
    });
    for f in k.my_folders().unwrap_or_default() {
        let n = kosha_core::manage::conflicts(Path::new(&f.path)).len() as u64;
        if n > 0 {
            needs.push(format!("{} in {} changed on two devices.", crate::plural(n, "file", "files"), f.root));
        }
    }
    if let Ok(d) = k.damaged_files()
        && !d.is_empty()
    {
        needs.push(format!("{} damaged in storage.", crate::plural(d.len() as u64, "file is", "files are")));
    }
    Pass { reached, needs, error: None, moving_error: None }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kosha_app_KoshaNative_syncOnce<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    context: JObject<'l>,
    home: JString<'l>,
    metered: jboolean,
    charging: jboolean,
    worker: JObject<'l>,
) -> jstring {
    let now = Conditions { metered: metered != 0, on_battery: charging == 0 };
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Pass, String> {
        let home: String = env.get_string(&home).map_err(|e| e.to_string())?.into();
        // Without the window, the keyring needs the job's own Android context.
        let ctx = android_native_keyring_store::AndroidContext::new(&mut env, &context).map_err(|e| e.to_string())?;
        let store = android_native_keyring_store::Store::new_with_context(ctx, Default::default())
            .map_err(|e| e.to_string())?;
        kosha_core::hub::use_android_keyring(store);
        let mut moving_error = None;
        // Tells the job how far a big transfer has got, for its "sending 3 of 40" notification.
        let mut moving = |root: &str, text: &str, no: u64, of: u64| {
            let shown = (|| -> jni::errors::Result<()> {
                let (root, text) = (env.new_string(root)?, env.new_string(text)?);
                env.call_method(
                    &worker,
                    "moving",
                    "(Ljava/lang/String;Ljava/lang/String;JJ)V",
                    &[(&root).into(), (&text).into(), (no as i64).into(), (of as i64).into()],
                )?;
                Ok(())
            })();
            // A notification that failed must not end the sync; the first failure is logged.
            if let Err(e) = shown {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
                moving_error.get_or_insert(e.to_string());
            }
        };
        let mut p = pass(&crate::engine(Path::new(&home)), now, &mut moving);
        p.moving_error = moving_error;
        Ok(p)
    }));
    let out = match run {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => Pass { reached: false, needs: Vec::new(), error: Some(e), moving_error: None },
        Err(_) => {
            Pass { reached: false, needs: Vec::new(), error: Some("the sync pass crashed".into()), moving_error: None }
        }
    };
    let text = serde_json::to_string(&out).unwrap_or_default();
    env.new_string(text).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_kosha_app_KoshaNative_stop<'l>(_env: JNIEnv<'l>, _class: JClass<'l>) {
    STOP.store(true, Ordering::Relaxed);
}
