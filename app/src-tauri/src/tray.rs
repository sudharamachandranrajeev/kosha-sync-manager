//! The tray icon: Kosha's state at a glance, told apart by shape as well as colour (a tick,
//! two arrows, two bars, an exclamation mark), and a quick way back in. Closing the window
//! only hides it; "Quit Kosha" really quits. Where a Linux desktop has no tray, starting Kosha
//! again brings the window back.

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Emitter, Manager, WindowEvent};

use crate::Look;

const TRAY_ID: &str = "kosha";
const SIZE: u32 = 32;

/// A 32×32 icon: a filled circle in the state's colour with a white mark.
fn icon(look: Look) -> Image<'static> {
    let (bg, mark): ([u8; 3], fn(f32, f32) -> bool) = match look {
        // A tick.
        Look::Ok => ([0x2e, 0x9e, 0x6b], |x, y| {
            let d1 = ((y - x - 2.0) / 1.414).abs() < 1.6 && (9.0..=14.0).contains(&x);
            let d2 = ((y + x - 30.0) / 1.414).abs() < 1.6 && (13.0..=23.0).contains(&x);
            (d1 && y >= 10.0) || (d2 && y <= 22.0)
        }),
        // Two arrows: up on the left, down on the right.
        Look::Syncing => ([0x2f, 0x6f, 0xd6], |x, y| {
            let up = (11.0..=13.0).contains(&x) && (11.0..=23.0).contains(&y)
                || (y - 8.0) >= (x - 12.0).abs() && (8.0..=13.0).contains(&y);
            let down = (19.0..=21.0).contains(&x) && (9.0..=21.0).contains(&y)
                || (24.0 - y) >= (x - 20.0).abs() && (19.0..=24.0).contains(&y);
            up || down
        }),
        // Two bars.
        Look::Paused => ([0x7a, 0x80, 0x8a], |x, y| {
            (9.0..=23.0).contains(&y) && ((10.0..=13.5).contains(&x) || (18.5..=22.0).contains(&x))
        }),
        // An exclamation mark.
        Look::Needs => ([0xd6, 0x3a, 0x2f], |x, y| {
            (14.5..=17.5).contains(&x) && ((7.0..=18.0).contains(&y) || (21.0..=24.0).contains(&y))
        }),
    };
    let mut px = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    let c = (SIZE as f32 - 1.0) / 2.0;
    for j in 0..SIZE {
        for i in 0..SIZE {
            let (x, y) = (i as f32, j as f32);
            let r = ((x - c).powi(2) + (y - c).powi(2)).sqrt();
            let alpha = (15.8 - r).clamp(0.0, 1.0);
            let rgb = if mark(x, y) { [0xff, 0xff, 0xff] } else { bg };
            px.extend_from_slice(&[rgb[0], rgb[1], rgb[2], (alpha * 255.0) as u8]);
        }
    }
    Image::new_owned(px, SIZE, SIZE)
}

/// Show the state in the tray: its icon, and its sentence as the tooltip.
pub fn show(app: &AppHandle, look: Look, sentence: &str) {
    if let Some(t) = app.tray_by_id(TRAY_ID) {
        let _ = t.set_icon(Some(icon(look)));
        let _ = t.set_tooltip(Some(format!("Kosha: {sentence}")));
    }
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

pub fn setup(app: &App) -> tauri::Result<()> {
    let main = app.get_webview_window("main").expect("main window is declared in tauri.conf.json");
    let w = main.clone();
    main.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = w.hide();
        }
    });

    let open = MenuItem::with_id(app, "open", "Open Kosha", true, None::<&str>)?;
    let sync = MenuItem::with_id(app, "sync", "Sync now", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "Pause for 1 hour", true, None::<&str>)?;
    let resume = MenuItem::with_id(app, "resume", "Resume", true, None::<&str>)?;
    let conflicts = MenuItem::with_id(app, "conflicts", "Conflicts…", true, None::<&str>)?;
    let restore = MenuItem::with_id(app, "restore", "Restore files…", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Kosha", true, None::<&str>)?;
    TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon(Look::Paused))
        .tooltip("Kosha: starting")
        .menu(&Menu::with_items(
            app,
            &[&open, &sync, &sep, &pause, &resume, &sep2, &conflicts, &restore, &quit],
        )?)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => show_main(app),
            "sync" => crate::sync_now_anyway(app),
            "pause" => crate::pause_for(app, 60),
            "resume" => crate::pause_for(app, 0),
            page @ ("conflicts" | "restore") => {
                show_main(app);
                let _ = app.emit("open-page", page);
            }
            "quit" => crate::quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}
