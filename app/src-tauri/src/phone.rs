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
